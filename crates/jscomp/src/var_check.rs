/*
 * Copyright 2004 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/VarCheck.java.

//! Port of `VarCheck.java`.

use crate::abstract_compiler::AbstractCompiler;
use crate::abstract_scope::ImplicitVar;
use crate::check_level::CheckLevel;
use crate::closure_coding_convention::matches_qualified_name_pattern;
use crate::compiler_input::CompilerInput;
use crate::compiler_pass::CompilerPass;
use crate::diagnostic_type::DiagnosticType;
use crate::js_chunk::JSChunk;
use crate::js_chunk_graph::JSChunkGraph;
use crate::js_error::JSError;
use crate::node_traversal::{Callback, NodeTraversal, ScopedCallback};
use crate::node_util::NodeUtil;
use crate::parallel_parse::{
    parallel_thread_count, parallel_thread_count_for_long_pass, root_source_chars,
    run_scoped_indexed,
};
use crate::scope::ScopeId;
use crate::source_file::bundled_externs::ScriptNames;
use crate::source_file::bundled_script::BundledScript;
use crate::syntactic_scope_creator::{RedeclarationHandler, SyntacticScopeCreator};
use crate::type_validator::TypeValidator;
use closure_rhino::check_state;
use closure_rhino::fast_hash::{IndexSet, LookupMap, LookupSet};
use closure_rhino::ir::IR;
use closure_rhino::js_string::JsString;
use closure_rhino::node::SnapshotUse;
use closure_rhino::node::{Ast, NodeId, Prop};
use closure_rhino::static_source_file::SourceKind;
use closure_rhino::token::Token;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

#[derive(Clone, Copy, PartialEq, Eq)]
enum VarCheckParallelMode {
    Off,
    On,
    Verify,
}

/// Rust-only (performance divergence): `CLOSURE_RS_VARCHECK_PARALLEL=off` uses serial
/// `NodeTraversal` + `SyntacticScopeCreator`; `=verify` runs both the `&Ast` scope-free worker
/// path and serial `NodeTraversal` and asserts identical diagnostics and synthesized externs.
static VARCHECK_PARALLEL_MODE: LazyLock<VarCheckParallelMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_VARCHECK_PARALLEL").as_deref() {
            Ok("off") => VarCheckParallelMode::Off,
            Ok("verify") => VarCheckParallelMode::Verify,
            _ => VarCheckParallelMode::On,
        },
    );

// port: VarCheck#UNDEFINED_VAR_ERROR
pub static UNDEFINED_VAR_ERROR: DiagnosticType =
    DiagnosticType::error("JSC_UNDEFINED_VARIABLE", "variable {0} is undeclared");

// port: VarCheck#VIOLATED_CHUNK_DEP_ERROR
pub static VIOLATED_CHUNK_DEP_ERROR: DiagnosticType = DiagnosticType::error(
    "JSC_VIOLATED_CHUNK_DEPENDENCY",
    "chunk {0} cannot reference {2}, defined in chunk {1}, since {1} loads after {0}",
);

// port: VarCheck#MISSING_CHUNK_DEP_ERROR
pub static MISSING_CHUNK_DEP_ERROR: DiagnosticType = DiagnosticType::warning(
    "JSC_MISSING_CHUNK_DEPENDENCY",
    "missing chunk dependency; chunk {0} should depend on chunk {1} because it references {2}",
);

// port: VarCheck#STRICT_CHUNK_DEP_ERROR
pub static STRICT_CHUNK_DEP_ERROR: DiagnosticType = DiagnosticType::disabled(
    "JSC_STRICT_CHUNK_DEPENDENCY",
    "cannot reference {2} because of a missing chunk dependency\ndefined in chunk {1}, referenced from chunk {0}",
);

// port: VarCheck#NAME_REFERENCE_IN_EXTERNS_ERROR
pub static NAME_REFERENCE_IN_EXTERNS_ERROR: DiagnosticType = DiagnosticType::warning(
    "JSC_NAME_REFERENCE_IN_EXTERNS",
    "accessing name {0} in externs has no effect. Perhaps you forgot to add a var keyword?",
);

// port: VarCheck#UNDEFINED_EXTERN_VAR_ERROR
pub static UNDEFINED_EXTERN_VAR_ERROR: DiagnosticType = DiagnosticType::warning(
    "JSC_UNDEFINED_EXTERN_VAR_ERROR",
    "name {0} is not defined in the externs.",
);

// port: VarCheck#VAR_MULTIPLY_DECLARED_ERROR
pub static VAR_MULTIPLY_DECLARED_ERROR: DiagnosticType = DiagnosticType::error(
    "JSC_VAR_MULTIPLY_DECLARED_ERROR",
    "Variable {0} declared more than once. First occurrence: {1}",
);

// port: VarCheck#BLOCK_SCOPED_DECL_MULTIPLY_DECLARED_ERROR
pub static BLOCK_SCOPED_DECL_MULTIPLY_DECLARED_ERROR: DiagnosticType = DiagnosticType::error(
    "JSC_BLOCK_SCOPED_DECL_MULTIPLY_DECLARED_ERROR",
    "Block-scoped variable {0} declared more than once. First occurrence: {1}",
);

// port: VarCheck#VAR_ARGUMENTS_SHADOWED_ERROR
pub static VAR_ARGUMENTS_SHADOWED_ERROR: DiagnosticType = DiagnosticType::error(
    "JSC_VAR_ARGUMENTS_SHADOWED_ERROR",
    "Shadowing \"arguments\" is not allowed",
);

// The arguments variable is special, in that it's declared in every local
// scope, but not explicitly declared.
// port: VarCheck#ARGUMENTS
const ARGUMENTS: &str = "arguments";
// The IRFactory parse step adds references to this special name for @closureUnaware support, but
// it's not actually defined anywhere - just a compiler internal implementation detail.
// port: VarCheck#JSCOMP_CLOSURE_UNAWARE_CODE_SHADOW_HOST_NAME
const JSCOMP_CLOSURE_UNAWARE_CODE_SHADOW_HOST_NAME: &str = "$jscomp_wrap_closure_unaware_code";

/// List of symbols that must always be externed even if they are not referenced anywhere (yet).
/// These are used by runtime libraries that might not be present when the first VarCheck runs.
// port: VarCheck#REQUIRED_SYMBOLS
pub static REQUIRED_SYMBOLS: [&str; 37] = [
    // go/keep-sorted start
    "AggregateError",
    "Array",
    "Error",
    "EvalError",
    "Float32Array",
    "Function",
    "Infinity",
    "Iterator",
    "JSCOMPILER_PRESERVE", // added by CheckSideEffects
    "JSCompiler_renameProperty",
    "Map",
    "Math",
    "NaN",
    "Number",
    "Object",
    "Promise",
    "RangeError",
    "ReferenceError",
    "Reflect",
    "RegExp",
    "Set",
    "String",
    "SuppressedError",
    "Symbol",
    "SyntaxError",
    "TypeError",
    "URIError",
    "Uint8Array",
    "WeakMap",
    "global",
    "globalThis",
    "isNaN",
    "parseFloat",
    "parseInt",
    "self",
    "undefined",
    "window",
    // go/keep-sorted end
];

/// Checks that all variables are declared, that file-private variables are accessed only in the
/// file that declares them, and that any var references that cross chunk boundaries respect
/// declared chunk dependencies.
pub struct VarCheck {
    // Vars that were referenced in the externs without being declared in externs, even if they
    // were defined in code. These will be declared at the end of this pass.
    undefined_names_from_externs: IndexSet<JsString>,

    // Whether this is the post-processing validity check.
    validity_check: bool,

    // Whether extern checks emit error.
    strict_extern_check: bool,

    dup_handler: Option<RedeclarationCheckHandler>,

    /// Rust-only (performance divergence): suppresses `REQUIRED_SYMBOLS` insertion when
    /// traversing `externs` separately before parallel `root` checking.
    skip_required_symbols_on_exit: bool,

    /// Rust-only (`CLOSURE_RS_VARCHECK_PARALLEL=verify`): logs serial `check_name` events on
    /// `root` to assert exact parity with the parallel `&Ast` worker path.
    verify_events: Option<Vec<VarCheckEvent>>,
}

impl VarCheck {
    // port: VarCheck#VarCheck(AbstractCompiler)
    pub fn new(compiler: &AbstractCompiler) -> Self {
        Self::new_with_validity_check(compiler, false)
    }

    // port: VarCheck#VarCheck(AbstractCompiler, boolean)
    pub fn new_with_validity_check(compiler: &AbstractCompiler, validity_check: bool) -> Self {
        let strict_extern_check = compiler.get_error_level(&JSError::make_with_source_location(
            "",
            0,
            0,
            &UNDEFINED_EXTERN_VAR_ERROR,
            &[],
        )) == CheckLevel::ERROR;
        Self {
            undefined_names_from_externs: IndexSet::<_>::default(),
            validity_check,
            strict_extern_check,
            dup_handler: None,
            skip_required_symbols_on_exit: false,
            verify_events: None,
        }
    }

    /// Creates the scope creator used by this pass. If not in validity check mode, use a
    /// `RedeclarationCheckHandler` to check var redeclarations.
    // port: VarCheck#createScopeCreator
    fn create_scope_creator(&mut self) -> SyntacticScopeCreator<'static> {
        if self.validity_check {
            SyntacticScopeCreator::new()
        } else {
            let dup_handler = RedeclarationCheckHandler::new();
            self.dup_handler = Some(dup_handler.clone());
            SyntacticScopeCreator::new_with_redeclaration_handler(Box::new(dup_handler))
        }
    }

    /// Validates that a NAME node does not refer to an undefined name.
    // port: VarCheck#checkName
    fn check_name(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, parent: Option<NodeId>) {
        // Rust-only: the name is read in place (performance divergence).
        // Only a function can have an empty name.
        if n.get_string_ref(t).is_empty() {
            // Name is optional for function expressions
            // x = function() {...}
            // Arrow functions are also expressions and cannot have a name
            // x = () => {...}
            // Member functions have an empty NAME node string, because the actual name is stored
            // on the MEMBER_FUNCTION_DEF object that contains the FUNCTION.
            // class C { foo() {...} }
            // x = { foo() {...} }
            let parent = parent.unwrap();
            check_state!(
                NodeUtil::is_function_expression(t, parent)
                    || NodeUtil::is_method_declaration(t, parent)
            );
            return;
        }

        // In `#x in obj`, IRFactory represents `#x` as a NAME node and validates at parse time
        // that it is inside a class and declared by an enclosing class. SyntacticScopeCreator only
        // tracks variables, not class members, so skip `Scope` lookup and extern synthesis here.
        if n.is_private_identifier(t) {
            let parent = parent.unwrap();
            check_state!(
                parent.is_in(t) && n.is_first_child_of(t, Some(parent)),
                "%s",
                n.to_string(t)
            );
            return;
        }

        let scope = t.get_scope();
        let var = scope.get_var_of_node(t.get_compiler(), n);

        // Check that the var has been declared.
        let Some(var) = var else {
            let parent = parent.unwrap();
            if (NodeUtil::is_function_expression(t, parent)
                || NodeUtil::is_class_expression(t, parent))
                && n.is_first_child_of(t, Some(parent))
            {
                // e.g. [ function foo() {} ], it's okay if "foo" isn't defined in the
                // current scope.
                return;
            }

            if NodeUtil::is_nonlocal_module_export_name(t, n) {
                // e.g. "export {a as b}" or "import {b as a} from './foo.js'
                // where b is defined in a module's export entries but not in any module scope.
                return;
            }

            if self.validity_check
                && n.get_string_ref(t) == "$jscomp"
                && t.get_compiler()
                    .get_options()
                    .get_skip_non_transpilation_passes()
            {
                // In transpile-only mode, Compiler.initOptions forces RuntimeLibraryMode.NO_OP (no
                // js/base.js injection), while transpilation passes still emit `$jscomp.*`
                // references.
                return;
            }

            if let Some(log) = &mut self.verify_events {
                let script_is_extern = t.get_input().is_some_and(|i| i.is_extern());
                log.push(VarCheckEvent::UndeclaredRef {
                    node: n,
                    script_is_extern,
                });
            }
            self.handle_undeclared_variable_ref(t, n);
            let compiler = t.get_compiler();
            let global_scope = scope.get_global_scope(compiler);
            let input = compiler.get_synthesized_externs_input().clone();
            global_scope.declare(compiler, n.get_string(compiler), n, Some(input));

            return;
        };

        let compiler = t.get_compiler();
        if var.is_implicit_goog_namespace(compiler)
            && var.get_implicit_goog_namespace_strength(compiler) == SourceKind::WEAK
            && Self::strength_of(compiler, n) == SourceKind::STRONG
        {
            if let Some(log) = &mut self.verify_events {
                let script_is_extern = t.get_input().is_some_and(|i| i.is_extern());
                log.push(VarCheckEvent::WeakGoogRef {
                    node: n,
                    script_is_extern,
                });
            }
            // This use will be retained but its definition will be deleted.
            self.handle_undeclared_variable_ref(t, n);
            return;
        }

        // Rust-only (performance divergence): both inputs are compared in place, and the current
        // input's chunk is the traversal's cached one, instead of copying them (Java compares the
        // objects and reads the chunk field).
        let var_chunk = {
            let (curr_input, compiler) = t.get_input_and_compiler();
            let var_input = var.input_ref(compiler);
            let (Some(curr_input), Some(var_input)) = (curr_input, var_input) else {
                // The variable was defined in the same file. This is fine.
                return;
            };
            if curr_input == var_input {
                // The variable was defined in the same file. This is fine.
                return;
            }
            var_input.get_chunk()
        };

        // Check chunk dependencies.
        let curr_chunk = t.get_compiler_and_chunk().1.cloned();
        if !self.validity_check
            && var_chunk != curr_chunk
            && let (Some(var_chunk), Some(curr_chunk)) = (var_chunk, curr_chunk)
        {
            let chunk_graph = t.get_compiler().get_chunk_graph().unwrap();
            let curr_depends_on_var = chunk_graph.depends_on(&curr_chunk, &var_chunk);
            if let Some(log) = &mut self.verify_events
                && (var_chunk.is_weak() || !curr_depends_on_var)
            {
                let in_global_scope = scope.is_global(t.get_compiler());
                let script_is_extern = t.get_input().is_some_and(|i| i.is_extern());
                log.push(VarCheckEvent::CrossChunkIssue {
                    node: n,
                    curr_chunk: curr_chunk.clone(),
                    var_chunk: var_chunk.clone(),
                    in_global_scope,
                    script_is_extern,
                });
            }
            if var_chunk.is_weak() {
                self.handle_undeclared_variable_ref(t, n);
            }

            let chunk_graph = t.get_compiler().get_chunk_graph().unwrap();
            // Read here, where Java reads it, because the report below needs the traversal.
            let var_depends_on_curr = chunk_graph.depends_on(&var_chunk, &curr_chunk);
            if curr_depends_on_var {
                // The chunk dependency was properly declared.
            } else {
                let var_name = n.get_string_ref(t).to_string();
                let args = [
                    curr_chunk.get_name(),
                    var_chunk.get_name(),
                    var_name.clone(),
                ];
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                if scope.is_global(t.get_compiler()) {
                    if var_depends_on_curr {
                        // The variable reference violates a declared chunk dependency.
                        t.report(n, &VIOLATED_CHUNK_DEP_ERROR, &args);
                    } else {
                        // The variable reference is between two chunks that have no dependency
                        // relationship. This should probably be considered an error, but just
                        // issue a warning for now.
                        t.report(n, &MISSING_CHUNK_DEP_ERROR, &args);
                    }
                } else {
                    t.report(n, &STRICT_CHUNK_DEP_ERROR, &args);
                }
            }
        }
    }

    // port: VarCheck#strengthOf
    fn strength_of(ast: &Ast, n: NodeId) -> SourceKind {
        let Some(source) = n.get_static_source_file(ast) else {
            return SourceKind::EXTERN;
        };

        source.get_kind()
    }

    // port: VarCheck#handleUndeclaredVariableRef
    fn handle_undeclared_variable_ref(&mut self, t: &mut NodeTraversal<'_>, n: NodeId) {
        check_state!(n.is_name(t));

        let var_name = n.get_string(t);

        if n.get_parent(t).unwrap().is_type_of(t) {
            // `typeof` is used for existence checks.
        } else if var_name == JSCOMP_CLOSURE_UNAWARE_CODE_SHADOW_HOST_NAME {
            // Compiler internal, we just create an extern for it.
        } else if self.strict_extern_check && t.get_input().unwrap().is_extern() {
            // The extern checks are stricter, don't report a second error.
        } else {
            t.report(n, &UNDEFINED_VAR_ERROR, &[&var_name.to_string()]);
        }

        if self.validity_check {
            // When the code is initially traversed, any undeclared variables are treated as
            // externs. During this sanity check, we ensure that all variables have either been
            // declared or marked as an extern. A failure at this point means that we have created
            // some variable/generated some code with an undefined reference.
            panic!("Unexpected variable {var_name}");
        } else if !self.undefined_names_from_externs.contains(&var_name) {
            // Skip this case if the name is already going to be added as an "undefined name from
            // extern". That declaration must take priority, to avoid the
            // RemoveUnnecessarySyntheticExterns pass accidentally treating the synthetic extern as
            // unnecessary.
            Self::create_synthesized_extern_var(
                t.get_compiler(),
                var_name,
                /* is_from_undefined_code_ref= */ true,
            );
        }
    }

    /// Create a new variable in a synthetic script. This will prevent subsequent compiler passes
    /// from crashing.
    // port: VarCheck#createSynthesizedExternVar
    fn create_synthesized_extern_var(
        compiler: &mut AbstractCompiler,
        var_name: JsString,
        is_from_undefined_code_ref: bool,
    ) {
        let name_node = IR::name(compiler, var_name.clone());

        // Mark the variable as constant if it matches the coding convention
        // for constant vars.
        // NOTE(nicksantos): honestly, I'm not sure how much this matters.
        // AFAIK, all people who use the CONST coding convention also
        // compile with undeclaredVars as errors. We have some test
        // cases for this configuration though, and it makes them happier.
        if compiler.get_coding_convention().is_constant(&var_name) {
            name_node.put_boolean_prop(compiler, Prop::IS_CONSTANT_NAME, true);
        }

        let synthetic_extern_var = IR::var(compiler, name_node);
        synthetic_extern_var
            .set_is_synthesized_unfulfilled_name_declaration(compiler, is_from_undefined_code_ref);
        let root = Self::get_synthesized_externs_root(compiler);
        root.add_child_to_back(compiler, synthetic_extern_var);
        compiler.report_change_to_enclosing_scope(synthetic_extern_var);
    }

    /// Returns true if duplication warnings are suppressed on either n or origVar.
    // port: VarCheck#hasDuplicateDeclarationSuppression
    pub fn has_duplicate_declaration_suppression(
        compiler: &AbstractCompiler,
        n: NodeId,
        orig_var: NodeId,
    ) -> bool {
        // For VarCheck and VariableReferenceCheck, variables in externs do not generate duplicate
        // warnings.
        if Self::is_extern_namespace(compiler, n) {
            return true;
        }
        TypeValidator::has_duplicate_declaration_suppression(compiler, orig_var)
    }

    /// Returns true if n is the name of a variable that declares a namespace in an externs file.
    // port: VarCheck#isExternNamespace
    pub fn is_extern_namespace(ast: &Ast, n: NodeId) -> bool {
        n.get_parent(ast).unwrap().is_var(ast)
            && n.is_from_externs(ast)
            && NodeUtil::is_namespace_decl(ast, n)
    }

    // port: VarCheck#reportVarMultiplyDeclared
    pub fn report_var_multiply_declared(
        compiler: &mut AbstractCompiler,
        current: NodeId,
        name: &str,
        original: Option<NodeId>,
    ) {
        let location = Self::location_of(compiler, original);
        let error = JSError::make(
            compiler,
            current,
            &VAR_MULTIPLY_DECLARED_ERROR,
            &[name, &location],
        );
        compiler.report(error);
    }

    // port: VarCheck#reportBlockScopedMultipleDeclaration
    fn report_block_scoped_multiple_declaration(
        compiler: &mut AbstractCompiler,
        current: NodeId,
        name: &str,
        original: Option<NodeId>,
    ) {
        let location = Self::location_of(compiler, original);
        let error = JSError::make(
            compiler,
            current,
            &BLOCK_SCOPED_DECL_MULTIPLY_DECLARED_ERROR,
            &[name, &location],
        );
        compiler.report(error);
    }

    // port: VarCheck#locationOf
    fn location_of(ast: &Ast, n: Option<NodeId>) -> String {
        match n {
            None => "<unknown>".to_string(),
            Some(n) => n.get_location(ast),
        }
    }

    /// Lazily create a "new" externs root for undeclared variables.
    // port: VarCheck#getSynthesizedExternsRoot
    fn get_synthesized_externs_root(compiler: &mut AbstractCompiler) -> NodeId {
        let input = compiler.get_synthesized_externs_input().clone();
        input.get_ast_root(compiler)
    }
}

