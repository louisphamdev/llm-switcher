//! `--capture DIR`: records what a client sends, for diagnosis. A capture never records how the
//! client authenticates, and a failure to write one never fails the request.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hyper::header::HeaderMap;
use serde_json::{Map, Value, json};

use crate::wsframe::{Frame, FrameReader};

const LIMIT: usize = 200_000;
const MAX_MESSAGE: u64 = 64 << 20;
const QUIET: Duration = Duration::from_millis(800);

const SECRET: [&str; 9] = [
    "authorization", "proxy-authorization", "cookie", "set-cookie", "x-api-key", "api-key", "chatgpt-account-id",
    "openai-organization", "x-goog-user-project",
];

pub fn redact(headers: &HeaderMap) -> Value {
    let mut out = Map::new();
    for name in headers.keys() {
        let value = if SECRET.contains(&name.as_str()) {
            "<redacted>".to_owned()
        } else {
            let all: Vec<_> = headers.get_all(name).iter().map(|v| String::from_utf8_lossy(v.as_bytes())).collect();
            all.join(", ")
        };
        out.insert(name.to_string(), value.into());
    }
    out.into()
}

pub fn file_name(method: &str, target: &str) -> String {
    let path = target.split('?').next().unwrap_or("");
    let mut safe = String::new();
    for c in path.chars() {
        if c.is_ascii_alphanumeric() || "._-".contains(c) {
            safe.push(c);
        } else if !safe.ends_with('_') {
            safe.push('_');
        }
    }
    let safe = safe.trim_matches('_');
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
    format!("{now}-{}-{}.json", method.to_uppercase(), if safe.is_empty() { "root" } else { safe })
}

fn clip(text: String) -> String {
    match text.char_indices().nth(LIMIT) {
        Some((at, _)) => format!("{}...[truncated]", &text[..at]),
        None => text,
    }
}

/// The wire bytes are compressed when the client asked for it. Only this copy is decoded.
pub fn decode_body(raw: &[u8], encoding: &str) -> String {
    let name = encoding.trim().to_ascii_lowercase();
    let mut out = Vec::new();
    let result = match name.as_str() {
        "gzip" | "x-gzip" => flate2::read::MultiGzDecoder::new(raw).read_to_end(&mut out).map_err(|e| e.to_string()),
        "deflate" => flate2::read::ZlibDecoder::new(raw).read_to_end(&mut out).map_err(|e| e.to_string()),
        "br" => brotli::Decompressor::new(raw, 4096).read_to_end(&mut out).map_err(|e| e.to_string()),
        "zstd" => ruzstd::decoding::StreamingDecoder::new(raw)
            .map_err(|e| e.to_string())
            .and_then(|mut d| d.read_to_end(&mut out).map_err(|e| e.to_string())),
        _ => return String::from_utf8_lossy(raw).into_owned(),
    };
    match result {
        Ok(_) => String::from_utf8_lossy(&out).into_owned(),
        Err(err) => format!("[capture: cannot decode {name} body of {} bytes: {err}]", raw.len()),
    }
}

pub struct Capture {
    dir: PathBuf,
    refused: Mutex<bool>,
    open: Mutex<Vec<Weak<WsCapture>>>,
}

impl Capture {
    pub fn new(dir: &str) -> Arc<Self> {
        Arc::new(Self { dir: dir.into(), refused: Mutex::new(false), open: Mutex::default() })
    }

    pub fn write(&self, name: &str, record: &Value) {
        match write_private(&self.dir, name, record) {
            Ok(true) => {}
            Ok(false) => {
                let mut refused = self.refused.lock().unwrap();
                if !std::mem::replace(&mut *refused, true) {
                    eprintln!(
                        "[blindfold] capture refused: {} is a symlink or is owned by another account. Nothing is recorded.",
                        self.dir.display()
                    );
                }
            }
            Err(err) => eprintln!("[blindfold] capture failed: {err}"),
        }
    }

    /// The process is about to end: write what still waits for its quiet period.
    pub fn flush_open(&self) {
        for capture in self.open.lock().unwrap().iter().filter_map(Weak::upgrade) {
            capture.flush();
        }
    }
}

