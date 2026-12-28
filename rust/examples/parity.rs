//! Runs functions of the Rust build on inputs that tests/rust-parity.test.mjs also gives to the Node
//! build: one JSON case per input line, one JSON result per output line.

use std::collections::HashMap;
use std::io::{BufRead, Write};

use llm_switcher::formats::emit::{Options, ThinkingMode, omit_images, refuses_images, upstream_body};
use llm_switcher::formats::heal::{estimate_tokens, heal_anthropic};
use llm_switcher::formats::ir::{Ir, Tool};
use llm_switcher::formats::parse::parse;
use llm_switcher::formats::render::{Frame, Stream, message, tools_of};
use llm_switcher::formats::schema::{padded_tools, to_gemini};
use llm_switcher::formats::upstream::{Collector, Normalizer};
use llm_switcher::formats::{ClientFormat, OutFormat, is_antigravity};
use llm_switcher::sse::Reader;
use llm_switcher::{compaction, js};
use llm_switcher::toolvocab::{ToolNameMap, ToolVocab, rewrite_mentions, sanitize_tool_name, tokenize};
use serde_json::{Value, json};

fn strings(v: &Value) -> Vec<String> {
    v.as_array().into_iter().flatten().filter_map(|x| x.as_str().map(str::to_owned)).collect()
}

fn tools(v: &Value) -> Vec<Tool> {
    let one = |t: &Value| Tool {
        name: t["name"].as_str().unwrap_or("").into(),
        parameters: t["parameters"].clone(),
        provider_run: t["side"] == "provider",
        ..Tool::default()
    };
    v.as_array().into_iter().flatten().map(one).collect()
}

fn client(v: &Value) -> ClientFormat {
    ClientFormat::from_name(js::text(v)).unwrap()
}

fn out(v: &Value) -> OutFormat {
    OutFormat::from_name(js::text(v)).unwrap()
}

fn build(a: &Value, opts: &Options) -> Result<(Ir, Value), String> {
    let ir = parse(client(&a[0]), &a[2], false)?;
    let body = upstream_body(out(&a[1]), &ir, js::text(&a[3]), opts)?;
    Ok((ir, body))
}

fn tools_for(a: &Value) -> Result<llm_switcher::formats::render::Tools, String> {
    let (ir, body) = build(a, &Options::default())?;
    let gemini = out(&a[1]) == OutFormat::Vertex || (out(&a[1]) == OutFormat::Chat && is_antigravity(js::text(&a[3])));
    Ok(tools_of(&ir, out(&a[1]), if gemini { padded_tools(&body) } else { Vec::new() }))
}

fn convert(a: &Value) -> Result<Value, String> {
    let o = &a[4];
    let opts = Options {
        thinking_mode: ThinkingMode::from_name(js::text(&o["thinkingMode"])),
        thinking_effort: js::text(&o["thinkingEffort"]).into(),
        replay_reasoning: o["replayReasoning"] == true,
        max_output_tokens: o["maxOutputTokens"].as_f64(),
    };
    build(a, &opts).map(|(_, body)| body)
}

