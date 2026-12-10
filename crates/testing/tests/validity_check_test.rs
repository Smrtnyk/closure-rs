/*
 * Copyright 2006 The Closure Compiler Authors.
 * Copyright 2009 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/CompilerPass.java,
//   test/com/google/javascript/jscomp/ValidityCheckTest.java.

//! Port of ValidityCheckTest (a CompilerTestCase) on the Rust CompilerTestCase port.
//!
//! Java's `otherPass` field holds an anonymous CompilerPass per test; here each test passes its
//! `otherPass` to set_up. The anonymous passes call `getLastCompiler()`, which is the compiler the
//! processor runs on, so they use the compiler handed to `process`. Java's `try { test(..);
//! fail(); } catch (IllegalStateException | RuntimeException e)` becomes a check that the run
//! fails (an exception Throwable or a panic) with a message containing the expected text.
mod var_checks_support;

use closure_jscomp::{
    abstract_compiler::{AbstractCompiler, LifeCycleStage},
    compiler_pass::CompilerPass,
    diagnostic_type::DiagnosticType,
    js_error::JSError,
    node_util::NodeUtil,
    validity_check::ValidityCheck,
};
use closure_parsing::parser::feature_set::{Feature, FeatureSet};
use closure_rhino::{
    ir::IR,
    node::{NodeId, Prop},
    token::Token,
};
use closure_testing::{compiler_test_case::CompilerTestCase, throwable::Throwable};
use std::panic::{AssertUnwindSafe, catch_unwind};
use var_checks_support::Hooks;

type OtherPass = fn(&mut AbstractCompiler, NodeId, NodeId);

/// ValidityCheckTest#getProcessor's anonymous CompilerPass.
struct Processor {
    other_pass: OtherPass,
    check_type_information: bool,
}

impl CompilerPass for Processor {
    // port: ValidityCheckTest#getProcessor (the anonymous CompilerPass#process)
    fn process(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, root: NodeId) {
        (self.other_pass)(compiler, externs, root);
        ValidityCheck::new_with_type_information(compiler, self.check_type_information)
            .process(compiler, externs, root);
    }
}

// port: ValidityCheckTest#setUp (with #getProcessor; otherPass is the test's assignment)
fn set_up(other_pass: OtherPass) -> (CompilerTestCase, Hooks) {
    set_up_with_type_information(other_pass, false)
}

fn set_up_with_type_information(
    other_pass: OtherPass,
    check_type_information: bool,
) -> (CompilerTestCase, Hooks) {
    let mut harness = CompilerTestCase::new("");
    harness.set_up();
    harness.disable_ast_validation().unwrap();
    // port: ValidityCheckTest#getProcessor
    let hooks = Hooks::new("ValidityCheckTest", move |_| {
        Box::new(Processor {
            other_pass,
            check_type_information,
        })
    });
    (harness, hooks)
}

/// The message of the exception a `test(..)` call ended with (a Throwable it returned, or the
/// panic it raised); fails like `assertWithMessage(..).fail()` when it completed normally.
fn exception_message(
    expected_exception: &str,
    run: impl FnOnce() -> Result<(), Throwable>,
) -> String {
    match catch_unwind(AssertUnwindSafe(run)) {
        Ok(Ok(())) => panic!("Expected {expected_exception}"),
        Ok(Err(Throwable::Exception { message, .. })) => message.unwrap_or_default(),
        Ok(Err(other)) => panic!("Expected {expected_exception}, got {other}"),
        Err(payload) => payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_default(),
    }
}

#[test]
fn test_unnormalize_node_types() {
    // port: ValidityCheckTest#testUnnormalizeNodeTypes (the anonymous otherPass)
    fn other_pass(compiler: &mut AbstractCompiler, _externs: NodeId, root: NodeId) {
        let script = root.get_first_child(compiler).unwrap();
        let true_node = compiler.new_node(Token::TRUE);
        let empty = compiler.new_node(Token::EMPTY);
        let if_node = compiler.new_node_with_children2(Token::IF, true_node, empty);
        if_node.srcref_tree(compiler, script);
        root.get_first_child(compiler)
            .unwrap()
            .add_child_to_back(compiler, if_node);
        compiler.report_change_to_enclosing_scope(script);
    }
    let (mut t, mut h) = set_up(other_pass);
    let message = exception_message("IllegalStateException", || {
        t.test_strings(&mut h, "var x = 3;", "var x=3;0;0")
    });
    assert!(
        message.contains("Expected BLOCK but was EMPTY"),
        "{message}"
    );
}

#[test]
fn test_unnormalized() {
    // port: ValidityCheckTest#testUnnormalized (the anonymous otherPass)
    fn other_pass(compiler: &mut AbstractCompiler, _externs: NodeId, _root: NodeId) {
        compiler.set_life_cycle_stage(LifeCycleStage::NORMALIZED);
    }
    let (mut t, mut h) = set_up(other_pass);
    let message = exception_message("RuntimeException", || {
        t.test_same_string(&mut h, "while(1){}")
    });
    assert!(
        message.contains("Normalize constraints violated:\nWHILE node"),
        "{message}"
    );
}

#[test]
fn test_constant_annotation_mismatch() {
    // port: ValidityCheckTest#testConstantAnnotationMismatch (the anonymous otherPass)
    fn other_pass(compiler: &mut AbstractCompiler, _externs: NodeId, root: NodeId) {
        let script = root.get_first_child(compiler).unwrap();
        let name = compiler.new_string_with_token(Token::NAME, "x");
        name.put_boolean_prop(compiler, Prop::IS_CONSTANT_NAME, true);
        let expr_result = compiler.new_node_with_child(Token::EXPR_RESULT, name);
        let expr_result = expr_result.srcref_tree(compiler, script);
        script.add_child_to_back(compiler, expr_result);
        compiler.report_change_to_enclosing_scope(script);
        compiler.set_life_cycle_stage(LifeCycleStage::NORMALIZED);
    }
    let (mut t, mut h) = set_up(other_pass);
    let message = exception_message("RuntimeException", || {
        t.test_strings(&mut h, "var x;", "var x; x;")
    });
    assert!(
        message.contains("The name x is not consistently annotated as constant."),
        "{message}"
    );
}

// port: ValidityCheckTest#testSourceInfoCheck
#[test]
fn test_source_info_check() {
    use closure_jscomp::{Compiler, source_info_check::SourceInfoCheck};
    let mut compiler = Compiler::new();
    let script = compiler.parse_test_code("var x = 3;");
    let foo = compiler.new_string("foo");
    let n = compiler.new_node_with_child(Token::EXPR_RESULT, foo); // Child missing source info
    let var = script.get_first_child(&compiler).unwrap();
    n.srcref(&mut compiler, var);
    script.add_child_to_back(&mut compiler, n);

    let mut check = SourceInfoCheck::new(&compiler);
    let root = compiler.new_node_with_child(Token::ROOT, script);
    // Java passes null externs; SourceInfoCheck does not read them.
    check.process(&mut compiler, root, root);

    let errors = compiler.get_errors();
    assert_eq!(errors.len(), 1);
    assert!(
        errors[0]
            .get_description()
            .contains("No source location information associated with"),
        "{}",
        errors[0].get_description()
    );
}

// port: ValidityCheckTest#testErrorPass
#[test]
fn test_error_pass() {
    use closure_jscomp::{Compiler, diagnostic_type::DiagnosticType, error_pass::ErrorPass};
    static TEST_ERROR: DiagnosticType =
        DiagnosticType::error("TEST_ERROR", "Test error description");
    let mut compiler = Compiler::new();
    let mut pass = ErrorPass::new(&compiler, &TEST_ERROR);
    let script = compiler.parse_test_code("var x = 1;");
    // Java passes null externs; ErrorPass does not read them.
    pass.process(&mut compiler, script, script);
    let errors = compiler.get_errors();
    assert_eq!(errors.len(), 1);
    assert!(std::ptr::eq(errors[0].get_type(), &TEST_ERROR));
}

// port: ValidityCheckTest#testMissingColorFailsWhenOptimizationColorsActive
#[test]
fn test_missing_color_fails_when_optimization_colors_active() {
    fn other_pass(compiler: &mut AbstractCompiler, _externs: NodeId, root: NodeId) {
        let script = root.get_first_child(compiler).unwrap();
        let num = IR::number(compiler, 42.0);
        let untyped_expr = IR::expr_result(compiler, num).srcref_tree(compiler, script);
        script.add_child_to_back(compiler, untyped_expr);
        compiler.report_change_to_enclosing_scope(script);
    }
    let (mut t, mut h) = set_up_with_type_information(other_pass, true);
    t.enable_type_check().unwrap();
    t.replace_types_with_colors().unwrap();
    let message = exception_message("IllegalStateException", || {
        t.test_same_string(&mut h, "var x = 1;")
    });
    assert!(message.contains("Color information missing"), "{message}");
}

// port: ValidityCheckTest#testMissingJSTypeFailsBeforeColors
#[test]
fn test_missing_js_type_fails_before_colors() {
    fn other_pass(compiler: &mut AbstractCompiler, _externs: NodeId, root: NodeId) {
        let script = root.get_first_child(compiler).unwrap();
        let num = IR::number(compiler, 42.0);
        let untyped_expr = IR::expr_result(compiler, num).srcref_tree(compiler, script);
        script.add_child_to_back(compiler, untyped_expr);
        compiler.report_change_to_enclosing_scope(script);
    }
    let (mut t, mut h) = set_up_with_type_information(other_pass, true);
    t.enable_type_check().unwrap();
    let message = exception_message("IllegalStateException", || {
        t.test_same_string(&mut h, "var x = 1;")
    });
    assert!(message.contains("Type information missing"), "{message}");
}

// port: ValidityCheckTest#testUnallowableScriptFeatureFails
#[test]
fn test_unallowable_script_feature_fails() {
    fn other_pass(compiler: &mut AbstractCompiler, _externs: NodeId, root: NodeId) {
        let script = root.get_first_child(compiler).unwrap();
        NodeUtil::add_feature_to_script(compiler, script, Feature::LET_DECLARATIONS);
        compiler.set_allowable_features(FeatureSet::ES5);
    }
    let (mut t, mut h) = set_up(other_pass);
    let message = exception_message("IllegalStateException", || {
        t.test_same_string(&mut h, "var x = 1;")
    });
    assert!(
        message.contains("SCRIPT node contains these unallowable features"),
        "{message}"
    );
}

// port: ValidityCheckTest#testMissingScriptFeatureForAstNodeFails
#[test]
fn test_missing_script_feature_for_ast_node_fails() {
    fn other_pass(compiler: &mut AbstractCompiler, _externs: NodeId, root: NodeId) {
        let script = root.get_first_child(compiler).unwrap();
        let name = IR::name(compiler, "y");
        let num = IR::number(compiler, 2.0);
        let let_decl = IR::let_with_value(compiler, name, num).srcref_tree(compiler, script);
        script.add_child_to_back(compiler, let_decl);
        compiler.report_change_to_enclosing_scope(script);
    }
    let (mut t, mut h) = set_up(other_pass);
    let message = exception_message("IllegalStateException", || {
        t.test_same_string(&mut h, "var x = 1;")
    });
    assert!(
        message.contains("SCRIPT node should be marked as containing feature let declaration"),
        "{message}"
    );
}

// port: ValidityCheckTest#testPostTranspilationSkipsScriptFeatureValidation
#[test]
fn test_post_transpilation_skips_script_feature_validation() {
    fn other_pass(compiler: &mut AbstractCompiler, _externs: NodeId, root: NodeId) {
        compiler.mark_transpilation_finished();
        let script = root.get_first_child(compiler).unwrap();
        let name = IR::name(compiler, "y");
        let num = IR::number(compiler, 2.0);
        let let_decl = IR::let_with_value(compiler, name, num).srcref_tree(compiler, script);
        script.add_child_to_back(compiler, let_decl);
        compiler.report_change_to_enclosing_scope(script);
    }
    let (mut t, mut h) = set_up(other_pass);
    t.test_strings(&mut h, "var x = 1;", "var x = 1; let y = 2;")
        .unwrap();
}

// port: ValidityCheckTest#testPostTranspilationStillChecksCompilerAllowableFeatures
#[test]
fn test_post_transpilation_still_checks_compiler_allowable_features() {
    fn other_pass(compiler: &mut AbstractCompiler, _externs: NodeId, root: NodeId) {
        compiler.set_allowable_features(FeatureSet::ES5);
        compiler.mark_transpilation_finished();
        let script = root.get_first_child(compiler).unwrap();
        let name = IR::name(compiler, "y");
        let num = IR::number(compiler, 2.0);
        let let_decl = IR::let_with_value(compiler, name, num).srcref_tree(compiler, script);
        script.add_child_to_back(compiler, let_decl);
        compiler.report_change_to_enclosing_scope(script);
    }
    let (mut t, mut h) = set_up(other_pass);
    let message = exception_message("IllegalStateException", || {
        t.test_same_string(&mut h, "var x = 1;")
    });
    assert!(
        message.contains("AST should not contain let declaration"),
        "{message}"
    );
}

// port: ValidityCheckTest#testHaltingErrorSkipsTypeAndFeatureValidation
#[test]
fn test_halting_error_skips_type_and_feature_validation() {
    static HALTING_ERROR: DiagnosticType =
        DiagnosticType::error("JSC_TEST_HALTING", "Halting test error");
    fn other_pass(compiler: &mut AbstractCompiler, _externs: NodeId, root: NodeId) {
        let script = root.get_first_child(compiler).unwrap();
        let num = IR::number(compiler, 42.0);
        let expr = IR::expr_result(compiler, num).srcref_tree(compiler, script);
        script.add_child_to_back(compiler, expr);
        NodeUtil::add_feature_to_script(compiler, script, Feature::LET_DECLARATIONS);
        compiler.set_allowable_features(FeatureSet::ES5);
        let err = JSError::make(compiler, script, &HALTING_ERROR, &[]);
        compiler.report(err);
        compiler.report_change_to_enclosing_scope(script);
    }
    let (mut t, mut h) = set_up_with_type_information(other_pass, true);
    t.enable_type_check().unwrap();
    t.replace_types_with_colors().unwrap();
    t.test_error(&mut h, "var x = 1;", &HALTING_ERROR).unwrap();
}

// port: ValidityCheckTest#testSkipNonTranspilationPassesAllowsUndeclaredJscompInVarCheck
#[test]
fn test_skip_non_transpilation_passes_allows_undeclared_jscomp_in_var_check() {
    fn other_pass(compiler: &mut AbstractCompiler, _externs: NodeId, _root: NodeId) {
        compiler
            .get_options_mut()
            .set_skip_non_transpilation_passes(true);
        compiler.set_life_cycle_stage(LifeCycleStage::NORMALIZED);
    }
    let (mut t, mut h) = set_up(other_pass);
    t.test_same_string(&mut h, "$jscomp;").unwrap();

    let message = exception_message("RuntimeException", || {
        t.test_same_string(&mut h, "undeclaredVar;")
    });
    assert!(
        message.contains("Unexpected variable undeclaredVar"),
        "{message}"
    );
}

// port: ValidityCheckTest#testSkipNonTranspilationPassesAllowsMixedJscompConstness
#[test]
fn test_skip_non_transpilation_passes_allows_mixed_jscomp_constness() {
    fn other_pass(compiler: &mut AbstractCompiler, _externs: NodeId, root: NodeId) {
        compiler
            .get_options_mut()
            .set_skip_non_transpilation_passes(true);
        let script = root.get_first_child(compiler).unwrap();
        let const_jscomp = IR::name(compiler, "$jscomp");
        const_jscomp.put_boolean_prop(compiler, Prop::IS_CONSTANT_NAME, true);
        let expr_result = IR::expr_result(compiler, const_jscomp).srcref_tree(compiler, script);
        script.add_child_to_back(compiler, expr_result);
        compiler.report_change_to_enclosing_scope(script);
        compiler.set_life_cycle_stage(LifeCycleStage::NORMALIZED);
    }
    let (mut t, mut h) = set_up(other_pass);
    t.test_strings(&mut h, "$jscomp;", "$jscomp; $jscomp;")
        .unwrap();
}
