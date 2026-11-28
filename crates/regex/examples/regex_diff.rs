/*
 * Copyright 2026 The closure-rs Authors.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

//! Differential check of the RegExpTree port against Java golden results.
//!
//! Usage: `cargo run -p closure-regex --example regex_diff -- <regex_golden.jsonl>`
//!
//! The golden file (format in `corpus-cache/regex/golden/README.md`) holds, per unique
//! (pattern, flags), what the reference `RegExpTree.parseRegExp` produced. Only the outcome is
//! compared, since that is all the compiler observes besides the tree: success, or the exception
//! class and message byte for byte. Exit code 1 on any mismatch.

use std::collections::BTreeMap;
use std::io::BufRead;
use std::panic::{self, AssertUnwindSafe};

use closure_regex::reg_exp_tree::RegExpTree;
use closure_rhino::js_string::JsString;
use serde_json::{Value, json};

fn unhex(s: &str) -> Vec<u16> {
    (0..s.len() / 4)
        .map(|i| u16::from_str_radix(&s[i * 4..i * 4 + 4], 16).unwrap())
        .collect()
}

fn hex(units: &[u16]) -> String {
    units.iter().map(|u| format!("{u:04x}")).collect()
}

/// The outcome in the golden file's shape: `{"ok": true}` or `{"exception", "message"}`.
fn run(pattern: &JsString, flags: &JsString) -> Value {
    let parsed = panic::catch_unwind(AssertUnwindSafe(|| {
        RegExpTree::parse_reg_exp(pattern, flags)
    }));
    match parsed {
        Err(p) => {
            let msg = p
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_default();
            json!({"exception": "panic", "message": msg})
        }
        Ok(Err(e)) => json!({
            "exception": e.class_name(),
            "message": e.get_message().map(|m| Value::String(hex(m.as_units()))).unwrap_or(Value::Null),
        }),
        Ok(Ok(_)) => json!({"ok": true}),
    }
}

/// The golden `parse` field reduced to the outcome.
fn expected_outcome(parse: &Value) -> Value {
    match parse.get("exception") {
        Some(exception) => json!({"exception": exception, "message": parse["message"]}),
        None => json!({"ok": true}),
    }
}

fn show(v: &Value) -> String {
    match v {
        Value::String(s) if s.len() % 4 == 0 && s.chars().all(|c| c.is_ascii_hexdigit()) => {
            format!("{:?}", String::from_utf16_lossy(&unhex(s)))
        }
        Value::Object(m) => {
            let parts: Vec<String> = m.iter().map(|(k, v)| format!("{k}: {}", show(v))).collect();
            format!("{{{}}}", parts.join(", "))
        }
        other => other.to_string(),
    }
}

fn main() {
    panic::set_hook(Box::new(|_| {}));
    let path = std::env::args()
        .nth(1)
        .expect("usage: regex_diff <regex_golden.jsonl>");
    let file = std::fs::File::open(&path).expect("open golden file");
    let mut total = 0usize;
    let mut mismatched_cases = 0usize;
    let mut per_src: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    let mut shown = 0;
    for line in std::io::BufReader::new(file).lines() {
        let line = line.unwrap();
        if line.is_empty() {
            continue;
        }
        let golden: Value = serde_json::from_str(&line).unwrap();
        total += 1;
        let pattern = JsString::from_units(unhex(golden["pattern"].as_str().unwrap()));
        let flags = JsString::from_units(unhex(golden["flags"].as_str().unwrap()));
        let src = golden["src"].as_str().unwrap_or("?").to_string();
        let expected = expected_outcome(&golden["parse"]);
        let actual = run(&pattern, &flags);
        let entry = per_src.entry(src.clone()).or_default();
        entry.0 += 1;
        if expected != actual {
            mismatched_cases += 1;
            entry.1 += 1;
            if shown < 20 {
                shown += 1;
                println!(
                    "MISMATCH [{src}] pattern={:?} flags={:?}",
                    pattern.to_string_lossy(),
                    flags.to_string_lossy()
                );
                println!("  expected: {}", show(&expected));
                println!("  actual:   {}", show(&actual));
            }
        }
    }
    println!("cases: {total}, mismatched cases: {mismatched_cases}");
    for (src, (n, bad)) in &per_src {
        println!("  src {src}: {n} cases, {bad} mismatched");
    }
    if mismatched_cases != 0 {
        std::process::exit(1);
    }
}
