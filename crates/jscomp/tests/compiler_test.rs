/*
 * Copyright 2010 The Closure Compiler Authors.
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
//   test/com/google/javascript/jscomp/CompilerTest.java.

use closure_jscomp::compiler_options::CompilerOptions;
// port: CompilerTest#testDeadPropertyAssignmentElimination_defaultsToOffIfPolymerEnabled
#[test]
fn test_dead_property_assignment_elimination_defaults_to_off_if_polymer_enabled() {
    let mut options = CompilerOptions::new();
    options.set_dead_assignment_elimination(true);
    assert!(options.should_run_dead_assignment_elimination());
    assert!(options.should_run_dead_property_assignment_elimination());
    options.set_polymer_version(Some(1));
    assert!(options.should_run_dead_assignment_elimination());
    assert!(!options.should_run_dead_property_assignment_elimination());
}
// port: CompilerTest#testDeadPropertyAssignmentElimination_canBeExplicitlyDisabled
#[test]
fn test_dead_property_assignment_elimination_can_be_explicitly_disabled() {
    let mut options = CompilerOptions::new();
    options.set_dead_assignment_elimination(true);
    assert!(options.should_run_dead_assignment_elimination());
    options.set_dead_property_assignment_elimination(false);
    assert!(!options.should_run_dead_property_assignment_elimination());
}

// port: CompilerTest#testScriptJsDocTagsClearedOnSyntheticScriptsAndBeforeChecksCustomPass
#[test]
fn test_script_jsdoc_tags_cleared_on_synthetic_scripts_and_before_checks_custom_pass() {
    use closure_jscomp::Compiler;
    use closure_jscomp::abstract_compiler::AbstractCompiler;
    use closure_jscomp::compiler_pass::CompilerPass;
    use closure_jscomp::custom_pass_execution_time::CustomPassExecutionTime;
    use closure_jscomp::source_file::SourceFile;
    use closure_rhino::jsdoc_info::{JSDocInfo, SeenTags};
    use closure_rhino::node::NodeId;
    use std::sync::{Arc, Mutex};

    let mut options = CompilerOptions::new();
    options.set_check_types(false);
    let mut compiler = Compiler::new();
    compiler.init(
        &[Arc::new(SourceFile::from_code("ext.js", "var ext;"))],
        &[Arc::new(SourceFile::from_code("in1.js", "var x = 1;"))],
        options,
    );
    compiler.parse();

    let first_source = compiler
        .get_js_root()
        .unwrap()
        .get_first_child(&compiler)
        .unwrap();
    assert_eq!(
        first_source.get_script_jsdoc_tags(&compiler),
        Some(SeenTags::EMPTY)
    );

    let synth_ext_input = compiler.get_synthesized_externs_input().clone();
    let synth_ext_root = synth_ext_input.get_ast_root(&mut compiler);
    assert_eq!(synth_ext_root.get_script_jsdoc_tags(&compiler), None);

    let synth_ts_input = compiler.get_synthesized_type_summary_input().clone();
    let synth_ts_root = synth_ts_input.get_ast_root(&mut compiler);
    assert_eq!(synth_ts_root.get_script_jsdoc_tags(&compiler), None);

    compiler.initialize_synthetic_code_input();
    let synthetic_script = compiler
        .get_js_root()
        .unwrap()
        .get_first_child(&compiler)
        .unwrap();
    assert_eq!(synthetic_script.get_script_jsdoc_tags(&compiler), None);

    // Merging non-empty synthetic code invalidates the destination script's SeenTags.
    let syn = compiler.parse_synthetic_code("syn.js", "var syn = 1;");
    let syn_child = syn.remove_first_child(&mut compiler).unwrap();
    synthetic_script.add_child_to_back(&mut compiler, syn_child);
    compiler.merge_synthetic_code_input();
    assert_eq!(first_source.get_script_jsdoc_tags(&compiler), None);

    // A BEFORE_CHECKS custom pass invalidates SeenTags on both externs and source scripts.
    struct AddNgInjectPass;
    impl CompilerPass for AddNgInjectPass {
        fn process(&mut self, compiler: &mut AbstractCompiler, _externs: NodeId, root: NodeId) {
            let fn_node = root.get_first_first_child(compiler).unwrap();
            let mut doc = JSDocInfo::builder();
            doc.record_ng_inject(true);
            fn_node.set_jsdoc_info(compiler, doc.build());
        }
    }

    let mut custom_compiler = Compiler::new();
    let mut custom_options = CompilerOptions::new();
    custom_options.set_check_types(false);
    custom_options.set_angular_pass(true);
    custom_options.add_custom_pass(
        CustomPassExecutionTime::BEFORE_CHECKS,
        Arc::new(Mutex::new(AddNgInjectPass)),
    );
    custom_compiler.init(
        &[Arc::new(SourceFile::from_code("ext.js", "var ext;"))],
        &[Arc::new(SourceFile::from_code(
            "in1.js",
            "function Ctrl(a) {}",
        ))],
        custom_options,
    );
    custom_compiler.parse();
    assert_eq!(
        custom_compiler
            .get_externs_root()
            .unwrap()
            .get_first_child(&custom_compiler)
            .unwrap()
            .get_script_jsdoc_tags(&custom_compiler),
        Some(SeenTags::EMPTY)
    );
    assert_eq!(
        custom_compiler
            .get_js_root()
            .unwrap()
            .get_first_child(&custom_compiler)
            .unwrap()
            .get_script_jsdoc_tags(&custom_compiler),
        Some(SeenTags::EMPTY)
    );

    custom_compiler.check();
    assert_eq!(
        custom_compiler
            .get_externs_root()
            .unwrap()
            .get_first_child(&custom_compiler)
            .unwrap()
            .get_script_jsdoc_tags(&custom_compiler),
        None
    );
    assert_eq!(
        custom_compiler
            .get_js_root()
            .unwrap()
            .get_first_child(&custom_compiler)
            .unwrap()
            .get_script_jsdoc_tags(&custom_compiler),
        None
    );
    assert!(
        custom_compiler
            .to_source()
            .to_string_lossy()
            .contains("$inject")
    );
}
