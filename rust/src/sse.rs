//! The framing of an upstream stream. SSE dispatches an event at a blank line and joins its data lines;
//! Vertex also sends bare JSON lines.

use serde_json::Value;

use crate::js;

pub const DEFAULT_IDLE_MS: u64 = 300_000;

/// The time a stream may send nothing before it counts as dead. A dead HTTP/2 session can hold it open.
pub fn idle_ms(setting: Option<&str>) -> u64 {
    let Some(text) = setting.filter(|s| !s.is_empty()) else { return DEFAULT_IDLE_MS };
    match text.trim().parse::<f64>() {
        Ok(n) if n.is_finite() && n >= 1.0 => n.min(f64::from(i32::MAX)) as u64,
        _ => {
            warn!("[llm-switcher] upstream idle limit {text:?} is not a positive number; using {DEFAULT_IDLE_MS} ms");
            DEFAULT_IDLE_MS
        }
    }
}

/// The most that one event may hold. Without it, a line that never ends takes all the memory.
const MAX_EVENT: usize = 64 * 1024 * 1024;

#[derive(Default)]
pub struct Reader {
    pending: Vec<u8>,
    data: Option<String>,
    started: bool,
    /// An OpenAI `[DONE]` came: the stream ends cleanly even without a finish reason.
    pub done: bool,
}

impl Reader {
    /// Puts each complete payload in `out`. What came before an error is in `out` too.
    pub fn feed(&mut self, chunk: &[u8], out: &mut Vec<Value>) -> Result<(), String> {
        let mut rest = chunk;
        while let Some(end) = rest.iter().position(|b| *b == b'\n') {
            self.pending.extend_from_slice(&rest[..end]);
            rest = &rest[end + 1..];
            let line = std::mem::take(&mut self.pending);
            self.line(&line, out)?;
        }
        self.pending.extend_from_slice(rest);
        if self.pending.len() + self.data.as_ref().map_or(0, String::len) > MAX_EVENT {
            return Err(format!("an upstream event is larger than {} MB", MAX_EVENT >> 20));
        }
        Ok(())
    }

    /// The end of the stream. An upstream may leave out the last blank line.
    pub fn end(&mut self, out: &mut Vec<Value>) -> Result<(), String> {
        let line = std::mem::take(&mut self.pending);
        if !line.is_empty() {
            self.line(&line, out)?;
        }
        self.dispatch(out)
    }

    fn line(&mut self, line: &[u8], out: &mut Vec<Value>) -> Result<(), String> {
        let line = String::from_utf8_lossy(line);
        let mut line = line.strip_suffix('\r').unwrap_or(&line);
        if !std::mem::replace(&mut self.started, true) {
            line = line.strip_prefix('\u{feff}').unwrap_or(line);
        }
        if line.is_empty() {
            return self.dispatch(out);
        }
        if let Some(field) = line.strip_prefix("data:") {
            let field = field.strip_prefix(' ').unwrap_or(field);
            match &mut self.data {
                Some(data) => {
                    data.push('\n');
                    data.push_str(field);
                }
                None => self.data = Some(field.to_owned()),
            }
        } else if line.starts_with('{') && self.data.is_none() {
            return self.payload(line, out);
        }
        Ok(())
    }

    fn dispatch(&mut self, out: &mut Vec<Value>) -> Result<(), String> {
        let data = self.data.take().unwrap_or_default();
        self.payload(&data, out)
    }

    fn payload(&mut self, text: &str, out: &mut Vec<Value>) -> Result<(), String> {
        let text = text.trim_matches(js::is_space);
        if text == "[DONE]" {
            self.done = true;
        } else if !text.is_empty() {
            let value = js::parse(text.as_bytes())?;
            if js::truthy(&value) {
                out.push(value);
            }
        }
        Ok(())
    }
}
