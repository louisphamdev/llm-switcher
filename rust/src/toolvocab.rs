//! Writes a tool call back in the vocabulary the client declared.
//!
//! A model can answer `read` when the client declared `Read`, and the client then refuses the call.
//! Two rules hold. Only a declared tool is a candidate. Nothing is guessed while two declared tools
//! are both plausible: the name stands, and the client reports the mismatch itself.
//! `apply_patch` and `Edit` stay apart on purpose: see docs/tool-vocabulary.md.

use std::collections::{HashMap, HashSet};

use aws_lc_rs::digest;
use serde_json::{Map, Value};

use crate::formats::ir::Tool;
use crate::formats::schema::strip_placeholders;
use crate::js;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Cap {
    Shell,
    Read,
    Write,
    Edit,
    Patch,
    Search,
    Glob,
    List,
    Plan,
    Web,
    WebSearch,
    Monitor,
    Lsp,
    Skill,
    Agent,
    Ask,
}

/// The names that Claude Code, Codex, OpenCode and other agents document.
fn documented(name: &str) -> Option<Cap> {
    Some(match name {
        "bash" | "powershell" | "shell" | "cmd" | "run_terminal_cmd" | "runterminalcmd" | "run_shell_command" => Cap::Shell,
        "monitor" => Cap::Monitor,
        "read" | "notebookread" | "taskoutput" | "readmcpresourcetool" | "read_file" => Cap::Read,
        "write" | "write_file" => Cap::Write,
        "edit" | "multiedit" | "notebookedit" | "str_replace_editor" | "str_replace_based_edit_tool" => Cap::Edit,
        "apply_patch" => Cap::Patch,
        "grep" | "rg" => Cap::Search,
        "glob" | "glob_file_search" | "file_search" => Cap::Glob,
        "tasklist" | "toolsearch" | "listmcpresourcestool" | "list_dir" | "list_directory" => Cap::List,
        "todowrite" | "taskcreate" | "taskget" | "taskupdate" | "taskstop" | "update_plan" | "todo_write" => Cap::Plan,
        "webfetch" | "web_fetch" => Cap::Web,
        "websearch" => Cap::WebSearch,
        "lsp" => Cap::Lsp,
        "skill" => Cap::Skill,
        "agent" => Cap::Agent,
        "askuserquestion" | "question" => Cap::Ask,
        _ => return None,
    })
}

/// Words of a name that no tool documents. Only a word with one meaning is here.
fn token_capability(token: &str) -> Option<Cap> {
    Some(match token {
        "shell" | "bash" | "sh" | "zsh" | "cmd" | "command" | "commands" | "terminal" | "console" | "exec" | "execute"
        | "run" | "spawn" | "process" => Cap::Shell,
        "monitor" => Cap::Monitor,
        "read" | "cat" | "view" | "open" => Cap::Read,
        "write" | "create" | "dump" | "save" => Cap::Write,
        "edit" | "replace" | "modify" | "multiedit" | "strreplace" | "streditor" | "stredit" => Cap::Edit,
        "patch" | "applypatch" => Cap::Patch,
        "grep" | "rg" | "ripgrep" | "ugrep" | "grepcontent" => Cap::Search,
        "glob" | "filesearch" | "globfiles" => Cap::Glob,
        "list" | "ls" | "dir" | "directory" => Cap::List,
        "plan" | "todo" | "todos" | "todowrite" | "updateplan" => Cap::Plan,
        "fetch" | "webfetch" | "url" | "http" | "download" => Cap::Web,
        "websearch" => Cap::WebSearch,
        "lsp" => Cap::Lsp,
        "skill" => Cap::Skill,
        "agent" | "subagent" => Cap::Agent,
        "question" | "ask" => Cap::Ask,
        _ => return None,
    })
}

/// `TodoWrite` is two words, `str_replace_editor` is three.
pub fn tokenize(name: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut previous = '\0';
    for c in name.chars() {
        if !c.is_ascii_alphanumeric() {
            out.push(String::new());
        } else {
            if c.is_ascii_uppercase() && (previous.is_ascii_lowercase() || previous.is_ascii_digit()) {
                out.push(String::new());
            }
            out.last_mut().unwrap().push(c);
        }
        previous = c;
    }
    out.retain(|t| !t.is_empty());
    out
}

