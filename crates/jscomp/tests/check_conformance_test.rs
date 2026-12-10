/*
 * Copyright 2006 The Closure Compiler Authors.
 * Copyright 2014 The Closure Compiler Authors.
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
//   test/com/google/javascript/jscomp/CheckConformanceTest.java,
//   test/com/google/javascript/jscomp/CompilerTestCase.java.

//! The `CheckConformanceTest` methods that call `CheckConformance` directly instead of through the
//! recorded harness, plus tests for the v20261208 conformance changes (`LinkedHashMultimap`
//! deterministic rule ordering and `BanReadableStreamAsyncIteration`).

use closure_jscomp::{
    Compiler,
    check_conformance::{self, CheckConformance},
    compiler_options::{CompilerOptions, ConformanceReportingMode},
    conformance_config::{ConformanceConfig, Requirement},
    deps::module_loader::ResolutionMode,
    diagnostic_groups,
    protobuf::text_format,
    source_file::SourceFile,
};
use closure_rhino::{fast_hash::IndexMap, java_lang::pattern::Pattern};
use closure_testing::{
    compiler_test_case::{CompilerTestCase, CompilerTestCaseHooks, TestPart},
    replay::{
        registry::Registry,
        replay_dsl::{CompilerHandle, Ctx, DslValue},
        replay_values::object,
    },
    throwable::Throwable,
};
use std::{cell::RefCell, rc::Rc, sync::Arc};

// port: CompilerTestCase#createCompiler
fn create_compiler() -> Compiler {
    let mut compiler = Compiler::new();
    compiler.init_options(CompilerOptions::new());
    compiler
}

// port: CheckConformanceTest#testMergeRequirementsErrorMessage
#[test]
fn test_merge_requirements_error_message() {
    let mut compiler = create_compiler();
    let mut builder = ConformanceConfig::new_builder();
    let mut root = Requirement::new_builder();
    root.set_rule_id("a").set_error_message("Root message.");
    builder.add_requirement(root);
    let mut extending = Requirement::new_builder();
    extending
        .set_extends("a")
        .set_error_message("Project message.");
    builder.add_requirement(extending);
    let mut check_conformance = CheckConformance::new_empty(&mut compiler);
    let requirements = check_conformance.merge_requirements(
        &mut compiler,
        &[builder.build()],
        /* is_library_level_conformance_reporting_mode= */ false,
    );
    assert_eq!(requirements.len(), 1);
    assert_eq!(
        requirements[0].get_error_message(),
        "Root message. Project message."
    );
}

fn conformance_externs() -> String {
    let default = CompilerTestCase::default_externs()
        .unwrap()
        .to_string_lossy();
    format!(
        "{default}\n\
/** @constructor */ function Window() {{}};\n\
/** @type {{Window}} */ var window;\n\
/** @type {{Function}} */ Arguments.prototype.callee;\n\
/** @type {{Function}} */ Arguments.prototype.caller;\n\
/** @type {{Arguments}} */ var arguments;\n\
/** @constructor\n\
 * @param {{*=}} opt_message\n\
 * @param {{*=}} opt_file\n\
 * @param {{*=}} opt_line\n\
 * @return {{!Error}}\n\
 */\n\
function Error(opt_message, opt_file, opt_line) {{}};\n\
function alert(y) {{}};\n\
/** @constructor */ function ObjectWithNoProps() {{}};\n\
function eval() {{}}\n"
    )
}

fn readable_stream_externs() -> String {
    format!(
        "{}\n\
/** @type {{typeof Symbol}} */ Window.prototype.Symbol;\n\
/** @type {{!Window}} */ var self;\n\
/**\n\
 * @constructor\n\
 * @template VALUE\n\
 * @implements {{AsyncIterable<VALUE>}}\n\
 */\n\
function ReadableStream() {{}}\n\
/**\n\
 * @param {{{{preventCancel: (boolean|undefined)}}=}} options\n\
 * @return {{!AsyncIteratorIterable<VALUE>}}\n\
 */\n\
ReadableStream.prototype.values = function(options) {{}};\n\
/**\n\
 * @param {{{{preventCancel: (boolean|undefined)}}=}} options\n\
 * @return {{!AsyncIteratorIterable<VALUE>}}\n\
 */\n\
ReadableStream.prototype[Symbol.asyncIterator] = function(options) {{}};\n\
/** @return {{!Object}} */\n\
ReadableStream.prototype.getReader = function() {{}};\n",
        conformance_externs()
    )
}

