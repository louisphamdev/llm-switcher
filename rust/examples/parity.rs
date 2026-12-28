//! Runs functions of the Rust build on inputs that tests/rust-parity.test.mjs also gives to the Node
//! build: one JSON case per input line, one JSON result per output line.

use std::collections::HashMap;
use std::io::{BufRead, Write};

use llm_switcher::toolvocab::{ToolNameMap, ToolVocab, rewrite_mentions, sanitize_tool_name, tokenize};
use serde_json::{Value, json};

fn strings(v: &Value) -> Vec<String> {
    v.as_array().into_iter().flatten().filter_map(|x| x.as_str().map(str::to_owned)).collect()
}

fn run(case: &Value) -> Value {
    let a = &case["args"];
    let text = |i: usize| a[i].as_str().unwrap_or("");
    let hyphens = |v: &Value| v["allowHyphens"].as_bool().unwrap_or(true);
    match case["fn"].as_str().unwrap_or("") {
        "sanitizeToolName" => sanitize_tool_name(text(0), hyphens(&a[1])).into(),
        "tokenize" => tokenize(text(0)).into(),
        "nameMap" => {
            let names = strings(&a[0]);
            let map = ToolNameMap::new(names.iter().map(String::as_str), hyphens(&a[1]));
            names.iter().map(|n| map.name(n)).collect::<Vec<_>>().into()
        }
        "nameMapForIR" => {
            let map = ToolNameMap::for_ir(&a[0], hyphens(&a[1]));
            strings(&a[2]).iter().map(|n| map.name(n)).collect::<Vec<_>>().into()
        }
        "mentions" => {
            let names: HashMap<String, String> =
                a[1].as_array().into_iter().flatten().map(|p| (p[0].as_str().unwrap().into(), p[1].as_str().unwrap().into())).collect();
            rewrite_mentions(text(0), &names).into()
        }
        "repair" => {
            let vocab = ToolVocab::new(a[0].as_array().map_or(&[], Vec::as_slice), hyphens(&a[1]), &strings(&a[1]["names"]));
            let (name, args) = (text(2), text(3));
            json!([vocab.name(name), vocab.args(name, args), vocab.is_shortened(name), vocab.needs_args_rewrite(name)])
        }
        other => json!({ "unknown": other }),
    }
}

fn main() {
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    for line in std::io::stdin().lock().lines() {
        let case: Value = serde_json::from_str(&line.unwrap()).unwrap();
        writeln!(out, "{}", run(&case)).unwrap();
    }
}