/// `mcp__github__create_issue` belongs to the github server.
fn is_namespaced(name: &str) -> bool {
    let segment = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    name.match_indices('_').any(|(i, _)| {
        let Some(rest) = name[i..].strip_prefix("__") else { return false };
        let server = &name[..i];
        !rest.is_empty()
            && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            && server.contains("__")
            && server.split("__").all(segment)
    })
}

fn capabilities(name: &str) -> HashSet<Cap> {
    match documented(&name.to_lowercase()) {
        Some(cap) => HashSet::from([cap]),
        None => tokenize(name).iter().filter_map(|t| token_capability(&t.to_lowercase())).collect(),
    }
}

/// `file_path`, `filePath` and `file-path` are one key.
fn normalize_key(key: &str) -> String {
    key.to_lowercase().chars().filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit()).collect()
}

/// `cmd` for `command`: same first and last letter, letters in order, at most about half as long.
/// `path` is never taken for `patch`.
fn is_abbreviation(short: &str, long: &str) -> bool {
    let (s, l) = (short.as_bytes(), long.as_bytes());
    if s.len() < 2 || s.len() * 2 > l.len() + 1 || s[0] != l[0] || s.last() != l.last() {
        return false;
    }
    let mut i = 0;
    for b in l {
        if s.get(i) == Some(b) {
            i += 1;
        }
    }
    i == s.len()
}

/// The schema key that `key` is another way of writing: the same letters, then one name inside the
/// other, then an abbreviation. One candidate or nothing.
fn schema_match<'a>(key: &str, value: &Value, keys: &[&'a String]) -> Option<&'a String> {
    let shape = normalize_key(key);
    if shape.is_empty() {
        return None;
    }
    let pick = |test: &dyn Fn(&str) -> bool| -> Vec<&'a String> {
        keys.iter().filter(|k| test(&normalize_key(k))).copied().collect()
    };
    let exact = pick(&|k| k == shape);
    if !exact.is_empty() {
        return (exact.len() == 1).then(|| exact[0]);
    }
    // A number or a flag is never moved into a longer name that it sits inside.
    if !value.is_string() {
        return None;
    }
    let loose = pick(&|k| k.contains(&shape) || shape.contains(k));
    if !loose.is_empty() {
        return (loose.len() == 1).then(|| loose[0]);
    }
    let short = pick(&|k| is_abbreviation(k, &shape) || is_abbreviation(&shape, k));
    (short.len() == 1).then(|| short[0])
}

/// The arguments as the schema names them, or `None` when nothing changes. A key with no single fit
/// stays, and the order stays.
fn repair_args(args: &Map<String, Value>, parameters: &Value) -> Option<Map<String, Value>> {
    let keys: Vec<&String> = parameters["properties"].as_object()?.keys().collect();
    let mut renames: HashMap<&String, &String> = HashMap::new();
    let mut counts: HashMap<&String, usize> = HashMap::new();
    for (key, value) in args {
        if keys.contains(&key) {
            continue;
        }
        if let Some(target) = schema_match(key, value, &keys).filter(|t| !args.contains_key(*t)) {
            renames.insert(key, target);
            *counts.entry(target).or_default() += 1;
        }
    }
    // Two keys that land on one schema key: either can be the one meant, so neither moves.
    renames.retain(|_, target| counts[target] == 1);
    if renames.is_empty() {
        return None;
    }
    Some(args.iter().map(|(k, v)| (renames.get(k).copied().unwrap_or(k).clone(), v.clone())).collect())
}

fn sha256_hex(data: &[u8], chars: usize) -> String {
    let full: String = digest::digest(&digest::SHA256, data).as_ref().iter().map(|b| format!("{b:02x}")).collect();
    full[..chars].to_owned()
}