const BAN_READABLE_STREAM_ASYNC_ITER_CONFIG: &str = r#"
requirement: {
  type: CUSTOM
  java_class: 'com.google.javascript.jscomp.ConformanceRules$BanReadableStreamAsyncIteration'
  value: 'polyfill.streams.async_iterator'
  error_message: 'Require ReadableStream async iterator polyfill'
}
"#;

struct CheckConformanceTest {
    ctx: Ctx,
    configuration: String,
    reporting_mode: ConformanceReportingMode,
    resolution_mode: Option<ResolutionMode>,
    browser_resolver_prefix_replacements: IndexMap<String, String>,
    conformance_remove_regex_from_path: Option<Pattern>,
}

impl CompilerTestCaseHooks for CheckConformanceTest {
    // port: CheckConformanceTest#getOptions
    fn get_options(
        &mut self,
        harness: &mut CompilerTestCase,
    ) -> Result<CompilerOptions, Throwable> {
        let mut options =
            harness.get_options_with_coding_convention(|| self.get_coding_convention())?;
        if let Some(mode) = self.resolution_mode {
            options.set_module_resolution_mode(mode);
        }
        if !self.browser_resolver_prefix_replacements.is_empty() {
            options.set_browser_resolver_prefix_replacements(
                self.browser_resolver_prefix_replacements.clone(),
            );
        }
        if let Some(ref pat) = self.conformance_remove_regex_from_path {
            options.set_conformance_remove_regex_from_path(Some(pat.clone()));
        }
        Ok(options)
    }

    // port: CheckConformanceTest#getProcessor
    fn get_processor(&mut self, compiler: CompilerHandle) -> Result<DslValue, Throwable> {
        let mut builder = ConformanceConfig::new_builder();
        text_format::merge(&self.configuration, &mut builder).unwrap();
        let config = builder.build();
        let pass = CheckConformance::new(
            &mut compiler.borrow_mut(),
            &[config],
            Some(self.reporting_mode),
        );
        Ok(DslValue::Pass(Rc::new(RefCell::new(Box::new(pass)))))
    }

    fn ctx(&mut self) -> &mut Ctx {
        &mut self.ctx
    }
}

impl CheckConformanceTest {
    // port: CheckConformanceTest#setUp
    fn set_up(configuration: &str) -> (CompilerTestCase, Self) {
        let mut harness = CompilerTestCase::new(conformance_externs());
        harness.set_up();
        harness.enable_type_check().unwrap();
        harness.enable_closure_pass().unwrap();
        harness.enable_closure_pass_for_expected().unwrap();
        harness.enable_rewrite_closure_code().unwrap();
        let missing_props: Vec<_> = diagnostic_groups::MISSING_PROPERTIES
            .get_types()
            .iter()
            .copied()
            .collect();
        harness.ignore_warnings(&missing_props).unwrap();
        let test = Self {
            ctx: Ctx::new(
                "CheckConformanceTest".into(),
                object([]),
                IndexMap::<_, _>::default(),
                Registry::from_tsv("descriptor\tlookup\tdeclaringClass\tsignature\twidened\n")
                    .unwrap(),
            ),
            configuration: configuration.to_string(),
            reporting_mode:
                ConformanceReportingMode::IGNORE_LIBRARY_LEVEL_BEHAVIOR_SPECIFIED_IN_CONFIG,
            resolution_mode: None,
            browser_resolver_prefix_replacements: IndexMap::<_, _>::default(),
            conformance_remove_regex_from_path: None,
        };
        (harness, test)
    }

