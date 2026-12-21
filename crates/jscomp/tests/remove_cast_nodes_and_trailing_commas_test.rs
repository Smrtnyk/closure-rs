/*
 * Copyright 2021 The Closure Compiler Authors.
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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 9e36fe5:
//   test/com/google/javascript/jscomp/RemoveCastNodesAndTrailingCommasTest.java.

//! The assertions `RemoveCastNodesAndTrailingCommasTest.java` makes on the AST after the pass; the
//! unit records replay its calls.

use closure_jscomp::{
    Compiler,
    compiler_options::{CompilerOptions, LanguageMode},
    compiler_pass::CompilerPass,
    remove_cast_nodes_and_trailing_commas::RemoveCastNodesAndTrailingCommas,
    source_file::SourceFile,
};
use closure_rhino::{node::NodeId, token::Token};
use std::sync::Arc;

/// Every list that can have a trailing comma, each with one.
const TRAILING_COMMAS: &str =
    "function f(a,) { return [1,]; } f({x: 1,},); new f(1,); f?.(1,); ((a,) => a)(2,);";

/// The compiler after the pass, with the CAST nodes and the nodes with a trailing comma that are
/// left below the externs and the sources.
fn run(externs: &str, js: &str, remove_casts: bool, remove_commas: bool) -> (Compiler, [usize; 2]) {
    let mut options = CompilerOptions::new();
    options.set_language_in(LanguageMode::UNSUPPORTED);
    let mut compiler = Compiler::new();
    compiler.init(
        &[Arc::new(SourceFile::from_code("externs", externs))],
        &[Arc::new(SourceFile::from_code("testcode", js))],
        options,
    );
    compiler.parse();
    assert!(
        compiler.get_errors().is_empty(),
        "{:?}",
        compiler.get_errors()
    );
    let (externs, root) = (
        compiler.get_externs_root().unwrap(),
        compiler.get_js_root().unwrap(),
    );
    RemoveCastNodesAndTrailingCommas::with_options(remove_casts, remove_commas).process(
        &mut compiler,
        externs,
        root,
    );
    let mut left = [0, 0];
    let mut stack: Vec<NodeId> = vec![externs, root];
    while let Some(n) = stack.pop() {
        left[0] += usize::from(n.get_token(&compiler) == Token::CAST);
        left[1] += usize::from(n.has_trailing_comma(&compiler));
        stack.extend(n.children(&compiler));
    }
    (compiler, left)
}

// port: RemoveCastNodesAndTrailingCommasTest#stripsTrailingCommasByDefault
#[test]
fn strips_trailing_commas_by_default() {
    let js = "function f(a,) { return [1,]; } f({x: 1,},);";
    assert_eq!(run("", js, true, true).1, [0, 0]);
}

// port: RemoveCastNodesAndTrailingCommasTest#preservesCastsWhenRemoveCastsIsFalse
#[test]
fn preserves_casts_when_remove_casts_is_false() {
    let js = "/** @type {string} */ (0); const a = [1,];";
    assert_eq!(run("", js, false, true).1, [1, 0]);
}

// port: RemoveCastNodesAndTrailingCommasTest#preservesTrailingCommasWhenRemoveTrailingCommasIsFalse
#[test]
fn preserves_trailing_commas_when_remove_trailing_commas_is_false() {
    let js = "/** @type {string} */ ([1,]);";
    assert_eq!(run("", js, true, false).1, [0, 1]);
}

// Rust-only: without a CAST node the pass clears the flags with one scan instead of the traversal;
// both clear every kind of list, in the externs too.
#[test]
fn scan_and_traversal_clear_the_same_commas() {
    let externs = "/** @type {!Array} */ var ext = [1,];";
    let count = |js: &str| run(externs, js, true, false).1[1];
    let cast = format!("{TRAILING_COMMAS} /** @type {{string}} */ (0);");
    assert_eq!(count(TRAILING_COMMAS), 9);
    assert_eq!(count(&cast), 9);
    for js in [TRAILING_COMMAS, &cast] {
        assert_eq!(run(externs, js, true, true).1, [0, 0], "{js}");
    }
}

// Rust-only: a node outside both roots keeps its flag, as the traversal would leave it.
#[test]
fn detached_nodes_keep_their_trailing_comma() {
    let (mut compiler, _) = run("", "f([1,]); g([2,]);", false, true);
    let root = compiler.get_js_root().unwrap();
    let script = root.get_first_child(&compiler).unwrap();
    let statement = script.get_first_child(&compiler).unwrap();
    let list = |compiler: &Compiler, statement: NodeId| {
        let call = statement.get_first_child(compiler).unwrap();
        call.get_second_child(compiler).unwrap()
    };
    let (detached, attached) = (
        list(&compiler, statement),
        list(&compiler, statement.get_next(&compiler).unwrap()),
    );
    detached.set_trailing_comma(&mut compiler, true);
    attached.set_trailing_comma(&mut compiler, true);
    statement.detach(&mut compiler);
    let externs = compiler.get_externs_root().unwrap();
    RemoveCastNodesAndTrailingCommas::new().process(&mut compiler, externs, root);
    assert!(detached.has_trailing_comma(&compiler));
    assert!(!attached.has_trailing_comma(&compiler));
}
