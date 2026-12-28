//! config.json, the two secrets next to it, and where the files of an installation are.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::args::{Args, parse_port};
use crate::js;

pub const DEFAULT_PORT: u16 = 3456;

#[derive(Clone)]
pub struct Paths {
    /// The checkout or the npm package: ui.html, icons and the Node files of the admin API.
    pub root: PathBuf,
    pub config: PathBuf,
    pub state: PathBuf,
}

fn env_path(name: &str) -> Option<PathBuf> {
    let value = std::env::var_os(name).filter(|v| !v.is_empty())?;
    Some(std::path::absolute(&value).unwrap_or_else(|_| value.into()))
}

impl Paths {
    /// The rules of `resolveDataDir` in state.mjs: the Node commands must find the same files.
    pub fn new(root: &str) -> Self {
        let root = std::path::absolute(root).unwrap_or_else(|_| root.into());
        let data = env_path("LLM_SWITCHER_HOME").unwrap_or_else(|| {
            if root.join(".git").exists() { root.clone() } else { std::env::home_dir().unwrap_or_default().join(".llm-switcher") }
        });
        let _ = fs::create_dir_all(&data);
        let config = env_path("LLM_SWITCHER_CONFIG").unwrap_or_else(|| data.join("config.json"));
        Self { root, config, state: env_path("LLM_SWITCHER_STATE_DIR").unwrap_or(data) }
    }

    pub fn beside_config(&self, name: &str) -> PathBuf {
        self.config.parent().unwrap_or(Path::new(".")).join(name)
    }

    pub fn admin_token(&self) -> PathBuf {
        self.beside_config("admin.token")
    }

    pub fn gateway_secret(&self) -> PathBuf {
        self.beside_config("gateway.secret")
    }
}

pub fn read_secret(file: &Path) -> Option<String> {
    fs::read_to_string(file).ok().map(|t| t.trim().to_owned()).filter(|t| !t.is_empty())
}

/// The secret in the file, made when there is none. Only the owner can read it.
pub fn ensure_secret(file: &Path) -> Result<String, String> {
    if let Some(secret) = read_secret(file) {
        // A restored or copied file can be open to every user of the machine.
        #[cfg(unix)]
        let _ = fs::set_permissions(file, std::os::unix::fs::PermissionsExt::from_mode(0o600));
        return Ok(secret);
    }
    let secret = js::random_hex(32);
    let temporary = file.with_extension(format!("{}.tmp", std::process::id()));
    let _ = fs::remove_file(&temporary);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let written = options.open(&temporary).and_then(|mut f| std::io::Write::write_all(&mut f, secret.as_bytes()));
    written.and_then(|()| fs::rename(&temporary, file)).map_err(|e| {
        let _ = fs::remove_file(&temporary);
        format!("cannot write {}: {e}", file.display())
    })?;
    read_secret(file).ok_or_else(|| format!("cannot read back {}", file.display()))
}

pub fn hmac_hex(secret: &str, message: &str) -> String {
    let key = aws_lc_rs::hmac::Key::new(aws_lc_rs::hmac::HMAC_SHA256, secret.as_bytes());
    aws_lc_rs::hmac::sign(&key, message.as_bytes()).as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

pub fn sha256_hex(data: &[u8]) -> String {
    aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, data).as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Default)]
struct Loaded {
    config: Option<Arc<Value>>,
    signature: String,
    error: Option<String>,
}

type Migrate = fn(&Paths) -> Result<(), String>;

/// config.json, read again when the file changes. A file that does not parse keeps the last good copy.
pub struct Store {
    pub paths: Paths,
    loaded: Arc<Mutex<Loaded>>,
    /// Rewrites a config of an older release. The rules are in state.mjs only.
    migrate: Migrate,
}

fn signature(file: &Path) -> Result<String, String> {
    let missing = |e: std::io::Error| {
        let what = if e.kind() == std::io::ErrorKind::NotFound { "ENOENT: no such file or directory, stat".to_owned() } else { e.to_string() };
        format!("{what} '{}'", file.display())
    };
    let meta = fs::metadata(file).map_err(missing)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(format!("{}.{}:{}.{}:{}:{}", meta.mtime(), meta.mtime_nsec(), meta.ctime(), meta.ctime_nsec(), meta.len(), meta.ino()))
    }
    #[cfg(not(unix))]
    Ok(format!("{:?}:{:?}:{}", meta.modified().ok(), meta.created().ok(), meta.len()))
}

fn read(file: &Path) -> Result<Value, String> {
    let bytes = fs::read(file).map_err(|e| e.to_string())?;
    let mut config = js::parse(&bytes)?;
    if !config.is_object() {
        return Err("config root must be an object".into());
    }
    if !config["profiles"].is_object() {
        config["profiles"] = json!({});
    }
    Ok(config)
}

impl Store {
    pub fn new(paths: Paths, migrate: Migrate) -> Self {
        Self { paths, loaded: Arc::default(), migrate }
    }

    pub fn load(&self) -> Option<Arc<Value>> {
        let mut loaded = self.loaded.lock().unwrap();
        if let Err(error) = self.refresh(&mut loaded) {
            loaded.error = Some(error);
        }
        loaded.config.clone()
    }

