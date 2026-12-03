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

//! Port of AdvancedOptimizationsIntegrationTest tests that assert on the Java exception chain of a
//! failed compile. Their records replay from corpus/unit/records (alpha_integration_records.rs),
//! which compares the top-level exception; this port checks the cause chain on the Rust compiler.
use closure_jscomp::{
    compilation_level::CompilationLevel,
    compiler_options::{CompilerOptions, DevMode, LanguageMode},
    google_coding_convention::GoogleCodingConvention,
};
use closure_rhino::js_string::JsString;
use closure_testing::{
    harness_passes as passes,
    integration::integration_test_case::IntegrationTestCase,
    replay::{native_unported, replay_dsl::DslValue},
    unit_test_utils::externs_builder_call,
};
use std::{
    panic::{AssertUnwindSafe, PanicHookInfo},
    sync::{Arc, Mutex},
};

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

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
        .unwrap_or_default()
}

/// The tests of this file replace the process-wide panic hook while they compile.
static HOOK_LOCK: Mutex<()> = Mutex::new(());

/// Rust-only: `assertThrows(RuntimeException.class, () -> compile(options, js))`. A panic carries
/// no cause, so the panic hook records every panic message raised during the compile (the inner
/// panics are Java's causes); returns the message of the panic that ends the compile and the
/// recorded messages.
fn compile_throws(
    t: &mut IntegrationTestCase,
    options: CompilerOptions,
    js: &str,
) -> (String, Vec<String>) {
    let _guard = HOOK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // The harness's own panic hook is installed once per process; install it before wrapping it.
    native_unported::capture(|| ()).unwrap();
    let previous: Arc<dyn Fn(&PanicHookInfo<'_>) + Send + Sync> =
        Arc::from(std::panic::take_hook());
    let messages = Arc::new(Mutex::new(Vec::<String>::new()));
    {
        let recorded = messages.clone();
        let previous = previous.clone();
        std::panic::set_hook(Box::new(move |info| {
            recorded.lock().unwrap().push(panic_message(info.payload()));
            previous(info);
        }));
    }
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
        t.compile(options, &[JsString::from(js)])
    }));
    std::panic::set_hook(Box::new(move |info| previous(info)));
    let message = match result {
        Ok(Ok(_)) => panic!("expected a RuntimeException"),
        Ok(Err(e)) => e.to_string(),
        Err(payload) => panic_message(&*payload),
    };
    let messages = messages.lock().unwrap().clone();
    (message, messages)
}

fn assert_normalize_cause(message: &str, causes: &[String]) {
    assert!(
        message.contains("Validity check failed for peepholeOptimizations"),
        "{message}"
    );
    // Java: hasCauseThat().hasCauseThat().hasCauseThat().hasMessageThat().contains(...). The cause
    // chain is the panics recorded before the one that ends the compile, innermost first:
    // [Normalize's IllegalStateException, the internal error that wraps it, "Validity checks failed
    // for pass: ...", "Validity check failed for ..."].
    assert!(causes.len() >= 4, "{causes:?}");
    assert_eq!(causes[causes.len() - 1], message, "{causes:?}");
    assert!(
        causes[causes.len() - 4]
            .contains("Normalize constraints violated:\nVar destructuring declaration rewritten"),
        "{causes:?}"
    );
}

// port: AdvancedOptimizationsIntegrationTest#testDestructuringAfterEarlyReturn_es2020_knownBug
#[test]
fn test_destructuring_after_early_return_es2020_known_bug() {
    let mut t = set_up();
    let mut options = create_compiler_options();
    CompilationLevel::ADVANCED_OPTIMIZATIONS.set_options_for_compilation_level(&mut options);
    options.set_language_out(LanguageMode::ECMASCRIPT_2020);
    add_console_externs(&mut t);

    // TODO(b/589806379): MinimizeExitPoints rewrites destructuring `let`/`const` declarations after
    // an early return to unnormalized `var` destructuring, failing ValidityCheck under EVERY_PASS.
    let (message, causes) = compile_throws(
        &mut t,
        options,
        "function f(skip, fn) {\n  if (skip) return;\n  const [a, b] = fn();\n  console.log(a, b);\n}\n\
         function g(skip, fn) {\n  if (skip) return;\n  let {x, y} = fn();\n  console.log(x, y);\n}\n\
         window['f'] = f;\nwindow['g'] = g;\n",
    );
    assert_normalize_cause(&message, &causes);
}

// port: AdvancedOptimizationsIntegrationTest#testDestructuringAfterEarlyReturn_simpleOptimizations_es2020_knownBug
#[test]
fn test_destructuring_after_early_return_simple_optimizations_es2020_known_bug() {
    let mut t = set_up();
    let mut options = create_compiler_options();
    CompilationLevel::SIMPLE_OPTIMIZATIONS.set_options_for_compilation_level(&mut options);
    options.set_language_out(LanguageMode::ECMASCRIPT_2020);
    add_console_externs(&mut t);

    // TODO(b/589806379): MinimizeExitPoints rewrites destructuring `let`/`const` declarations after
    // an early return to unnormalized `var` destructuring, failing ValidityCheck under EVERY_PASS.
    let (message, causes) = compile_throws(
        &mut t,
        options,
        "function f(skip, fn) {\n  if (skip) return;\n  const [a, b] = fn();\n  console.log(a, b);\n}\n\
         function g(skip, fn) {\n  if (skip) return;\n  let {x, y} = fn();\n  console.log(x, y);\n}\n",
    );
    assert_normalize_cause(&message, &causes);
}
