//! Minimal RFC 6455 frame reader. It works on a copy of relayed bytes: it answers no ping, closes
//! nothing and writes nothing.

use flate2::{Decompress, FlushDecompress, Status};

const WINDOW: usize = 32768;
const TAIL: [u8; 4] = [0x00, 0x00, 0xff, 0xff];

#[derive(Debug, Default, PartialEq)]
pub struct Frame {
    pub kind: String,
    pub payload: Vec<u8>,
    pub compressed: bool,
    pub note: Option<String>,
    /// Set on an error item. The reader returns nothing more after it.
    pub reason: Option<String>,
}

pub struct FrameReader {
    inflate: bool,
    max_message: u64,
    buffer: Vec<u8>,
    needed: usize,
    failed: bool,
    message: Vec<u8>,
    opcode: Option<u8>,
    compressed: bool,
    /// The last 32 KiB of inflated output. permessage-deflate keeps its window between messages.
    history: Vec<u8>,
}

fn name(opcode: u8) -> String {
    match opcode {
        0x0 => "continuation".into(),
        0x1 => "text".into(),
        0x2 => "binary".into(),
        0x8 => "close".into(),
        0x9 => "ping".into(),
        0xa => "pong".into(),
        other => format!("opcode-{other}"),
    }
}

struct Header {
    fin: bool,
    rsv1: bool,
    opcode: u8,
    mask: Option<[u8; 4]>,
    start: usize,
    end: usize,
}

impl FrameReader {
    pub fn new(inflate: bool, max_message: u64) -> Self {
        Self {
            inflate,
            max_message,
            buffer: Vec::new(),
            needed: 2,
            failed: false,
            message: Vec::new(),
            opcode: None,
            compressed: false,
            history: Vec::new(),
        }
    }

    pub fn push(&mut self, chunk: &[u8]) -> Vec<Frame> {
        let mut out = Vec::new();
        if self.failed {
            return out;
        }
        self.buffer.extend_from_slice(chunk);
        if self.buffer.len() < self.needed {
            return out;
        }
        let buffer = std::mem::take(&mut self.buffer);
        let mut at = 0;
        loop {
            match self.header(&buffer[at..]) {
                Ok(Some(h)) => {
                    let mut payload = buffer[at + h.start..at + h.end].to_vec();
                    at += h.end;
                    if let Some(key) = h.mask {
                        payload.iter_mut().enumerate().for_each(|(i, b)| *b ^= key[i & 3]);
                    }
                    out.extend(self.accept(&h, payload));
                }
                Ok(None) => break,
                Err(reason) => {
                    self.failed = true;
                    self.message = Vec::new();
                    out.push(Frame { kind: "error".into(), reason: Some(reason), ..Frame::default() });
                    return out;
                }
            }
        }
        self.buffer = buffer[at..].to_vec();
        out
    }

    /// `Ok(None)` when the frame is not complete; `needed` then holds the size to wait for. The size
    /// limit is applied to the header, before the body is buffered.
    fn header(&mut self, b: &[u8]) -> Result<Option<Header>, String> {
        self.needed = 2;
        if b.len() < 2 {
            return Ok(None);
        }
        let mut offset = 2;
        let mut length = u64::from(b[1] & 0x7f);
        if length == 126 {
            self.needed = 4;
            if b.len() < 4 {
                return Ok(None);
            }
            length = u64::from(u16::from_be_bytes([b[2], b[3]]));
            offset = 4;
        } else if length == 127 {
            self.needed = 10;
            if b.len() < 10 {
                return Ok(None);
            }
            length = u64::from_be_bytes(b[2..10].try_into().unwrap());
            offset = 10;
        }
        let opcode = b[0] & 0x0f;
        let carried = if opcode == 0 { self.message.len() as u64 } else { 0 };
        if length.saturating_add(carried) > self.max_message {
            return Err(format!("message exceeds {} bytes", self.max_message));
        }
        let mut mask = None;
        if b[1] & 0x80 != 0 {
            self.needed = offset + 4;
            if b.len() < self.needed {
                return Ok(None);
            }
            mask = Some(b[offset..offset + 4].try_into().unwrap());
            offset += 4;
        }
        self.needed = offset + length as usize;
        if b.len() < self.needed {
            return Ok(None);
        }
        Ok(Some(Header { fin: b[0] & 0x80 != 0, rsv1: b[0] & 0x40 != 0, opcode, mask, start: offset, end: self.needed }))
    }

    fn accept(&mut self, h: &Header, payload: Vec<u8>) -> Option<Frame> {
        if h.opcode >= 0x8 {
            return Some(Frame { kind: name(h.opcode), payload, ..Frame::default() });
        }
        if h.opcode != 0 {
            self.opcode = Some(h.opcode);
            self.compressed = h.rsv1;
            self.message = payload;
        } else {
            self.message.extend_from_slice(&payload);
        }
        if !h.fin {
            return None;
        }
        let mut payload = std::mem::take(&mut self.message);
        let compressed = std::mem::take(&mut self.compressed);
        let mut note = None;
        if compressed && self.inflate {
            match self.inflate_message(&payload) {
                Ok(text) => payload = text,
                Err(err) => note = Some(format!("cannot inflate permessage-deflate payload: {err}")),
            }
        }
        Some(Frame { kind: name(self.opcode.take().unwrap_or(0)), payload, compressed, note, reason: None })
    }