    fn refresh(&self, loaded: &mut Loaded) -> Result<(), String> {
        let file = &self.paths.config;
        let current = signature(file)?;
        if loaded.config.is_some() && loaded.signature == current {
            return Ok(());
        }
        loaded.error = None;
        let mut config = read(file)?;
        loaded.signature = current;
        if needs_migration(&config) {
            if loaded.config.is_some() {
                self.migrate_behind(config);
                return Ok(());
            }
            // A config that cannot be migrated still serves; every write of it is refused.
            match (self.migrate)(&self.paths) {
                Ok(()) => {
                    loaded.signature = signature(file)?;
                    config = read(file)?;
                }
                Err(error) => loaded.error = Some(error),
            }
        }
        loaded.config = Some(Arc::new(config));
        Ok(())
    }

    /// While Node rewrites the file, the requests go on with the last good copy. The next load reads the
    /// result, because the file changed.
    fn migrate_behind(&self, config: Value) {
        let (paths, loaded, migrate) = (self.paths.clone(), self.loaded.clone(), self.migrate);
        std::thread::spawn(move || {
            if let Err(error) = migrate(&paths) {
                let mut loaded = loaded.lock().unwrap();
                loaded.error = Some(error);
                loaded.config = Some(Arc::new(config));
            }
        });
    }

    pub fn error(&self) -> Option<String> {
        self.loaded.lock().unwrap().error.clone()
    }
}

/// `needsMigration` in state.mjs.
pub fn needs_migration(config: &Value) -> bool {
    let has = |v: &Value, key: &str| v.get(key).is_some();
    has(config, "activeProfile")
        || ["anthropic", "responses", "openai-chat", "vertex"].iter().any(|k| has(&config["activeProfiles"], k))
        || config.get("blindfold").is_some_and(|b| !b.is_object())
        || config["profiles"].as_object().into_iter().flatten().any(|(key, p)| {
            is_command_word(key)
                || p.is_object()
                    && (["inFormat", "blindfold", "blindfoldPort", "blindfoldHost", "blindfoldPrefix"].iter().any(|k| has(p, k)) || !has(p, "tool"))
        })
}

fn is_command_word(key: &str) -> bool {
    ["claude", "codex", "agy", "on", "off", "status", "doctor", "ui"].contains(&key.to_lowercase().as_str())
}

/// `--port` or `-p`, then LLM_SWITCHER_PORT, then the config.
pub fn port(args: &Args, config: Option<&Value>) -> u16 {
    let lead = |text: &str| {
        let digits = text.trim_start().split(|c: char| !c.is_ascii_digit()).next().unwrap_or("").to_owned();
        parse_port(&digits)
    };
    args.get("port")
        .or_else(|| args.short("-p"))
        .and_then(lead)
        .or_else(|| std::env::var("LLM_SWITCHER_PORT").ok().and_then(|v| lead(&v)))
        .or_else(|| config.and_then(|c| lead(&js::to_string(&c["port"]))))
        .unwrap_or(DEFAULT_PORT)
}

// ---------- profiles ----------

pub fn profile<'a>(config: &'a Value, key: &str) -> Option<&'a Value> {
    config["profiles"].get(key).filter(|p| !key.is_empty() && p.is_object())
}

/// The profile key of each tool. A key that is present wins even when it is null: "off" must not fall
/// through to the older single pointer.
pub fn active_map(config: &Value) -> Value {
    let map = &config["activeProfiles"];
    let pointer = |tool: &str, legacy: &str| map.get(tool).or_else(|| map.get(legacy)).unwrap_or(&config["activeProfile"]).clone();
    // agy is newer than the single pointer, so only its own key can turn it on.
    json!({ "claude": pointer("claude", "anthropic"), "codex": pointer("codex", "responses"), "agy": map["agy"] })
}

pub const CLAUDE_SLOTS: &[&str] = &["opus", "sonnet", "haiku", "fable"];
pub const CODEX_SLOTS: &[&str] = &["main", "review", "subagent"];

fn slots(profile: &Value) -> &'static [&'static str] {
    match (js::text(&profile["tool"]), js::text(&profile["inFormat"])) {
        ("claude", _) => CLAUDE_SLOTS,
        ("codex", _) => CODEX_SLOTS,
        ("agy", _) => &["main"],
        (_, "responses") => CODEX_SLOTS,
        (_, "openai-chat" | "vertex") => &["default"],
        _ => CLAUDE_SLOTS,
    }
}

/// The model of a slot, or "". An explicit empty value clears the value of an older key.
pub fn model_for_slot<'a>(profile: &'a Value, slot: &str) -> &'a str {
    let models = &profile["defaultModels"];
    if let Some(model) = models.get(slot) {
        return js::text(model);
    }
    let older: &[&str] = match slot {
        "main" => &["opus"],
        "review" => &["sonnet"],
        "subagent" => &["fast", "fallback", "haiku", "fable"],
        "default" => &["sonnet", "opus", "haiku", "fable"],
        _ => &[],
    };
    js::text(js::first_truthy(models, older))
}

