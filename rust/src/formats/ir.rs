//! The request between the two protocols.

use std::collections::HashMap;

use serde_json::{Value, json};

use crate::js;

#[derive(Clone, Debug, Default)]
pub struct Ir {
    pub model: String,
    pub system: String,
    pub messages: Vec<Message>,
    pub tools: Vec<Tool>,
    pub tool_choice: Option<ToolChoice>,
    pub params: Params,
    pub thinking: Option<Thinking>,
    pub response_format: Option<ResponseFormat>,
    pub stream: bool,
    /// How Codex declared each tool, by the name in `tools`.
    pub tool_meta: HashMap<String, ToolMeta>,
    /// The history holds a compaction item of OpenAI, which only OpenAI can read.
    pub opaque_compaction: bool,
    /// The request asks for a compaction summary.
    pub compaction: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Role {
    #[default]
    User,
    Assistant,
    Tool,
}

#[derive(Clone, Debug, Default)]
pub struct Message {
    pub role: Role,
    pub content: Option<Content>,
    pub tool_calls: Vec<ToolCall>,
    pub reasoning: String,
    // The rest belongs to a tool result.
    pub tool_call_id: Option<String>,
    pub name: Option<String>,
    pub images: Vec<String>,
    /// Kept only when the result names other tools, whose names change with the upstream.
    pub result_parts: Vec<ResultPart>,
    pub is_error: bool,
}

#[derive(Clone, PartialEq, Debug)]
pub enum Content {
    Text(String),
    Parts(Vec<Part>),
}

#[derive(Clone, PartialEq, Debug)]
pub enum Part {
    Text(String),
    Image(String),
}

#[derive(Clone, Debug)]
pub enum ResultPart {
    Text(String),
    ToolReference(Value),
}

#[derive(Clone, Debug)]
pub struct ToolCall {
    pub id: Option<String>,
    pub name: String,
    pub args: Value,
    pub signature: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Tool {
    pub name: String,
    pub description: String,
    pub parameters: Value,
    pub strict: Option<bool>,
    /// The provider runs it. Another provider gets no such tool: the work would move to the caller.
    pub provider_run: bool,
}

#[derive(Clone, PartialEq, Debug)]
pub enum ToolChoice {
    Auto,
    Required,
    None,
    Named(String),
}

#[derive(Clone, Debug, Default)]
pub struct Params {
    pub max_tokens: Option<f64>,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub top_k: Option<f64>,
    pub stop: Vec<String>,
    pub no_parallel_calls: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ThinkingKind {
    Enabled,
    Adaptive,
    Disabled,
}

#[derive(Clone, Debug)]
pub struct Thinking {
    pub kind: ThinkingKind,
    pub budget: Option<f64>,
    pub effort: Option<String>,
}

impl Thinking {
    pub fn new(kind: ThinkingKind) -> Self {
        Self { kind, budget: None, effort: None }
    }
}

#[derive(Clone, Debug)]
pub enum ResponseFormat {
    JsonObject,
    JsonSchema { name: Option<String>, schema: Value, strict: Option<bool> },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ToolKind {
    Function,
    Custom,
    LocalShell,
}

#[derive(Clone, Debug)]
pub struct ToolMeta {
    pub kind: ToolKind,
    pub name: String,
    pub namespace: Option<String>,
}

impl Content {
    pub fn to_chat(&self) -> Value {
        match self {
            Self::Text(t) => t.as_str().into(),
            Self::Parts(parts) => parts.iter().map(Part::to_chat).collect(),
        }
    }
}

impl Part {
    pub fn to_chat(&self) -> Value {
        match self {
            Self::Text(t) => json!({ "type": "text", "text": t }),
            Self::Image(url) => json!({ "type": "image_url", "image_url": { "url": url } }),
        }
    }
}

impl Message {
    pub fn text(role: Role, text: String) -> Self {
        Self { role, content: Some(Content::Text(text)), ..Self::default() }
    }

    /// The text of a tool result, which is never made of parts.
    pub fn result_text(&self) -> &str {
        match &self.content {
            Some(Content::Text(t)) => t,
            _ => "",
        }
    }
}

impl Ir {
    pub fn client_tools(&self) -> impl Iterator<Item = &Tool> {
        self.tools.iter().filter(|t| !t.provider_run)
    }

    /// Every tool name the request carries: declared, called, answered or forced.
    pub fn tool_names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self.tools.iter().map(|t| t.name.as_str()).collect();
        for m in &self.messages {
            names.extend(m.tool_calls.iter().map(|c| c.name.as_str()));
            names.extend(m.name.as_deref());
        }
        if let Some(ToolChoice::Named(name)) = &self.tool_choice {
            names.push(name);
        }
        names
    }

    pub fn thinks(&self) -> bool {
        self.thinking.as_ref().is_some_and(|t| t.kind != ThinkingKind::Disabled)
    }
}

/// Tool arguments as an object. Text that is no JSON stays readable under `raw`.
pub fn parse_args(v: &Value) -> Value {
    match v {
        Value::Object(_) | Value::Array(_) => v.clone(),
        Value::String(s) if !s.trim().is_empty() => js::parse(s.as_bytes()).unwrap_or_else(|_| json!({ "raw": s })),
        _ => json!({}),
    }
}

pub fn stringify_args(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "{}".into(),
        other => js::to_json(other),
    }
}