impl CompilerPass for VarCheck {
    // port: VarCheck#process
    fn process(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, root: NodeId) {
        let mode = *VARCHECK_PARALLEL_MODE;
        if self.validity_check {
            if mode != VarCheckParallelMode::Off
                && try_parallel_validity_check(
                    compiler,
                    externs,
                    root,
                    mode == VarCheckParallelMode::Verify,
                )
                && mode != VarCheckParallelMode::Verify
            {
                return;
            }
            self.process_serial(compiler, externs, root);
            return;
        }
        if mode != VarCheckParallelMode::Off
            && self.try_process_normal_parallel(
                compiler,
                externs,
                root,
                mode == VarCheckParallelMode::Verify,
            )
        {
            return;
        }
        self.process_serial(compiler, externs, root);
    }
}

impl VarCheck {
    fn process_serial(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, root: NodeId) {
        let mut scope_creator = self.create_scope_creator();

        // Don't run externs-checking in sanity check mode. Normalization will
        // remove duplicate VAR declarations, which will make
        // externs look like they have assigns.
        if !self.validity_check {
            let mut name_ref_in_externs_check = NameRefInExternsCheck {
                undefined_names_from_externs: &mut self.undefined_names_from_externs,
            };
            NodeTraversal::builder()
                .set_compiler(compiler)
                .set_callback(&mut name_ref_in_externs_check)
                .set_scope_creator(&mut scope_creator)
                .traverse(externs);
        }

        NodeTraversal::builder()
            .set_compiler(compiler)
            .set_callback(self)
            .set_scope_creator(&mut scope_creator)
            .traverse_roots(externs, root);

        for var_name in self.undefined_names_from_externs.clone() {
            Self::create_synthesized_extern_var(
                compiler, var_name, /* is_from_undefined_code_ref= */ false,
            );
        }

        if let Some(dup_handler) = &self.dup_handler {
            dup_handler.remove_duplicates(compiler);
        }
    }

    fn emit_undeclared_variable_ref(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        script_is_extern: bool,
    ) {
        check_state!(n.is_name(compiler));
        let var_name = n.get_string(compiler);
        if n.get_parent(compiler).unwrap().is_type_of(compiler) {
            // `typeof` is used for existence checks.
        } else if var_name == JSCOMP_CLOSURE_UNAWARE_CODE_SHADOW_HOST_NAME {
            // Compiler internal, we just create an extern for it.
        } else if self.strict_extern_check && script_is_extern {
            // The extern checks are stricter, don't report a second error.
        } else {
            let error = JSError::make(compiler, n, &UNDEFINED_VAR_ERROR, &[&var_name.to_string()]);
            compiler.report(error);
        }

        if !self.undefined_names_from_externs.contains(&var_name) {
            Self::create_synthesized_extern_var(
                compiler, var_name, /* is_from_undefined_code_ref= */ true,
            );
        }
    }