pub fn primary_model(profile: &Value) -> &str {
    slots(profile).iter().map(|slot| model_for_slot(profile, slot)).find(|m| !m.is_empty()).unwrap_or("")
}

/// The name Codex knows for a role. The published list is read by position: dropping a blank entry
/// would move each later role onto the wrong model.
pub fn codex_public_model<'a>(profile: &'a Value, slot: &str) -> &'a str {
    if let Some(name) = profile["codexRoles"].get(slot) {
        return js::text(name);
    }
    CODEX_SLOTS.iter().position(|s| *s == slot).map_or("", |i| js::text(&profile["publicModels"][i]))
}

/// A name that is safe in a header line and stays a string in config.toml.
pub fn is_safe_model_name(name: &str) -> bool {
    (1..=128).contains(&name.len())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._:/-".contains(&b))
        && !is_toml_literal(&name.to_ascii_lowercase())
}

fn is_toml_literal(name: &str) -> bool {
    if !name.bytes().any(|b| b.is_ascii_lowercase()) || name == "true" || name == "false" {
        return true;
    }
    let number = name.strip_prefix(['+', '-']).unwrap_or(name);
    let all = |digits: &str, ok: fn(u8) -> bool| !digits.is_empty() && digits.bytes().all(|b| b == b'_' || ok(b));
    let decimal = |digits: &str| all(digits, |b| b.is_ascii_digit());
    let mantissa = |m: &str| m.split_once('.').map_or(decimal(m), |(whole, part)| decimal(whole) && decimal(part));
    number == "inf"
        || number == "nan"
        || number.strip_prefix("0x").is_some_and(|d| all(d, |b| b.is_ascii_hexdigit()))
        || number.split_once('e').is_some_and(|(m, e)| mantissa(m) && decimal(e.strip_prefix(['+', '-']).unwrap_or(e)))
        || is_toml_date(name)
}

/// `2026-01-02t10:20:30z`: the one date form that holds a letter.
fn is_toml_date(name: &str) -> bool {
    let shape: String = name.chars().map(|c| if c.is_ascii_digit() { '0' } else { c }).collect();
    let Some(time) = shape.strip_prefix("0000-00-00t00:00").or_else(|| shape.strip_prefix("0000-00-00")) else { return false };
    let time = time.strip_prefix(":00").map_or(time, |t| t.strip_prefix('.').map_or(t, |t| t.trim_start_matches('0')));
    matches!(time, "" | "z" | "+00:00" | "-00:00")
}

/// The contract lab block. A block with no usable URL or key is off.
pub struct ContractLab {
    pub url: String,
    pub key: String,
    pub enabled: bool,
}

pub fn contract_lab(config: Option<&Value>) -> ContractLab {
    let raw = config.map_or(&Value::Null, |c| &c["contractLab"]);
    let key = js::text(&raw["apiKey"]).trim().to_owned();
    let url = js::text(&raw["url"]).trim();
    let usable = url::Url::parse(url).is_ok_and(|u| matches!(u.scheme(), "http" | "https"));
    let url = if usable { url.trim_end_matches('/').to_owned() } else { String::new() };
    ContractLab { enabled: raw["enabled"] == true && !url.is_empty() && !key.is_empty(), url, key }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_older_config_is_named_for_migration() {
        let current = json!({"activeProfiles": {"claude": "a"}, "profiles": {"a": {"tool": "claude"}, "b": {"tool": null, "disabled": true}}});
        assert!(!needs_migration(&current));
        for old in [
            json!({"activeProfile": null}),
            json!({"activeProfiles": {"anthropic": "a"}}),
            json!({"profiles": {"a": {}}}),
            json!({"profiles": {"ui": {"tool": "claude"}}}),
            json!({"profiles": {"a": {"tool": "claude", "inFormat": "auto"}}}),
            json!({"blindfold": true}),
        ] {
            assert!(needs_migration(&old), "{old}");
        }
    }

    #[test]
    fn a_slot_reads_its_own_key_first() {
        let p = json!({"defaultModels": {"opus": "o", "main": "", "fast": "", "haiku": "h"}});
        assert_eq!((model_for_slot(&p, "main"), model_for_slot(&p, "subagent"), primary_model(&p)), ("", "h", "o"));
        let p = json!({"tool": "codex", "defaultModels": {"opus": "o"}, "publicModels": ["", "gpt-r"], "codexRoles": {"subagent": ""}});
        assert_eq!((primary_model(&p), codex_public_model(&p, "main"), codex_public_model(&p, "review")), ("o", "", "gpt-r"));
    }

    #[test]
    fn a_name_that_toml_reads_as_a_value_is_not_safe() {
        for bad in ["", "12.5", "true", "0xff", "1e5", "nan", "2026-01-02t10:20:30z", "a b", "2026-01-02"] {
            assert!(!is_safe_model_name(bad), "{bad}");
        }
        for good in ["gpt-5.6-sol", "ag/gemini-3", "e5", "o3"] {
            assert!(is_safe_model_name(good), "{good}");
        }
    }
}
