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

//! Rust-only: the focused traversals (`closure_jscomp::focused_traversal`) give the output,
//! diagnostics and unique names of full traversals, on code with every construct their passes and
//! checks act on. `verify` also checks that nothing happens at a node they would pass over.

use std::io::Write;
use std::process::{Command, Stdio};

const PROGRAM: &str = r#"
const obj = {a: 1, ...window['x'], async m() { return await 1; }, get g() { return 2 ** 3; }};
const plain = {b: [...window['y']], c: function() { return {...{}}; }};
async function first(p = async () => await p) { return (await p) ** 2; }
function* gen() { yield* gen(); yield {...obj}; }
async function* agen(x) { for await (const y of x) { yield y; } return await x; }
const arrow = async (q) => { for await (q of agen(q)) { await q; } };
const nested = () => function() { return async () => this.z + arguments.length; };
function outer() { return () => { let f = () => 1; return class { h() { return f; } }; }; }
class Base { constructor(v) { this.v = v; } static s() { return this.name; } }
class Derived extends Base {
  p = 1;
  static q = 2;
  static r = Derived.q;
  w = this.p + 1;
  ['c' + 'd'] = () => this.toString();
  static { this.t = 1; for (const k of [1]) { Derived.k = k ** 2; } }
  constructor(...rest) { super(...rest); const g = () => this.f; g(); this.u = 'p' in this; }
  async am() { return super.toString() + await this.pm(); }
  pm() { return this.p **= 2; }
  get acc() { return this.p; }
  set acc(v) { this.p = v; }
}
const Inner = class Named extends (class extends Base { f = 1; }) {
  n() { return Named; }
  static o = Named;
};
let anonymous = class { static x = 1; };
label: for (var i = 0; i < 3; i **= 2) { if (i == NaN) continue label; }
if (window['x']); else { window['z'](); }
if (!('a' in obj)) { window['z'](1 in 2, !window in window, 3 instanceof window); }
window['z']((() => 1) && 2, {} || 3, 'x' || i, null && i, window?.a.b, (window?.a).b);
switch (i) { case 1: case 2: case 1: break; case 'a': case 'a': default: }
function unreachable(a) { return a; a = 1; function inner() { throw a; a++; } }
function dead() { while (true) {} window['z'](); }
/** @return {number} */ function missing(a) { if (a) { return 1; } }
/** @return {!Promise<number>} */ async function missingAsync(a) { if (a) { return 1; } }
/** @return {!Generator<number>} */ function* missingGen(a) { if (a) { return 1; } }
/** @type {function(): string} */ const missingArrow = () => { try { window['z'](); } catch {} };
Object.defineProperty(window, 'def', {get() { return 1; }, set: function(v) {}});
Object.create(null, {'cre': {get: () => 1}});
function usesThis() { return this.a + (() => this.b)(); } this.x = function() { this.y = 1; };
(window['t'] = this).q = {k: function() { return this.k; }, m() { return this.k; }};
const lent = /** @lends {Base.prototype} */ ({k: function() { return this.k; }});
Base.prototype.z = function() { return this.v + (() => this)(); };
/** @this {Base} */ function boundThis() { return this.v; }
window['z'](function() { return this.v; }, this, [this][0], lent, usesThis, boundThis);
window['r'] = [obj, plain, first, gen, agen, arrow, nested, outer, Derived, Inner, anonymous,
    unreachable, dead, missing, missingAsync, missingGen, missingArrow];
"#;