    fn test_warning_files(
        &mut self,
        h: &mut CompilerTestCase,
        externs: &str,
        files: &[(&str, &str)],
        expected_msg: Option<&str>,
    ) {
        let src_files: Vec<Arc<SourceFile>> = files
            .iter()
            .map(|(name, code)| Arc::new(SourceFile::from_code(name, *code)))
            .collect();
        let mut warning = CompilerTestCase::warning(&check_conformance::CONFORMANCE_VIOLATION);
        if let Some(msg) = expected_msg {
            warning = warning.with_message(msg).unwrap();
        }
        h.test_warning_externs(
            self,
            CompilerTestCase::externs(externs),
            CompilerTestCase::srcs_files(src_files),
            warning,
        )
        .unwrap();
    }

    fn test_no_warning_files(
        &mut self,
        h: &mut CompilerTestCase,
        externs: &str,
        files: &[(&str, &str)],
    ) {
        let src_files: Vec<Arc<SourceFile>> = files
            .iter()
            .map(|(name, code)| Arc::new(SourceFile::from_code(name, *code)))
            .collect();
        h.test_no_warning_externs(
            self,
            CompilerTestCase::externs(externs),
            CompilerTestCase::srcs_files(src_files),
        )
        .unwrap();
    }
}

// port: CheckConformanceTest#testDeterministicViolationOrderAcrossMultipleRules
#[test]
fn test_deterministic_violation_order_across_multiple_rules() {
    let (mut h, mut t) = CheckConformanceTest::set_up(
        r#"
requirement: {
  type: BANNED_NAME
  value: 'eval'
  error_message: 'rule1'
}
requirement: {
  type: BANNED_NAME
  value: 'eval'
  error_message: 'rule2'
}
requirement: {
  type: BANNED_NAME
  value: 'eval'
  error_message: 'rule3'
}
requirement: {
  type: BANNED_NAME
  value: 'eval'
  error_message: 'rule4'
}
"#,
    );

    for _ in 0..10 {
        h.test(
            &mut t,
            vec![
                TestPart::Sources(CompilerTestCase::srcs("eval()")),
                TestPart::Expected(CompilerTestCase::expected("eval()")),
                TestPart::Diagnostic(
                    CompilerTestCase::warning(&check_conformance::CONFORMANCE_VIOLATION)
                        .with_message("Violation: rule4")
                        .unwrap(),
                ),
                TestPart::Diagnostic(
                    CompilerTestCase::warning(&check_conformance::CONFORMANCE_VIOLATION)
                        .with_message("Violation: rule3")
                        .unwrap(),
                ),
                TestPart::Diagnostic(
                    CompilerTestCase::warning(&check_conformance::CONFORMANCE_VIOLATION)
                        .with_message("Violation: rule2")
                        .unwrap(),
                ),
                TestPart::Diagnostic(
                    CompilerTestCase::warning(&check_conformance::CONFORMANCE_VIOLATION)
                        .with_message("Violation: rule1")
                        .unwrap(),
                ),
            ],
        )
        .unwrap();
    }
}

