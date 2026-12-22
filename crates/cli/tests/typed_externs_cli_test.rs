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

//! Rust-only (performance divergence, crates/DESIGN.md): an ADVANCED compile through the CLI
//! restores the typing of the bundled externs from the prepared data (closure-jscomp's
//! `typed_scope_creator/typed_externs.bin`) instead of typing them again. When the data is stale
//! (made from other bundled externs or another type system) or the CLI's compile no longer meets
//! its conditions, the compile is still correct, only slower; this test fails instead. The data is
//! made again with `CLOSURE_RS_REGENERATE_TYPED_EXTERNS=1 cargo test -p closure-jscomp --lib
//! typed_externs_data_is_current` (the port-data step of scripts/upstream_sync.py).
use std::path::Path;
use std::process::{Command, Stdio};

#[test]
fn advanced_compile_restores_the_typed_externs() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("typed-externs-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("a.js"),
        "var p = Promise.resolve(document.title);\np.then(function(t) { window.alert(t.length); });\n",
    )
    .unwrap();
    let log = dir.join("typed-externs.log");
    let output = Command::new(env!("CARGO_BIN_EXE_closure-rs"))
        .args([
            "--compilation_level=ADVANCED",
            "--js=a.js",
            "--js_output_file=out.js",
        ])
        .current_dir(&dir)
        .env("CLOSURE_RS_TYPED_EXTERNS_LOG", &log)
        .env_remove("CLOSURE_RS_TYPED_EXTERNS")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let outcome = std::fs::read_to_string(&log).unwrap_or_default();
    assert_eq!(
        outcome.lines().collect::<Vec<_>>(),
        [
            "restored",
            "resolution applied",
            "inference applied",
            "checks applied",
            "access controls applied",
        ],
        "the typed externs data did not apply to an ADVANCED compile of the CLI; if it is stale, \
         make it again with CLOSURE_RS_REGENERATE_TYPED_EXTERNS=1 cargo test -p closure-jscomp \
         --lib typed_externs_data_is_current"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The fast paths of type inference for plain extern statements infer what the ordinary
/// traversal does, also where a var declared for the qualified name has a type of its own or
/// where the statement declares the property.
#[test]
fn extern_statements_infer_as_the_ordinary_traversal() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("extern-statements-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("externs.js"),
        "/** @fileoverview @externs */
/** @constructor @template T */ function Lane(a) {}
/** @type {number} */ Lane.prototype.num;
/** @type {T} */ Lane.prototype.item;
Lane.prototype.stub;
Lane.prototype.num;
/** @return {T} */ Lane.prototype.get = function() {};
/** @type {string} */ Lane.name2;
Lane.stub2;
Lane.name2;
/** @param {number} n */ Lane.make = function(n) {};
/** @const */ var laneNs = {};
/** @type {number} */ laneNs.count;
/** @interface */ laneNs.Shape = function() {};
/** @return {number} */ laneNs.Shape.prototype.area = function() {};
/** @constructor @implements {laneNs.Shape} */ laneNs.Box = function() {};
laneNs.Box.prototype.area;
/** @const */ laneNs.BoxAlias = laneNs.Box;
/** @type {!Lane<string>} */ var lane;
/** @type {number} */ lane.extra;
/** @type {!Element} */ var laneElement;
/** @type {string} */ laneElement.probe;
/** @suppress {duplicate} */ var Lane;
/** @type {boolean} */ Lane.prototype.num;
laneElement = lane;
lane.extra;
",
    )
    .unwrap();
    std::fs::write(
        dir.join("a.js"),
        "/** @type {boolean} */ var a = lane.num;
/** @type {boolean} */ var b = lane.item;
/** @type {boolean} */ var c = lane.stub;
/** @type {boolean} */ var d = lane.get();
/** @type {boolean} */ var e = Lane.name2;
/** @type {boolean} */ var f = Lane.stub2;
/** @type {boolean} */ var g = laneNs.count;
/** @type {boolean} */ var h = new laneNs.Box().area();
/** @type {boolean} */ var i = new laneNs.BoxAlias().area();
/** @type {boolean} */ var j = lane.extra;
/** @type {boolean} */ var k = laneElement.probe;
Lane.make('');
console.log(a, b, c, d, e, f, g, h, i, j, k);
",
    )
    .unwrap();
    let compile = |mode: Option<&str>| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_closure-rs"));
        command
            .args([
                "--compilation_level=ADVANCED",
                "--warning_level=VERBOSE",
                "--externs=externs.js",
                "--js=a.js",
            ])
            .current_dir(&dir)
            .stdin(Stdio::null());
        match mode {
            // The statements of the bundled externs too.
            Some(mode) => command
                .env("CLOSURE_RS_COW_FLOW_SCOPE", mode)
                .env("CLOSURE_RS_EXTERN_INFERENCE", "off"),
            None => command.env_remove("CLOSURE_RS_COW_FLOW_SCOPE"),
        };
        let output = command.output().unwrap();
        (
            output.status.code(),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    };
    let ordinary = compile(Some("off"));
    assert!(ordinary.2.contains("JSC_TYPE_MISMATCH"), "{}", ordinary.2);
    assert_eq!(compile(None), ordinary);
    assert_eq!(compile(Some("verify")), ordinary);
    let _ = std::fs::remove_dir_all(&dir);
}
