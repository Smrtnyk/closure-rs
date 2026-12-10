/*
 * Copyright 2012 The Closure Compiler Authors.
 * Copyright 2020 The Closure Compiler Authors.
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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 89e9466:
//   test/com/google/javascript/jscomp/integration/AdvancedOptimizationsIntegrationTest.java,
//   test/com/google/javascript/jscomp/integration/IntegrationTestCase.java.

//! Port of AdvancedOptimizationsIntegrationTest tests that assert directly on the Rust compiler
//! (compiled output / injected libraries / validity checks). Their records replay from
//! corpus/unit/records (alpha_integration_records.rs).
use closure_jscomp::{
    compilation_level::CompilationLevel,
    compiler_options::{CompilerOptions, DevMode, LanguageMode},
    google_coding_convention::GoogleCodingConvention,
    js::runtime_js_lib_manager::RuntimeLibraryMode,
};
use closure_rhino::js_string::JsString;
use closure_testing::{
    harness_passes as passes, integration::integration_test_case::IntegrationTestCase,
    replay::replay_dsl::DslValue, unit_test_utils::externs_builder_call,
};
use std::sync::Arc;

// port: IntegrationTestCase#setUp (DEFAULT_EXTERNS)
fn set_up() -> IntegrationTestCase {
    IntegrationTestCase::set_up(IntegrationTestCase::default_externs().unwrap())
}

// port: AdvancedOptimizationsIntegrationTest#createCompilerOptions
fn create_compiler_options() -> CompilerOptions {
    let mut options = CompilerOptions::new();
    options.set_language_out(LanguageMode::ECMASCRIPT3);
    options.set_dev_mode(DevMode::EVERY_PASS);
    options.set_coding_convention(Arc::new(GoogleCodingConvention::new()));
    options.set_rename_prefix_namespace_assume_cross_chunk_names(true);
    options.set_assume_getters_are_pure(false);
    // Make the test mismatch results easier to read
    options.set_pretty_print(true);
    // Starting the output with `'use strict';` is just noise.
    options.set_emit_use_strict(false);
    options
}

/// `externs` plus `new TestExternsBuilder().addConsole().buildExternsFile("extra_externs.js")`.
fn add_console_externs(t: &mut IntegrationTestCase) {
    let builder = passes::test_externs_builder().unwrap();
    let builder = externs_builder_call(&builder, "addConsole", vec![]).unwrap();
    match externs_builder_call(
        &builder,
        "buildExternsFile",
        vec![DslValue::String(JsString::from("extra_externs.js"))],
    )
    .unwrap()
    {
        DslValue::SourceFile(f) => t.externs.push(f),
        _ => panic!("TestExternsBuilder.buildExternsFile must return a SourceFile"),
    }
}

// https://github.com/google/closure-compiler/issues/4401
// port: AdvancedOptimizationsIntegrationTest#testExportedEs6MethodNamedLikeIteratorHelperDoesNotInjectIteratorPolyfill
#[test]
fn test_exported_es6_method_named_like_iterator_helper_does_not_inject_iterator_polyfill() {
    let mut t = set_up();
    let mut options = create_compiler_options();
    CompilationLevel::ADVANCED_OPTIMIZATIONS.set_options_for_compilation_level(&mut options);
    CompilationLevel::ADVANCED_OPTIMIZATIONS.set_type_based_optimization_options(&mut options);
    options.set_generate_exports(true);
    options.set_rewrite_polyfills(true);
    options.set_language_out(LanguageMode::ECMASCRIPT_2015);
    options.set_runtime_library_mode(RuntimeLibraryMode::RECORD_ONLY);

    let compiler = t
        .compile(
            options,
            &[JsString::from(
                "class Foo {\n\
                   constructor() { /** @const {!Array<number>} */ this.a = [1, 2]; }\n\
                   /** @param {number} i @return {number} @export */\n\
                   find(i) { return this.a[i]; }\n\
                   /** @param {number} i @return {number} @export */\n\
                   static some(i) { return i; }\n\
                 }\n\
                 window['makeFoo'] = () => new Foo();\n",
            )],
        )
        .unwrap();

    assert!(compiler.borrow().get_errors().is_empty());
    let output = compiler.borrow_mut().to_source().to_string();
    assert!(output.contains("\"find\", a.prototype.find"), "{output}");
    let injected = compiler
        .borrow()
        .get_runtime_js_lib_manager()
        .lock()
        .unwrap()
        .get_injected_libraries();
    assert!(
        !injected.iter().any(|l| l == "es6/iterator/find"),
        "{injected:?}"
    );
    assert!(
        !injected.iter().any(|l| l == "es6/iterator/some"),
        "{injected:?}"
    );
}