// port: CheckConformanceTest#testDeterministicViolationOrderAcrossDistinctPreconditions
#[test]
fn test_deterministic_violation_order_across_distinct_preconditions() {
    let (mut h, mut t) = CheckConformanceTest::set_up(
        r#"
requirement: {
  type: BANNED_PROPERTY
  value: 'Arguments.prototype.callee'
  error_message: 'prop1'
}
requirement: {
  type: BANNED_PROPERTY_CALL
  value: 'Arguments.prototype.callee'
  error_message: 'call1'
}
requirement: {
  type: BANNED_PROPERTY_READ
  value: 'Arguments.prototype.callee'
  error_message: 'read1'
}
requirement: {
  type: BANNED_PROPERTY
  value: 'Arguments.prototype.callee'
  error_message: 'prop2'
}
requirement: {
  type: BANNED_PROPERTY_CALL
  value: 'Arguments.prototype.callee'
  error_message: 'call2'
}
"#,
    );

    let code = "function f() { arguments.callee(); }";
    h.test(
        &mut t,
        vec![
            TestPart::Sources(CompilerTestCase::srcs(code)),
            TestPart::Expected(CompilerTestCase::expected(code)),
            TestPart::Diagnostic(
                CompilerTestCase::warning(&check_conformance::CONFORMANCE_VIOLATION)
                    .with_message("Violation: read1")
                    .unwrap(),
            ),
            TestPart::Diagnostic(
                CompilerTestCase::warning(&check_conformance::CONFORMANCE_VIOLATION)
                    .with_message("Violation: call2")
                    .unwrap(),
            ),
            TestPart::Diagnostic(
                CompilerTestCase::warning(&check_conformance::CONFORMANCE_VIOLATION)
                    .with_message("Violation: call1")
                    .unwrap(),
            ),
            TestPart::Diagnostic(
                CompilerTestCase::warning(&check_conformance::CONFORMANCE_VIOLATION)
                    .with_message("Violation: prop2")
                    .unwrap(),
            ),
            TestPart::Diagnostic(
                CompilerTestCase::warning(&check_conformance::CONFORMANCE_VIOLATION)
                    .with_message("Violation: prop1")
                    .unwrap(),
            ),
        ],
    )
    .unwrap();

    t.configuration = r#"
requirement: {
  type: BANNED_PROPERTY_READ
  value: 'Arguments.prototype.callee'
  error_message: 'read1'
}
requirement: {
  type: BANNED_PROPERTY_CALL
  value: 'Arguments.prototype.callee'
  error_message: 'call1'
}
requirement: {
  type: BANNED_PROPERTY
  value: 'Arguments.prototype.callee'
  error_message: 'prop1'
}
"#
    .to_string();

    h.test(
        &mut t,
        vec![
            TestPart::Sources(CompilerTestCase::srcs(code)),
            TestPart::Expected(CompilerTestCase::expected(code)),
            TestPart::Diagnostic(
                CompilerTestCase::warning(&check_conformance::CONFORMANCE_VIOLATION)
                    .with_message("Violation: prop1")
                    .unwrap(),
            ),
            TestPart::Diagnostic(
                CompilerTestCase::warning(&check_conformance::CONFORMANCE_VIOLATION)
                    .with_message("Violation: call1")
                    .unwrap(),
            ),
            TestPart::Diagnostic(
                CompilerTestCase::warning(&check_conformance::CONFORMANCE_VIOLATION)
                    .with_message("Violation: read1")
                    .unwrap(),
            ),
        ],
    )
    .unwrap();
}

