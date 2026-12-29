//! The gateway: Claude Code, Codex and agy send their requests here, and each goes to the profile of its
//! tool, in the format that the provider speaks.

mod codeassist;
mod contract;
mod convert;
mod goalcheck;
mod idle;
mod interceptor;
mod reply;
mod request;
mod server;
mod store;
mod turn;
mod websocket;
mod windows;
mod worker;

use std::collections::{HashMap, VecDeque};
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::process::{Child, Command};
use tokio::sync::watch;

use crate::args::Args;
use crate::js;
use crate::net::Client;

type Log = Mutex<VecDeque<Value>>;

const REQUESTS: usize = 40;
const GOALS: usize = 64;

pub struct Gateway {
    /// Fixed at the start: the tools hold it in their environment.
    port: u16,
    store: Arc<store::Store>,
    client: Arc<Client>,
    windows: Arc<windows::Windows>,
    bifrost: request::Bifrost,
    idle: idle::Cache,
    lab: Arc<contract::Lab>,
    google: codeassist::Google,
    worker: Arc<worker::Worker>,
    interceptor: interceptor::Slot,
    admin_token: String,
    requests: Log,
    goals: Log,
    /// The versions of the tools, and when a catalog was asked for each. No time: the catalog has it.
    tools_seen: Mutex<HashMap<(&'static str, String), Option<Instant>>>,
    /// One catalog job at a time.
    catalog: tokio::sync::Mutex<()>,
}

/// The file that this process runs, and the size and time that it had at the start. Linux cannot name the
/// file any more after an install replaced it.
pub struct Program {
    path: PathBuf,
    stamp: String,
}

impl Program {
    fn current() -> Result<Self, String> {
        let path = std::env::current_exe().map_err(|e| format!("cannot find the program of this process: {e}"))?;
        let meta = std::fs::metadata(&path).ok();
        let time = meta.as_ref().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
        Ok(Self { path, stamp: format!("{}:{}", meta.map_or(0, |m| m.len()), time.unwrap_or_default().as_millis()) })
    }
}

fn push(log: &Log, size: usize, mut entry: Value, kind: &str) {
    entry["id"] = format!("{kind}_{}_{}", js::now_ms(), js::random_hex(2)).into();
    entry["timestamp"] = js::now_ms().into();
    let mut log = log.lock().unwrap();
    if log.len() >= size {
        log.pop_front();
    }
    log.push_back(entry);
}

impl Gateway {
    fn log_request(&self, entry: Value) {
        push(&self.requests, REQUESTS, entry, "req");
    }

    fn log_goal(&self, entry: Value) {
        push(&self.goals, GOALS, entry, "gc");
    }

    fn debugs(&self) -> bool {
        self.store.load().is_some_and(|c| js::truthy(&c["debug"]))
    }