    /// Rust-only (performance divergence): runs normal `VarCheck` (`validity_check == false`) by
    /// keeping `NameRefInExternsCheck`, global scope creation, and `externs` traversal serial
    /// (preserving bundled-extern skips and global redeclaration checks), then checking `root` on
    /// read-only `&Ast` workers without allocating arena `SyntacticScope`/`VarId` objects.
    fn try_process_normal_parallel(
        &mut self,
        compiler: &mut AbstractCompiler,
        externs: NodeId,
        root: NodeId,
        verify: bool,
    ) -> bool {
        let Some(global_root) = externs
            .get_parent(compiler)
            .filter(|&p| root.get_parent(compiler) == Some(p))
        else {
            return false;
        };

        let mut scope_creator = self.create_scope_creator();

        // 1. Run `NameRefInExternsCheck` serially on `externs` — skipping `NodeTraversal` and
        // throwaway `externs` `SyntacticScope` creation when every extern script is an unchanged
        // bundled extern whose `global_property_roots` are all declared by bundled externs.
        let skipped_name_ref_externs =
            !verify && try_check_bundled_extern_name_refs(&compiler.ast, externs);
        if !skipped_name_ref_externs {
            let err_before = compiler.get_error_count();
            let mut name_ref_in_externs_check = NameRefInExternsCheck {
                undefined_names_from_externs: &mut self.undefined_names_from_externs,
            };
            NodeTraversal::builder()
                .set_compiler(compiler)
                .set_callback(&mut name_ref_in_externs_check)
                .set_scope_creator(&mut scope_creator)
                .traverse(externs);
            if verify && try_check_bundled_extern_name_refs(&compiler.ast, externs) {
                assert!(
                    self.undefined_names_from_externs.is_empty()
                        && compiler.get_error_count() == err_before,
                    "CLOSURE_RS_VARCHECK_PARALLEL=verify: bundled NameRefInExternsCheck skip missed diagnostics"
                );
            }
        }

        // 2. Build `global_scope` serially over `global_root` (runs `RedeclarationCheckHandler`
        // for all global declarations across `externs` and `root` in exact order).
        let global_scope = scope_creator.create_scope(compiler, global_root, None);

        // 3. Traverse `externs` serially under `global_scope` (suppressing `REQUIRED_SYMBOLS`
        // until after `root` finishes), bypassing `NodeTraversal` per-script setup for unchanged
        // bundled externs whose referenced names are all declared in `global_scope`.
        self.skip_required_symbols_on_exit = true;
        if !verify
            && *crate::variable_reference_check::SKIP_BUNDLED_EXTERNS
            && externs.is_root(compiler)
            && compiler
                .get_options()
                .get_synthetic_block_start_marker()
                .is_none()
        {
            let window_declared = global_scope
                .get_var(compiler, JsString::from("window"))
                .is_some();
            let mut ext_child = externs.get_first_child(compiler);
            while let Some(script) = ext_child {
                ext_child = script.get_next(compiler);
                if script.is_script(compiler)
                    && let Some(record) = compiler
                        .parsed_script_record_with_generated::<BundledScript>(
                            script,
                            SnapshotUse::SyntaxAndNonParamNames,
                        )
                    && record.data.has_plain_statements()
                {
                    let all_declared =
                        if let Some(names) = ScriptNames::of(compiler, script, record.data) {
                            names
                                .reference_name_refs()
                                .all(|n| global_scope.get_var(compiler, n.clone()).is_some())
                        } else if let Some(mut ref_names) = record.data.referenced_names() {
                            ref_names.all(|n| global_scope.get_var(compiler, n).is_some())
                        } else {
                            false
                        };
                    if all_declared && (record.generated.is_none() || window_declared) {
                        let mut st = record.rest;
                        while let Some(s) = st {
                            st = s.get_next(compiler);
                            NodeTraversal::builder()
                                .set_compiler(compiler)
                                .set_callback(&mut *self)
                                .set_scope_creator(&mut scope_creator)
                                .traverse_with_scope(s, global_scope);
                        }
                        continue;
                    }
                }
                NodeTraversal::builder()
                    .set_compiler(compiler)
                    .set_callback(&mut *self)
                    .set_scope_creator(&mut scope_creator)
                    .traverse_with_scope(script, global_scope);
            }
        } else {
            NodeTraversal::builder()
                .set_compiler(compiler)
                .set_callback(&mut *self)
                .set_scope_creator(&mut scope_creator)
                .traverse_with_scope(externs, global_scope);
        }
        self.skip_required_symbols_on_exit = false;

        // 4. Snapshot read-only global variable table from `global_scope` (after `externs` may
        // have synthesized undeclared globals).
        let mut global_vars: LookupMap<JsString, GlobalVarMeta> = LookupMap::default();
        for v in global_scope.get_var_iterable(compiler) {
            let name = v.get_name(compiler);
            let is_weak_implicit_goog = v.is_implicit_goog_namespace(compiler)
                && v.get_implicit_goog_namespace_strength(compiler) == SourceKind::WEAK;
            let input = v.input_ref(compiler).cloned();
            let chunk = input
                .as_ref()
                .filter(|inp| !inp.is_extern())
                .and_then(CompilerInput::get_chunk);
            global_vars.insert(
                name,
                GlobalVarMeta {
                    is_weak_implicit_goog,
                    input,
                    chunk,
                },
            );
        }

        // 5. Partition `root` scripts and split giant IIFEs into work units.
        let mut scripts: Vec<ScriptWorkMeta> = Vec::new();
        let mut headers: Vec<Arc<IifeVarCheckHeader>> = Vec::new();
        let mut units: Vec<NormalCheckUnit> = Vec::new();
        let mut stmts: Vec<NodeId> = Vec::new();
        let mut fallback_script: Vec<bool> = Vec::new();

        let mut code_child = root.get_first_child(compiler);
        while let Some(child) = code_child {
            let script_idx = scripts.len();
            let input_id = if child.is_script(compiler) {
                child.get_input_id(compiler)
            } else {
                NodeUtil::get_input_id(compiler, child)
            };
            let input = input_id
                .as_deref()
                .and_then(|id| compiler.get_input(id))
                .cloned();
            let chunk = input.as_ref().and_then(CompilerInput::get_chunk);
            let is_extern = input.as_ref().is_some_and(CompilerInput::is_extern);
            scripts.push(ScriptWorkMeta {
                node: child,
                input,
                chunk,
                is_extern,
            });
            fallback_script.push(false);

            let ast = &compiler.ast;
            if child.is_script(ast)
                && let Some(first) = child.get_first_child(ast)
                && !first.is_module_body(ast)
            {
                if !push_normal_script_units(
                    ast,
                    script_idx,
                    child,
                    first,
                    true,
                    &mut headers,
                    &mut stmts,
                    &mut units,
                ) {
                    fallback_script[script_idx] = true;
                }
            } else {
                units.push(NormalCheckUnit {
                    script_idx,
                    kind: NormalUnitKind::Subtree(child, Some(root)),
                });
            }
            code_child = child.get_next(compiler);
        }

        let ast = &compiler.ast;
        let chunk_graph = compiler.get_chunk_graph();
        let strict_extern_check = self.strict_extern_check;
        let threads = if verify {
            parallel_thread_count(units.len(), 1, 8).max(1)
        } else {
            parallel_thread_count_for_long_pass(units.len(), 2, root_source_chars(ast, root))
        };

        let mut per_unit: Vec<Option<Vec<VarCheckEvent>>> =
            (0..units.len()).map(|_| None).collect();
        if !units.is_empty() {
            if threads < 2 || units.len() < 2 {
                let mut checker = NormalVarChecker::new(
                    &global_vars,
                    chunk_graph,
                    strict_extern_check,
                    &headers,
                    &stmts,
                );
                for (idx, unit) in units.iter().enumerate() {
                    if fallback_script[unit.script_idx] {
                        continue;
                    }
                    let meta = &scripts[unit.script_idx];
                    match checker.check_unit(ast, unit, meta) {
                        Ok(events) => {
                            if !events.is_empty() {
                                per_unit[idx] = Some(events);
                            }
                        }
                        Err(()) => fallback_script[unit.script_idx] = true,
                    }
                }
            } else {
                let global_vars_ref = &global_vars;
                let headers_ref = &headers;
                let stmts_ref = &stmts;
                let scripts_ref = &scripts;
                let fallback_ref = &fallback_script;
                let batches = run_scoped_indexed("closure-varcheck", threads, &units, |_, unit| {
                    if fallback_ref[unit.script_idx] {
                        return None;
                    }
                    let mut checker = NormalVarChecker::new(
                        global_vars_ref,
                        chunk_graph,
                        strict_extern_check,
                        headers_ref,
                        stmts_ref,
                    );
                    let meta = &scripts_ref[unit.script_idx];
                    Some((unit.script_idx, checker.check_unit(ast, unit, meta)))
                });
                for batch in batches {
                    for (idx, (script_idx, res)) in batch {
                        match res {
                            Ok(events) => {
                                if !events.is_empty() {
                                    per_unit[idx] = Some(events);
                                }
                            }
                            Err(()) => fallback_script[script_idx] = true,
                        }
                    }
                }
            }
        }

        if verify {
            let all_parallel = fallback_script.iter().all(|&f| !f);
            let mut expected_events = Vec::new();
            if all_parallel {
                let mut newly_declared: LookupSet<JsString> = LookupSet::default();
                for evs in per_unit.into_iter().flatten() {
                    for ev in evs {
                        if let VarCheckEvent::UndeclaredRef { node, .. } = &ev {
                            let name = node.get_string_ref(&compiler.ast);
                            if newly_declared.contains(name) {
                                continue;
                            }
                            newly_declared.insert(name.clone());
                        }
                        expected_events.push(ev);
                    }
                }
            }
            self.verify_events = Some(Vec::new());
            NodeTraversal::builder()
                .set_compiler(compiler)
                .set_callback(&mut *self)
                .set_scope_creator(&mut scope_creator)
                .traverse_with_scope(root, global_scope);
            let actual_events = self.verify_events.take().unwrap_or_default();
            if all_parallel {
                assert_eq!(
                    expected_events,
                    actual_events,
                    "CLOSURE_RS_VARCHECK_PARALLEL=verify: event mismatch (parallel={}, serial={})",
                    expected_events.len(),
                    actual_events.len()
                );
            }
        } else {
            // 6. Replay events and run any fallback scripts serially in exact script/unit order.
            let mut cursor = 0usize;
            for (script_idx, meta) in scripts.iter().enumerate() {
                let start = cursor;
                while cursor < units.len() && units[cursor].script_idx == script_idx {
                    cursor += 1;
                }
                if fallback_script[script_idx] {
                    self.skip_required_symbols_on_exit = true;
                    NodeTraversal::builder()
                        .set_compiler(compiler)
                        .set_callback(&mut *self)
                        .set_scope_creator(&mut scope_creator)
                        .traverse_with_scope(meta.node, global_scope);
                    self.skip_required_symbols_on_exit = false;
                    continue;
                }
                for events in per_unit[start..cursor].iter().flatten() {
                    for ev in events {
                        match ev {
                            VarCheckEvent::UndeclaredRef {
                                node,
                                script_is_extern,
                            } => {
                                let name = node.get_string(compiler);
                                if global_scope.get_var(compiler, name.clone()).is_some() {
                                    continue;
                                }
                                self.emit_undeclared_variable_ref(
                                    compiler,
                                    *node,
                                    *script_is_extern,
                                );
                                let input = compiler.get_synthesized_externs_input().clone();
                                global_scope.declare(compiler, name, *node, Some(input));
                            }
                            VarCheckEvent::WeakGoogRef {
                                node,
                                script_is_extern,
                            } => {
                                self.emit_undeclared_variable_ref(
                                    compiler,
                                    *node,
                                    *script_is_extern,
                                );
                            }
                            VarCheckEvent::CrossChunkIssue {
                                node,
                                curr_chunk,
                                var_chunk,
                                in_global_scope,
                                script_is_extern,
                            } => {
                                if var_chunk.is_weak() {
                                    self.emit_undeclared_variable_ref(
                                        compiler,
                                        *node,
                                        *script_is_extern,
                                    );
                                }
                                let cg = compiler.get_chunk_graph().unwrap();
                                let curr_depends_on_var = cg.depends_on(curr_chunk, var_chunk);
                                let var_depends_on_curr = cg.depends_on(var_chunk, curr_chunk);
                                if !curr_depends_on_var {
                                    let var_name = node.get_string_ref(compiler).to_string();
                                    let args = [
                                        curr_chunk.get_name(),
                                        var_chunk.get_name(),
                                        var_name.clone(),
                                    ];
                                    let arg_refs: Vec<&str> =
                                        args.iter().map(String::as_str).collect();
                                    let diag = if *in_global_scope {
                                        if var_depends_on_curr {
                                            &VIOLATED_CHUNK_DEP_ERROR
                                        } else {
                                            &MISSING_CHUNK_DEP_ERROR
                                        }
                                    } else {
                                        &STRICT_CHUNK_DEP_ERROR
                                    };
                                    let error = JSError::make(compiler, *node, diag, &arg_refs);
                                    compiler.report(error);
                                }
                            }
                        }
                    }
                }
            }

            // 7. Match `VarCheck::exit_scope` on global scope: add missing `REQUIRED_SYMBOLS`.
            for required_symbol in REQUIRED_SYMBOLS {
                if global_scope.get_var(compiler, required_symbol).is_none() {
                    self.undefined_names_from_externs
                        .insert(JsString::from(required_symbol));
                }
            }
        }

        // 8. Synthesize externs for `undefined_names_from_externs` and remove duplicate extern
        // namespaces, identical to `VarCheck::process`.
        for var_name in self.undefined_names_from_externs.clone() {
            Self::create_synthesized_extern_var(
                compiler, var_name, /* is_from_undefined_code_ref= */ false,
            );
        }

        if let Some(dup_handler) = &self.dup_handler {
            dup_handler.remove_duplicates(compiler);
        }
        true
    }
}

const IMPLICIT_ARGUMENTS: u8 = 1 << 0;
const IMPLICIT_THIS_SUPER: u8 = 1 << 1;
const IMPLICIT_EXPORTS: u8 = 1 << 2;

const VARCHECK_STMT_CHUNK: usize = 64;
const VARCHECK_IIFE_MIN_STMTS: usize = 64;
const LOCAL_DECL_LINEAR_LIMIT: usize = 16;

#[derive(Clone, Debug, PartialEq, Eq)]
enum VarCheckEvent {
    UndeclaredRef {
        node: NodeId,
        script_is_extern: bool,
    },
    WeakGoogRef {
        node: NodeId,
        script_is_extern: bool,
    },
    CrossChunkIssue {
        node: NodeId,
        curr_chunk: JSChunk,
        var_chunk: JSChunk,
        in_global_scope: bool,
        script_is_extern: bool,
    },
}

struct GlobalVarMeta {
    is_weak_implicit_goog: bool,
    input: Option<CompilerInput>,
    chunk: Option<JSChunk>,
}

struct ScriptWorkMeta {
    node: NodeId,
    input: Option<CompilerInput>,
    chunk: Option<JSChunk>,
    is_extern: bool,
}

struct IifeVarCheckHeader {
    locals: LookupSet<JsString>,
    implicit_mask: u8,
}

enum NormalUnitKind {
    Subtree(NodeId, Option<NodeId>),
    StmtSlice(NodeId, usize, usize),
    IifeBodySlice {
        header_idx: usize,
        body: NodeId,
        start: usize,
        end: usize,
    },
    PostVisitName(NodeId, Option<NodeId>),
}

struct NormalCheckUnit {
    script_idx: usize,
    kind: NormalUnitKind,
}

fn varcheck_callee_iife_fn(ast: &Ast, callee: NodeId) -> Option<NodeId> {
    if callee.is_function(ast) {
        Some(callee)
    } else if callee.is_get_prop(ast) {
        let prop = callee.get_string_ref(ast);
        if prop == "call" || prop == "apply" {
            callee.get_first_child(ast).filter(|r| r.is_function(ast))
        } else {
            None
        }
    } else {
        None
    }
}

/// Checks if `fn_node` is a function expression with plain `NAME` parameters (none named
/// `"arguments"`) and a `BLOCK` body with more than `VARCHECK_IIFE_MIN_STMTS` statements.
fn is_splittable_varcheck_iife_fn(ast: &Ast, fn_node: NodeId) -> Option<NodeId> {
    if !fn_node.is_function(ast) || !NodeUtil::is_function_expression(ast, fn_node) {
        return None;
    }
    let fn_name = fn_node.get_first_child(ast)?;
    let params = fn_name.get_next(ast)?;
    let body = params.get_next(ast)?;
    if !params.is_param_list(ast) || !body.is_block(ast) {
        return None;
    }
    let mut p = params.get_first_child(ast);
    while let Some(param) = p {
        if !param.is_name(ast) || param.has_children(ast) {
            return None;
        }
        let s = param.string_payload(ast)?;
        if s.is_empty() || *s == ARGUMENTS {
            return None;
        }
        p = param.get_next(ast);
    }
    let mut count = 0usize;
    let mut c = body.get_first_child(ast);
    while let Some(st) = c {
        count += 1;
        if count > VARCHECK_IIFE_MIN_STMTS {
            return Some(body);
        }
        c = st.get_next(ast);
    }
    None
}

/// Unwraps a top-level IIFE call statement for `VarCheck` splitting.
/// Returns `(call, assign_lhs, var_name_post)`.
fn unwrap_varcheck_iife_stmt(
    ast: &Ast,
    stmt: NodeId,
) -> Option<(NodeId, Option<NodeId>, Option<NodeId>)> {
    let (expr, var_name_post) = match stmt.get_token(ast) {
        Token::EXPR_RESULT => (stmt.get_first_child(ast)?, None),
        Token::VAR => {
            if !stmt.has_one_child(ast) {
                return None;
            }
            let name = stmt.get_first_child(ast)?;
            if !name.is_name(ast) {
                return None;
            }
            (name.get_first_child(ast)?, Some(name))
        }
        _ => return None,
    };
    let mut cur = expr;
    let mut assign_lhs = None;
    for _ in 0..3 {
        match cur.get_token(ast) {
            Token::NOT | Token::VOID | Token::POS | Token::NEG | Token::BITNOT => {
                cur = cur.get_first_child(ast)?;
            }
            Token::ASSIGN => {
                if assign_lhs.is_some() {
                    return None;
                }
                assign_lhs = cur.get_first_child(ast);
                cur = cur.get_last_child(ast)?;
            }
            Token::CALL => {
                let callee = cur.get_first_child(ast)?;
                let has_large = varcheck_callee_iife_fn(ast, callee)
                    .and_then(|f| is_splittable_varcheck_iife_fn(ast, f))
                    .is_some()
                    || {
                        let mut arg = callee.get_next(ast);
                        let mut found = false;
                        while let Some(a) = arg {
                            if is_splittable_varcheck_iife_fn(ast, a).is_some() {
                                found = true;
                                break;
                            }
                            arg = a.get_next(ast);
                        }
                        found
                    };
                return has_large.then_some((cur, assign_lhs, var_name_post));
            }
            _ => return None,
        }
    }
    None
}

fn build_iife_varcheck_header(
    ast: &Ast,
    fn_node: NodeId,
    body: NodeId,
    check_redecls: bool,
) -> Option<IifeVarCheckHeader> {
    let fn_name = fn_node.get_first_child(ast)?;
    let params = fn_name.get_next(ast)?;
    let is_arrow = fn_node.is_arrow_function(ast);
    let mut locals: LookupSet<JsString> = LookupSet::default();
    let mut param_names: LookupSet<&JsString> = LookupSet::default();
    let mut p = params.get_first_child(ast);
    while let Some(param) = p {
        let s = param.string_payload(ast)?;
        param_names.insert(s);
        locals.insert(s.clone());
        p = param.get_next(ast);
    }
    if let Some(s) = fn_name.string_payload(ast)
        && !s.is_empty()
    {
        if check_redecls && *s == ARGUMENTS {
            return None;
        }
        locals.insert(s.clone());
    }
    let mut body_decls: LookupMap<&JsString, (Token, NodeId)> = LookupMap::default();
    let ok = scan_iife_body_decls(
        ast,
        body,
        body,
        true,
        true,
        check_redecls,
        is_arrow,
        &param_names,
        &mut body_decls,
        &mut locals,
    );
    if !ok {
        return None;
    }
    let implicit_mask = if is_arrow {
        0
    } else {
        IMPLICIT_ARGUMENTS | IMPLICIT_THIS_SUPER
    };
    Some(IifeVarCheckHeader {
        locals,
        implicit_mask,
    })
}