// port: CheckConformanceTest#testBanReadableStreamAsyncIteration_forAwaitOf
#[test]
fn test_ban_readable_stream_async_iteration_for_await_of() {
    let externs = readable_stream_externs();
    let (mut h, mut t) = CheckConformanceTest::set_up(BAN_READABLE_STREAM_ASYNC_ITER_CONFIG);

    t.test_warning_files(
        &mut h,
        &externs,
        &[(
            "testcode",
            r#"
/** @param {!ReadableStream<string>} stream */
async function f(stream) {
  for await (const chunk of stream) {}
}
"#,
        )],
        Some("Violation: Require ReadableStream async iterator polyfill"),
    );

    t.test_warning_files(
        &mut h,
        &externs,
        &[(
            "testcode",
            r#"
/**
 * @param {?ReadableStream<string>} stream
 * @suppress {checkTypes}
 */
async function f(stream) {
  for await (const chunk of stream) {}
}
"#,
        )],
        None,
    );

    t.test_warning_files(
        &mut h,
        &externs,
        &[(
            "testcode",
            r#"
/** @extends {ReadableStream<string>} */
class CustomStream extends ReadableStream {}
/** @param {!CustomStream} stream */
async function f(stream) {
  for await (const chunk of stream) {}
}
"#,
        )],
        None,
    );

    t.test_warning_files(
        &mut h,
        &externs,
        &[(
            "testcode",
            r#"
/**
 * @template T
 * @extends {ReadableStream<T>}
 */
class GenericStream extends ReadableStream {}
/** @param {!GenericStream<number>} stream */
async function f(stream) {
  for await (const chunk of stream) {}
}
"#,
        )],
        None,
    );

    t.test_warning_files(
        &mut h,
        &externs,
        &[(
            "testcode",
            r#"
/** @param {!ReadableStream<string>|!AsyncIterable<string>} input */
async function f(input) {
  for await (const chunk of input) {}
}
"#,
        )],
        None,
    );

    t.test_warning_files(
        &mut h,
        &externs,
        &[(
            "testcode",
            r#"
/** @param {!ReadableStream<string>} stream */
async function f(stream) {
  for await (const chunk of stream.values()) {}
}
"#,
        )],
        None,
    );

    let bounded_generics: Vec<_> = diagnostic_groups::BOUNDED_GENERICS
        .get_types()
        .iter()
        .copied()
        .collect();
    h.ignore_warnings(&bounded_generics).unwrap();
    t.test_warning_files(
        &mut h,
        &externs,
        &[(
            "testcode",
            r#"
/**
 * @template {!ReadableStream<*>} T
 * @param {T} stream
 */
async function f(stream) {
  for await (const chunk of stream) {}
}
"#,
        )],
        None,
    );

    t.test_no_warning_files(
        &mut h,
        &externs,
        &[(
            "testcode",
            r#"
/**
 * @param {!AsyncIterable<string>} iter
 * @param {!Array<string>} arr
 * @param {?} unk
 */
async function f(iter, arr, unk) {
  for await (const a of iter) {}
  for await (const b of arr) {}
  for await (const c of unk) {}
}
/**
 * @param {*} all
 * @suppress {checkTypes}
 */
async function g(all) {
  for await (const d of all) {}
}
/**
 * @template T
 * @param {T} val
 * @suppress {checkTypes}
 */
async function h(val) {
  for await (const e of val) {}
}
"#,
        )],
    );
}

// port: CheckConformanceTest#testBanReadableStreamAsyncIteration_valuesAndSymbolAsyncIterator
#[test]
fn test_ban_readable_stream_async_iteration_values_and_symbol_async_iterator() {
    let externs = readable_stream_externs();
    let (mut h, mut t) = CheckConformanceTest::set_up(BAN_READABLE_STREAM_ASYNC_ITER_CONFIG);

    for code in [
        "/** @param {!ReadableStream<string>} stream */\nfunction f(stream) { return stream.values(); }",
        "/** @param {!ReadableStream<string>} stream */\nfunction f(stream) { return stream['values'](); }",
        "/** @param {?ReadableStream<string>} stream */\nfunction f(stream) { return stream?.values({preventCancel: true}); }",
        "/** @param {?ReadableStream<string>} stream */\nfunction f(stream) { return stream?.values?.(); }",
        "/** @param {!ReadableStream<string>} stream */\nfunction f(stream) { return stream[Symbol.asyncIterator](); }",
        "/** @param {!ReadableStream<string>} stream */\nfunction f(stream) { return stream[globalThis.Symbol.asyncIterator](); }",
        "/** @param {!ReadableStream<string>} stream */\nfunction f(stream) { return stream[window.Symbol.asyncIterator](); }",
        "/** @param {!ReadableStream<string>} stream */\nfunction f(stream) { return stream[self.Symbol.asyncIterator](); }",
        "/** @param {?ReadableStream<string>} stream */\nfunction f(stream) { return stream?.[Symbol.asyncIterator](); }",
        "/** @param {?ReadableStream<string>} stream */\nfunction f(stream) { return stream?.[Symbol.asyncIterator]?.(); }",
        "/** @param {!ReadableStream<string>} stream */\nfunction f(stream) { return ReadableStream.prototype.values.call(stream); }",
        "/** @param {!ReadableStream<string>} stream */\nfunction f(stream) { return ReadableStream.prototype[Symbol.asyncIterator].apply(stream, []); }",
        "/** @param {!ReadableStream<string>} stream */\nfunction f(stream) { return ReadableStream.prototype.values.bind(stream); }",
        "/** @param {!ReadableStream<string>} stream */\nfunction f(stream) { return stream.values?.call(stream); }",
    ] {
        t.test_warning_files(&mut h, &externs, &[("testcode", code)], None);
    }

    t.test_no_warning_files(
        &mut h,
        &externs,
        &[(
            "testcode",
            r#"
/** @param {!ReadableStream<string>} stream */
function f(stream) {
  const hasValues = typeof stream.values === 'function';
  const hasProtoValues = typeof ReadableStream.prototype.values === 'function';
  const hasProtoIter =
      typeof ReadableStream.prototype[Symbol.asyncIterator] === 'function';
  if (stream.values && stream[Symbol.asyncIterator]) {
    return hasValues && hasProtoValues && hasProtoIter;
  }
  const n = null;
  n?.values();
  const u = undefined;
  u?.values();
  return false;
}
"#,
        )],
    );

    t.test_no_warning_files(
        &mut h,
        &externs,
        &[(
            "testcode",
            "/** @param {!Array<string>} arr */\nfunction f(arr) { return arr.values(); }",
        )],
    );

    t.test_no_warning_files(
        &mut h,
        &externs,
        &[(
            "testcode",
            r#"
/**
 * @param {!ReadableStream<string>} stream
 * @param {string} key
 */
function f(stream, key) {
  stream.getReader();
  stream[key]();
  stream.values.toString();
}
"#,
        )],
    );
}

