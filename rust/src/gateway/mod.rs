//! The gateway: Claude Code, Codex and agy send their requests here, and each goes to the profile of its
//! tool, in the format that the provider speaks.

mod codeassist;
mod contract;
mod convert;
mod goalcheck;
mod idle;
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
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::net::TcpListener;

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
    admin_token: String,
    requests: Log,
    goals: Log,
    /// The last version of each tool, and when its catalog was asked for. No time: the catalog has it.
    tools_seen: Mutex<HashMap<&'static str, (String, Option<Instant>)>>,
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

    fn debug(&self, line: impl FnOnce() -> String) {
        if self.store.load().is_some_and(|c| js::truthy(&c["debug"])) {
            println!("[DEBUG] {}", line());
        }
    }
}

pub fn run(args: &Args) -> i32 {
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("[llm-switcher:ERROR] cannot start: {error}");
            return 1;
        }
    };
    runtime.block_on(async {
        serve(args).await.unwrap_or_else(|error| {
            eprintln!("[llm-switcher:ERROR] {error}");
            1
        })
    })
}

async fn serve(args: &Args) -> Result<i32, String> {
    let paths = store::Paths::from_env()?;
    let admin_token = store::ensure_secret(&paths.admin_token())?;
    // The key of the agy relay. Each proof reads the file, so no copy stays here.
    store::ensure_secret(&paths.gateway_secret())?;
    let store = Arc::new(store::Store::new(paths, worker::migrate));
    let config = store.load();
    let port = store::port(args, config.as_deref());
    if config.is_none() {
        let error = store.error().unwrap_or_else(|| "missing file".into());
        eprintln!("[llm-switcher:WARN] Could not load {}: {error}. Copy config.example.json to config.json.", store.paths.config.display());
    }
    let client = Arc::new(Client::new()?);
    let gateway = Arc::new(Gateway {
        port,
        windows: Arc::new(windows::Windows::new(&store.paths.state)),
        bifrost: request::Bifrost::new(),
        idle: idle::Cache::new(&store.paths.state),
        lab: contract::Lab::new(store.clone(), client.clone()),
        google: codeassist::Google::from_env(),
        worker: worker::Worker::new(client.clone(), &store.paths, port),
        admin_token,
        requests: Log::default(),
        goals: Log::default(),
        tools_seen: Mutex::default(),
        store,
        client,
    });
    // --autoupdate is on the command line of the service: each logon starts the newest release.
    if args.has("autoupdate") && gateway.worker.job("autoupdate", &Value::Null).await == worker::UPDATED {
        return hand_over(None).await;
    }

    let listener = TcpListener::bind(("127.0.0.1", port)).await.map_err(|error| match error.kind() {
        ErrorKind::AddrInUse => format!(
            "Port {port} is already in use by another process!\n- Run 'switch status' to check, or 'switch off' to stop a running LLM Switcher.\n- If another tool (e.g. headroom/rtk/proxy) is using port {port}, change \"port\" in config.json or pass --port."
        ),
        _ => format!("cannot listen on port {port}: {error}"),
    })?;
    println!("[llm-switcher] Server running on http://127.0.0.1:{port}");
    println!("[llm-switcher] Web UI available at: http://127.0.0.1:{port}/ui (open it with `switch ui`)");
    println!("[llm-switcher] Endpoints: /v1/messages (Claude Code) | /v1/responses (Codex)");
    // The launch files and the interceptor follow the config, also after a change without the gateway.
    let starter = gateway.clone();
    tokio::spawn(async move { starter.worker.job("startup", &Value::Null).await });

    loop {
        tokio::select! {
            () = gateway.worker.updated.notified() => return hand_over(Some(listener)).await,
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => drop(tokio::spawn(server::serve(gateway.clone(), stream))),
                // Out of file descriptors, for one: wait for some to close.
                Err(error) => {
                    eprintln!("[llm-switcher:ERROR] {error}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            },
        }
    }
}

/// Starts the new code as a child, which takes the port. This process ends its open streams and then
/// waits as the parent, so a service manager keeps the pid that it started.
async fn hand_over(listener: Option<TcpListener>) -> Result<i32, String> {
    drop(listener);
    let program = std::env::current_exe().map_err(|e| e.to_string())?;
    let arguments = std::env::args_os().skip(1).filter(|a| a != "--autoupdate");
    let mut child = tokio::process::Command::new(program).args(arguments).kill_on_drop(true).spawn().map_err(|e| format!("cannot start the new version: {e}"))?;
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
    use serde_json::json;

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