/// The directory is 0700 and each file 0600. `Ok(false)` when another account owns the directory or
/// it is a symlink: that account could read the files.
fn write_private(dir: &Path, name: &str, record: &Value) -> std::io::Result<bool> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    let mut file = std::fs::OpenOptions::new();
    file.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        builder.mode(0o700);
        file.mode(0o600);
    }
    builder.create(dir)?;
    let meta = std::fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() {
        return Ok(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if meta.uid() != unsafe { libc::getuid() } {
            return Ok(false);
        }
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    // Rename: a kill mid-write keeps the previous file, and a planted symlink is replaced.
    let tmp = dir.join(format!("{name}.{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    std::io::Write::write_all(&mut file.open(&tmp)?, serde_json::to_string_pretty(record)?.as_bytes())?;
    std::fs::rename(&tmp, dir.join(name))?;
    Ok(true)
}

/// One HTTP exchange. `bodies` is false for a request that goes to its own host: those bytes can be
/// a sign-in, and a capture exists to be shared.
pub struct Exchange {
    capture: Arc<Capture>,
    bodies: bool,
    record: Map<String, Value>,
    request_encoding: String,
    response_encoding: String,
    request: Vec<u8>,
    response: Vec<u8>,
}

fn encoding(headers: &HeaderMap) -> String {
    headers.get("content-encoding").and_then(|v| v.to_str().ok()).unwrap_or("").to_owned()
}

impl Exchange {
    pub fn new(capture: Arc<Capture>, method: &str, target: &str, headers: &HeaderMap, bodies: bool) -> Arc<Mutex<Self>> {
        let mut record = Map::new();
        record.insert("method".into(), method.into());
        record.insert("url".into(), target.into());
        record.insert("requestHeaders".into(), redact(headers));
        Arc::new(Mutex::new(Self {
            capture,
            bodies,
            record,
            request_encoding: encoding(headers),
            response_encoding: String::new(),
            request: Vec::new(),
            response: Vec::new(),
        }))
    }

    pub fn answered(&mut self, status: u16, headers: &HeaderMap) {
        self.record.insert("status".into(), status.into());
        self.record.insert("responseHeaders".into(), redact(headers));
        self.response_encoding = encoding(headers);
    }

    pub fn request_bytes(&mut self, bytes: &[u8]) {
        if self.bodies {
            self.request.extend_from_slice(bytes);
        }
    }

    pub fn response_bytes(&mut self, bytes: &[u8]) {
        if self.bodies {
            self.response.extend_from_slice(bytes);
        }
    }

    pub fn finish(&mut self) {
        let mut record = std::mem::take(&mut self.record);
        if record.is_empty() {
            return;
        }
        if self.bodies {
            record.insert("requestBody".into(), clip(decode_body(&self.request, &self.request_encoding)).into());
            record.insert("responseBody".into(), clip(decode_body(&self.response, &self.response_encoding)).into());
        }
        let name = file_name(record["method"].as_str().unwrap_or(""), record["url"].as_str().unwrap_or(""));
        self.capture.write(&name, &record.into());
    }
}

/// The messages of one WebSocket. The file is written when the traffic goes quiet, not only at the
/// close: a WebSocket can stay open for as long as the client runs.
pub struct WsCapture {
    capture: Arc<Capture>,
    name: String,
    method: String,
    target: String,
    headers: Value,
    state: Mutex<WsState>,
}

struct WsState {
    client: FrameReader,
    server: FrameReader,
    messages: Vec<Value>,
    written: usize,
    dirty: Option<Instant>,
}

impl WsCapture {
    pub fn new(capture: Arc<Capture>, method: &str, target: &str, headers: Value, inflate: bool) -> Arc<Self> {
        let this = Arc::new(Self {
            name: file_name(method, target),
            method: method.into(),
            target: target.into(),
            headers,
            state: Mutex::new(WsState {
                client: FrameReader::new(inflate, MAX_MESSAGE),
                server: FrameReader::new(inflate, MAX_MESSAGE),
                messages: Vec::new(),
                written: 0,
                dirty: None,
            }),
            capture: capture.clone(),
        });
        {
            let mut open = capture.open.lock().unwrap();
            open.retain(|w| w.strong_count() > 0);
            open.push(Arc::downgrade(&this));
        }
        let weak = Arc::downgrade(&this);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(QUIET / 4).await;
                let Some(this) = weak.upgrade() else { return };
                if this.state.lock().unwrap().dirty.is_some_and(|at| at.elapsed() >= QUIET) {
                    this.flush();
                }
            }
        });
        this
    }

    pub fn seen(&self, from_client: bool, bytes: &[u8]) {
        let mut guard = self.state.lock().unwrap();
        let state = &mut *guard;
        let frames = if from_client { state.client.push(bytes) } else { state.server.push(bytes) };
        for Frame { kind, payload, compressed, note, reason } in frames {
            state.dirty = Some(Instant::now());
            if state.written >= LIMIT {
                return;
            }
            let text = String::from_utf8_lossy(&payload).into_owned();
            state.written += text.len();
            let mut item = json!({ "from": if from_client { "client" } else { "server" }, "type": kind });
            if compressed {
                item["compressed"] = true.into();
            }
            if let Some(note) = note {
                item["note"] = note.into();
            }
            if let Some(reason) = reason {
                item["reason"] = reason.into();
            }
            item["payload"] = clip(text).into();
            state.messages.push(item);
        }
    }

    pub fn flush(&self) {
        let record = {
            let mut state = self.state.lock().unwrap();
            state.dirty = None;
            json!({
                "method": self.method, "url": self.target, "protocol": "websocket", "requestHeaders": self.headers,
                "messageCount": state.messages.len(), "messages": state.messages
            })
        };
        self.capture.write(&self.name, &record);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn credentials_are_redacted_and_everything_else_stays() {
        let mut h = HeaderMap::new();
        for name in SECRET {
            h.insert(name, "secret-value".parse().unwrap());
        }
        h.insert("user-agent", "codex_cli_rs/0.154.0".parse().unwrap());
        let out = redact(&h);
        assert!(!out.to_string().contains("secret-value"));
        assert_eq!(out["authorization"], "<redacted>");
        assert_eq!(out["user-agent"], "codex_cli_rs/0.154.0");
    }

    #[test]
    fn a_compressed_body_is_decoded_and_a_broken_one_says_why() {
        let sse = "event: message_start\ndata: {\"type\":\"message_start\"}\n\n";
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(sse.as_bytes()).unwrap();
        let gz = gz.finish().unwrap();
        let mut zl = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        zl.write_all(sse.as_bytes()).unwrap();
        let mut br = Vec::new();
        brotli::CompressorWriter::new(&mut br, 4096, 5, 22).write_all(sse.as_bytes()).unwrap();
        let zstd = ruzstd::encoding::compress_to_vec(sse.as_bytes(), ruzstd::encoding::CompressionLevel::Fastest);
        assert_eq!(decode_body(&gz, "GZIP"), sse);
        assert_eq!(decode_body(&zl.finish().unwrap(), "deflate"), sse);
        assert_eq!(decode_body(&br, "br"), sse);
        assert_eq!(decode_body(&zstd, "zstd"), sse);
        assert_eq!(decode_body(sse.as_bytes(), "identity"), sse);
        assert!(decode_body(&gz[..8], "gzip").starts_with("[capture: cannot decode gzip body of 8 bytes: "));
    }

    #[test]
    fn a_file_name_has_no_separator_and_no_query() {
        let name = file_name("post", "/backend-api/codex/responses?stream=true");
        assert!(name.ends_with("-POST-backend-api_codex_responses.json"), "{name}");
        assert!(file_name("GET", "/").ends_with("-GET-root.json"));
    }

    #[cfg(unix)]
    #[test]
    fn a_capture_is_private_and_never_follows_a_symlink() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("llmsw-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (dir, target) = (base.join("captures"), base.join("target"));
        assert!(write_private(&dir, "a.json", &json!({})).unwrap());
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&dir), mode(&dir.join("a.json"))), (0o700, 0o600));
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(&target, base.join("linked")).unwrap();
        assert!(!write_private(&base.join("linked"), "b.json", &json!({})).unwrap());
        assert_eq!(mode(&target), 0o755);
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);
        std::fs::remove_dir_all(&base).unwrap();
    }
}
