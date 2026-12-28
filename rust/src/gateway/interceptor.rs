//! The interceptor inside the gateway process. state.mjs decides when it runs and with which tools; it
//! asks for that through `/_control/interceptor`, where it starts a process for the Node gateway.

use serde_json::{Value, json};
use tokio::sync::Mutex;

use super::Gateway;
use crate::blindfold::{self, Options, Running};
use crate::js;

#[derive(Default)]
pub struct Slot(Mutex<Option<Running>>);

impl Slot {
    /// For the next gateway, which binds the same port. The requests in progress go on.
    pub async fn free_port(&self) {
        if let Some(running) = self.0.lock().await.as_mut() {
            running.stop_listening().await;
        }
    }
}

impl Gateway {
    /// `{port, certs, activeTools}` runs it with these values. Anything else stops it.
    pub async fn set_interceptor(&self, wanted: &Value) -> Value {
        let mut slot = self.interceptor.0.lock().await;
        // The old one holds the port that the new one needs.
        if let Some(mut running) = slot.take() {
            running.stop_listening().await;
        }
        let Some(port) = wanted["port"].as_u64().and_then(|p| u16::try_from(p).ok()) else { return json!({ "ok": true }) };
        let paths = &self.store.paths;
        let options = Options {
            port,
            gateway_host: "127.0.0.1".into(),
            gateway_port: self.port,
            config: paths.config.clone(),
            certs: js::text(&wanted["certs"]).into(),
            token_file: paths.admin_token(),
            active_tools: js::text(&wanted["activeTools"]).into(),
            embedded: true,
            ..Default::default()
        };
        match blindfold::start(options).await {
            Ok(running) => {
                *slot = Some(running);
                json!({ "ok": true })
            }
            Err(error) => {
                eprintln!("[blindfold] {error}");
                json!({ "ok": false, "error": error })
            }
        }
    }

    /// Runs the one that this gateway had before it stopped.
    pub async fn start_recorded_interceptor(&self) {
        let file = self.store.paths.beside_config("blindfold.json");
        let recorded = std::fs::read(file).ok().and_then(|b| js::parse(&b).ok()).unwrap_or_default();
        if recorded["gatewayPort"] == self.port && recorded["certs"].is_string() {
            self.set_interceptor(&recorded).await;
        }
    }
}
