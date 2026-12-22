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

//! Rust-only: the walks that read the tree in place of a `NodeTraversal` with scopes (the second
//! part of Normalize, the leading checks, RewritePolyfills, the names GlobalNamespace looks for)
//! give the output and diagnostics of the traversals. `verify` runs both and compares what they
//! found.

use std::io::Write;
use std::process::{Command, Stdio};

/// Names in destructuring patterns: declarations, parameters, redeclarations, constants.
const PATTERNS: &str = r#"
/** @const */ var CONSTANT = 1, other = 2;
const {head, ['x' + head]: computed = CONSTANT, ...restOfTop} = window['a'];
let [first, , [second = first] = [], ...{length}] = window['b'];
var {redeclared} = window['c']; var redeclared = 3; var {redeclared, redeclared: again} = {};
function params({a, b: [c, d = a] = [a], ...e}, [f, ...g], h = function() { return a + CONSTANT; }, ...[i]) {
  var {a, j} = h, [j] = c, a = 4, f;
  function j() { return a; }
  var {k} = e; function k() {} var k = 5; var k;
  for (const {l, m: {n}} of g) window['z'](l, n, () => l);
  for (let [o] in d) { let {o: p} = o; { const o = p; window['z'](o); } }
  for (var {q} = i, [r] = q; q; q--) { const {q} = r; window['z'](q); }
  try { const s = 1; window['z'](s); } catch ({message, stack: [t]}) { var message = t, {u} = t; const v = message; window['z'](v, u); }
  switch (a) { case 1: const {w} = b; let CONSTANT = w; window['z'](w, CONSTANT); }
  ({a, b: [c.x, d], ...e.y} = g); [a, [f]] = [f, [a]];
  return (({x: a}, a1 = a) => { const {y} = a, [z = y] = y; return z + a1 + CONSTANT; })(a);
}
const expression = function named({named: x}, y) { const {named} = y; return named(x, y); };
const shadowed = function named2({named2}) { return named2; };
class C { static { const {s1} = C; var [s2] = s1; C.t = s1 + s2; } m({f} = {}, [g] = f) { const {m} = g; return m; } }
window['r'] = [head, computed, restOfTop, first, second, length, redeclared, again, params,
    expression, shadowed, C, other];
"#;

/// Polyfills, plain and guarded, in every kind of condition, after a check that returns, shadowed
/// and by their global names.
const POLYFILLS: &str = r#"
function guarded(a, b) {
  if (typeof Map === 'undefined') { return null; }
  a.push(new Map([[1, 2]]));
  if (!Promise) return; else { b(); }
  { { Promise.resolve(b); } }
  function inner() { return Promise.reject(a); }
  if (a.includes) { if (b) { throw a; } a.includes(1); }
  if (b.startsWith) return inner; b.startsWith('x');
  while (b) { if (!Symbol) throw 1; b = Symbol('x'); }
  return a.flatMap && a.flatMap(b) || a.padStart?.(1) || (Set ? new Set : null);
}
function unguarded(a) { { return new WeakMap, a.fill(0).findLast(a), Object.entries(a), Array.from(a); } }
function shadowed(Map) { return new Map(function(Set) { return new Set; }); }
class Local { get endsWith() { return this.endsWith; } [Symbol.iterator]() { return Reflect.ownKeys(this); }
  static { if (!window.WeakSet) { throw new Error; } new WeakSet; } static x = Number.isNaN(1); }
const chain = window?.Promise?.all(x => { if (Object.is) { return Object.is(x, 1); } return Math.sign(x); });
var late = String.raw ? String.raw`a` : Math.trunc(1), Reflect;
for (const x of globalThis.Array.of(1)) { if (Boolean(Object.values) && Object.values(x)) continue; Object.values(x); }
window['r'] = [guarded, unguarded, shadowed, Local, chain, late];
"#;

/// Names of namespaces, their aliases, shadowed and in nested functions; defines.
const NAMESPACES: &str = r#"
/** @define {boolean} */ const FLAG = true;
/** @const */ var ns = {}; ns.sub = {f() { return ns.sub.g; }, g: 1};
ns.Ctor = class { static s() { return ns.Ctor.t; } }; ns.Ctor.t = 2;
/** @const */ var alias = ns.sub; const {sub: destructured} = ns;
function uses(ns) { return ns.sub + function() { return alias.f() + (FLAG ? ns : 1); }(); }
function param(a = ns.Ctor.s(), {b} = alias, [c = ns] = []) { { let ns = a; ns.sub = b; } return ns.hasOwnProperty(c); }
function shadowedCall(ns) { return ns.hasOwnProperty('sub') || ns.sub.propertyIsEnumerable('f'); }
(function() { const inner = ns; inner.sub.g++; for (const ns of [inner]) { switch (ns.sub) { case alias: ns.h = 1; } } })();
window['r'] = [uses, param, shadowedCall, destructured];
"#;