// https://github.com/google/closure-compiler/issues/4401
// port: AdvancedOptimizationsIntegrationTest#testExportedEs5MethodNamedLikeIteratorHelperDoesNotInjectIteratorPolyfill
#[test]
fn test_exported_es5_method_named_like_iterator_helper_does_not_inject_iterator_polyfill() {
    let mut t = set_up();
    let mut options = create_compiler_options();
    CompilationLevel::ADVANCED_OPTIMIZATIONS.set_options_for_compilation_level(&mut options);
    CompilationLevel::ADVANCED_OPTIMIZATIONS.set_type_based_optimization_options(&mut options);
    options.set_generate_exports(true);
    options.set_rewrite_polyfills(true);
    options.set_language_out(LanguageMode::ECMASCRIPT_2015);
    options.set_runtime_library_mode(RuntimeLibraryMode::RECORD_ONLY);

    let compiler = t
        .compile(
            options,
            &[JsString::from(
                "/** @constructor */\n\
                 function Foo() { /** @const {!Array<number>} */ this.a = [1, 2]; }\n\
                 /** @param {number} i @return {number} @export */\n\
                 Foo.prototype.find = function(i) { return this.a[i]; };\n\
                 /** @param {number} i @return {number} @export */\n\
                 Foo.some = function(i) { return i; };\n\
                 window['makeFoo'] = function() { return new Foo(); };\n",
            )],
        )
        .unwrap();

    assert!(compiler.borrow().get_errors().is_empty());
    let output = compiler.borrow_mut().to_source().to_string();
    assert!(output.contains("\"find\", a.prototype.find"), "{output}");
    let injected = compiler
        .borrow()
        .get_runtime_js_lib_manager()
        .lock()
        .unwrap()
        .get_injected_libraries();
    assert!(
        !injected.iter().any(|l| l == "es6/iterator/find"),
        "{injected:?}"
    );
    assert!(
        !injected.iter().any(|l| l == "es6/iterator/some"),
        "{injected:?}"
    );
}

// port: AdvancedOptimizationsIntegrationTest#testDestructuringAfterEarlyReturn_es2020_passesValidityCheck
#[test]
fn test_destructuring_after_early_return_es2020_passes_validity_check() {
    let mut t = set_up();
    let mut options = create_compiler_options();
    CompilationLevel::ADVANCED_OPTIMIZATIONS.set_options_for_compilation_level(&mut options);
    options.set_language_out(LanguageMode::ECMASCRIPT_2020);
    add_console_externs(&mut t);

    t.test_string(
        options,
        &JsString::from(
            "function f(skip, fn) {\n\
               if (skip) return;\n\
               const [a, b] = fn();\n\
               console.log(a, b);\n\
             }\n\
             function g(skip, fn) {\n\
               if (skip) return;\n\
               let {x, y} = fn();\n\
               console.log(x, y);\n\
             }\n\
             window['f'] = f;\n\
             window['g'] = g;\n",
        ),
        &JsString::from(
            "window.f = function(a, b) {\n\
               if (a) return;\n\
               var [c, d] = b();\n\
               console.log(c, d);\n\
             };\n\
             window.g = function(a, b) {\n\
               if (a) return;\n\
               var {a: c, b: d} = b();\n\
               console.log(c, d);\n\
             };\n",
        ),
    )
    .unwrap();
}

// port: AdvancedOptimizationsIntegrationTest#testDestructuringAfterEarlyReturn_simpleOptimizations_es2020_passesValidityCheck
#[test]
fn test_destructuring_after_early_return_simple_optimizations_es2020_passes_validity_check() {
    let mut t = set_up();
    let mut options = create_compiler_options();
    CompilationLevel::SIMPLE_OPTIMIZATIONS.set_options_for_compilation_level(&mut options);
    options.set_language_out(LanguageMode::ECMASCRIPT_2020);
    add_console_externs(&mut t);

    t.test_string(
        options,
        &JsString::from(
            "function f(skip, fn) {\n\
               if (skip) return;\n\
               const [a, b] = fn();\n\
               console.log(a, b);\n\
             }\n\
             function g(skip, fn) {\n\
               if (skip) return;\n\
               let {x, y} = fn();\n\
               console.log(x, y);\n\
             }\n",
        ),
        &JsString::from(
            "function f(a, b) {\n\
               if (a) return;\n\
               var [c, d] = b();\n\
               console.log(c, d);\n\
             }\n\
             function g(a, b) {\n\
               if (a) return;\n\
               var {x: c, y: d} = b();\n\
               console.log(c, d);\n\
             }\n",
        ),
    )
    .unwrap();
}
