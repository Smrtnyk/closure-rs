/*
 * Copyright 2018 The Closure Compiler Authors.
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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 256ac6a:
//   test/com/google/javascript/jscomp/InjectTranspilationRuntimeLibrariesTest.java.

//! Port of InjectTranspilationRuntimeLibrariesTest.java.
use closure_jscomp::{
    Compiler,
    compiler_options::{CompilerOptions, LanguageMode},
    compiler_pass::CompilerPass,
    inject_runtime_libraries::InjectRuntimeLibraries,
    inject_transpilation_runtime_libraries::InjectTranspilationRuntimeLibraries,
    js::runtime_js_lib_manager::RuntimeLibraryMode,
    source_file::SourceFile,
};
use closure_rhino::fast_hash::IndexSet;
use std::sync::Arc;

struct InjectTranspilationRuntimeLibrariesTest {
    compiler: Compiler,
    language_out: LanguageMode,
    instrument_async_context: bool,
    assume_for_of_iterator_close_is_not_needed: bool,
}

impl InjectTranspilationRuntimeLibrariesTest {
    // port: InjectTranspilationRuntimeLibrariesTest#setup
    fn setup() -> Self {
        Self {
            compiler: Compiler::new(),
            language_out: LanguageMode::ECMASCRIPT5,
            instrument_async_context: false,
            assume_for_of_iterator_close_is_not_needed: false,
        }
    }

    /// Parses the given code and runs the `InjectTranspilationRuntimeLibraries` pass over the
    /// resulting AST
    ///
    /// Returns the set of paths to all the injected libraries
    // port: InjectTranspilationRuntimeLibrariesTest#parseAndRunInjectionPass
    fn parse_and_run_injection_pass(&mut self, js: &str) -> IndexSet<String> {
        let mut options = CompilerOptions::new();
        options.set_language_out(self.language_out);
        options.set_instrument_async_context(self.instrument_async_context);
        options.set_assume_for_of_iterator_close_is_not_needed(
            self.assume_for_of_iterator_close_is_not_needed,
        );
        options.set_runtime_library_mode(RuntimeLibraryMode::RECORD_ONLY);

        let compiler = &mut self.compiler;
        compiler.init(
            &[Arc::new(SourceFile::from_code("externs", ""))],
            &[Arc::new(SourceFile::from_code("testcode", js))],
            options,
        );
        compiler.parse();
        let externs_root = compiler.get_externs_root().unwrap();
        let js_root = compiler.get_js_root().unwrap();
        InjectTranspilationRuntimeLibraries::new(compiler).process(compiler, externs_root, js_root);

        let runtime_libs = compiler.get_runtime_js_lib_manager();
        let injected = runtime_libs.lock().unwrap().get_injected_libraries();
        injected.into_iter().collect()
    }
}

/// Truth's `assertThat(set).containsExactly(...)` (order-insensitive).
fn assert_contains_exactly(actual: &IndexSet<String>, expected: &[&str]) {
    let expected: IndexSet<String> = expected.iter().map(|s| s.to_string()).collect();
    assert_eq!(
        actual.len(),
        expected.len(),
        "{actual:?} contains exactly {expected:?}"
    );
    assert!(
        expected.iter().all(|e| actual.contains(e)),
        "{actual:?} contains exactly {expected:?}"
    );
}

// port: InjectTranspilationRuntimeLibrariesTest#testEmptyInjected
#[test]
fn test_empty_injected() {
    let mut t = InjectTranspilationRuntimeLibrariesTest::setup();
    let injected = t.parse_and_run_injection_pass("");

    assert!(injected.is_empty(), "{injected:?} is empty");
}

// port: InjectTranspilationRuntimeLibrariesTest#testMakeIteratorAndAssignInjectedForObjectPatternRest
#[test]
fn test_make_iterator_and_assign_injected_for_object_pattern_rest() {
    let mut t = InjectTranspilationRuntimeLibrariesTest::setup();
    let injected = t.parse_and_run_injection_pass("const {a, ...rest} = something();");
    assert_contains_exactly(&injected, &["es6/util/makeiterator", "es6/util/assign"]);
}

// port: InjectTranspilationRuntimeLibrariesTest#testMakeIteratorAndAssignInjectedForObjectPatternRest_es6Out_doesNotInjectAssign
#[test]
fn test_make_iterator_and_assign_injected_for_object_pattern_rest_es6_out_does_not_inject_assign() {
    let mut t = InjectTranspilationRuntimeLibrariesTest::setup();
    t.language_out = LanguageMode::ECMASCRIPT_2015;
    let injected = t.parse_and_run_injection_pass("const {a, ...rest} = something();");
    assert_contains_exactly(&injected, &["es6/util/makeiterator"]);
}

// port: InjectTranspilationRuntimeLibrariesTest#testAssignInjectedForObjectSpread_es5Out
#[test]
fn test_assign_injected_for_object_spread_es5_out() {
    let mut t = InjectTranspilationRuntimeLibrariesTest::setup();
    let injected = t.parse_and_run_injection_pass("const obj = {a, ...rest};");
    assert_contains_exactly(&injected, &["es6/util/assign"]);
}

// port: InjectTranspilationRuntimeLibrariesTest#testAssignInjectedForObjectSpread_es6Out_doesNotInjectAssign
#[test]
fn test_assign_injected_for_object_spread_es6_out_does_not_inject_assign() {
    let mut t = InjectTranspilationRuntimeLibrariesTest::setup();
    t.language_out = LanguageMode::ECMASCRIPT_2015;
    let injected = t.parse_and_run_injection_pass("const obj = {a, ...rest};");
    assert!(injected.is_empty(), "{injected:?} is empty");
}

// port: InjectTranspilationRuntimeLibrariesTest#testForOf_injectsMakeIterator
#[test]
fn test_for_of_injects_make_iterator() {
    let mut t = InjectTranspilationRuntimeLibrariesTest::setup();
    let injected = t.parse_and_run_injection_pass("for (x of []) {}");

    assert_contains_exactly(
        &injected,
        &["es6/util/makeiterator", "es6/util/iteratorclose"],
    );
}

// port: InjectTranspilationRuntimeLibrariesTest#testForOf_assumeIteratorCloseIsNotNeeded_doesNotInjectIteratorClose
#[test]
fn test_for_of_assume_iterator_close_is_not_needed_does_not_inject_iterator_close() {
    let mut t = InjectTranspilationRuntimeLibrariesTest::setup();
    t.assume_for_of_iterator_close_is_not_needed = true;
    let injected = t.parse_and_run_injection_pass("for (x of []) {}");

    assert_contains_exactly(&injected, &["es6/util/makeiterator"]);
}

// port: InjectTranspilationRuntimeLibrariesTest#testArrayPattern_injectsMakeIterator
#[test]
fn test_array_pattern_injects_make_iterator() {
    let mut t = InjectTranspilationRuntimeLibrariesTest::setup();
    let injected = t.parse_and_run_injection_pass("var [a] = [];");

    assert_contains_exactly(&injected, &["es6/util/makeiterator"]);
}

// port: InjectTranspilationRuntimeLibrariesTest#testObjectPattern_injectsNothing
#[test]
fn test_object_pattern_injects_nothing() {
    let mut t = InjectTranspilationRuntimeLibrariesTest::setup();
    let injected = t.parse_and_run_injection_pass("var {a} = {};");

    assert!(injected.is_empty(), "{injected:?} is empty");
}

// port: InjectTranspilationRuntimeLibrariesTest#testArrayPatternRest_injectsArrayFromIterator
#[test]
fn test_array_pattern_rest_injects_array_from_iterator() {
    let mut t = InjectTranspilationRuntimeLibrariesTest::setup();
    let injected = t.parse_and_run_injection_pass("var [...a] = [];");

    assert_contains_exactly(
        &injected,
        &["es6/util/makeiterator", "es6/util/arrayfromiterator"],
    );
}

// port: InjectTranspilationRuntimeLibrariesTest#testInjectsExecuteAsyncFunctionSupport_es5Out_includesGeneratorEngine
#[test]
fn test_injects_execute_async_function_support_es5_out_includes_generator_engine() {
    let mut t = InjectTranspilationRuntimeLibrariesTest::setup();
    let injected = t.parse_and_run_injection_pass("async function foo() {}");

    assert_contains_exactly(
        &injected,
        &["es6/execute_async_generator", "es6/generator_engine"],
    );
}

// port: InjectTranspilationRuntimeLibrariesTest#testInjectsExecuteAsyncFunctionSupport_es6Out_doesNotIncludeGeneratorEngine
#[test]
fn test_injects_execute_async_function_support_es6_out_does_not_include_generator_engine() {
    let mut t = InjectTranspilationRuntimeLibrariesTest::setup();
    t.language_out = LanguageMode::ECMASCRIPT_2015;
    let injected = t.parse_and_run_injection_pass("async function foo() {}");

    assert_contains_exactly(&injected, &["es6/execute_async_generator"]);
}

// port: InjectTranspilationRuntimeLibrariesTest#testTaggedTemplateFirstArgCreaterInjected
#[test]
fn test_tagged_template_first_arg_creater_injected() {
    let mut t = InjectTranspilationRuntimeLibrariesTest::setup();
    let injected = t.parse_and_run_injection_pass("function tag(...a) {}; tag`hello`;");
    assert_contains_exactly(
        &injected,
        &[
            "es6/util/createtemplatetagfirstarg",
            "es6/util/restarguments",
        ],
    );
}

// port: InjectTranspilationRuntimeLibrariesTest#testClassInheritance_injectsInheritsAndConstruct
#[test]
fn test_class_inheritance_injects_inherits_and_construct() {
    let mut t = InjectTranspilationRuntimeLibrariesTest::setup();
    let injected = t.parse_and_run_injection_pass("class A {} class B extends A {}");
    assert_contains_exactly(
        &injected,
        &[
            "es6/util/inherits",
            "es6/util/construct",
            "es6/util/arrayfromiterable",
        ],
    );
}

// port: InjectTranspilationRuntimeLibrariesTest#testClass_noInheritances_doesNotInject
#[test]
fn test_class_no_inheritances_does_not_inject() {
    let mut t = InjectTranspilationRuntimeLibrariesTest::setup();
    let injected = t.parse_and_run_injection_pass("class A {}");
    assert!(injected.is_empty(), "{injected:?} is empty");
}

// port: InjectTranspilationRuntimeLibrariesTest#testPublicClassFields_protoFieldInjectsGlobal_ordinaryFieldDoesNot
#[test]
fn test_public_class_fields_proto_field_injects_global_ordinary_field_does_not() {
    let mut t = InjectTranspilationRuntimeLibrariesTest::setup();
    let injected_for_proto = t.parse_and_run_injection_pass("class A { __proto__ = 1; }");
    assert!(
        injected_for_proto.contains("util/global"),
        "{injected_for_proto:?} contains util/global"
    );

    let mut t = InjectTranspilationRuntimeLibrariesTest::setup();
    let injected_for_computed_proto =
        t.parse_and_run_injection_pass("class A { ['__proto__'] = 1; }");
    assert!(
        injected_for_computed_proto.contains("util/global"),
        "{injected_for_computed_proto:?} contains util/global"
    );

    let mut t = InjectTranspilationRuntimeLibrariesTest::setup();
    let injected_for_ordinary = t.parse_and_run_injection_pass("class A { x = 1; }");
    assert!(
        injected_for_ordinary.is_empty(),
        "{injected_for_ordinary:?} is empty"
    );
}

// port: InjectTranspilationRuntimeLibrariesTest#testComputedProperty_es5Out_injectsCreateDataProperty
#[test]
fn test_computed_property_es5_out_injects_create_data_property() {
    let mut t = InjectTranspilationRuntimeLibrariesTest::setup();
    let injected = t.parse_and_run_injection_pass("var obj = {[k]: 1};");
    assert_contains_exactly(&injected, &["es6/util/createdataproperty"]);

    let mut t = InjectTranspilationRuntimeLibrariesTest::setup();
    let injected_for_class_method = t.parse_and_run_injection_pass("class A { [k]() {} }");
    assert_contains_exactly(&injected_for_class_method, &["es6/util/createdataproperty"]);
}

// port: InjectTranspilationRuntimeLibrariesTest#testComputedProperty_es6Out_doesNotInjectCreateDataProperty
#[test]
fn test_computed_property_es6_out_does_not_inject_create_data_property() {
    let mut t = InjectTranspilationRuntimeLibrariesTest::setup();
    t.language_out = LanguageMode::ECMASCRIPT_2015;
    let injected = t.parse_and_run_injection_pass("var obj = {['__proto__']: 1, [k]: 2};");
    assert!(injected.is_empty(), "{injected:?} is empty");
}

// port: InjectTranspilationRuntimeLibrariesTest#testClassGetterSetter_es5Out_injectsCreateDataProperty
#[test]
fn test_class_getter_setter_es5_out_injects_create_data_property() {
    let expected = &["util/global", "es6/util/createdataproperty"];
    let mut t = InjectTranspilationRuntimeLibrariesTest::setup();
    let injected_for_getter =
        t.parse_and_run_injection_pass("class A { get __proto__() { return 1; } }");
    assert_contains_exactly(&injected_for_getter, expected);

    let mut t = InjectTranspilationRuntimeLibrariesTest::setup();
    let injected_for_setter = t.parse_and_run_injection_pass("class A { set x(v) {} }");
    assert_contains_exactly(&injected_for_setter, expected);

    let mut t = InjectTranspilationRuntimeLibrariesTest::setup();
    t.language_out = LanguageMode::ECMASCRIPT_2015;
    let injected_for_es6 =
        t.parse_and_run_injection_pass("class A { get __proto__() { return 1; } }");
    assert!(injected_for_es6.is_empty(), "{injected_for_es6:?} is empty");
}

// port: InjectTranspilationRuntimeLibrariesTest#testInjectRuntimeLibraries_forceInject
#[test]
fn test_inject_runtime_libraries_force_inject() {
    let mut compiler = Compiler::new();
    let mut options = CompilerOptions::new();
    options.set_language_out(LanguageMode::ECMASCRIPT5);
    options.set_runtime_library_mode(RuntimeLibraryMode::RECORD_ONLY);

    compiler.init(
        &[Arc::new(SourceFile::from_code("externs", ""))],
        &[Arc::new(SourceFile::from_code("testcode", ""))],
        options,
    );
    compiler.parse();

    let mut pass = InjectRuntimeLibraries::new(
        &mut compiler,
        ["es6/util/makeiterator".to_string()].into_iter().collect(),
    );
    let externs_root = compiler.get_externs_root().unwrap();
    let js_root = compiler.get_js_root().unwrap();
    pass.process(&mut compiler, externs_root, js_root);

    let injected = compiler
        .get_runtime_js_lib_manager()
        .lock()
        .unwrap()
        .get_injected_libraries();
    assert!(
        injected.iter().any(|l| l == "es6/util/makeiterator"),
        "{injected:?} contains es6/util/makeiterator"
    );
}
