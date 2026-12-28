//! One ladder of thinking levels, so a level survives any number of hops and a token budget is the
//! level it stands for. A target that names fewer levels gets the nearest one it names.

use super::ir::Thinking;

pub const LEVELS: [&str; 8] = ["none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"];
/// The levels that `reasoning_effort` of a strict OpenAI Chat upstream accepts.
pub const CHAT_LEVELS: [&str; 4] = ["minimal", "low", "medium", "high"];
/// Gemini refuses a larger thinking budget; it does not trim it.
pub const GEMINI_MAX_BUDGET: f64 = 32768.0;

const BUDGETS: [(&str, f64); 7] =
    [("minimal", 512.0), ("low", 1024.0), ("medium", 2048.0), ("high", 8000.0), ("xhigh", 16000.0), ("max", 32768.0), ("ultra", 65536.0)];

fn rank(level: &str) -> Option<usize> {
    LEVELS.iter().position(|l| *l == level)
}

pub fn normalize(effort: &str) -> &'static str {
    let level = effort.trim().to_lowercase();
    if level == "extra-low" { "minimal" } else { rank(&level).map_or("medium", |i| LEVELS[i]) }
}

/// The nearest level in `allowed`. On a tie the higher one keeps more of the request.
pub fn cap(effort: &str, allowed: &[&'static str]) -> &'static str {
    let wanted = rank(normalize(effort)).unwrap_or_default();
    allowed.iter().copied().min_by_key(|l| {
        let r = rank(l).unwrap_or_default();
        (r.abs_diff(wanted), std::cmp::Reverse(r))
    }).unwrap_or(LEVELS[wanted])
}

pub fn from_budget(budget: f64) -> &'static str {
    BUDGETS.iter().rev().find(|(_, b)| budget >= *b).map_or("minimal", |(l, _)| l)
}

pub fn to_budget(effort: &str) -> f64 {
    let level = normalize(effort);
    BUDGETS.iter().find(|(l, _)| *l == level).map_or(2048.0, |(_, b)| *b)
}

pub fn clamp_budget(budget: f64) -> f64 {
    if budget == 0.0 { 2048.0 } else { budget.max(1024.0) }
}

/// The budget that a request asks for in either form.
pub fn wanted_budget(thinking: &Thinking, default: f64) -> f64 {
    thinking.budget.unwrap_or_else(|| thinking.effort.as_deref().map_or(default, to_budget))
}

/// The effort that a profile forces, or `None` for `auto` and for a value no API names.
pub fn forced(effort: &str) -> Option<&'static str> {
    rank(&effort.to_lowercase()).map(|i| LEVELS[i])
}
