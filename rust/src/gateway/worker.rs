//! The admin API writes the configuration of Claude Code and Codex, and that code stays in Node. It runs
//! only while somebody uses the dashboard or the CLI, so it holds no memory for the rest of the day.

use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::Request;
use hyper::body::{Frame, Incoming, SizeHint};
use hyper::header::{HOST, HeaderValue};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::Notify;

use super::reply::{Reply, json_reply};
use super::store::Paths;
use crate::js;
use crate::net::{Body, Client};

/// The exit code of the `autoupdate` job when it put new code on the disk.
pub const UPDATED: i32 = 10;
const START_LIMIT: Duration = Duration::from_secs(20);

struct Running {
    child: Child,
    port: u16,
}

pub struct Worker {
    client: Arc<Client>,
    script: std::path::PathBuf,
    port: u16,
    idle: Duration,
    running: tokio::sync::Mutex<Option<Running>>,
    /// Open calls, and how many there were: the worker stops when both stay the same for `idle`.
    open: AtomicUsize,
    calls: AtomicU64,
    /// An update put new code on the disk.
    pub updated: Notify,
}

fn node() -> std::ffi::OsString {
    std::env::var_os("LLM_SWITCHER_NODE").filter(|n| !n.is_empty()).unwrap_or_else(|| "node".into())
}

fn script(paths: &Paths) -> std::path::PathBuf {
    paths.root.join("admin-worker.mjs")
}

/// Rewrites a config of an older release, before the first request needs it.
pub fn migrate(paths: &Paths) -> Result<(), String> {
    let run = std::process::Command::new(node()).arg(script(paths)).arg("migrate").stdin(Stdio::null()).output();
    let output = run.map_err(|e| format!("cannot run node to migrate {}: {e}", paths.config.display()))?;
    if output.status.success() {
        return Ok(());
    }
    let error = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    eprintln!("[llm-switcher:ERROR] {error}");
    Err(error)
}

/// The answer of the worker. It keeps the worker alive until its last byte.
struct Held {
    body: Incoming,
    _open: Open,
}

struct Open(Arc<Worker>);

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

impl hyper::body::Body for Held {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        Pin::new(&mut self.body).poll_frame(cx).map_err(std::io::Error::other)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

impl Worker {
    pub fn new(client: Arc<Client>, paths: &Paths, port: u16) -> Arc<Self> {
        let idle = std::env::var("LLM_SWITCHER_ADMIN_IDLE_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(30_000);
        let (script, idle) = (script(paths), Duration::from_millis(idle));
        Arc::new(Self { client, script, port, idle, running: Default::default(), open: AtomicUsize::new(0), calls: AtomicU64::new(0), updated: Notify::new() })
    }

    fn command(&self, job: &str) -> Command {
        let mut command = Command::new(node());
        command.arg(&self.script).arg(job).arg("--port").arg(self.port.to_string());
        // The worker lives as long as this pipe, also when this process is killed.
        command.stdin(Stdio::piped()).kill_on_drop(true);
        command
    }

    /// The port of the worker, which starts when it does not run.
    async fn port(self: &Arc<Self>) -> Result<u16, String> {
        let mut running = self.running.lock().await;
        if let Some(worker) = running.as_mut()
            && matches!(worker.child.try_wait(), Ok(None))
        {
            return Ok(worker.port);
        }
        let mut child = self.command("serve").stdout(Stdio::piped()).spawn().map_err(|e| format!("cannot start node: {e}"))?;
        let mut lines = BufReader::new(child.stdout.take().expect("stdout is piped")).lines();
        let first = tokio::time::timeout(START_LIMIT, lines.next_line()).await;
        let first = first.ok().and_then(Result::ok).flatten().unwrap_or_default();
        let port = js::parse(first.as_bytes()).ok().and_then(|v| v["port"].as_u64()).and_then(|p| u16::try_from(p).ok());
        let port = port.ok_or("the admin process did not start; its error is in the log of the gateway")?;
        let this = Arc::downgrade(self);
        tokio::spawn(async move {
            while let Ok(Some(line)) = lines.next_line().await {
                match this.upgrade() {
                    Some(this) if line == r#"{"event":"updated"}"# => this.updated.notify_one(),
                    _ => println!("{line}"),
                }
            }
        });
        *running = Some(Running { child, port });
        Ok(port)
    }

    pub async fn call(self: &Arc<Self>, mut request: Request<Body>) -> Reply {
        self.open.fetch_add(1, Ordering::Relaxed);
        self.calls.fetch_add(1, Ordering::Relaxed);
        let open = Open(self.clone());
        let sent = async {
            let port = self.port().await?;
            let path = request.uri().path_and_query().map_or("/", |p| p.as_str()).to_owned();
            *request.uri_mut() = format!("http://127.0.0.1:{port}{path}").parse().map_err(|_| "bad path")?;
            if let Ok(host) = HeaderValue::from_str(&format!("127.0.0.1:{port}")) {
                request.headers_mut().insert(HOST, host);
            }
            self.client.pass(request).await
        };
        match sent.await {
            Ok(response) => {
                let (mut parts, body) = response.into_parts();
                for name in ["connection", "keep-alive", "transfer-encoding"] {
                    parts.headers.remove(name);
                }
                Reply::from_parts(parts, Held { body, _open: open }.boxed())
            }
            Err(error) => json_reply(502, &serde_json::json!({ "error": format!("The admin process does not answer: {error}") })),
        }
    }

    /// Runs one job in a process of its own, and gives its exit code.
    pub async fn job(&self, job: &str, input: &Value) -> i32 {
        let mut command = self.command(job);
        command.env("LLM_SWITCHER_JOB", js::to_json(input));
        match command.spawn() {
            Ok(mut child) => {
                // `wait` closes the pipe first, and the pipe is what keeps the job alive.
                let pipe = child.stdin.take();
                let status = child.wait().await;
                drop(pipe);
                status.ok().and_then(|s| s.code()).unwrap_or(1)
            }
            Err(error) => {
                eprintln!("[llm-switcher:ERROR] cannot start node for {job}: {error}");
                1
            }
        }
    }
}