/// A name that every upstream accepts: at most 64 letters, digits, underscores and, with
/// `allow_hyphens`, hyphens. A longer name keeps its head and tail around a hash.
pub fn sanitize_tool_name(name: &str, allow_hyphens: bool) -> String {
    if name.is_empty() {
        return "tool".into();
    }
    let mut cleaned = String::with_capacity(name.len());
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || c == '_' || (allow_hyphens && c == '-') {
            cleaned.push(c);
        } else {
            // One underscore per UTF-16 unit, as the Node build counts.
            (0..c.len_utf16()).for_each(|_| cleaned.push('_'));
        }
    }
    if !allow_hyphens && cleaned.starts_with(|c: char| c.is_ascii_digit()) {
        cleaned.insert(0, '_');
    }
    if cleaned.len() <= 64 {
        return cleaned;
    }
    format!("{}_{}_{}", &cleaned[..32], sha256_hex(name.as_bytes(), 8), &cleaned[cleaned.len() - 22..])
}

/// The names of one request and the aliases an upstream sees for them. No two names share an alias.
pub struct ToolNameMap {
    forward: HashMap<String, String>,
    allow_hyphens: bool,
}

impl ToolNameMap {
    pub fn new<'a>(names: impl IntoIterator<Item = &'a str>, allow_hyphens: bool) -> Self {
        let mut originals: Vec<&str> = names.into_iter().filter(|n| !n.is_empty()).collect();
        originals.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
        originals.dedup();
        let mut forward = HashMap::new();
        let mut taken = HashSet::new();
        // Names that need no alias come first, so the declaration order does not matter.
        for name in &originals {
            if sanitize_tool_name(name, allow_hyphens) == **name {
                forward.insert((*name).to_owned(), (*name).to_owned());
                taken.insert((*name).to_owned());
            }
        }
        for name in originals {
            if forward.contains_key(name) {
                continue;
            }
            let base = sanitize_tool_name(name, allow_hyphens);
            let mut alias = base.clone();
            let mut salt = 0;
            while taken.contains(&alias) {
                alias = format!("{}_{}", &base[..base.len().min(51)], sha256_hex(format!("{name}\0{salt}").as_bytes(), 12));
                salt += 1;
            }
            taken.insert(alias.clone());
            forward.insert(name.to_owned(), alias);
        }
        Self { forward, allow_hyphens }
    }

    pub fn name(&self, name: &str) -> String {
        self.forward.get(name).cloned().unwrap_or_else(|| sanitize_tool_name(name, self.allow_hyphens))
    }
}

/// Replaces whole mentions of a name. A longer identifier that contains a name is not a mention.
pub fn rewrite_mentions(text: &str, names: &HashMap<String, String>) -> String {
    let mut changed: Vec<(&String, &String)> = names.iter().filter(|(from, to)| !from.is_empty() && from != to).collect();
    if changed.is_empty() {
        return text.to_owned();
    }
    changed.sort_by_key(|(from, _)| std::cmp::Reverse(from.len()));
    let word = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    let mut out = String::with_capacity(text.len());
    let mut previous = None;
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let hit = (!word(previous))
            .then(|| changed.iter().find(|(from, _)| rest.strip_prefix(from.as_str()).is_some_and(|tail| !word(tail.chars().next()))))
            .flatten();
        match hit {
            Some((from, to)) => {
                out.push_str(to);
                previous = from.chars().last();
                rest = &rest[from.len()..];
            }
            None => {
                out.push(c);
                previous = Some(c);
                rest = &rest[c.len_utf8()..];
            }
        }
    }
    out
}

/// Only the query of ToolSearch names other tools. Any other argument is data of the caller.
pub fn rewrite_tool_search_args(name: &str, args: &Value, names: &HashMap<String, String>) -> Option<Value> {
    let query = args.get("query").and_then(Value::as_str).filter(|_| name == "ToolSearch")?;
    let rewritten = rewrite_mentions(query, names);
    if rewritten == query {
        return None;
    }
    let mut out = args.clone();
    out["query"] = rewritten.into();
    Some(out)
}

struct Declared {
    parameters: Value,
    namespaced: bool,
    caps: HashSet<Cap>,
}

/// The vocabulary one request declared. The default one rewrites nothing.
#[derive(Default)]
pub struct ToolVocab {
    tools: Vec<(String, Declared)>,
    /// Upstream alias to the name the client declared.
    shortened: HashMap<String, String>,
    useful: bool,
    /// Upstream name to the schema it was sent with, where Gemini needed a placeholder key.
    padded: HashMap<String, Value>,
}