    fn debug(&self, line: impl FnOnce() -> String) {
        if self.debugs() {
            say!("[DEBUG] {}", line());
        }
    }
}

pub fn run(args: &Args) -> i32 {
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().thread_stack_size(js::STACK).build() {
        Ok(runtime) => runtime,
        Err(error) => {
            warn!("[llm-switcher:ERROR] cannot start: {error}");
            return 1;
        }
    };
    runtime.block_on(async {
        serve(args).await.unwrap_or_else(|error| {
            warn!("[llm-switcher:ERROR] {error}");
            1
        })
    })
}

async fn serve(args: &Args) -> Result<i32, String> {
    let root = args.get("root").ok_or("--root must name the folder that holds switch.mjs and ui.html")?;
    let paths = store::Paths::new(root);
    let admin_token = store::ensure_secret(&paths.admin_token())?;
    // The key of the agy relay. Each proof reads the file, so no copy stays here.
    store::ensure_secret(&paths.gateway_secret())?;
    let store = Arc::new(store::Store::new(paths, worker::migrate));
    let config = store.load();
    let port = store::port(args, config.as_deref());
    if config.is_none() {
        let error = store.error().unwrap_or_else(|| "missing file".into());
        warn!("[llm-switcher:WARN] Could not load {}: {error}. Copy config.example.json to config.json.", store.paths.config.display());
    }
    let (client, program) = (Arc::new(Client::new()?), Arc::new(Program::current()?));
    let gateway = Arc::new(Gateway {
        port,
        windows: Arc::new(windows::Windows::new(&store.paths.state)),
        bifrost: request::Bifrost::new(),
        idle: idle::Cache::new(&store.paths.state),
        lab: contract::Lab::new(store.clone(), client.clone()),
        google: codeassist::Google::from_env(),
        worker: worker::Worker::new(client.clone(), &store.paths, program.clone(), port, &admin_token),
        interceptor: Default::default(),
        admin_token,
        requests: Log::default(),
        goals: Log::default(),
        tools_seen: Mutex::default(),
        catalog: Default::default(),
        store,
        client,
    });
    // --autoupdate is on the command line of the service: each logon starts the newest release.
    if args.has("autoupdate") && gateway.worker.job("autoupdate", &json!({})).await["restarts"] == true {
        match successor(&program) {
            Ok(child) => return follow(child).await,
            Err(error) => warn!("[llm-switcher:ERROR] {error}. This version goes on."),
        }
    }

    let mut listener = listen(port).await?;
    say!("[llm-switcher] Server running on http://127.0.0.1:{port}");
    say!("[llm-switcher] Web UI available at: http://127.0.0.1:{port}/ui (open it with `switch ui`)");
    say!("[llm-switcher] Endpoints: /v1/messages (Claude Code) | /v1/responses (Codex)");
    let starter = gateway.clone();
    tokio::spawn(async move {
        // The tools reach no host without it, so it does not wait for Node.
        starter.start_recorded_interceptor().await;
        // It follows the config, which can have changed while no gateway ran.
        starter.worker.job("startup", &json!({})).await;
    });

    let (leaving, open) = watch::channel(false);
    loop {
        tokio::select! {
            () = gateway.worker.restart.notified() => {
                drop(listener);
                gateway.interceptor.free_port().await;
                match successor(&program) {
                    Ok(child) => {
                        // A client that keeps an idle connection must reach the new gateway with its next request.
                        leaving.send_replace(true);
                        return follow(child).await;
                    }
                    Err(error) => {
                        warn!("[llm-switcher:ERROR] {error}. This version goes on.");
                        listener = listen(port).await?;
                        gateway.start_recorded_interceptor().await;
                    }
                }
            }
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => drop(tokio::spawn(server::serve(gateway.clone(), stream, open.clone()))),
                // Out of file descriptors, for one: wait for some to close.
                Err(error) => {
                    warn!("[llm-switcher:ERROR] {error}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            },
        }
    }
}

async fn listen(port: u16) -> Result<TcpListener, String> {
    TcpListener::bind(("127.0.0.1", port)).await.map_err(|error| match error.kind() {
        ErrorKind::AddrInUse => format!(
            "Port {port} is already in use by another process!\n- Run 'switch status' to check, or 'switch off' to stop a running LLM Switcher.\n- If another tool (e.g. headroom/rtk/proxy) is using port {port}, change \"port\" in config.json or pass --port."
        ),
        _ => format!("cannot listen on port {port}: {error}"),
    })
}

/// Starts the new program as a child, which takes the port.
fn successor(program: &Program) -> Result<Child, String> {
    let arguments = std::env::args_os().skip(1).filter(|a| a != "--autoupdate");
    let started = Command::new(&program.path).args(arguments).kill_on_drop(true).spawn();
    started.map_err(|e| format!("cannot start the new version of {}: {e}", program.path.display()))
}

/// This process ends its open streams and then waits as the parent, so a service manager keeps the pid
/// that it started.
async fn follow(mut child: Child) -> Result<i32, String> {
    let status = tokio::select! {
        status = child.wait() => status.map_err(|e| e.to_string())?,
        () = crate::stop_signal() => {
            let _ = child.kill().await;
            return Ok(0);
        }
    };
    Ok(status.code().unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_log_keeps_the_newest_entries() {
        let log = Log::default();
        for n in 0..5 {
            push(&log, 3, json!({ "n": n }), "req");
        }
        let kept: Vec<_> = log.lock().unwrap().iter().map(|e| e["n"].clone()).collect();
        assert_eq!(kept, [2, 3, 4]);
    }
}