// port: CheckConformanceTest#testBanReadableStreamAsyncIteration_googRequireDirectAndTransitive
#[test]
fn test_ban_readable_stream_async_iteration_goog_require_direct_and_transitive() {
    let externs = readable_stream_externs();
    let (mut h, mut t) = CheckConformanceTest::set_up(BAN_READABLE_STREAM_ASYNC_ITER_CONFIG);
    let polyfill = (
        "polyfill.js",
        "goog.module('polyfill.streams.async_iterator');",
    );

    t.test_no_warning_files(
        &mut h,
        &externs,
        &[
            polyfill,
            (
                "consumer.js",
                r#"
goog.module('app.consumer');
goog.require('polyfill.streams.async_iterator');
/** @param {!ReadableStream<string>} stream */
async function f(stream) {
  for await (const chunk of stream) {}
  stream.values();
  stream[Symbol.asyncIterator]();
}
"#,
            ),
        ],
    );

    t.test_no_warning_files(
        &mut h,
        &externs,
        &[
            polyfill,
            (
                "middle.js",
                r#"
goog.module('app.middle');
goog.require('polyfill.streams.async_iterator');
exports.ok = true;
"#,
            ),
            (
                "consumer.js",
                r#"
goog.module('app.consumer');
goog.require('app.middle');
/** @param {!ReadableStream<string>} stream */
async function f(stream) {
  for await (const chunk of stream) {}
}
"#,
            ),
        ],
    );

    t.test_no_warning_files(
        &mut h,
        &externs,
        &[
            polyfill,
            (
                "middle.js",
                r#"
goog.provide('app.middle');
goog.require('polyfill.streams.async_iterator');
"#,
            ),
            (
                "consumer.js",
                r#"
goog.provide('app.consumer');
goog.require('app.middle');
/** @param {!ReadableStream<string>} stream */
app.consumer.f = async function(stream) {
  for await (const chunk of stream) {}
};
"#,
            ),
        ],
    );

    t.test_no_warning_files(
        &mut h,
        &externs,
        &[
            (
                "polyfill.js",
                "goog.declareModuleId('polyfill.streams.async_iterator');\nexport {};",
            ),
            (
                "consumer.js",
                r#"
goog.module('app.consumer');
goog.require('polyfill.streams.async_iterator');
/** @param {!ReadableStream<string>} stream */
async function f(stream) {
  for await (const chunk of stream) {}
}
"#,
            ),
        ],
    );

    t.test_warning_files(
        &mut h,
        &externs,
        &[
            polyfill,
            (
                "consumer.js",
                r#"
goog.module('app.consumer');
goog.requireType('polyfill.streams.async_iterator');
/** @param {!ReadableStream<string>} stream */
async function f(stream) {
  for await (const chunk of stream) {}
}
"#,
            ),
        ],
        None,
    );

    t.test_warning_files(
        &mut h,
        &externs,
        &[
            polyfill,
            (
                "consumer.js",
                r#"
goog.module('app.consumer');
goog.forwardDeclare('polyfill.streams.async_iterator');
/** @param {!ReadableStream<string>} stream */
async function f(stream) {
  for await (const chunk of stream) {}
}
"#,
            ),
        ],
        None,
    );

    t.test_warning_files(
        &mut h,
        &externs,
        &[
            polyfill,
            (
                "consumer.js",
                r#"
goog.module('app.consumer');
async function load() {
  const mod = await goog.requireDynamic('polyfill.streams.async_iterator');
  return mod;
}
/** @param {!ReadableStream<string>} stream */
async function f(stream) {
  for await (const chunk of stream) {}
}
"#,
            ),
        ],
        None,
    );

    t.test_warning_files(
        &mut h,
        &externs,
        &[
            polyfill,
            (
                "other.js",
                r#"
goog.module('app.other');
goog.require('polyfill.streams.async_iterator');
"#,
            ),
            (
                "consumer.js",
                r#"
goog.module('app.consumer');
/** @param {!ReadableStream<string>} stream */
async function f(stream) {
  for await (const chunk of stream) {}
}
"#,
            ),
        ],
        None,
    );
}