impl ToolVocab {
    /// `names` are other names of the request, so an alias is the one the request was sent with.
    pub fn new(declared: &[Tool], allow_hyphens: bool, names: &[String]) -> Self {
        // A tool the provider runs is no target: it would move the work to the user's machine.
        let own: Vec<&Tool> = declared.iter().filter(|t| !t.provider_run && !t.name.is_empty()).collect();
        let aliases = ToolNameMap::new(own.iter().map(|t| t.name.as_str()).chain(names.iter().map(String::as_str)), allow_hyphens);
        let mut vocab = Self::default();
        for Tool { name, parameters, .. } in own {
            let alias = aliases.name(name);
            if alias != *name {
                vocab.shortened.insert(alias, name.clone());
            }
            let entry = Declared { parameters: parameters.clone(), namespaced: is_namespaced(name), caps: capabilities(name) };
            vocab.tools.push((name.clone(), entry));
        }
        vocab.useful = vocab.tools.len() >= 2 && vocab.tools.iter().any(|(_, t)| !t.caps.is_empty());
        vocab
    }

    pub fn with_padding(mut self, padded: Vec<(String, Value)>) -> Self {
        self.padded = padded.into_iter().collect();
        self
    }

    /// The padded schema of a call, by its upstream name or its client name. Two padded tools that share a
    /// client name make that name unclear, so neither is taken.
    fn padding(&self, name: &str) -> Option<&Value> {
        if self.padded.is_empty() {
            return None;
        }
        self.padded.get(name).or_else(|| {
            let client = self.name(name);
            let mut fits = self.padded.iter().filter(|(upstream, _)| self.name(upstream) == client);
            let only = fits.next()?;
            fits.next().is_none().then_some(only.1)
        })
    }

    fn get(&self, name: &str) -> Option<&Declared> {
        // The last declaration of a name wins, as in a map.
        self.tools.iter().rev().find(|(n, _)| n == name).map(|(_, t)| t)
    }

    pub fn is_shortened(&self, upstream: &str) -> bool {
        self.shortened.contains_key(upstream)
    }

    pub fn name(&self, upstream: &str) -> String {
        self.rename(upstream).unwrap_or(upstream).to_owned()
    }

    fn rename(&self, upstream: &str) -> Option<&str> {
        if upstream.is_empty() || upstream == "tool" {
            return None;
        }
        if let Some(original) = self.shortened.get(upstream) {
            return Some(original);
        }
        // A tool of a server never becomes a local one, nor the other way round.
        if !self.useful || self.get(upstream).is_some() || is_namespaced(upstream) {
            return None;
        }
        let want = capabilities(upstream);
        if want.is_empty() {
            return None;
        }
        let mut fits = self.tools.iter().filter(|(_, t)| !t.namespaced && want.is_subset(&t.caps));
        let first = fits.next()?;
        fits.next().is_none().then_some(first.0.as_str())
    }

    /// Truncated JSON passes unchanged.
    pub fn args(&self, upstream: &str, args: &str) -> String {
        let repaired = self.repaired_args(upstream, args);
        let Some(schema) = self.padding(upstream) else { return repaired };
        let source = if repaired.is_empty() { "{}" } else { &repaired };
        match js::parse(source.as_bytes()) {
            Ok(mut value) => if strip_placeholders(&mut value, schema) { js::to_json(&value) } else { repaired },
            Err(_) => repaired,
        }
    }

    fn repaired_args(&self, upstream: &str, args: &str) -> String {
        let name = self.name(upstream);
        let Some(declared) = self.get(&name) else { return args.to_owned() };
        let source = if args.is_empty() { "{}" } else { args };
        let Ok(Value::Object(parsed)) = js::parse(source.as_bytes()) else { return args.to_owned() };
        let repaired = repair_args(&parsed, &declared.parameters);
        let changed = repaired.is_some();
        let value = Value::Object(repaired.unwrap_or(parsed));
        match rewrite_tool_search_args(&name, &value, &self.shortened) {
            Some(v) => js::to_json(&v),
            None if changed => js::to_json(&value),
            None => args.to_owned(),
        }
    }

    pub fn needs_args_rewrite(&self, upstream: &str) -> bool {
        self.padding(upstream).is_some()
            || !self.shortened.is_empty() && self.name(upstream) == "ToolSearch" && self.get("ToolSearch").is_some()
    }
}