    /// Each message is inflated on its own, after the window of the earlier ones is restored. The
    /// window goes in as a stored deflate block, so a message that ends its stream (BFINAL) does
    /// not break the messages after it.
    fn inflate_message(&mut self, payload: &[u8]) -> Result<Vec<u8>, String> {
        let mut z = Decompress::new(false);
        if !self.history.is_empty() {
            let len = self.history.len() as u16;
            let mut block = vec![0];
            block.extend_from_slice(&len.to_le_bytes());
            block.extend_from_slice(&(!len).to_le_bytes());
            block.extend_from_slice(&self.history);
            run_inflate(&mut z, &block, WINDOW as u64)?;
        }
        let out = run_inflate(&mut z, &[payload, &TAIL].concat(), self.max_message)?;
        self.history.extend_from_slice(&out);
        let drop = self.history.len().saturating_sub(WINDOW);
        self.history.drain(..drop);
        Ok(out)
    }
}

fn run_inflate(z: &mut Decompress, input: &[u8], limit: u64) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(input.len().saturating_mul(3).max(1024));
    let start = z.total_in();
    loop {
        let used = (z.total_in() - start) as usize;
        let before = out.len();
        let status = z.decompress_vec(&input[used..], &mut out, FlushDecompress::Sync).map_err(|e| e.to_string())?;
        if out.len() as u64 > limit {
            return Err(format!("output exceeds {limit} bytes"));
        }
        let consumed = (z.total_in() - start) as usize == input.len();
        if status == Status::StreamEnd || (consumed && out.len() < out.capacity()) {
            return Ok(out);
        }
        if !consumed && out.len() == before && out.len() < out.capacity() {
            return Err("unexpected end of deflate data".into());
        }
        out.reserve(out.len().max(4096));
    }
}

/// Without this test a payload that was never compressed would be inflated.
pub fn negotiates_deflate(header: &str) -> bool {
    header.to_ascii_lowercase().contains("permessage-deflate")
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compress, Compression, FlushCompress};

    fn frame(b0: u8, payload: &[u8], mask: bool) -> Vec<u8> {
        let m = if mask { 0x80 } else { 0 };
        let mut out = vec![b0];
        match payload.len() {
            n if n < 126 => out.push(m | n as u8),
            n if n < 65536 => {
                out.push(m | 126);
                out.extend((n as u16).to_be_bytes());
            }
            n => {
                out.push(m | 127);
                out.extend((n as u64).to_be_bytes());
            }
        }
        if mask {
            let key = [1, 2, 3, 4];
            out.extend(key);
            out.extend(payload.iter().enumerate().map(|(i, b)| b ^ key[i & 3]));
        } else {
            out.extend(payload);
        }
        out
    }

    #[test]
    fn frames_survive_any_chunking() {
        let big = vec![b'x'; 70000];
        let mut wire = frame(0x81, b"hello", true);
        wire.extend(frame(0x01, b"he", false));
        wire.extend(frame(0x89, b"ping", false));
        wire.extend(frame(0x80, b"llo", false));
        wire.extend(frame(0x82, &big, false));
        for size in [1, 3, 1000, wire.len()] {
            let mut reader = FrameReader::new(false, u64::MAX);
            let got: Vec<_> = wire.chunks(size).flat_map(|c| reader.push(c)).map(|f| (f.kind, f.payload)).collect();
            assert_eq!(got.len(), 4, "chunk size {size}");
            assert_eq!(got[0], ("text".into(), b"hello".to_vec()));
            assert_eq!(got[1], ("ping".into(), b"ping".to_vec()));
            assert_eq!(got[2], ("text".into(), b"hello".to_vec()));
            assert_eq!(got[3], ("binary".into(), big.clone()));
        }
    }

    #[test]
    fn the_compression_window_carries_over_between_messages() {
        let mut z = Compress::new(Compression::default(), false);
        let mut reader = FrameReader::new(true, 1 << 26);
        for i in 0..40 {
            let text = format!("{{\"type\":\"response.output_text.delta\",\"n\":{i},\"pad\":\"{}\"}}", "ab".repeat(900));
            let mut body = Vec::with_capacity(8192);
            z.compress_vec(text.as_bytes(), &mut body, FlushCompress::Sync).unwrap();
            body.truncate(body.len() - 4);
            let got = reader.push(&frame(0xc1, &body, true));
            assert_eq!(got[0].note, None, "message {i}");
            assert_eq!(String::from_utf8_lossy(&got[0].payload), text);
            assert!(got[0].compressed);
        }
    }

    #[test]
    fn an_oversized_message_is_refused_from_its_header() {
        let mut reader = FrameReader::new(false, 1000);
        let mut head = vec![0x81, 127];
        head.extend((1u64 << 60).to_be_bytes());
        assert_eq!(reader.push(&head)[0].kind, "error");
        assert!(reader.push(&frame(0x81, b"later", false)).is_empty());
        // Fragments count together.
        let mut reader = FrameReader::new(false, 10);
        assert!(reader.push(&frame(0x01, b"123456", false)).is_empty());
        assert_eq!(reader.push(&frame(0x80, b"123456", false))[0].kind, "error");
    }
}