#[allow(clippy::too_many_arguments)]
fn declare_iife_body_var<'a>(
    ast: &'a Ast,
    name_node: NodeId,
    check_redecls: bool,
    is_arrow: bool,
    param_names: &LookupSet<&'a JsString>,
    body_decls: &mut LookupMap<&'a JsString, (Token, NodeId)>,
    locals: &mut LookupSet<JsString>,
) -> bool {
    let Some(name) = name_node.string_payload(ast) else {
        return false;
    };
    if !check_redecls {
        locals.insert(name.clone());
        return true;
    }
    let decl_tok = if name_node.is_import_star(ast) {
        Token::IMPORT
    } else {
        NodeUtil::get_declaring_parent(ast, name_node).get_token(ast)
    };
    if let Some(&(existing_tok, existing_node)) = body_decls.get(name) {
        if existing_node == name_node {
            return true;
        }
        if matches!(decl_tok, Token::CLASS | Token::CONST | Token::LET)
            || matches!(existing_tok, Token::CLASS | Token::CONST | Token::LET)
            || (existing_tok == Token::FUNCTION && decl_tok == Token::FUNCTION)
        {
            return false;
        }
        return true;
    }
    if *name == ARGUMENTS {
        if is_arrow
            || matches!(decl_tok, Token::CLASS | Token::CONST | Token::LET)
            || !(NodeUtil::is_name_declaration(ast, name_node.get_parent(ast))
                && name_node.is_name(ast))
        {
            return false;
        }
        return true;
    }
    if param_names.contains(name) {
        if matches!(decl_tok, Token::CLASS | Token::CONST | Token::LET) {
            return false;
        }
        return true;
    }
    body_decls.insert(name, (decl_tok, name_node));
    locals.insert(name.clone());
    true
}

#[allow(clippy::too_many_arguments)]
fn scan_iife_body_decls<'a>(
    ast: &'a Ast,
    scope_root: NodeId,
    n: NodeId,
    hoist: bool,
    block: bool,
    check_redecls: bool,
    is_arrow: bool,
    param_names: &LookupSet<&'a JsString>,
    body_decls: &mut LookupMap<&'a JsString, (Token, NodeId)>,
    locals: &mut LookupSet<JsString>,
) -> bool {
    let mut declare_lhs = |target: NodeId| -> bool {
        let mut valid = true;
        NodeUtil::visit_lhs_nodes_in_node_readonly(ast, target, &mut |lhs| {
            if !valid {
                return;
            }
            if !(lhs.is_name(ast) || lhs.is_import_star(ast)) {
                valid = false;
                return;
            }
            if !declare_iife_body_var(
                ast,
                lhs,
                check_redecls,
                is_arrow,
                param_names,
                body_decls,
                locals,
            ) {
                valid = false;
            }
        });
        valid
    };
    match n.get_token(ast) {
        Token::VAR => {
            if hoist && !declare_lhs(n) {
                return false;
            }
            return true;
        }
        Token::LET | Token::CONST => {
            if block && !declare_lhs(n) {
                return false;
            }
            return true;
        }
        Token::IMPORT => {
            if !hoist {
                return false;
            }
            return declare_lhs(n);
        }
        Token::EXPORT => {
            let Some(decl) = n.get_first_child(ast) else {
                return false;
            };
            return scan_iife_body_decls(
                ast,
                scope_root,
                decl,
                hoist,
                block,
                check_redecls,
                is_arrow,
                param_names,
                body_decls,
                locals,
            );
        }
        Token::FUNCTION => {
            if NodeUtil::is_function_expression(ast, n) || !block {
                return true;
            }
            let Some(fn_name) = n.get_first_child(ast) else {
                return false;
            };
            let Some(s) = fn_name.string_payload(ast) else {
                return false;
            };
            if !s.is_empty()
                && !declare_iife_body_var(
                    ast,
                    fn_name,
                    check_redecls,
                    is_arrow,
                    param_names,
                    body_decls,
                    locals,
                )
            {
                return false;
            }
            return true;
        }
        Token::CLASS => {
            if NodeUtil::is_class_expression(ast, n) || !block {
                return true;
            }
            let Some(class_name) = n.get_first_child(ast) else {
                return false;
            };
            let Some(s) = class_name.string_payload(ast) else {
                return false;
            };
            if !s.is_empty()
                && !declare_iife_body_var(
                    ast,
                    class_name,
                    check_redecls,
                    is_arrow,
                    param_names,
                    body_decls,
                    locals,
                )
            {
                return false;
            }
            return true;
        }
        Token::CATCH => {
            if !n.has_two_children(ast) {
                return false;
            }
            if block && !declare_lhs(n) {
                return false;
            }
            let Some(catch_block) = n.get_second_child(ast) else {
                return false;
            };
            return scan_iife_body_decls(
                ast,
                scope_root,
                catch_block,
                hoist,
                block,
                check_redecls,
                is_arrow,
                param_names,
                body_decls,
                locals,
            );
        }
        Token::MODULE_BODY if n != scope_root => return false,
        _ => {}
    }
    let is_block_start = block && n == scope_root;
    let entering_new_block = !is_block_start && NodeUtil::creates_block_scope(ast, n);
    if entering_new_block && !hoist {
        return true;
    }
    if NodeUtil::is_shallow_statement_tree(ast, Some(n)) {
        let child_block = if entering_new_block { false } else { block };
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            if !scan_iife_body_decls(
                ast,
                scope_root,
                c,
                hoist,
                child_block,
                check_redecls,
                is_arrow,
                param_names,
                body_decls,
                locals,
            ) {
                return false;
            }
            child = c.get_next(ast);
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn push_normal_script_units(
    ast: &Ast,
    script_idx: usize,
    script: NodeId,
    first_stmt: NodeId,
    check_redecls: bool,
    headers: &mut Vec<Arc<IifeVarCheckHeader>>,
    stmts: &mut Vec<NodeId>,
    units: &mut Vec<NormalCheckUnit>,
) -> bool {
    let mut run_start = stmts.len();
    let flush_run = |run_start: &mut usize, stmts: &[NodeId], units: &mut Vec<NormalCheckUnit>| {
        let mut offset = *run_start;
        while offset < stmts.len() {
            let end = (offset + VARCHECK_STMT_CHUNK).min(stmts.len());
            units.push(NormalCheckUnit {
                script_idx,
                kind: NormalUnitKind::StmtSlice(script, offset, end),
            });
            offset = end;
        }
        *run_start = stmts.len();
    };
    let mut cur = Some(first_stmt);
    while let Some(stmt) = cur {
        if let Some((call, assign_lhs, var_name_post)) = unwrap_varcheck_iife_stmt(ast, stmt) {
            // Try building headers for all large IIFE functions in this call first; if any header
            // scan detects a local redeclaration error, fall back cleanly on this script.
            let callee = call.get_first_child(ast).unwrap();
            let mut callee_split: Option<(NodeId, IifeVarCheckHeader)> = None;
            if let Some(fn_node) = varcheck_callee_iife_fn(ast, callee)
                && let Some(body) = is_splittable_varcheck_iife_fn(ast, fn_node)
            {
                let Some(header) = build_iife_varcheck_header(ast, fn_node, body, check_redecls)
                else {
                    return false;
                };
                callee_split = Some((body, header));
            }
            let mut arg_splits: Vec<(NodeId, Option<(NodeId, IifeVarCheckHeader)>)> = Vec::new();
            let mut arg = callee.get_next(ast);
            while let Some(a) = arg {
                if let Some(body) = is_splittable_varcheck_iife_fn(ast, a) {
                    let Some(header) = build_iife_varcheck_header(ast, a, body, check_redecls)
                    else {
                        return false;
                    };
                    arg_splits.push((a, Some((body, header))));
                } else {
                    arg_splits.push((a, None));
                }
                arg = a.get_next(ast);
            }

            flush_run(&mut run_start, stmts, units);
            if let Some(lhs) = assign_lhs {
                units.push(NormalCheckUnit {
                    script_idx,
                    kind: NormalUnitKind::Subtree(lhs, lhs.get_parent(ast)),
                });
            }
            let push_iife_body =
                |body: NodeId,
                 header: IifeVarCheckHeader,
                 headers: &mut Vec<Arc<IifeVarCheckHeader>>,
                 stmts: &mut Vec<NodeId>,
                 units: &mut Vec<NormalCheckUnit>| {
                    let header_idx = headers.len();
                    headers.push(Arc::new(header));
                    let b_start = stmts.len();
                    let mut s = body.get_first_child(ast);
                    while let Some(st) = s {
                        stmts.push(st);
                        s = st.get_next(ast);
                    }
                    let mut offset = b_start;
                    while offset < stmts.len() {
                        let end = (offset + VARCHECK_STMT_CHUNK).min(stmts.len());
                        units.push(NormalCheckUnit {
                            script_idx,
                            kind: NormalUnitKind::IifeBodySlice {
                                header_idx,
                                body,
                                start: offset,
                                end,
                            },
                        });
                        offset = end;
                    }
                };
            if let Some((body, header)) = callee_split {
                push_iife_body(body, header, headers, stmts, units);
            } else {
                units.push(NormalCheckUnit {
                    script_idx,
                    kind: NormalUnitKind::Subtree(callee, Some(call)),
                });
            }
            for (arg_node, split) in arg_splits {
                if let Some((body, header)) = split {
                    push_iife_body(body, header, headers, stmts, units);
                } else {
                    units.push(NormalCheckUnit {
                        script_idx,
                        kind: NormalUnitKind::Subtree(arg_node, Some(call)),
                    });
                }
            }
            if let Some(var_name) = var_name_post {
                units.push(NormalCheckUnit {
                    script_idx,
                    kind: NormalUnitKind::PostVisitName(var_name, Some(stmt)),
                });
            }
            run_start = stmts.len();
            cur = stmt.get_next(ast);
            continue;
        }
        stmts.push(stmt);
        cur = stmt.get_next(ast);
    }
    flush_run(&mut run_start, stmts, units);
    true
}

/// Rust-only (performance divergence): collects global variable names directly from `&Ast`
/// without creating a `SyntacticScope` or rebuilding `SyntacticScopeCache` (mirroring
/// `SyntacticScopeCreator::scan_vars` for global scope). Returns `None` on constructs that can
/// declare implicit `goog` namespaces (e.g. `MODULE_BODY`, `goog.provide`, `goog.loadModule`) or
/// unexpected root shapes so the caller falls back to `SyntacticScopeCreator`.
fn collect_global_var_names_direct(
    ast: &Ast,
    global_root: NodeId,
    externs: NodeId,
    root: NodeId,
) -> Option<LookupSet<JsString>> {
    if !global_root.is_root(ast) || global_root.get_child_count(ast) != 2 {
        return None;
    }
    let check_goog = ast.has_seen_name(closure_rhino::node::WatchedName::Goog);
    let mut vars = LookupSet::<JsString>::with_capacity(2048);

    fn declare_lhs(ast: &Ast, n: NodeId, vars: &mut LookupSet<JsString>) {
        if n.has_one_child(ast)
            && let Some(first) = n.get_first_child(ast)
            && first.is_name(ast)
        {
            vars.insert(first.get_string(ast));
        } else {
            NodeUtil::visit_lhs_nodes_in_node_readonly(ast, n, &mut |lhs| {
                vars.insert(lhs.get_string(ast));
            });
        }
    }

    fn scan_node(
        ast: &Ast,
        n: NodeId,
        in_block_scope: bool,
        check_goog: bool,
        vars: &mut LookupSet<JsString>,
    ) -> bool {
        match n.get_token(ast) {
            Token::VAR => {
                declare_lhs(ast, n, vars);
                return true;
            }
            Token::LET | Token::CONST => {
                if in_block_scope {
                    declare_lhs(ast, n, vars);
                }
                return true;
            }
            Token::IMPORT => {
                declare_lhs(ast, n, vars);
                return true;
            }
            Token::EXPORT => {
                let Some(decl) = n.get_first_child(ast) else {
                    return false;
                };
                return scan_node(ast, decl, in_block_scope, check_goog, vars);
            }
            Token::FUNCTION => {
                if NodeUtil::is_function_expression(ast, n) || !in_block_scope {
                    return true;
                }
                if let Some(fn_name) = n.get_first_child(ast)
                    && fn_name.is_name(ast)
                    && !fn_name.get_string_ref(ast).is_empty()
                {
                    vars.insert(fn_name.get_string(ast));
                }
                return true;
            }
            Token::CLASS => {
                if NodeUtil::is_class_expression(ast, n) || !in_block_scope {
                    return true;
                }
                if let Some(class_name) = n.get_first_child(ast)
                    && class_name.is_name(ast)
                    && !class_name.get_string_ref(ast).is_empty()
                {
                    vars.insert(class_name.get_string(ast));
                }
                return true;
            }
            Token::CATCH => {
                if !n.has_two_children(ast) {
                    return false;
                }
                if in_block_scope {
                    declare_lhs(ast, n, vars);
                }
                let block = n.get_second_child(ast).unwrap();
                return scan_node(ast, block, in_block_scope, check_goog, vars);
            }
            Token::MODULE_BODY => return false,
            Token::EXPR_RESULT => {
                if check_goog
                    && n.get_parent(ast).is_some_and(|p| p.is_script(ast))
                    && (NodeUtil::is_goog_provide_call(ast, n)
                        || n.get_first_child(ast)
                            .is_some_and(|call| NodeUtil::is_bundled_goog_module_call(ast, call)))
                {
                    return false;
                }
                return true;
            }
            Token::BLOCK
            | Token::FOR
            | Token::FOR_IN
            | Token::FOR_OF
            | Token::FOR_AWAIT_OF
            | Token::SWITCH_BODY => {
                let entering_new_block = NodeUtil::creates_block_scope(ast, n);
                if NodeUtil::is_shallow_statement_tree(ast, Some(n)) {
                    let child_block_scope = if entering_new_block {
                        false
                    } else {
                        in_block_scope
                    };
                    let mut c = n.get_first_child(ast);
                    while let Some(cur) = c {
                        if !scan_node(ast, cur, child_block_scope, check_goog, vars) {
                            return false;
                        }
                        c = cur.get_next(ast);
                    }
                }
                return true;
            }
            Token::DO
            | Token::WHILE
            | Token::WITH
            | Token::IF
            | Token::LABEL
            | Token::TRY
            | Token::SWITCH
            | Token::CASE
            | Token::DEFAULT_CASE
            | Token::ROOT
            | Token::SCRIPT => {}
            _ => return true,
        }
        let mut c = n.get_first_child(ast);
        while let Some(cur) = c {
            if !scan_node(ast, cur, in_block_scope, check_goog, vars) {
                return false;
            }
            c = cur.get_next(ast);
        }
        true
    }

    // Scan externs using `ScriptNames::globals` for unchanged bundled scripts (`record.generated`
    // only appends `window.X` EXPR_RESULTs, which declare no global variables).
    let mut ext_child = externs.get_first_child(ast);
    while let Some(child) = ext_child {
        if child.is_script(ast)
            && let Some(record) = ast.parsed_script_record_with_generated::<BundledScript>(
                child,
                SnapshotUse::SyntaxAndNonParamNames,
            )
            && let Some(names) = ScriptNames::of(ast, child, record.data)
        {
            for name_node in names.globals() {
                vars.insert(name_node.get_string(ast));
            }
            let mut st = record.rest;
            while let Some(s) = st {
                if !scan_node(ast, s, true, check_goog, &mut vars) {
                    return None;
                }
                st = s.get_next(ast);
            }
        } else if !scan_node(ast, child, true, check_goog, &mut vars) {
            return None;
        }
        ext_child = child.get_next(ast);
    }

    // Scan code root (skipping function bodies).
    if !scan_node(ast, root, true, check_goog, &mut vars) {
        return None;
    }
    Some(vars)
}

/// Rust-only (performance divergence): verifies `NameRefInExternsCheck` without constructing a
/// throwaway `SyntacticScope` over `externs` when every non-empty extern script is an unchanged
/// bundled browser extern whose `global_property_roots` (plus any `DeclaredGlobalExternsOnWindow`
/// `window.X` / `window.X = Y[.Z]*` suffix statements) only reference names declared by the
/// bundled externs' `declared_var_names`.
fn try_check_bundled_extern_name_refs(ast: &Ast, externs: NodeId) -> bool {
    if !externs.is_root(ast) {
        return false;
    }
    let mut declared: LookupSet<&'static str> = LookupSet::with_capacity(2048);
    let mut roots_to_check: Vec<(&'static [&'static str], bool)> = Vec::with_capacity(128);
    let mut rest_roots: Vec<NodeId> = Vec::new();
    let mut needs_window = false;
    let mut script = externs.get_first_child(ast);
    while let Some(s) = script {
        script = s.get_next(ast);
        if !s.is_script(ast) {
            return false;
        }
        if NodeUtil::is_from_type_summary(ast, s) || s.get_first_child(ast).is_none() {
            continue;
        }
        let Some(record) = ast
            .parsed_script_record_with_generated::<BundledScript>(s, SnapshotUse::SyntaxAndNames)
        else {
            return false;
        };
        let (Some(decl_names), Some(roots)) = (
            record.data.declared_var_names,
            record.data.global_property_roots,
        ) else {
            return false;
        };
        let mut st = record.rest;
        while let Some(stmt) = st {
            st = stmt.get_next(ast);
            if !stmt.is_expr_result(ast) || !stmt.has_one_child(ast) {
                return false;
            }
            let expr = stmt.get_first_child(ast).unwrap();
            if expr.is_get_prop(ast) {
                if !expr.has_one_child(ast)
                    || !expr.get_first_child(ast).is_some_and(|c| {
                        c.is_name(ast) && !c.has_children(ast) && c.get_string_ref(ast) == "window"
                    })
                {
                    return false;
                }
                needs_window = true;
            } else if expr.is_assign(ast) && expr.has_two_children(ast) {
                let lhs = expr.get_first_child(ast).unwrap();
                let rhs = expr.get_last_child(ast).unwrap();
                if !lhs.is_get_prop(ast)
                    || !lhs.has_one_child(ast)
                    || !lhs.get_first_child(ast).is_some_and(|c| {
                        c.is_name(ast) && !c.has_children(ast) && c.get_string_ref(ast) == "window"
                    })
                {
                    return false;
                }
                needs_window = true;
                if rhs.is_name(ast) && !rhs.has_children(ast) {
                    // `window.X = X;` — `NameRefInExternsCheck` ignores qualified-name RHS.
                } else if rhs.is_get_prop(ast) {
                    let mut cur = rhs;
                    while cur.is_get_prop(ast) {
                        if !cur.has_one_child(ast) {
                            return false;
                        }
                        cur = cur.get_first_child(ast).unwrap();
                    }
                    if !cur.is_name(ast) || cur.has_children(ast) {
                        return false;
                    }
                    rest_roots.push(cur);
                } else {
                    return false;
                }
            } else {
                return false;
            }
        }
        for &name in decl_names {
            declared.insert(name);
        }
        if record.generated.is_some() {
            needs_window = true;
        }
        roots_to_check.push((roots, false));
    }
    if roots_to_check.is_empty() {
        return false;
    }
    if needs_window && !declared.contains(&"window") {
        return false;
    }
    for (roots, _) in roots_to_check {
        for &r in roots {
            if !declared.contains(&r) {
                return false;
            }
        }
    }
    for name_node in rest_roots {
        let name = name_node.get_string_ref(ast);
        let Ok(name_str) = String::from_utf16(name.as_units()) else {
            return false;
        };
        if !declared.contains(&name_str.as_str()) {
            return false;
        }
    }
    true
}

/// Rust-only (performance divergence): verifies `VarCheck` validity-check invariants read-only
/// on `&Ast` (skipping verified bundled extern prefixes via `BundledScript::extern_referenced_names`
/// and running across scoped worker threads, splitting giant IIFEs), returning `false` on any
/// violation or edge case so the caller falls back to the exact sequential `NodeTraversal` for
/// byte-identical diagnostics and panics.
fn try_parallel_validity_check(
    compiler: &mut AbstractCompiler,
    externs: NodeId,
    root: NodeId,
    force_parallel_verify: bool,
) -> bool {
    let Some(global_root) = externs
        .get_parent(compiler)
        .filter(|&p| root.get_parent(compiler) == Some(p))
    else {
        return false;
    };
    let direct_vars = collect_global_var_names_direct(&compiler.ast, global_root, externs, root);
    let (global_vars, weak_implicit_goog) = if !force_parallel_verify
        && let Some(direct_vars) = direct_vars
    {
        (direct_vars, LookupSet::<JsString>::default())
    } else {
        let mut scope_creator = SyntacticScopeCreator::new();
        let global_scope = scope_creator.create_scope(compiler, global_root, None);
        let (global_vars_idx, weak_implicit_goog_idx) =
            global_scope.collect_global_var_names(compiler);
        if force_parallel_verify && let Some(direct_vars) = direct_vars {
            assert!(
                direct_vars.len() == global_vars_idx.len()
                    && global_vars_idx.iter().all(|n| direct_vars.contains(n)),
                "CLOSURE_RS_VARCHECK_PARALLEL=verify: direct global vars mismatch (direct={}, scope={})",
                direct_vars.len(),
                global_vars_idx.len(),
            );
            assert!(
                weak_implicit_goog_idx.is_empty(),
                "CLOSURE_RS_VARCHECK_PARALLEL=verify: unexpected weak implicit goog namespaces"
            );
        }
        let global_vars: LookupSet<JsString> = global_vars_idx.into_iter().collect();
        let weak_implicit_goog: LookupSet<JsString> = weak_implicit_goog_idx.into_iter().collect();
        (global_vars, weak_implicit_goog)
    };

    let mut headers: Vec<Arc<IifeVarCheckHeader>> = Vec::new();
    let mut units: Vec<NormalCheckUnit> = Vec::new();
    let mut stmts: Vec<NodeId> = Vec::new();
    let window_name = JsString::from("window");
    let window_declared =
        global_vars.contains(&window_name) && !weak_implicit_goog.contains(&window_name);

    // Collect externs work units, skipping verified bundled extern prefixes.
    let mut extern_child = externs.get_first_child(compiler);
    while let Some(child) = extern_child {
        if child.is_script(compiler)
            && let Some(record) = compiler.parsed_script_record_with_generated::<BundledScript>(
                child,
                SnapshotUse::SyntaxAndNonParamNames,
            )
        {
            let declared =
                |name: &JsString| global_vars.contains(name) && !weak_implicit_goog.contains(name);
            let all_declared = if let Some(names) = ScriptNames::of(compiler, child, record.data) {
                names.reference_name_refs().all(declared)
            } else if let Some(mut ref_names) = record.data.referenced_names() {
                ref_names.all(|name| declared(&name))
            } else {
                false
            };
            // The generated statements name `window` and names that the script itself uses.
            if all_declared && (record.generated.is_none() || window_declared) {
                let mut st = record.rest;
                while let Some(s) = st {
                    units.push(NormalCheckUnit {
                        script_idx: 0,
                        kind: NormalUnitKind::Subtree(s, Some(child)),
                    });
                    st = s.get_next(compiler);
                }
                extern_child = child.get_next(compiler);
                continue;
            }
        }
        units.push(NormalCheckUnit {
            script_idx: 0,
            kind: NormalUnitKind::Subtree(child, Some(externs)),
        });
        extern_child = child.get_next(compiler);
    }

    // Collect code root work units, splitting giant IIFEs and chunking multi-statement scripts.
    let ast = &compiler.ast;
    let mut code_child = root.get_first_child(ast);
    while let Some(child) = code_child {
        if child.is_script(ast)
            && let Some(first) = child.get_first_child(ast)
            && !first.is_module_body(ast)
        {
            if !push_normal_script_units(
                ast,
                0,
                child,
                first,
                false,
                &mut headers,
                &mut stmts,
                &mut units,
            ) {
                return false;
            }
        } else {
            units.push(NormalCheckUnit {
                script_idx: 0,
                kind: NormalUnitKind::Subtree(child, Some(root)),
            });
        }
        code_child = child.get_next(ast);
    }

    if units.is_empty() {
        return true;
    }

    let threads = if force_parallel_verify {
        parallel_thread_count(units.len(), 1, 8).max(1)
    } else {
        parallel_thread_count_for_long_pass(units.len(), 2, root_source_chars(ast, root))
    };
    let ok = AtomicBool::new(true);
    let global_vars_ref = &global_vars;
    let weak_ref = &weak_implicit_goog;
    let headers_ref = &headers;
    let stmts_ref = &stmts;

    if threads < 2 || units.len() < 2 {
        let mut checker = ValidityChecker::new(global_vars_ref, weak_ref, headers_ref);
        for unit in &units {
            if !checker.check_unit(ast, unit, stmts_ref) {
                return false;
            }
        }
        return true;
    }

    crate::parallel_parse::run_scoped_for_each(
        "closure-varcheck",
        threads,
        &units,
        |_idx, unit| {
            if !ok.load(Ordering::Relaxed) {
                return;
            }
            let mut checker = ValidityChecker::new(global_vars_ref, weak_ref, headers_ref);
            if !checker.check_unit(ast, unit, stmts_ref) {
                ok.store(false, Ordering::Relaxed);
            }
        },
    );
    ok.load(Ordering::Relaxed)
}

struct ScopeDeclFrame<'a> {
    mark: usize,
    big_map: Option<LookupMap<&'a JsString, (Token, NodeId)>>,
    is_fn_or_fn_block: bool,
    is_arrow_fn_or_block: bool,
    is_fn_block: bool,
    param_names: Option<LookupSet<&'a JsString>>,
}