fn chunks(v: &Value) -> Vec<Vec<u8>> {
    let hex = |s: &str| (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect();
    v.as_array().into_iter().flatten().map(|c| hex(js::text(c))).collect()
}

fn frames(list: impl IntoIterator<Item = Frame>) -> Value {
    list.into_iter().map(|f| json!([f.event, f.data])).collect::<Vec<_>>().into()
}

fn answer(a: &Value) -> Result<Value, String> {
    let tools = tools_for(a)?;
    let mut whole = Collector::default();
    whole.add(&Normalizer::new(out(&a[1])).read(&a[4]));
    match &whole.error {
        Some(e) => Err(e.clone()),
        None => Ok(message(client(&a[0]), js::text(&a[3]), &whole, &tools)),
    }
}

/// The loop of `pumpStream` in proxy.mjs.
fn stream(a: &Value) -> Result<Value, String> {
    let mut writer = Stream::new(client(&a[0]), js::text(&a[3]), tools_for(a)?);
    let (mut reader, mut normalizer, mut whole) = (Reader::default(), Normalizer::new(out(&a[1])), Collector::default());
    let (mut seen, mut error) = (0, None);
    writer.start();
    let mut parts: Vec<Option<Vec<u8>>> = chunks(&a[4]).into_iter().map(Some).collect();
    parts.push(None);
    'read: for part in parts {
        let mut payloads = Vec::new();
        let read = match &part {
            Some(bytes) => reader.feed(bytes, &mut payloads),
            None => reader.end(&mut payloads),
        };
        for payload in payloads {
            seen += 1;
            let event = normalizer.read(&payload);
            whole.add(&event);
            if let Some(e) = event.error {
                error = Some(e);
                break 'read;
            }
            writer.event(&event);
        }
        if read.is_err() {
            error = Some("stream interrupted".into());
            break;
        }
    }
    if error.is_none() && seen == 0 {
        error = Some("Upstream returned an empty stream".into());
    } else if error.is_none() && whole.finish.is_none() && !reader.done {
        error = Some("Upstream stream ended before a finish reason".into());
    }
    match error {
        Some(e) => writer.error(&e, None),
        None => writer.finish(whole.finish, &(&whole).into()),
    }
    Ok(frames(writer.frames()))
}

fn compact(a: &Value) -> Result<Value, String> {
    let (mut summary, mut reader) = (compaction::Summary::new(out(&a[0])), Reader::default());
    let mut parts: Vec<Option<Vec<u8>>> = chunks(&a[1]).into_iter().map(Some).collect();
    parts.push(None);
    for part in parts {
        let mut payloads = Vec::new();
        let read = match &part {
            Some(bytes) => reader.feed(bytes, &mut payloads),
            None => reader.end(&mut payloads),
        };
        for payload in &payloads {
            summary.add(payload)?;
        }
        read.map_err(|_| "JSON".to_owned())?;
    }
    summary.end()?;
    summary.response("m").map(|r| frames(compaction::frames(r)))
}

fn expand(a: &Value) -> Result<Value, String> {
    let mut payload = a[0].clone();
    compaction::expand(&mut payload).map(|_| payload)
}

fn or_error(result: Result<Value, String>) -> Value {
    result.unwrap_or_else(|e| json!({ "error": e }))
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
        "mentions" => {
            let names: HashMap<String, String> =
                a[1].as_array().into_iter().flatten().map(|p| (p[0].as_str().unwrap().into(), p[1].as_str().unwrap().into())).collect();
            rewrite_mentions(text(0), &names).into()
        }
        "repair" => {
            let vocab = ToolVocab::new(&tools(&a[0]), hyphens(&a[1]), &strings(&a[1]["names"]));
            let (name, args) = (text(2), text(3));
            json!([vocab.name(name), vocab.args(name, args), vocab.is_shortened(name), vocab.needs_args_rewrite(name)])
        }
        "convert" => or_error(convert(a)),
        "answer" => or_error(answer(a)),
        "stream" => or_error(stream(a)),
        "compact" => or_error(compact(a)),
        "expand" => or_error(expand(a)),
        "heal" => {
            let mut payload = a[0].clone();
            let healed = heal_anthropic(&mut payload);
            json!([payload, healed.changed, healed.notes])
        }
        "estimate" => estimate_tokens(&a[0]).into(),
        "gemini" => to_gemini(&a[0]),
        "images" => {
            let mut body = a[1].clone();
            let omitted = omit_images(&mut body);
            json!([refuses_images(text(0)), omitted, body])
        }
        other => json!({ "unknown": other }),
    }
}

fn main() {
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    for line in std::io::stdin().lock().lines() {
        let case = js::parse(line.unwrap().as_bytes()).unwrap();
        writeln!(out, "{}", js::to_json(&run(&case))).unwrap();
    }
}
