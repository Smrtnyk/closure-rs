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

//! Compiles with `CLOSURE_RS_PEEPHOLE_FIXPOINT=verify`, which traverses the statements that the
//! peephole passes skip and stops if that changes one.

use std::{
    io::Write as _,
    process::{Command, Stdio},
};

/// The access is not folded because of the call in the literal, but each visit puts a temporary
/// node in the place of `Array` to find that out, and then puts `Array` back.
const PROGRAM: &str = "
window['f'] = function() {
  if (window) ({a: Array, b: alert()}).a;
  window;
};
window['h'] = function() {
  window['x'] = {a: Array, b: alert()}.a;
  window;
};
";

fn compile(mode: &str, level: &str) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_closure-rs"))
        .args(["--js=-", "--jscomp_off=*", "-O", level])
        .env("CLOSURE_RS_PEEPHOLE_FIXPOINT", mode)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(PROGRAM.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{mode} {level}: {stderr}");
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn a_node_that_is_taken_out_and_put_back_is_no_change() {
    for level in ["SIMPLE", "ADVANCED"] {
        let full = compile("off", level);
        assert!(full.contains("a:Array"), "{full}");
        assert_eq!(compile("verify", level), full);
        assert_eq!(compile("on", level), full);
    }
}