struct NormalVarChecker<'a> {
    global_vars: &'a LookupMap<JsString, GlobalVarMeta>,
    chunk_graph: Option<&'a JSChunkGraph>,
    strict_extern_check: bool,
    headers: &'a [Arc<IifeVarCheckHeader>],
    stmts: &'a [NodeId],
    local_counts: LookupMap<&'a JsString, u32>,
    undo_log: Vec<&'a JsString>,
    scope_decls: Vec<(&'a JsString, Token, NodeId)>,
    decl_frames: Vec<ScopeDeclFrame<'a>>,
    iife_header: Option<&'a IifeVarCheckHeader>,
    implicit_mask: u8,
    depth: u32,
    seen_undeclared: LookupSet<&'a JsString>,
    events: Vec<VarCheckEvent>,
    curr_input: Option<&'a CompilerInput>,
    curr_chunk: Option<&'a JSChunk>,
    curr_is_extern: bool,
}

impl<'a> NormalVarChecker<'a> {
    fn new(
        global_vars: &'a LookupMap<JsString, GlobalVarMeta>,
        chunk_graph: Option<&'a JSChunkGraph>,
        strict_extern_check: bool,
        headers: &'a [Arc<IifeVarCheckHeader>],
        stmts: &'a [NodeId],
    ) -> Self {
        Self {
            global_vars,
            chunk_graph,
            strict_extern_check,
            headers,
            stmts,
            local_counts: LookupMap::default(),
            undo_log: Vec::new(),
            scope_decls: Vec::new(),
            decl_frames: Vec::new(),
            iife_header: None,
            implicit_mask: 0,
            depth: 0,
            seen_undeclared: LookupSet::default(),
            events: Vec::new(),
            curr_input: None,
            curr_chunk: None,
            curr_is_extern: false,
        }
    }

    fn check_unit(
        &mut self,
        ast: &'a Ast,
        unit: &NormalCheckUnit,
        meta: &'a ScriptWorkMeta,
    ) -> Result<Vec<VarCheckEvent>, ()> {
        self.events.clear();
        self.seen_undeclared.clear();
        self.curr_input = meta.input.as_ref();
        self.curr_chunk = meta.chunk.as_ref();
        self.curr_is_extern = meta.is_extern;
        self.iife_header = None;
        self.implicit_mask = 0;
        self.depth = 0;
        let ok = match unit.kind {
            NormalUnitKind::Subtree(node, parent) => self.check_node(ast, node, parent),
            NormalUnitKind::StmtSlice(script, start, end) => {
                let mut all_ok = true;
                for &stmt in &self.stmts[start..end] {
                    if !self.check_node(ast, stmt, Some(script)) {
                        all_ok = false;
                        break;
                    }
                }
                all_ok
            }
            NormalUnitKind::IifeBodySlice {
                header_idx,
                body,
                start,
                end,
            } => {
                let h = &self.headers[header_idx];
                self.iife_header = Some(h);
                self.implicit_mask = h.implicit_mask;
                self.depth = 2;
                let mut all_ok = true;
                for &stmt in &self.stmts[start..end] {
                    if !self.check_node(ast, stmt, Some(body)) {
                        all_ok = false;
                        break;
                    }
                }
                self.iife_header = None;
                self.implicit_mask = 0;
                self.depth = 0;
                all_ok
            }
            NormalUnitKind::PostVisitName(name, parent) => self.check_name_only(ast, name, parent),
        };
        if !ok {
            // Reset stack state before returning Err so checker stays clean if reused serially.
            self.pop_to(0);
            self.scope_decls.clear();
            self.decl_frames.clear();
            return Err(());
        }
        Ok(std::mem::take(&mut self.events))
    }

    #[inline]
    fn push_local(&mut self, name: &'a JsString) {
        *self.local_counts.entry(name).or_default() += 1;
        self.undo_log.push(name);
    }

    #[inline]
    fn pop_to(&mut self, mark: usize) {
        while self.undo_log.len() > mark {
            let name = self.undo_log.pop().unwrap();
            if let Some(count) = self.local_counts.get_mut(name) {
                *count -= 1;
            }
        }
    }

