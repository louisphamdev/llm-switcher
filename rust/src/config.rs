//! Questions that the interceptor asks of config.json.

use serde_json::Value;

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

fn accepts_codex(profile: &Value) -> bool {
    if truthy(&profile["tool"]) {
        return profile["tool"] == "codex";
    }
    let format = &profile["inFormat"];
    !truthy(format) || ["auto", "responses", "codex"].iter().any(|f| format == f)
}

/// The tools that this config points at a profile, sorted.
///
/// A key that is present wins even when it is null: an explicit "off" must not fall through to the
/// older single pointer. A pointer to a profile that does not exist keeps Codex on.
pub fn derive_active_tools(raw: &Value) -> Vec<String> {
    let map = &raw["activeProfiles"];
    let pointer = |key: &str, legacy: &str| {
        map.get(key).or_else(|| map.get(legacy)).unwrap_or(&raw["activeProfile"]).clone()
    };
    let mut tools = Vec::new();
    if truthy(&pointer("claude", "anthropic")) {
        tools.push("claude".to_owned());
    }
    let codex = pointer("codex", "responses");
    if truthy(&codex) {
        let profile = codex.as_str().and_then(|key| raw["profiles"].get(key));
        if profile.is_none_or(accepts_codex) {
            tools.push("codex".to_owned());
        }
    }
    tools
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tools(raw: Value) -> String {
        derive_active_tools(&raw).join(",")
    }

    #[test]
    fn reads_both_key_spellings_and_the_single_pointer() {
        assert_eq!(tools(json!({"activeProfiles": {"claude": "a", "codex": "b"}})), "claude,codex");
        assert_eq!(tools(json!({"activeProfiles": {"anthropic": "a", "responses": "b"}})), "claude,codex");
        assert_eq!(tools(json!({"activeProfile": "a"})), "claude,codex");
        assert_eq!(tools(json!({"activeProfile": "a", "activeProfiles": {"claude": null}})), "codex");
        assert_eq!(tools(json!({})), "");
        assert_eq!(tools(Value::Null), "");
    }

    #[test]
    fn codex_needs_a_profile_that_serves_it() {
        let with = |profile: Value| tools(json!({"activeProfiles": {"codex": "p"}, "profiles": {"p": profile}}));
        assert_eq!(with(json!({"tool": "codex"})), "codex");
        assert_eq!(with(json!({"tool": "claude"})), "");
        assert_eq!(with(json!({"inFormat": "anthropic"})), "");
        assert_eq!(with(json!({"inFormat": "responses"})), "codex");
        assert_eq!(with(json!({})), "codex");
    }
}