/// Exit code, stdout and stderr.
fn compile(mode: &str, program: &str, args: &[&str]) -> (Option<i32>, String, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_closure-rs"))
        .args(["--js=-", "--jscomp_warning=*", "--formatting=PRETTY_PRINT"])
        .args(args)
        .env("CLOSURE_RS_FOCUSED_TRAVERSAL", mode)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(program.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    (
        output.status.code(),
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr)
            .unwrap()
            .lines()
            // The line has the id of the thread.
            .filter(|line| !line.starts_with("thread 'jscompiler'"))
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

#[track_caller]
fn assert_same(program: &str, args: &[&str]) -> (Option<i32>, String, String) {
    let full = compile("off", program, args);
    for mode in ["on", "verify"] {
        let focused = compile(mode, program, args);
        assert!(
            focused == full,
            "{args:?}, CLOSURE_RS_FOCUSED_TRAVERSAL={mode}:\n{focused:#?}\nfull traversals:\n{full:#?}"
        );
    }
    full
}

#[test]
fn focused_traversals_change_nothing() {
    for level in ["WHITESPACE_ONLY", "SIMPLE", "ADVANCED"] {
        for language in [
            "ECMASCRIPT5_STRICT",
            "ECMASCRIPT_2015",
            "ECMASCRIPT_2017",
            "ECMASCRIPT_NEXT",
        ] {
            let level = format!("--compilation_level={level}");
            let language = format!("--language_out={language}");
            let (code, stdout, stderr) = assert_same(PROGRAM, &[&level, &language]);
            assert_eq!(code, Some(0), "{level} {language}: {stderr}");
            assert!(!stdout.is_empty());
            if level.ends_with("SIMPLE") || level.ends_with("ADVANCED") {
                for key in [
                    "JSC_SUSPICIOUS_SEMICOLON",
                    "JSC_SUSPICIOUS_NAN",
                    "JSC_SUSPICIOUS_IN",
                    "JSC_SUSPICIOUS_INSTANCEOF_LEFT",
                    "JSC_SUSPICIOUS_NEGATED_LEFT_OPERAND_OF_IN_OPERATOR",
                    "JSC_SUSPICIOUS_LEFT_OPERAND_OF_LOGICAL_OPERATOR",
                    "SUSPICIOUS_BREAKING_OUT_OF_OPTIONAL_CHAIN",
                    "JSC_DUPLICATE_CASE",
                    "JSC_UNREACHABLE_CODE",
                    "JSC_USED_GLOBAL_THIS",
                ] {
                    assert!(stderr.contains(key), "{key} missing: {stderr}");
                }
            }
        }
    }
}

#[test]
fn focused_traversals_change_nothing_with_other_options() {
    for args in [
        &["--checks_only"][..],
        &["--compilation_level=ADVANCED", "--debug"],
        &["--language_out=ECMASCRIPT5", "--checks_only"],
        &["--compilation_level=ADVANCED", "--checks_only"],
        &["--language_out=ECMASCRIPT5", "--assume_function_wrapper"],
        &["--language_out=ECMASCRIPT5", "--isolation_mode=IIFE"],
        &["--jscomp_error=suspiciousCode"],
        &[
            "--jscomp_error=missingReturn",
            "--compilation_level=ADVANCED",
        ],
        &["--jscomp_off=*"],
        &["--env=CUSTOM", "--jscomp_off=undefinedVars"],
    ] {
        assert_same(PROGRAM, args);
    }
}

#[test]
fn statements_after_errors_and_top_level_await() {
    for program in [
        // Errors before and after what the passes look for.
        "with (a) {} async function f() { await 1; }",
        "async function f() { return x ** 2; } let f;",
        "export {}; await 1; for await (const x of y) {}",
        "",
        ";",
        "a\n**\nb;",
        "class A { static async *[a ** b]() { yield* {...super.x}; } }",
        "class A extends B { constructor() { super(); this.f = class A { static g = A; }; } }",
        "var A = class A { static f = A; static { A.g = function() { return A; }; } h = A; };",
        "class A { a = class { b = class { c = this; }; }; }",
        "class A extends B { constructor() { (() => super())(); } }",
        "class A { #p = 1; static #q; m() { return #p in this && this.#p ** A.#q; } }",
        "async function f() { class A { async g() { await super.g(); } x = async () => this; } }",
    ] {
        assert_same(program, &["--language_out=ECMASCRIPT5"]);
        let more = [
            "--language_out=ECMASCRIPT_2016",
            "--compilation_level=ADVANCED",
        ];
        assert_same(program, &more);
    }
}