    fn push_decl_frame(
        &mut self,
        is_fn_or_fn_block: bool,
        is_arrow_fn_or_block: bool,
        is_fn_block: bool,
        track_params: bool,
    ) {
        self.decl_frames.push(ScopeDeclFrame {
            mark: self.scope_decls.len(),
            big_map: None,
            is_fn_or_fn_block,
            is_arrow_fn_or_block,
            is_fn_block,
            param_names: track_params.then(LookupSet::default),
        });
    }

    fn pop_decl_frame(&mut self) {
        if let Some(frame) = self.decl_frames.pop() {
            self.scope_decls.truncate(frame.mark);
        }
    }

    fn declare_local_var(&mut self, ast: &'a Ast, name_node: NodeId, is_param: bool) -> bool {
        let Some(name) = name_node.string_payload(ast) else {
            return false;
        };
        let decl_tok = if name_node.is_import_star(ast) {
            Token::IMPORT
        } else {
            NodeUtil::get_declaring_parent(ast, name_node).get_token(ast)
        };
        let frame_idx = self.decl_frames.len() - 1;
        let is_fn_or_fn_block = self.decl_frames[frame_idx].is_fn_or_fn_block;
        let is_arrow_fn_or_block = self.decl_frames[frame_idx].is_arrow_fn_or_block;
        let is_fn_block = self.decl_frames[frame_idx].is_fn_block;

        // Check if already declared in this scope.
        let existing = if let Some(map) = &self.decl_frames[frame_idx].big_map {
            map.get(name).copied()
        } else {
            let mark = self.decl_frames[frame_idx].mark;
            self.scope_decls[mark..]
                .iter()
                .find(|(k, _, _)| *k == name)
                .map(|&(_, tok, node)| (tok, node))
        };
        if let Some((existing_tok, existing_node)) = existing {
            if existing_node == name_node {
                return true;
            }
            if matches!(decl_tok, Token::CLASS | Token::CONST | Token::LET)
                || matches!(existing_tok, Token::CLASS | Token::CONST | Token::LET)
                || (existing_tok == Token::FUNCTION && decl_tok == Token::FUNCTION)
            {
                return false;
            }
            return true;
        }

        if is_fn_or_fn_block && *name == ARGUMENTS {
            if is_arrow_fn_or_block
                || matches!(decl_tok, Token::CLASS | Token::CONST | Token::LET)
                || !(NodeUtil::is_name_declaration(ast, name_node.get_parent(ast))
                    && name_node.is_name(ast))
            {
                return false;
            }
            return true;
        }

        if is_fn_block
            && frame_idx > 0
            && self.decl_frames[frame_idx - 1]
                .param_names
                .as_ref()
                .is_some_and(|pp| pp.contains(name))
        {
            if matches!(decl_tok, Token::CLASS | Token::CONST | Token::LET) {
                return false;
            }
            return true;
        }

        let frame = &mut self.decl_frames[frame_idx];
        if let Some(map) = &mut frame.big_map {
            map.insert(name, (decl_tok, name_node));
        } else {
            self.scope_decls.push((name, decl_tok, name_node));
            if self.scope_decls.len() - frame.mark > LOCAL_DECL_LINEAR_LIMIT {
                let mut map = LookupMap::with_capacity(LOCAL_DECL_LINEAR_LIMIT * 2);
                for &(k, tok, node) in &self.scope_decls[frame.mark..] {
                    map.insert(k, (tok, node));
                }
                self.scope_decls.truncate(frame.mark);
                frame.big_map = Some(map);
            }
        }
        if is_param && let Some(pp) = &mut frame.param_names {
            pp.insert(name);
        }
        self.push_local(name);
        true
    }

    fn declare_lhs(&mut self, ast: &'a Ast, n: NodeId, is_param: bool) -> bool {
        if n.has_one_child(ast)
            && let Some(first) = n.get_first_child(ast)
            && first.is_name(ast)
        {
            return self.declare_local_var(ast, first, is_param);
        }
        let mut valid = true;
        NodeUtil::visit_lhs_nodes_in_node_readonly(ast, n, &mut |lhs| {
            if !valid {
                return;
            }
            if !(lhs.is_name(ast) || lhs.is_import_star(ast)) {
                valid = false;
                return;
            }
            if !self.declare_local_var(ast, lhs, is_param) {
                valid = false;
            }
        });
        valid
    }

    fn scan_vars(
        &mut self,
        ast: &'a Ast,
        scope_root: NodeId,
        n: NodeId,
        hoist: bool,
        block: bool,
    ) -> bool {
        match n.get_token(ast) {
            Token::VAR => {
                if hoist && !self.declare_lhs(ast, n, false) {
                    return false;
                }
                return true;
            }
            Token::LET | Token::CONST => {
                if block && !self.declare_lhs(ast, n, false) {
                    return false;
                }
                return true;
            }
            Token::IMPORT => {
                if !hoist {
                    return false;
                }
                return self.declare_lhs(ast, n, false);
            }
            Token::EXPORT => {
                let Some(decl) = n.get_first_child(ast) else {
                    return false;
                };
                return self.scan_vars(ast, scope_root, decl, hoist, block);
            }
            Token::FUNCTION => {
                if NodeUtil::is_function_expression(ast, n) || !block {
                    return true;
                }
                let Some(fn_name) = n.get_first_child(ast) else {
                    return false;
                };
                let Some(s) = fn_name.string_payload(ast) else {
                    return false;
                };
                if !s.is_empty() && !self.declare_local_var(ast, fn_name, false) {
                    return false;
                }
                return true;
            }
            Token::CLASS => {
                if NodeUtil::is_class_expression(ast, n) || !block {
                    return true;
                }
                let Some(class_name) = n.get_first_child(ast) else {
                    return false;
                };
                let Some(s) = class_name.string_payload(ast) else {
                    return false;
                };
                if !s.is_empty() && !self.declare_local_var(ast, class_name, false) {
                    return false;
                }
                return true;
            }
            Token::CATCH => {
                if !n.has_two_children(ast) {
                    return false;
                }
                if block && !self.declare_lhs(ast, n, false) {
                    return false;
                }
                let Some(catch_block) = n.get_second_child(ast) else {
                    return false;
                };
                return self.scan_vars(ast, scope_root, catch_block, hoist, block);
            }
            Token::MODULE_BODY if n != scope_root => return false,
            _ => {}
        }

        let is_block_start = block && n == scope_root;
        let entering_new_block = !is_block_start && NodeUtil::creates_block_scope(ast, n);
        if entering_new_block && !hoist {
            return true;
        }
        if NodeUtil::is_shallow_statement_tree(ast, Some(n)) {
            let child_block = if entering_new_block { false } else { block };
            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                if !self.scan_vars(ast, scope_root, c, hoist, child_block) {
                    return false;
                }
                child = c.get_next(ast);
            }
        }
        true
    }

    #[inline]
    fn is_declared_locally(&self, name: &JsString) -> bool {
        if self.local_counts.get(name).copied().unwrap_or(0) > 0 {
            return true;
        }
        if let Some(h) = self.iife_header
            && h.locals.contains(name)
        {
            return true;
        }
        match ImplicitVar::of(name) {
            Some(ImplicitVar::ARGUMENTS) => self.implicit_mask & IMPLICIT_ARGUMENTS != 0,
            Some(ImplicitVar::THIS | ImplicitVar::SUPER) => {
                self.implicit_mask & IMPLICIT_THIS_SUPER != 0
            }
            Some(ImplicitVar::EXPORTS) => self.implicit_mask & IMPLICIT_EXPORTS != 0,
            None => false,
        }
    }

    #[inline]
    fn check_name_only(&mut self, ast: &'a Ast, n: NodeId, parent: Option<NodeId>) -> bool {
        let Some(s) = n.string_payload(ast) else {
            return false;
        };
        if s.is_empty() {
            return parent.is_some_and(|p| {
                NodeUtil::is_function_expression(ast, p) || NodeUtil::is_method_declaration(ast, p)
            });
        }
        if n.is_private_identifier(ast) {
            return parent.is_some_and(|p| p.is_in(ast) && n.is_first_child_of(ast, Some(p)));
        }
        if self.is_declared_locally(s) {
            return true;
        }
        if let Some(meta) = self.global_vars.get(s) {
            if meta.is_weak_implicit_goog && VarCheck::strength_of(ast, n) == SourceKind::STRONG {
                if self.strict_extern_check && self.curr_input.is_none() {
                    return false;
                }
                self.events.push(VarCheckEvent::WeakGoogRef {
                    node: n,
                    script_is_extern: self.curr_is_extern,
                });
                return true;
            }
            let (Some(curr_input), Some(var_input)) = (self.curr_input, meta.input.as_ref()) else {
                return true;
            };
            if curr_input == var_input {
                return true;
            }
            let (Some(curr_chunk), Some(var_chunk)) = (self.curr_chunk, meta.chunk.as_ref()) else {
                return true;
            };
            if curr_chunk == var_chunk {
                return true;
            }
            let Some(cg) = self.chunk_graph else {
                return false;
            };
            let curr_depends_on_var = cg.depends_on(curr_chunk, var_chunk);
            if var_chunk.is_weak() || !curr_depends_on_var {
                if var_chunk.is_weak() && self.strict_extern_check && self.curr_input.is_none() {
                    return false;
                }
                self.events.push(VarCheckEvent::CrossChunkIssue {
                    node: n,
                    curr_chunk: curr_chunk.clone(),
                    var_chunk: var_chunk.clone(),
                    in_global_scope: self.depth == 0,
                    script_is_extern: self.curr_is_extern,
                });
            }
            return true;
        }
        if parent.is_some_and(|p| {
            (NodeUtil::is_function_expression(ast, p) || NodeUtil::is_class_expression(ast, p))
                && n.is_first_child_of(ast, Some(p))
        }) {
            return true;
        }
        if NodeUtil::is_nonlocal_module_export_name(ast, n) {
            return true;
        }
        if self.strict_extern_check && self.curr_input.is_none() {
            return false;
        }
        if self.seen_undeclared.insert(s) {
            self.events.push(VarCheckEvent::UndeclaredRef {
                node: n,
                script_is_extern: self.curr_is_extern,
            });
        }
        true
    }

    fn check_node(&mut self, ast: &'a Ast, n: NodeId, parent: Option<NodeId>) -> bool {
        match n.get_token(ast) {
            Token::NAME => {
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    if !self.check_node(ast, c, Some(n)) {
                        return false;
                    }
                    child = c.get_next(ast);
                }
                self.check_name_only(ast, n, parent)
            }
            Token::FUNCTION => {
                let Some(fn_name) = n.get_first_child(ast) else {
                    return false;
                };
                let Some(args) = fn_name.get_next(ast) else {
                    return false;
                };
                let Some(body) = args.get_next(ast) else {
                    return false;
                };
                if !args.is_param_list(ast) {
                    return false;
                }
                let is_decl = parent.is_some() && NodeUtil::is_function_declaration(ast, n);
                if is_decl && !self.check_node(ast, fn_name, Some(n)) {
                    return false;
                }
                let mark = self.undo_log.len();
                let prev_implicit = self.implicit_mask;
                let is_arrow = n.is_arrow_function(ast);
                if !is_arrow {
                    self.implicit_mask |= IMPLICIT_ARGUMENTS | IMPLICIT_THIS_SUPER;
                }
                self.depth += 1;
                self.push_decl_frame(true, is_arrow, false, args.has_children(ast));
                let mut valid = self.declare_lhs(ast, args, true);
                if valid && NodeUtil::is_function_expression(ast, n) {
                    if let Some(s) = fn_name.string_payload(ast) {
                        if !s.is_empty() {
                            valid = self.declare_local_var(ast, fn_name, false);
                        }
                    } else {
                        valid = false;
                    }
                }
                if valid && !is_decl {
                    valid = self.check_node(ast, fn_name, Some(n));
                }
                if valid {
                    valid = self.check_node(ast, args, Some(n));
                }
                if valid {
                    valid = self.check_node(ast, body, Some(n));
                }
                self.pop_decl_frame();
                self.depth -= 1;
                self.implicit_mask = prev_implicit;
                self.pop_to(mark);
                valid
            }
            Token::CLASS => {
                let Some(class_name) = n.get_first_child(ast) else {
                    return false;
                };
                let Some(extends_clause) = class_name.get_next(ast) else {
                    return false;
                };
                let Some(body) = extends_clause.get_next(ast) else {
                    return false;
                };
                let is_expr = NodeUtil::is_class_expression(ast, n);
                if !self.check_node(ast, extends_clause, Some(n)) {
                    return false;
                }
                if !is_expr && !self.check_node(ast, class_name, Some(n)) {
                    return false;
                }
                let mark = self.undo_log.len();
                self.depth += 1;
                self.push_decl_frame(false, false, false, false);
                let mut valid = true;
                if is_expr && !class_name.is_empty(ast) {
                    valid = self.declare_local_var(ast, class_name, false);
                }
                if valid && is_expr {
                    valid = self.check_node(ast, class_name, Some(n));
                }
                if valid {
                    valid = self.check_node(ast, body, Some(n));
                }
                self.pop_decl_frame();
                self.depth -= 1;
                self.pop_to(mark);
                valid
            }
            Token::CLASS_MEMBERS => {
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    if c.is_computed_prop(ast) || c.is_computed_field_def(ast) {
                        let Some(key) = c.get_first_child(ast) else {
                            return false;
                        };
                        if !self.check_node(ast, key, Some(c)) {
                            return false;
                        }
                    }
                    child = c.get_next(ast);
                }
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    match c.get_token(ast) {
                        Token::COMPUTED_PROP => {
                            let Some(val) = c.get_last_child(ast) else {
                                return false;
                            };
                            if !self.check_node(ast, val, Some(c)) {
                                return false;
                            }
                        }
                        Token::COMPUTED_FIELD_DEF => {
                            if c.has_two_children(ast) {
                                let prev = self.implicit_mask;
                                self.implicit_mask |= IMPLICIT_THIS_SUPER;
                                self.depth += 1;
                                let ok =
                                    self.check_node(ast, c.get_last_child(ast).unwrap(), Some(c));
                                self.depth -= 1;
                                self.implicit_mask = prev;
                                if !ok {
                                    return false;
                                }
                            }
                        }
                        Token::MEMBER_FIELD_DEF => {
                            if let Some(init) = c.get_first_child(ast) {
                                let prev = self.implicit_mask;
                                self.implicit_mask |= IMPLICIT_THIS_SUPER;
                                self.depth += 1;
                                let ok = self.check_node(ast, init, Some(c));
                                self.depth -= 1;
                                self.implicit_mask = prev;
                                if !ok {
                                    return false;
                                }
                            }
                        }
                        _ => {
                            if !self.check_node(ast, c, Some(n)) {
                                return false;
                            }
                        }
                    }
                    child = c.get_next(ast);
                }
                true
            }
            Token::MODULE_BODY => {
                let mark = self.undo_log.len();
                let prev_implicit = self.implicit_mask;
                if parent.is_some_and(|p| p.get_boolean_prop(ast, NodeId::GOOG_MODULE)) {
                    self.implicit_mask |= IMPLICIT_EXPORTS;
                }
                self.depth += 1;
                self.push_decl_frame(false, false, false, false);
                let mut valid = self.scan_vars(ast, n, n, true, true);
                if valid {
                    let mut child = n.get_first_child(ast);
                    while let Some(c) = child {
                        if !self.check_node(ast, c, Some(n)) {
                            valid = false;
                            break;
                        }
                        child = c.get_next(ast);
                    }
                }
                self.pop_decl_frame();
                self.depth -= 1;
                self.implicit_mask = prev_implicit;
                self.pop_to(mark);
                valid
            }
            Token::BLOCK
            | Token::FOR
            | Token::FOR_IN
            | Token::FOR_OF
            | Token::FOR_AWAIT_OF
            | Token::SWITCH_BODY
                if NodeUtil::creates_block_scope(ast, n) =>
            {
                let mark = self.undo_log.len();
                let prev_implicit = self.implicit_mask;
                let is_static_block = n.is_block(ast) && NodeUtil::is_class_static_block(ast, n);
                let is_fn_block = n.is_block(ast) && NodeUtil::is_function_block(ast, n);
                let hoist = is_static_block || is_fn_block;
                let is_arrow_block = is_fn_block
                    && parent.is_some_and(|p| p.is_function(ast) && p.is_arrow_function(ast));
                if is_static_block {
                    self.implicit_mask |= IMPLICIT_THIS_SUPER;
                }
                self.depth += 1;
                self.push_decl_frame(is_fn_block, is_arrow_block, is_fn_block, false);
                let mut valid = self.scan_vars(ast, n, n, hoist, true);
                if valid {
                    let mut child = n.get_first_child(ast);
                    while let Some(c) = child {
                        if !self.check_node(ast, c, Some(n)) {
                            valid = false;
                            break;
                        }
                        child = c.get_next(ast);
                    }
                }
                self.pop_decl_frame();
                self.depth -= 1;
                self.implicit_mask = prev_implicit;
                self.pop_to(mark);
                valid
            }
            _ => {
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    if !self.check_node(ast, c, Some(n)) {
                        return false;
                    }
                    child = c.get_next(ast);
                }
                true
            }
        }
    }
}