/// What the leading checks report.
const CHECKS: &str = r#"
function f(a, a) { delete a; with (a) { arguments.callee; } eval = 1; var arguments; return f.caller; }
class A extends B { constructor() { this.x; super(); } m() { super(); super.x; } static m() {} static m() {} }
function g() { super.x; new.target; return class { x = super.y; [super.z] = 1; }; }
({a: 1, a: 2, get b() { return 1; }, get b() { return 2; }, set b(v) {}});
f; 1 + 1; f == g; `x`; ({}).x; void 0; a.b; 'use strict'; f() + 1; (0, f)(); a ? b : c; [1]; x => x;
/a{/; /(/.test(RegExp.$1); RegExp.lastMatch; new RegExp('[');
/** @type {Undeclared} */ var typed; /** @return {number} misplaced */ typed = 1; /** @export */ (typed);
/** @template T */ function h(/** T */ x) { /** @const */ x.y = 1; let undefined; var NaN; }
"#;

const MODES: &[&str] = &[
    "CLOSURE_RS_NORMALIZE_PASS2_PARALLEL",
    "CLOSURE_RS_POLYFILL_FAST",
    "CLOSURE_RS_GLOBAL_NAMESPACE_FAST",
    "CLOSURE_RS_CHECKS_PARALLEL",
];

/// Exit code, stdout and stderr.
fn compile(mode: &str, program: &str, args: &[&str]) -> (Option<i32>, String, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_closure-rs"))
        .args(["--js=-", "--jscomp_warning=*", "--formatting=PRETTY_PRINT"])
        .args(args)
        .envs(MODES.iter().map(|variable| (variable, mode)))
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

/// The program compiles to the same with the traversals and with the walks.
#[track_caller]
fn assert_same(program: &str, args: &[&str]) -> (Option<i32>, String, String) {
    let traversals = compile("off", program, args);
    for mode in ["on", "verify"] {
        let walks = compile(mode, program, args);
        assert!(
            walks == traversals,
            "{program}\n{args:?}, {mode}:\n{walks:#?}\ntraversals:\n{traversals:#?}"
        );
    }
    traversals
}

const OPTIONS: &[&[&str]] = &[
    &["--language_out=ECMASCRIPT5_STRICT"],
    &["--language_out=ECMASCRIPT_NEXT", "--debug"],
    &[
        "--compilation_level=ADVANCED",
        "--language_out=ECMASCRIPT_2015",
    ],
    &[
        "--compilation_level=ADVANCED",
        "--language_out=ECMASCRIPT_NEXT",
        "--assume_function_wrapper",
    ],
];

/// `assert_same` for the program as a script and in a function; it has no errors.
#[track_caller]
fn assert_compiles_the_same(program: &str) {
    // A define has to be global.
    let in_function = program.replace("@define {boolean}", "@const");
    for args in OPTIONS {
        for program in [program, &format!("(function() {{{in_function}}})();")] {
            let (code, stdout, stderr) = assert_same(program, args);
            assert_eq!(code, Some(0), "{args:?}: {stderr}");
            assert!(!stdout.is_empty());
        }
    }
}

#[test]
fn names_in_patterns() {
    assert_compiles_the_same(PATTERNS);
    for program in [
        "function f({x}) { var {arguments} = x; return arguments; }",
        "function f({arguments}, [x = arguments]) { return x; }",
        "function f({x}) { with (x) { var {y} = x; } let {x} = y; }",
        "function f(a, {a}) { try { } catch ({a, b: {a}}) { let [a] = a; } }",
    ] {
        assert_same(program, OPTIONS[0]);
        assert_same(program, OPTIONS[2]);
    }
}

#[test]
fn polyfills_and_their_guards() {
    assert_compiles_the_same(POLYFILLS);
    let module = "if (!Map) { throw 1; } new Map; import * as Set from './x.js'; new Set;";
    assert_same(module, OPTIONS[0]);
}

#[test]
fn names_of_namespaces() {
    assert_compiles_the_same(NAMESPACES);
}

#[test]
fn leading_checks() {
    // Each statement alone, too: many are errors that end the parse of the whole.
    for program in [CHECKS].into_iter().chain(CHECKS.lines()) {
        assert_same(program, OPTIONS[0]);
    }
    assert_same(CHECKS, OPTIONS[3]);
}