// port: CheckConformanceTest#testBanReadableStreamAsyncIteration_es6ImportsAndResolutionModes
#[test]
fn test_ban_readable_stream_async_iteration_es6_imports_and_resolution_modes() {
    let externs = readable_stream_externs();
    let (mut h, mut t) = CheckConformanceTest::set_up(
        r#"
requirement: {
  type: CUSTOM
  java_class: 'com.google.javascript.jscomp.ConformanceRules$BanReadableStreamAsyncIteration'
  value: 'polyfill/streams/async_iterator.js'
  value: 'polyfill.streams.async_iterator'
  error_message: 'Require ReadableStream async iterator polyfill'
}
"#,
    );

    t.test_no_warning_files(
        &mut h,
        &externs,
        &[
            ("polyfill/streams/async_iterator.js", "export {};"),
            (
                "app/middle.js",
                "import '../polyfill/streams/async_iterator.js';",
            ),
            (
                "app/consumer.js",
                r#"
import './middle.js';
/** @param {!ReadableStream<string>} stream */
async function f(stream) {
  for await (const chunk of stream) {}
}
"#,
            ),
        ],
    );

    t.test_no_warning_files(
        &mut h,
        &externs,
        &[
            ("polyfill/streams/async_iterator.js", "export {};"),
            (
                "app/middle.js",
                "import '/polyfill/streams/async_iterator.js';",
            ),
            (
                "app/consumer.js",
                r#"
import '/app/middle.js';
/** @param {!ReadableStream<string>} stream */
async function f(stream) {
  for await (const chunk of stream) {}
}
"#,
            ),
        ],
    );

    t.test_no_warning_files(
        &mut h,
        &externs,
        &[
            (
                "polyfill.js",
                "goog.module('polyfill.streams.async_iterator');",
            ),
            (
                "app/consumer.js",
                r#"
import 'goog:polyfill.streams.async_iterator';
/** @param {!ReadableStream<string>} stream */
async function f(stream) {
  for await (const chunk of stream) {}
}
"#,
            ),
        ],
    );

    t.resolution_mode = Some(ResolutionMode::BROWSER_WITH_TRANSFORMED_PREFIXES);
    t.browser_resolver_prefix_replacements
        .insert("root/".to_string(), "/".to_string());
    t.test_no_warning_files(
        &mut h,
        &externs,
        &[
            ("polyfill/streams/async_iterator.js", "export {};"),
            (
                "app/middle.js",
                "import 'root/polyfill/streams/async_iterator.js';",
            ),
            (
                "app/consumer.js",
                r#"
import 'root/app/middle.js';
/** @param {!ReadableStream<string>} stream */
async function f(stream) {
  for await (const chunk of stream) {}
}
"#,
            ),
        ],
    );
}