struct ValidityChecker<'a> {
    global_vars: &'a LookupSet<JsString>,
    weak_implicit_goog: &'a LookupSet<JsString>,
    headers: &'a [Arc<IifeVarCheckHeader>],
    iife_header: Option<&'a IifeVarCheckHeader>,
    local_counts: LookupMap<&'a JsString, u32>,
    undo_log: Vec<&'a JsString>,
    implicit_mask: u8,
}

impl<'a> ValidityChecker<'a> {
    fn new(
        global_vars: &'a LookupSet<JsString>,
        weak_implicit_goog: &'a LookupSet<JsString>,
        headers: &'a [Arc<IifeVarCheckHeader>],
    ) -> Self {
        Self {
            global_vars,
            weak_implicit_goog,
            headers,
            iife_header: None,
            local_counts: LookupMap::default(),
            undo_log: Vec::new(),
            implicit_mask: 0,
        }
    }

    fn check_unit(&mut self, ast: &'a Ast, unit: &NormalCheckUnit, stmts: &[NodeId]) -> bool {
        self.iife_header = None;
        self.implicit_mask = 0;
        match unit.kind {
            NormalUnitKind::Subtree(node, parent) => self.check_node(ast, node, parent),
            NormalUnitKind::StmtSlice(script, start, end) => {
                for &stmt in &stmts[start..end] {
                    if !self.check_node(ast, stmt, Some(script)) {
                        return false;
                    }
                }
                true
            }
            NormalUnitKind::IifeBodySlice {
                header_idx,
                body,
                start,
                end,
            } => {
                let h = &self.headers[header_idx];
                self.iife_header = Some(h);
                self.implicit_mask = h.implicit_mask;
                for &stmt in &stmts[start..end] {
                    if !self.check_node(ast, stmt, Some(body)) {
                        self.iife_header = None;
                        self.implicit_mask = 0;
                        return false;
                    }
                }
                self.iife_header = None;
                self.implicit_mask = 0;
                true
            }
            NormalUnitKind::PostVisitName(name, parent) => {
                let Some(s) = name.string_payload(ast) else {
                    return false;
                };
                if s.is_empty() {
                    return parent.is_some_and(|p| {
                        NodeUtil::is_function_expression(ast, p)
                            || NodeUtil::is_method_declaration(ast, p)
                    });
                }
                if self.is_declared_locally(s) {
                    return true;
                }
                if self.global_vars.contains(s) {
                    return !(!self.weak_implicit_goog.is_empty()
                        && self.weak_implicit_goog.contains(s)
                        && VarCheck::strength_of(ast, name) == SourceKind::STRONG);
                }
                false
            }
        }
    }

    #[inline]
    fn push_local(&mut self, name: &'a JsString) {
        *self.local_counts.entry(name).or_default() += 1;
        self.undo_log.push(name);
    }

    #[inline]
    fn pop_to(&mut self, mark: usize) {
        while self.undo_log.len() > mark {
            let name = self.undo_log.pop().unwrap();
            if let Some(count) = self.local_counts.get_mut(name) {
                *count -= 1;
            }
        }
    }

    fn declare_lhs(&mut self, ast: &'a Ast, n: NodeId) -> bool {
        if n.has_one_child(ast)
            && let Some(first) = n.get_first_child(ast)
            && first.is_name(ast)
        {
            let Some(s) = first.string_payload(ast) else {
                return false;
            };
            self.push_local(s);
            return true;
        }
        let mut valid = true;
        NodeUtil::visit_lhs_nodes_in_node_readonly(ast, n, &mut |lhs| {
            if !valid {
                return;
            }
            if !(lhs.is_name(ast) || lhs.is_import_star(ast)) {
                valid = false;
                return;
            }
            let Some(s) = lhs.string_payload(ast) else {
                valid = false;
                return;
            };
            self.push_local(s);
        });
        valid
    }

    /// Mirrors `SyntacticScopeCreator.ScopeScanner#scanVars`.
    fn scan_vars(
        &mut self,
        ast: &'a Ast,
        scope_root: NodeId,
        n: NodeId,
        hoist: bool,
        block: bool,
    ) -> bool {
        match n.get_token(ast) {
            Token::VAR => {
                if hoist && !self.declare_lhs(ast, n) {
                    return false;
                }
                return true;
            }
            Token::LET | Token::CONST => {
                if block && !self.declare_lhs(ast, n) {
                    return false;
                }
                return true;
            }
            Token::IMPORT => {
                if !hoist {
                    return false;
                }
                return self.declare_lhs(ast, n);
            }
            Token::EXPORT => {
                let Some(decl) = n.get_first_child(ast) else {
                    return false;
                };
                return self.scan_vars(ast, scope_root, decl, hoist, block);
            }
            Token::FUNCTION => {
                if NodeUtil::is_function_expression(ast, n) || !block {
                    return true;
                }
                let Some(fn_name) = n.get_first_child(ast) else {
                    return false;
                };
                let Some(s) = fn_name.string_payload(ast) else {
                    return false;
                };
                if !s.is_empty() {
                    self.push_local(s);
                }
                return true;
            }
            Token::CLASS => {
                if NodeUtil::is_class_expression(ast, n) || !block {
                    return true;
                }
                let Some(class_name) = n.get_first_child(ast) else {
                    return false;
                };
                let Some(s) = class_name.string_payload(ast) else {
                    return false;
                };
                if !s.is_empty() {
                    self.push_local(s);
                }
                return true;
            }
            Token::CATCH => {
                if !n.has_two_children(ast) {
                    return false;
                }
                if block && !self.declare_lhs(ast, n) {
                    return false;
                }
                let Some(catch_block) = n.get_second_child(ast) else {
                    return false;
                };
                return self.scan_vars(ast, scope_root, catch_block, hoist, block);
            }
            Token::MODULE_BODY if n != scope_root => {
                return false;
            }
            _ => {}
        }

        let is_block_start = block && n == scope_root;
        let entering_new_block = !is_block_start && NodeUtil::creates_block_scope(ast, n);
        if entering_new_block && !hoist {
            return true;
        }
        if NodeUtil::is_shallow_statement_tree(ast, Some(n)) {
            let child_block = if entering_new_block { false } else { block };
            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                if !self.scan_vars(ast, scope_root, c, hoist, child_block) {
                    return false;
                }
                child = c.get_next(ast);
            }
        }
        true
    }

    #[inline]
    fn is_declared_locally(&self, name: &JsString) -> bool {
        if self.local_counts.get(name).copied().unwrap_or(0) > 0 {
            return true;
        }
        if let Some(h) = self.iife_header
            && h.locals.contains(name)
        {
            return true;
        }
        match ImplicitVar::of(name) {
            Some(ImplicitVar::ARGUMENTS) => self.implicit_mask & IMPLICIT_ARGUMENTS != 0,
            Some(ImplicitVar::THIS | ImplicitVar::SUPER) => {
                self.implicit_mask & IMPLICIT_THIS_SUPER != 0
            }
            Some(ImplicitVar::EXPORTS) => self.implicit_mask & IMPLICIT_EXPORTS != 0,
            None => false,
        }
    }

    fn check_node(&mut self, ast: &'a Ast, n: NodeId, parent: Option<NodeId>) -> bool {
        match n.get_token(ast) {
            Token::NAME => {
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    if !self.check_node(ast, c, Some(n)) {
                        return false;
                    }
                    child = c.get_next(ast);
                }
                let Some(s) = n.string_payload(ast) else {
                    return false;
                };
                if s.is_empty() {
                    return parent.is_some_and(|p| {
                        NodeUtil::is_function_expression(ast, p)
                            || NodeUtil::is_method_declaration(ast, p)
                    });
                }
                if n.is_private_identifier(ast) {
                    return parent
                        .is_some_and(|p| p.is_in(ast) && n.is_first_child_of(ast, Some(p)));
                }
                if self.is_declared_locally(s) {
                    return true;
                }
                if self.global_vars.contains(s) {
                    if !self.weak_implicit_goog.is_empty()
                        && self.weak_implicit_goog.contains(s)
                        && VarCheck::strength_of(ast, n) == SourceKind::STRONG
                    {
                        return false;
                    }
                    return true;
                }
                if parent.is_some_and(|p| {
                    (NodeUtil::is_function_expression(ast, p)
                        || NodeUtil::is_class_expression(ast, p))
                        && n.is_first_child_of(ast, Some(p))
                }) {
                    return true;
                }
                NodeUtil::is_nonlocal_module_export_name(ast, n)
            }
            Token::FUNCTION => {
                let Some(fn_name) = n.get_first_child(ast) else {
                    return false;
                };
                let Some(args) = fn_name.get_next(ast) else {
                    return false;
                };
                let Some(body) = args.get_next(ast) else {
                    return false;
                };
                if !args.is_param_list(ast) {
                    return false;
                }
                let is_decl = parent.is_some() && NodeUtil::is_function_declaration(ast, n);
                if is_decl && !self.check_node(ast, fn_name, Some(n)) {
                    return false;
                }
                let mark = self.undo_log.len();
                let prev_implicit = self.implicit_mask;
                if !n.is_arrow_function(ast) {
                    self.implicit_mask |= IMPLICIT_ARGUMENTS | IMPLICIT_THIS_SUPER;
                }
                let mut valid = self.declare_lhs(ast, args);
                if valid && NodeUtil::is_function_expression(ast, n) {
                    if let Some(s) = fn_name.string_payload(ast) {
                        if !s.is_empty() {
                            self.push_local(s);
                        }
                    } else {
                        valid = false;
                    }
                }
                if valid && !is_decl {
                    valid = self.check_node(ast, fn_name, Some(n));
                }
                if valid {
                    valid = self.check_node(ast, args, Some(n));
                }
                if valid {
                    valid = self.check_node(ast, body, Some(n));
                }
                self.implicit_mask = prev_implicit;
                self.pop_to(mark);
                valid
            }
            Token::CLASS => {
                let Some(class_name) = n.get_first_child(ast) else {
                    return false;
                };
                let Some(extends_clause) = class_name.get_next(ast) else {
                    return false;
                };
                let Some(body) = extends_clause.get_next(ast) else {
                    return false;
                };
                let is_expr = NodeUtil::is_class_expression(ast, n);
                if !self.check_node(ast, extends_clause, Some(n)) {
                    return false;
                }
                if !is_expr && !self.check_node(ast, class_name, Some(n)) {
                    return false;
                }
                let mark = self.undo_log.len();
                let mut valid = true;
                if is_expr && !class_name.is_empty(ast) {
                    if let Some(s) = class_name.string_payload(ast) {
                        self.push_local(s);
                    } else {
                        valid = false;
                    }
                }
                if valid && is_expr {
                    valid = self.check_node(ast, class_name, Some(n));
                }
                if valid {
                    valid = self.check_node(ast, body, Some(n));
                }
                self.pop_to(mark);
                valid
            }
            Token::CLASS_MEMBERS => {
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    if c.is_computed_prop(ast) || c.is_computed_field_def(ast) {
                        let Some(key) = c.get_first_child(ast) else {
                            return false;
                        };
                        if !self.check_node(ast, key, Some(c)) {
                            return false;
                        }
                    }
                    child = c.get_next(ast);
                }
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    match c.get_token(ast) {
                        Token::COMPUTED_PROP => {
                            let Some(val) = c.get_last_child(ast) else {
                                return false;
                            };
                            if !self.check_node(ast, val, Some(c)) {
                                return false;
                            }
                        }
                        Token::COMPUTED_FIELD_DEF => {
                            if c.has_two_children(ast) {
                                let prev = self.implicit_mask;
                                self.implicit_mask |= IMPLICIT_THIS_SUPER;
                                let ok =
                                    self.check_node(ast, c.get_last_child(ast).unwrap(), Some(c));
                                self.implicit_mask = prev;
                                if !ok {
                                    return false;
                                }
                            }
                        }
                        Token::MEMBER_FIELD_DEF => {
                            if let Some(init) = c.get_first_child(ast) {
                                let prev = self.implicit_mask;
                                self.implicit_mask |= IMPLICIT_THIS_SUPER;
                                let ok = self.check_node(ast, init, Some(c));
                                self.implicit_mask = prev;
                                if !ok {
                                    return false;
                                }
                            }
                        }
                        _ => {
                            if !self.check_node(ast, c, Some(n)) {
                                return false;
                            }
                        }
                    }
                    child = c.get_next(ast);
                }
                true
            }
            Token::MODULE_BODY => {
                let mark = self.undo_log.len();
                let prev_implicit = self.implicit_mask;
                if parent.is_some_and(|p| p.get_boolean_prop(ast, NodeId::GOOG_MODULE)) {
                    self.implicit_mask |= IMPLICIT_EXPORTS;
                }
                let mut valid = self.scan_vars(ast, n, n, true, true);
                if valid {
                    let mut child = n.get_first_child(ast);
                    while let Some(c) = child {
                        if !self.check_node(ast, c, Some(n)) {
                            valid = false;
                            break;
                        }
                        child = c.get_next(ast);
                    }
                }
                self.implicit_mask = prev_implicit;
                self.pop_to(mark);
                valid
            }
            Token::BLOCK
            | Token::FOR
            | Token::FOR_IN
            | Token::FOR_OF
            | Token::FOR_AWAIT_OF
            | Token::SWITCH_BODY
                if NodeUtil::creates_block_scope(ast, n) =>
            {
                let mark = self.undo_log.len();
                let prev_implicit = self.implicit_mask;
                let is_static_block = n.is_block(ast) && NodeUtil::is_class_static_block(ast, n);
                let hoist =
                    is_static_block || (n.is_block(ast) && NodeUtil::is_function_block(ast, n));
                if is_static_block {
                    self.implicit_mask |= IMPLICIT_THIS_SUPER;
                }
                let mut valid = self.scan_vars(ast, n, n, hoist, true);
                if valid {
                    let mut child = n.get_first_child(ast);
                    while let Some(c) = child {
                        if !self.check_node(ast, c, Some(n)) {
                            valid = false;
                            break;
                        }
                        child = c.get_next(ast);
                    }
                }
                self.implicit_mask = prev_implicit;
                self.pop_to(mark);
                valid
            }
            _ => {
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    if !self.check_node(ast, c, Some(n)) {
                        return false;
                    }
                    child = c.get_next(ast);
                }
                true
            }
        }
    }
}

