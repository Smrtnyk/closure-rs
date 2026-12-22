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

//! Rust-only (performance divergence, crates/DESIGN.md): the checks that worker threads make of
//! the statements of one script. `CLOSURE_RS_CHECKS_PARALLEL=verify` splits every script into very
//! short runs of statements and panics when they report anything else than the serial traversal.
//! The settings are read once per process, so each case is a run of the CLI.
use std::path::Path;
use std::process::{Command, Stdio};

/// What one repetition holds: diagnostics of each check, in statements, blocks, functions, classes
/// and object literals, and names that resolve to a declaration in a scope around the statement.
const STATEMENTS: &str = r#"
var topNAME = 1, unusedNAME;
topNAME == 1;
{
  let innerNAME = topNAME;
  { const deepNAME = innerNAME; deepNAME; innerNAME + 1; undeclaredNAME(deepNAME); }
  { function hoistedNAME() { arguments = 3; return arguments.callee; } hoistedNAME(); }
  if (innerNAME) { "a string"; for (let i = 0; i < 3; i++) { i; eval = i; } }
  let RegExp = function() {}; RegExp.$1; { RegExp.$2; new RegExp("a").test("b"); }
}
{ let arguments = 1; { arguments; delete topNAME; } }
RegExp.$3; /a/.exec("a");
with (topNAME) { x; }
function fNAME(a, a) { "use strict"; this.x; delete a; { eval("a"); a - 1; } return void 0; }
class CNAME extends Object { constructor() { super(); super.x; } m() { super.m(); { 1; } } }
var oNAME = { a: 1, a: 2, m() { super.toString(); }, f: function() { super.x; } };
try { fNAME(); } catch (e) { e; { let e = 2; e; } }
switch (topNAME) { case 1: { 5; } default: topNAME; }
labelNAME: { break labelNAME; }
"#;

fn run(dir: &Path, args: &[&str], checks: &str) -> (Option<i32>, String, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_closure-rs"))
        .args(args)
        .current_dir(dir)
        .env("CLOSURE_RS_PARALLEL", "force")
        .env("CLOSURE_RS_CHECKS_PARALLEL", checks)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn statements_checked_on_worker_threads_report_what_the_serial_traversal_reports() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("parallel-checks-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let body: String = (0..12)
        .map(|i| STATEMENTS.replace("NAME", &i.to_string()))
        .collect();
    // `with` and duplicate parameters do not parse in a module.
    let module_body: String = body
        .lines()
        .filter(|l| !l.starts_with("with") && !l.contains("(a, a)"))
        .fold(String::new(), |all, l| all + l + "\n");
    std::fs::write(dir.join("script.js"), &body).unwrap();
    std::fs::write(dir.join("strict.js"), format!("'use strict';\n{body}")).unwrap();
    std::fs::write(
        dir.join("module.js"),
        format!("import {{x as imported}} from './other.js';\nimported;\n{module_body}export {{top0}};\n"),
    )
    .unwrap();
    std::fs::write(dir.join("other.js"), "export let x = 1;\nx;\n").unwrap();
    std::fs::write(
        dir.join("iife.js"),
        format!("(function(root) {{\n{body}\n}})(this);\n!function() {{ {{ {body} }} }}();\n"),
    )
    .unwrap();
    let mut reported = 0;
    for files in [
        &["--js=script.js"][..],
        &["--js=strict.js"],
        &["--js=other.js", "--js=module.js"],
        &["--js=iife.js"],
        &["--js=script.js", "--js=iife.js", "--js=strict.js"],
    ] {
        for flags in [
            &["--strict_mode_input=false"][..],
            &["--strict_mode_input=true"],
            &["--warning_level=VERBOSE", "--checks_only"],
            &["--jscomp_error=*", "--strict_mode_input=false"],
        ] {
            let args: Vec<&str> = files.iter().chain(flags).copied().collect();
            let serial = run(&dir, &args, "off");
            assert_eq!(run(&dir, &args, "verify"), serial, "{args:?}");
            assert_eq!(run(&dir, &args, "on"), serial, "{args:?}");
            reported +=
                serial.2.matches("WARNING - ").count() + serial.2.matches("ERROR - ").count();
        }
    }
    assert!(reported > 500, "only {reported} diagnostics compared");
    let _ = std::fs::remove_dir_all(&dir);
}