// port: CheckConformanceTest#testBanReadableStreamAsyncIteration_pathNormalizationAndConfigOptions
#[test]
fn test_ban_readable_stream_async_iteration_path_normalization_and_config_options() {
    let externs = readable_stream_externs();
    let (mut h, mut t) = CheckConformanceTest::set_up(
        r#"
requirement: {
  type: CUSTOM
  java_class: 'com.google.javascript.jscomp.ConformanceRules$BanReadableStreamAsyncIteration'
  value: 'polyfill/streams/async_iterator.js'
  error_message: 'Require ReadableStream async iterator polyfill'
}
"#,
    );

    t.conformance_remove_regex_from_path = Some(Pattern::compile("^out/bin/"));
    t.test_no_warning_files(
        &mut h,
        &externs,
        &[
            ("out/bin/polyfill/streams/async_iterator.js", "export {};"),
            (
                "app/consumer.js",
                r#"
import '../out/bin/polyfill/streams/async_iterator.js';
/** @param {!ReadableStream<string>} stream */
async function f(stream) {
  for await (const chunk of stream) {}
}
"#,
            ),
        ],
    );

    t.conformance_remove_regex_from_path = None;
    t.test_no_warning_files(
        &mut h,
        &externs,
        &[
            (
                "polyfill/streams/async_iterator.js.i.js",
                "goog.module('polyfill.streams.async_iterator');",
            ),
            (
                "app/consumer.js",
                r#"
goog.module('app.consumer');
goog.require('polyfill.streams.async_iterator');
/** @param {!ReadableStream<string>} stream */
async function f(stream) {
  for await (const chunk of stream) {}
}
"#,
            ),
        ],
    );

    t.configuration = r#"
requirement: {
  type: CUSTOM
  java_class: 'com.google.javascript.jscomp.ConformanceRules$BanReadableStreamAsyncIteration'
  value: 'polyfill.streams.async_iterator'
  only_apply_to: 'checked/'
  allowlist: 'checked/allowed.js'
  error_message: 'Require ReadableStream async iterator polyfill'
}
"#
    .to_string();
    t.test_no_warning_files(
        &mut h,
        &externs,
        &[
            (
                "unchecked/file.js",
                r#"
/** @param {!ReadableStream<string>} stream */
async function f(stream) {
  for await (const chunk of stream) {}
}
"#,
            ),
            (
                "checked/allowed.js",
                r#"
/** @param {!ReadableStream<string>} stream */
async function g(stream) {
  for await (const chunk of stream) {}
}
"#,
            ),
        ],
    );
    t.test_warning_files(
        &mut h,
        &externs,
        &[(
            "checked/blocked.js",
            r#"
/** @param {!ReadableStream<string>} stream */
async function f(stream) {
  for await (const chunk of stream) {}
}
"#,
        )],
        None,
    );

    let base_externs = conformance_externs();
    t.configuration = BAN_READABLE_STREAM_ASYNC_ITER_CONFIG.to_string();
    t.test_no_warning_files(
        &mut h,
        &base_externs,
        &[(
            "testcode",
            r#"
/** @param {!Array<string>} arr */
async function f(arr) {
  for await (const x of arr) {}
  arr.values();
}
"#,
        )],
    );
}

// port: CheckConformanceTest#testBanReadableStreamAsyncIteration_emptyValueBansUnconditionally
#[test]
fn test_ban_readable_stream_async_iteration_empty_value_bans_unconditionally() {
    let externs = readable_stream_externs();
    let (mut h, mut t) = CheckConformanceTest::set_up(
        r#"
requirement: {
  type: CUSTOM
  java_class: 'com.google.javascript.jscomp.ConformanceRules$BanReadableStreamAsyncIteration'
  error_message: 'ReadableStream async iteration banned'
}
"#,
    );
    t.test_warning_files(
        &mut h,
        &externs,
        &[(
            "testcode",
            r#"
/** @param {!ReadableStream<string>} stream */
async function f(stream) {
  for await (const chunk of stream) {}
}
"#,
        )],
        Some("Violation: ReadableStream async iteration banned"),
    );
}
