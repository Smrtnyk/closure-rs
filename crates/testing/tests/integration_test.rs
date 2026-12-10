/*
 * Copyright 2009 The Closure Compiler Authors.
 * Copyright 2012 The Closure Compiler Authors.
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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit ab8910a:
//   test/com/google/javascript/jscomp/integration/IntegrationTest.java,
//   test/com/google/javascript/jscomp/integration/IntegrationTestCase.java.

//! Port of IntegrationTest tests that assert after the hooked `compile` on the compiler itself.
//! Their records replay from corpus/unit/records (alpha_integration_records.rs); this port runs the
//! same assertions directly on the Rust compiler.
use closure_jscomp::{
    compilation_level::CompilationLevel,
    compiler_options::{CompilerOptions, DevMode, IncrementalCheckMode, LanguageMode},
    google_coding_convention::GoogleCodingConvention,
    source_file::SourceFile,
};
use closure_rhino::js_string::JsString;
use closure_testing::{
    harness_passes as passes,
    integration::integration_test_case::{
        IntegrationTestCase, check_unexpected_errors_or_warnings,
    },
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

/// Creates a CompilerOptions object with google coding conventions.
// port: IntegrationTest#createCompilerOptions
fn create_compiler_options() -> CompilerOptions {
    let mut options = CompilerOptions::new();
    options.set_language_out(LanguageMode::ECMASCRIPT3);
    options.set_dev_mode(DevMode::EVERY_PASS);
    options.set_coding_convention(Arc::new(GoogleCodingConvention::new()));
    options.set_rename_prefix_namespace_assume_cross_chunk_names(true);
    options.set_assume_getters_are_pure(false);
    options.set_pretty_print(true);
    options
}

// port: IntegrationTest#testGenerateIjsWithHoistedExternsInChunks
#[test]
fn test_generate_ijs_with_hoisted_externs_in_chunks() {
    let mut t = set_up();
    let mut options = create_compiler_options();
    options.set_incremental_checks(IncrementalCheckMode::GENERATE_IJS);

    let compiler = t
        .compile(
            options,
            &[
                JsString::from("/** @externs */ /** @constructor */ function MyExternType() {}"),
                JsString::from("/** @type {!MyExternType} */ var x = new MyExternType();"),
            ],
        )
        .unwrap();
    {
        let compiler = compiler.borrow();
        check_unexpected_errors_or_warnings(&compiler.get_errors(), &compiler.get_warnings(), 0)
            .unwrap();
    }

    let chunks = compiler.borrow().get_chunks().unwrap();
    assert_eq!(
        compiler
            .borrow_mut()
            .to_source_for_chunk(&chunks[0])
            .to_string(),
        "/** @fileoverview @typeSummary */\n\
         /** @externs */ \n\
         /** @constructor */ \n\
         function MyExternType() {\n\
         }\n\
         ;"
    );
    assert_eq!(
        compiler
            .borrow_mut()
            .to_source_for_chunk(&chunks[1])
            .to_string(),
        "/** @fileoverview @typeSummary */\n\
         /** @type {!MyExternType} */ \n\
         var x;\n"
    );
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
        .unwrap_or_default()
}

/// The tests below replace the process-wide panic hook while they compile.
static HOOK_LOCK: Mutex<()> = Mutex::new(());

fn array_extra_externs(extra: &str) -> Vec<Arc<SourceFile>> {
    let builder = passes::test_externs_builder().unwrap();
    let builder = externs_builder_call(&builder, "addArray", vec![]).unwrap();
    let builder = externs_builder_call(
        &builder,
        "addExtra",
        vec![DslValue::String(JsString::from(extra))],
    )
    .unwrap();
    let code = match externs_builder_call(&builder, "build", vec![]).unwrap() {
        DslValue::String(s) => s,
        _ => panic!("TestExternsBuilder.build must return a String"),
    };
    vec![Arc::new(SourceFile::from_code("testExterns.js", code))]
}

