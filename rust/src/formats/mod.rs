//! Protocol adapters: a client request becomes an [`ir::Ir`], the IR becomes an upstream body, and the
//! upstream events become the events of the client.
//!
//! Clients: Anthropic Messages (Claude Code), OpenAI Responses (Codex), Code Assist (Antigravity CLI).
//! Upstreams: OpenAI Chat, Anthropic Messages, Vertex.

pub mod effort;
pub mod emit;
pub mod heal;
pub mod ir;
pub mod parse;
pub mod render;
pub mod schema;
pub mod signatures;
pub mod upstream;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OutFormat {
    Chat,
    Anthropic,
    Vertex,
}

impl OutFormat {
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "openai-chat" => Self::Chat,
            "anthropic" => Self::Anthropic,
            "vertex" => Self::Vertex,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ClientFormat {
    Anthropic,
    Responses,
    CodeAssist,
}

impl ClientFormat {
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "anthropic" => Self::Anthropic,
            "responses" => Self::Responses,
            "codeassist" => Self::CodeAssist,
            _ => return None,
        })
    }
}

pub fn is_antigravity(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    m.starts_with("ag/") || m.starts_with("antigravity/")
}