impl Callback for VarCheck {
    // port: VarCheck#shouldTraverse
    fn should_traverse(
        &mut self,
        _t: &mut NodeTraversal<'_>,
        _n: NodeId,
        _parent: Option<NodeId>,
    ) -> bool {
        true
    }

    /// Rust-only (performance divergence): Java visits every NAME of the bundled externs. In an
    /// unchanged bundled prefix with plain statements every function is a stub with distinct
    /// plain parameters (its scopes declare each name once, so the redeclaration handler is not
    /// called), its parameters resolve in their own scope and in their own input, and the
    /// remaining names are `extern_referenced_names`, resolved in the global scope. When the
    /// global scope declares all of them, `checkName` finds every var and reports nothing: an
    /// extern input belongs to no chunk, and a NAME in an extern file is not a strong use of a weak
    /// implicit goog namespace. The same holds for the statements DeclaredGlobalExternsOnWindow
    /// appended to the script; others are visited as usual.
    fn should_traverse_script(
        &mut self,
        t: &mut NodeTraversal<'_>,
        script: NodeId,
        parent: Option<NodeId>,
    ) -> bool {
        if *crate::variable_reference_check::SKIP_BUNDLED_EXTERNS
            && t.in_global_scope()
            && let Some(record) = t.bundled_script(script, SnapshotUse::SyntaxAndNonParamNames)
            && record.data.has_plain_statements()
        {
            // Java makes the global scope at the first NAME of the first script it visits, and
            // reports nothing between entering the script and that NAME.
            t.get_scope();
            if t.global_declares_names_of(&record) {
                t.traverse_script_suffix(script, parent, record.rest, self);
                return false;
            }
        }
        self.should_traverse(t, script, parent)
    }

    // port: VarCheck#visit
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, parent: Option<NodeId>) {
        if n.is_name(t) {
            self.check_name(t, n, parent);
        }
    }

    fn as_scoped_callback(&mut self) -> Option<&mut dyn ScopedCallback> {
        Some(self)
    }
}

impl ScopedCallback for VarCheck {
    // port: VarCheck#enterScope
    fn enter_scope(&mut self, _t: &mut NodeTraversal<'_>) {}

    // port: VarCheck#exitScope
    fn exit_scope(&mut self, t: &mut NodeTraversal<'_>) {
        if !self.validity_check && !self.skip_required_symbols_on_exit && t.in_global_scope() {
            let scope = t.get_scope();
            // Add symbols that are known to be needed to the standard injected code (polyfills,
            // etc).
            for required_symbol in REQUIRED_SYMBOLS {
                let var = scope.get_var(t.get_compiler(), required_symbol);
                if var.is_none() {
                    self.undefined_names_from_externs
                        .insert(JsString::from(required_symbol));
                }
            }
        }
    }
}

/// A check for name references in the externs inputs. These used to prevent a variable from
/// getting renamed, but no longer have any effect.
struct NameRefInExternsCheck<'a> {
    undefined_names_from_externs: &'a mut IndexSet<JsString>,
}

// port: VarCheck#googForwardDeclare
/// Rust-only: Java's static node lives in an arena of its own (as CheckClosureImports' node
/// constants do), not in the compilation's, so that a compilation's arena only holds nodes of its
/// code; it is matched with `Node#matchesQualifiedName(Node)` across the two arenas.
static GOOG_FORWARD_DECLARE: LazyLock<(Ast, NodeId)> = LazyLock::new(|| {
    let mut ast = Ast::new();
    let goog = IR::name(&mut ast, "goog");
    let node = IR::getprop(&mut ast, goog, "forwardDeclare");
    (ast, node)
});

impl Callback for NameRefInExternsCheck<'_> {
    // port: VarCheck.NameRefInExternsCheck#shouldTraverse
    fn should_traverse(
        &mut self,
        t: &mut NodeTraversal<'_>,
        n: NodeId,
        _parent: Option<NodeId>,
    ) -> bool {
        // Type summaries are generated from code rather than hand-written,
        // so warning about name references there would usually not be helpful.
        !n.is_script(t) || !NodeUtil::is_from_type_summary(t, n)
    }

    fn should_traverse_script(
        &mut self,
        t: &mut NodeTraversal<'_>,
        script: NodeId,
        parent: Option<NodeId>,
    ) -> bool {
        if NodeUtil::is_from_type_summary(t, script) {
            return false;
        }
        let Some(record) = t.bundled_script(script, SnapshotUse::SyntaxAndNames) else {
            return true;
        };
        let Some(roots) = record.data.global_property_roots else {
            return true;
        };
        if !roots.is_empty() && !t.global_declares_all(roots) {
            return true;
        }
        // `visit` accepts X in the generated `window.X = X;` as it does in Java, and the root of
        // the Y.Z in `window.X = Y.Z;` is one in `var X = Y.Z;` too. That leaves `window`.
        let rest = if t.global_declares_all(&["window"]) {
            record.rest
        } else {
            record.generated.or(record.rest)
        };
        t.traverse_script_suffix(script, parent, rest, self);
        false
    }

    // port: VarCheck.NameRefInExternsCheck#visit
    #[allow(clippy::collapsible_match)] // Retain Java control flow.
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, parent: Option<NodeId>) {
        if n.is_name(t) {
            let parent = parent.unwrap();
            match parent.get_token(t) {
                Token::VAR
                | Token::LET
                | Token::CONST
                | Token::FUNCTION
                | Token::CLASS
                | Token::PARAM_LIST
                | Token::DEFAULT_VALUE
                | Token::ITER_REST
                | Token::OBJECT_REST
                | Token::ARRAY_PATTERN => {
                    // These are okay.
                    return;
                }
                Token::STRING_KEY => {
                    if parent.get_parent(t).unwrap().is_object_pattern(t) {
                        return;
                    }
                }
                Token::GETPROP => {
                    if Some(n) == parent.get_first_child(t) {
                        let scope = t.get_scope();
                        let name = n.get_string(t);
                        let var = scope.get_var(t.get_compiler(), name);
                        if var.is_some() {
                            return;
                        }
                        if matches_qualified_name_pattern(
                            t,
                            parent,
                            &GOOG_FORWARD_DECLARE.0,
                            GOOG_FORWARD_DECLARE.1,
                        ) {
                            // Allow using `goog.forwardDeclare` in the externs without an externs
                            // definition of goog.
                            return;
                        }
                        let name = n.get_string(t);
                        t.report(n, &UNDEFINED_EXTERN_VAR_ERROR, &[&name.to_string()]);
                        self.undefined_names_from_externs.insert(name);
                    }
                    return;
                }
                Token::ASSIGN => {
                    // Don't warn for the "window.foo = foo;" nodes added by
                    // DeclaredGlobalExternsOnWindow, nor for alias declarations
                    // of the form "/** @const */ ns.Foo = Bar;"
                    if Some(n) == parent.get_last_child(t)
                        && n.is_qualified_name(t)
                        && parent.get_first_child(t).unwrap().is_qualified_name(t)
                    {
                        return;
                    }
                }
                Token::NAME => {
                    // Don't warn for simple var assignments "/** @const */ var foo = bar;"
                    // They are used to infer the types of namespace aliases.
                    if NodeUtil::is_name_declaration(t, parent.get_parent(t)) {
                        return;
                    }
                }
                Token::OR => {
                    // Don't warn for namespace declarations: "/** @const */ var ns = ns || {};"
                    if NodeUtil::is_namespace_decl(t, parent.get_parent(t).unwrap()) {
                        return;
                    }
                }
                _ => {}
            }
            let name = n.get_string(t);
            t.report(n, &NAME_REFERENCE_IN_EXTERNS_ERROR, &[&name.to_string()]);
            let scope = t.get_scope();
            let var = scope.get_var(t.get_compiler(), name.clone());
            if var.is_none() {
                self.undefined_names_from_externs.insert(name);
            }
        }
    }
}

/// The handler for duplicate declarations.
///
/// Java's VarCheck keeps the handler it gave the scope creator in its `dupHandler` field; the
/// Rust scope creator owns its handler, so the two copies share the node list.
#[derive(Clone)]
struct RedeclarationCheckHandler {
    dup_decl_nodes: Rc<RefCell<Vec<NodeId>>>,
}

impl RedeclarationCheckHandler {
    fn new() -> Self {
        Self {
            dup_decl_nodes: Rc::new(RefCell::new(Vec::new())),
        }
    }

    // port: VarCheck.RedeclarationCheckHandler#removeDuplicates
    fn remove_duplicates(&self, compiler: &mut AbstractCompiler) {
        for n in self.dup_decl_nodes.borrow().iter().copied() {
            let parent = n.get_parent(compiler);
            if let Some(parent) = parent {
                n.detach(compiler);
                compiler.report_change_to_enclosing_scope(parent);
            }
        }
    }
}

impl RedeclarationHandler for RedeclarationCheckHandler {
    // port: VarCheck.RedeclarationCheckHandler#onRedeclaration
    #[allow(clippy::collapsible_match)] // Retain Java control flow.
    fn on_redeclaration(
        &mut self,
        compiler: &mut AbstractCompiler,
        s: ScopeId,
        name: &JsString,
        n: NodeId,
        _input: Option<CompilerInput>,
    ) {
        let parent = NodeUtil::get_declaring_parent(compiler, n);
        let orig_var = s.get_var(compiler, name.clone()).unwrap();
        // origNode will be null for `arguments`, since there's no node that declares it.
        let orig_node = orig_var.get_node(compiler);
        let orig_parent =
            orig_node.map(|orig_node| NodeUtil::get_declaring_parent(compiler, orig_node));
        let name_str = name.to_string();

        match parent.get_token(compiler) {
            Token::CLASS | Token::CONST | Token::LET => {
                VarCheck::report_block_scoped_multiple_declaration(
                    compiler, n, &name_str, orig_node,
                );
                return;
            }
            _ => {}
        }

        if let Some(orig_parent) = orig_parent {
            match orig_parent.get_token(compiler) {
                Token::CLASS | Token::CONST | Token::LET => {
                    VarCheck::report_block_scoped_multiple_declaration(
                        compiler, n, &name_str, orig_node,
                    );
                    return;
                }
                Token::FUNCTION => {
                    // Redeclarations of functions in global scope are fairly common, so allow them
                    // (at least for now).
                    if !s.is_global(compiler) && parent.is_function(compiler) {
                        VarCheck::report_block_scoped_multiple_declaration(
                            compiler, n, &name_str, orig_node,
                        );
                        return;
                    }
                }
                _ => {}
            }
        }

        // Don't allow multiple variables to be declared at the top-level scope
        if s.is_global(compiler) {
            // Java dereferences origParent here (NullPointerException when it is null).
            if orig_parent.unwrap().is_catch(compiler) && parent.is_catch(compiler) {
                // Okay, both are 'catch(x)' variables.
                return;
            }

            let allow_dupe = VarCheck::has_duplicate_declaration_suppression(
                compiler,
                n,
                orig_var.get_name_node(compiler).unwrap(),
            );
            if VarCheck::is_extern_namespace(compiler, n) {
                self.dup_decl_nodes.borrow_mut().push(parent);
                return;
            }
            if !allow_dupe {
                VarCheck::report_var_multiply_declared(compiler, n, &name_str, orig_node);
            }
        } else if *name == ARGUMENTS
            && !(NodeUtil::is_name_declaration(compiler, n.get_parent(compiler))
                && n.is_name(compiler))
        {
            // Disallow shadowing "arguments" as we can't handle with our current
            // scope modeling.
            let error = JSError::make(compiler, n, &VAR_ARGUMENTS_SHADOWED_ERROR, &[]);
            compiler.report(error);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::Compiler;
    use crate::compiler_options::CompilerOptions;
    use crate::source_file::SourceFile;
    use std::sync::Arc;

    #[test]
    fn collect_global_var_names_direct_matches_syntactic_scope() {
        let extern_src = "var extVar; function extFn() {}";
        let code_src = r#"
            var topVar = 1;
            let topLet = 2;
            const topConst = 3;
            function topFn() { var innerVar = 4; }
            class TopClass {}
            var anonClass = class {};
            if (true) {
                var hoistedVar = 5;
                let blockLet = 6;
                const blockConst = 7;
                function blockFn() {}
            }
            var {destrA, nested: [destrB]} = obj;
        "#;
        let mut compiler = Compiler::new();
        let ext = Arc::new(SourceFile::from_code("externs.js", extern_src));
        let input = Arc::new(SourceFile::from_code("input.js", code_src));
        compiler.init(&[ext], &[input], CompilerOptions::new());
        compiler.parse_inputs();
        let externs = compiler.get_externs_root().unwrap();
        let root = compiler.get_js_root().unwrap();
        let global_root = externs.get_parent(&compiler).unwrap();

        let direct = collect_global_var_names_direct(&compiler.ast, global_root, externs, root)
            .expect("direct global var collection");
        let mut creator = SyntacticScopeCreator::new();
        let scope = creator.create_scope(&mut compiler, global_root, None);
        let expected: Vec<JsString> = scope
            .get_var_iterable(&compiler)
            .into_iter()
            .map(|v| v.get_name(&compiler))
            .collect();
        assert_eq!(direct.len(), expected.len());
        for name in &expected {
            assert!(direct.contains(name), "missing global var {name}");
        }
    }
}