// port: IntegrationTest#assertInlineConstLoopThrows
fn assert_inline_const_loop_throws(
    t: &mut IntegrationTestCase,
    options: CompilerOptions,
    input: &str,
) {
    let _guard = HOOK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
        t.compile(options, &[JsString::from(input)])
    }));
    std::panic::set_hook(Box::new(move |info| previous(info)));
    let message = match result {
        Ok(Ok(_)) => panic!("expected a RuntimeException"),
        Ok(Err(e)) => e.to_string(),
        Err(payload) => panic_message(&*payload),
    };
    let causes = messages.lock().unwrap().clone();
    assert!(
        message.contains("Validity check failed for inlineFunctions"),
        "{message}"
    );
    assert!(
        causes
            .iter()
            .any(|m| m.contains("Should be const but not marked as const.")),
        "{causes:?}"
    );
}

// port: IntegrationTest#testInlineFunctionWithConstInLoop_advancedEs2020
#[test]
fn test_inline_function_with_const_in_loop_advanced_es2020() {
    let mut t = set_up();
    let mut options = create_compiler_options();
    CompilationLevel::ADVANCED_OPTIMIZATIONS.set_options_for_compilation_level(&mut options);
    options.set_language_out(LanguageMode::ECMASCRIPT_2020);
    t.externs =
        array_extra_externs("var window; /** @return {number} */ function readEntry(m, k) {}");

    assert_inline_const_loop_throws(
        &mut t,
        options,
        "function lookup(m, k) {\n\
           const v = readEntry(m, k);\n\
           if (v) return v;\n\
           return 0;\n\
         }\n\
         function sumFirst(m, keys) {\n\
           for (let i = 0; i < keys.length; i++) {\n\
             const r = lookup(m, keys[i]);\n\
             if (r) return r;\n\
           }\n\
           return 0;\n\
         }\n\
         window['sumFirst'] = sumFirst;\n",
    );
}

// port: IntegrationTest#testInlineFunctionWithConstInLoop_simpleEs2020
#[test]
fn test_inline_function_with_const_in_loop_simple_es2020() {
    let mut t = set_up();
    let mut options = create_compiler_options();
    CompilationLevel::SIMPLE_OPTIMIZATIONS.set_options_for_compilation_level(&mut options);
    options.set_language_out(LanguageMode::ECMASCRIPT_2020);
    t.externs =
        array_extra_externs("var window; /** @return {number} */ function readEntry(m, k) {}");

    assert_inline_const_loop_throws(
        &mut t,
        options,
        "function sumFirst(m, keys) {\n\
           function lookup(a, k) {\n\
             const v = readEntry(a, k);\n\
             if (v) return v;\n\
             return 0;\n\
           }\n\
           for (let i = 0; i < keys.length; i++) {\n\
             const r = lookup(m, keys[i]);\n\
             if (r) return r;\n\
           }\n\
           return 0;\n\
         }\n\
         window['sumFirst'] = sumFirst;\n",
    );
}

// port: IntegrationTest#testInlineFunctionWithConstDestructuringInLoop_advancedEs2020
#[test]
fn test_inline_function_with_const_destructuring_in_loop_advanced_es2020() {
    let mut t = set_up();
    let mut options = create_compiler_options();
    CompilationLevel::ADVANCED_OPTIMIZATIONS.set_options_for_compilation_level(&mut options);
    options.set_language_out(LanguageMode::ECMASCRIPT_2020);
    t.externs = array_extra_externs("var window; function getPair(x) {}");

    assert_inline_const_loop_throws(
        &mut t,
        options,
        "function readPair(x) {\n\
           const {a, b} = getPair(x);\n\
           if (a) return a + b;\n\
           return 0;\n\
         }\n\
         function run(xs) {\n\
           let total = 0;\n\
           for (let i = 0; i < xs.length; i++) {\n\
             total += readPair(xs[i]);\n\
           }\n\
           return total;\n\
         }\n\
         window['run'] = run;\n",
    );
}
