/*
 * Copyright 2008 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/Normalize.java.

//! Port of `Normalize.java`.
//!
//! The goal with this pass is to simplify the other passes, by making less complex statements.
//!
//! Starting with statements like: `var a = 0, b = foo();`
//!
//! Which become: `var a = 0; var b = foo();`
//!
//! The key here is only to break down things that help the other passes and can be put back
//! together in a form that is at least as small when all is said and done.
//!
//! This pass currently does the following:
//!
//! 1. Simplifies the AST by splitting var/let/const statements, moving initializers out of for
//!    loops, and converting whiles to fors.
//! 2. Makes all variable names globally unique (extern or otherwise) so that no value is ever
//!    shadowed (note: "arguments" may require special handling).
//! 3. Removes duplicate variable declarations.
//! 4. Marks constants with the IS_CONSTANT_NAME annotation.
//! 5. Rewrite body of arrow function as a block.
//! 6. Take var statements out from for-loop initializer. This: for(var a = 0;a<0;a++) {}
//!    becomes: var a = 0; for(a;a<0;a++) {}
// Preserve the Java switch cases with nested ifs.
#![allow(clippy::collapsible_match)]
use crate::{
    abstract_compiler::{AbstractCompiler, LifeCycleStage},
    ast_factory::AstFactory,
    change_tracker::ChangeTracker,
    coding_convention::CodingConvention,
    compiler_input::CompilerInput,
    compiler_pass::CompilerPass,
    make_declared_names_unique::{
        ContextualRenamer, FlatContextualRenamer, MakeDeclaredNamesUnique, is_numbered_name,
    },
    node_traversal::{Callback, NodeTraversal, ScopedCallback},
    node_util::NodeUtil,
    parallel_parse::{
        parallel_thread_count, parallel_thread_count_for_chars, root_source_chars,
        run_scoped_indexed,
    },
    rewrite_logical_assignment_operators_helper::RewriteLogicalAssignmentOperatorsHelper,
    scope::ScopeId,
    source_file::bundled_externs::ScriptNames,
    source_file::bundled_script::BundledScript,
    source_file::declarations,
    syntactic_scope_cache::SyntacticScopeCache,
    syntactic_scope_creator::{RedeclarationHandler, SyntacticScopeCreator},
};
use closure_parsing::parser::feature_set::Feature;
use closure_rhino::fast_hash::{IndexSet, LookupMap, LookupSet};
use closure_rhino::{
    check_argument, check_not_null, check_state,
    ir::IR,
    js_string::JsString,
    node::{Ast, NodeId, Prop, SnapshotUse},
    token::Token,
};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, LazyLock};

/// Rust-only (performance divergence): see `Normalize::process`.
static NORMALIZE_SCOPE_ROUND: LazyLock<bool> =
    LazyLock::new(|| std::env::var("CLOSURE_RS_NORMALIZE_SCOPE_ROUND").as_deref() != Ok("off"));

/// Rust-only (performance divergence): `CLOSURE_RS_NORMALIZE_PASS1_FAST=off` uses serial
/// `NodeTraversal` + `SyntacticScopeCreator` for Pass 1 (`NormalizeStatements` +
/// `MakeDeclaredNamesUnique`); `=verify` runs both the scope-free parallel pre-scan and serial
/// Pass 1 and asserts identical renames, `IS_CONSTANT_NAME` marks, and counter state.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pass1FastMode {
    Off,
    On,
    Verify,
}

static NORMALIZE_PASS1_FAST: LazyLock<Pass1FastMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_NORMALIZE_PASS1_FAST").as_deref() {
            Ok("off") => Pass1FastMode::Off,
            Ok("verify") => Pass1FastMode::Verify,
            _ => Pass1FastMode::On,
        },
    );

/// Rust-only (performance divergence): `CLOSURE_RS_NORMALIZE_PASS2_PARALLEL=off` uses serial
/// `NodeTraversal` + `SyntacticScopeCreator`; `=verify` runs both the `&Ast` worker path and
/// serial Pass 2 and asserts identical rewrites and `IS_CONSTANT_NAME` markings.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pass2ParallelMode {
    Off,
    On,
    Verify,
}

static NORMALIZE_PASS2_PARALLEL: LazyLock<Pass2ParallelMode> = LazyLock::new(
    || match std::env::var("CLOSURE_RS_NORMALIZE_PASS2_PARALLEL").as_deref() {
        Ok("off") => Pass2ParallelMode::Off,
        Ok("verify") => Pass2ParallelMode::Verify,
        _ => Pass2ParallelMode::On,
    },
);

pub struct Normalize {
    ast_factory: AstFactory,
    assert_on_change: bool,
}

impl Normalize {
    // port: Normalize#Normalize
    fn new(builder: Builder<'_>) -> Self {
        let assert_on_change = builder.assert_on_change;
        let ast_factory = builder.compiler.create_ast_factory();
        Self {
            ast_factory,
            assert_on_change,
        }
    }

    /// Rewrites a compound assignment to a name (`x += 1`) into a plain assignment
    /// (`x = x + 1`). Returns whether it did.
    // port: Normalize#maybeNormalizeAssignShorthand
    pub(crate) fn maybe_normalize_assign_shorthand(
        compiler: &mut AbstractCompiler,
        shorthand: NodeId,
    ) -> bool {
        if !NodeUtil::is_compound_assignment_op(compiler, shorthand)
            || NodeUtil::is_logical_assignment_op(compiler, shorthand)
            || !shorthand
                .get_first_child(compiler)
                .unwrap()
                .is_name(compiler)
        {
            return false;
        }

        check_argument!(
            shorthand.has_two_children(compiler),
            "Expected two children for shorthand assignment."
        );
        let lhs = shorthand.get_first_child(compiler).unwrap();
        let rhs = shorthand.get_second_child(compiler).unwrap();
        lhs.detach(compiler);
        rhs.detach(compiler);

        let op = NodeUtil::get_op_from_assignment_op(compiler, shorthand);
        let lhs_clone = lhs.clone_node(compiler).srcref(compiler, lhs);
        let op_node = compiler
            .new_node_with_children2(op, lhs_clone, rhs)
            .srcref(compiler, shorthand)
            .copy_type_from(compiler, shorthand);

        // Change the original ASSIGN_X to an ASSIGN.
        shorthand.set_token(compiler, Token::ASSIGN);
        lhs.copy_type_from(compiler, shorthand);
        shorthand.add_child_to_back(compiler, lhs);
        shorthand.add_child_to_back(compiler, op_node);
        true
    }

    // port: Normalize#createNormalizeForOptimizations
    pub fn create_normalize_for_optimizations(compiler: &mut AbstractCompiler) -> Normalize {
        // The default option values are the right ones for optimizations
        Self::builder(compiler).build()
    }

    // port: Normalize#builder
    pub fn builder(compiler: &mut AbstractCompiler) -> Builder<'_> {
        Builder::new(compiler)
    }

    // port: Normalize#reportCodeChange
    fn report_code_change(
        &self,
        compiler: &mut AbstractCompiler,
        change_description: &str,
        n: NodeId,
    ) {
        if self.assert_on_change {
            panic!("Normalize constraints violated:\n{change_description}");
        }
        compiler.report_change_to_enclosing_scope(n);
    }

    /// Is this a name node of a function expression?
    // port: Normalize#isFunctionExpressionNameNode
    fn is_function_expression_name_node(ast: &Ast, n: Option<NodeId>) -> bool {
        let Some(n) = n else {
            return false;
        };
        if !n.is_name(ast) {
            return false;
        }
        let Some(parent) = n.get_parent(ast) else {
            return false;
        };
        NodeUtil::is_function_expression(ast, parent) && n.is_first_child_of(ast, Some(parent))
    }
}

impl CompilerPass for Normalize {
    // port: Normalize#process
    fn process(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, root: NodeId) {
        let as_in_java = compiler.get_change_tracker_ref().change_times_are_shown();
        let pass1_mode = if as_in_java {
            Pass1FastMode::Off
        } else {
            *NORMALIZE_PASS1_FAST
        };
        let global_root = root.get_parent(compiler);
        if pass1_mode != Pass1FastMode::Off
            && !self.assert_on_change
            && let Some(global_root) = global_root
            && externs.get_parent(compiler) == Some(global_root)
        {
            self.run_pass1_fast(
                compiler,
                global_root,
                externs,
                root,
                pass1_mode == Pass1FastMode::Verify,
            );
            SyntacticScopeCache::drain_changes_coarsely(compiler);
        } else {
            let renamer = MakeDeclaredNamesUnique::builder()
                .with_assert_on_change(self.assert_on_change)
                .build();
            let mut normalize_statements =
                NormalizeStatements::new(compiler, self.assert_on_change, Some(renamer));
            NodeTraversal::traverse_roots(compiler, &mut normalize_statements, externs, root);
        }
        // Rust-only (performance divergence): the traversal below makes its scopes anew, as in
        // Java, and nothing it does reads the scopes of the traversal above, which are done with
        // (a scope a pass declares or undeclares a name in is never handed out again, and one
        // whose code changed is scanned anew); so it may receive the scopes the traversal above
        // received (`SyntacticScopeCache`), those whose scan called no redeclaration handler, as
        // a scan with its handler would not call it either. `CLOSURE_RS_NORMALIZE_SCOPE_ROUND=off`
        // scans them anew.
        if *NORMALIZE_SCOPE_ROUND {
            compiler.start_scope_handout_round();
        }

        let pass2_mode = if as_in_java {
            Pass2ParallelMode::Off
        } else {
            *NORMALIZE_PASS2_PARALLEL
        };
        if pass2_mode != Pass2ParallelMode::Off
            && !self.assert_on_change
            && let Some(global_root) = global_root
            && externs.get_parent(compiler) == Some(global_root)
        {
            self.run_pass2_parallel(
                compiler,
                global_root,
                externs,
                root,
                pass2_mode == Pass2ParallelMode::Verify,
            );
        } else {
            let mut propagate_constant_property_over_vars =
                PropagateConstantPropertyOverVars::new(self.assert_on_change);
            let mut scope_creator = SyntacticScopeCreator::new_with_redeclaration_handler(
                Box::new(DuplicateDeclarationHandler::new(self)),
            );
            NodeTraversal::builder()
                .set_compiler(compiler)
                .set_callback(&mut propagate_constant_property_over_vars)
                .set_scope_creator(&mut scope_creator)
                .traverse_roots(externs, root);
        }

        if !compiler.get_life_cycle_stage().is_normalized() {
            compiler.set_life_cycle_stage(LifeCycleStage::NORMALIZED);
        }
    }
}

/// Configures and builds a `Normalize` object.
pub struct Builder<'a> {
    compiler: &'a mut AbstractCompiler,
    assert_on_change: bool,
}

impl<'a> Builder<'a> {
    // port: Normalize.Builder#Builder
    fn new(compiler: &'a mut AbstractCompiler) -> Self {
        Self {
            compiler,
            assert_on_change: false,
        }
    }

    /// If the Normalize pass finds work to do, it will throw an exception.
    ///
    /// This is intended for use in validating that an AST is already normalized.
    ///
    /// This option is `false` by default.
    // port: Normalize.Builder#assertOnChange
    pub fn assert_on_change(mut self, assert_on_change: bool) -> Self {
        self.assert_on_change = assert_on_change;
        self
    }

    // port: Normalize.Builder#build
    pub fn build(self) -> Normalize {
        Normalize::new(self)
    }
}

/// Propagate constant annotations and IS_CONSTANT_NAME property over the Var graph.
///
/// Also invokes t.getScope() on every scope, for use with the `DuplicateDeclarationHandler`.
struct PropagateConstantPropertyOverVars<'a> {
    assert_on_change: bool,
    /// Rust-only (performance divergence): caches per-VarId constant status (0 = unknown,
    /// 1 = not constant, 2 = constant) so repeated references to the same variable avoid
    /// re-checking JSDoc and AST structure.
    var_const_cache: Vec<u8>,
    /// Rust-only (performance divergence): per-scope cumulative 64-bit Bloom bitmask of constant
    /// variable names declared in the current scope chain, skipping `scope.get_var_of_node` for
    /// non-matching `NAME`s.
    scope_const_masks: Vec<u64>,
    /// Rust-only (performance divergence): optional precomputed `(global_scope, global_const_mask)`
    /// whose `var_const_cache` entries are already populated, avoiding repeated O(#global_vars)
    /// scans across externs and fallback scripts in `run_pass2_parallel`.
    precomputed_global: Option<(ScopeId, u64)>,
    /// Rust-only (performance divergence): optional precomputed set of constant global variable
    /// names so `ScriptNames` bundled externs check membership directly without `get_var_of_node`.
    global_consts: Option<&'a LookupSet<JsString>>,
    /// Rust-only (performance divergence): optional verification log for
    /// `CLOSURE_RS_NORMALIZE_PASS2_PARALLEL=verify`.
    verify_const_marks: Option<Vec<NodeId>>,
}

impl<'a> PropagateConstantPropertyOverVars<'a> {
    // port: Normalize.PropagateConstantPropertyOverVars#PropagateConstantPropertyOverVars
    fn new(forbid_changes: bool) -> Self {
        Self {
            assert_on_change: forbid_changes,
            var_const_cache: Vec::new(),
            scope_const_masks: Vec::new(),
            precomputed_global: None,
            global_consts: None,
            verify_const_marks: None,
        }
    }

    fn new_with_global_cache(
        forbid_changes: bool,
        global_scope: ScopeId,
        var_const_cache: Vec<u8>,
        global_const_mask: u64,
        global_consts: &'a LookupSet<JsString>,
    ) -> Self {
        Self {
            assert_on_change: forbid_changes,
            var_const_cache,
            scope_const_masks: Vec::new(),
            precomputed_global: Some((global_scope, global_const_mask)),
            global_consts: Some(global_consts),
            verify_const_marks: None,
        }
    }
}

impl ScopedCallback for PropagateConstantPropertyOverVars<'_> {
    // port: Normalize.PropagateConstantPropertyOverVars#enterScope
    fn enter_scope(&mut self, t: &mut NodeTraversal<'_>) {
        // Cause the scope to be created, which will cause duplicate
        // to be found.
        let scope = t.get_scope();
        if let Some((pre_scope, pre_mask)) = self.precomputed_global
            && scope == pre_scope
        {
            let mask = self.scope_const_masks.last().copied().unwrap_or(0) | pre_mask;
            self.scope_const_masks.push(mask);
            return;
        }
        let compiler = t.get_compiler();
        let mut mask = self.scope_const_masks.last().copied().unwrap_or(0);
        for var in scope.get_var_iterable(compiler) {
            let idx = var.index();
            let val = var.is_const(compiler)
                || Normalize::is_function_expression_name_node(compiler, var.get_node(compiler))
                || var
                    .get_jsdoc_info(compiler)
                    .is_some_and(|info| info.is_constant());
            if self.var_const_cache.len() <= idx {
                self.var_const_cache.resize(idx + 1, 0);
            }
            self.var_const_cache[idx] = if val { 2 } else { 1 };
            if val {
                let h = var.get_name(compiler).hash_code() as usize;
                mask |= 1u64 << (h & 63);
            }
        }
        self.scope_const_masks.push(mask);
    }

    // port: Normalize.PropagateConstantPropertyOverVars#exitScope
    fn exit_scope(&mut self, _t: &mut NodeTraversal<'_>) {
        self.scope_const_masks.pop();
    }
}

impl Callback for PropagateConstantPropertyOverVars<'_> {
    // port: Normalize.PropagateConstantPropertyOverVars#shouldTraverse
    fn should_traverse(
        &mut self,
        _t: &mut NodeTraversal<'_>,
        _n: NodeId,
        _parent: Option<NodeId>,
    ) -> bool {
        true
    }

    /// Rust-only (performance divergence): skip traversing `GETPROP` chains and empty function
    /// stub scopes in unchanged `normalize_clean` bundled extern prefixes, checking only the
    /// script's non-param `NAME`s when the global constant Bloom mask intersects the script.
    fn should_traverse_script(
        &mut self,
        t: &mut NodeTraversal<'_>,
        script: NodeId,
        parent: Option<NodeId>,
    ) -> bool {
        use crate::source_file::declarations;
        use closure_rhino::node::SnapshotUse;

        if !t.in_global_scope() {
            return true;
        }
        let Some(record) = t.bundled_script(script, SnapshotUse::SyntaxAndNonParamNames) else {
            return true;
        };
        // All NAMEs of a script with a table are in the global scope except the parameters, which
        // are not constant unless pass 1 marked them. `visit` decides by the name alone, for the
        // generated statements as well (`Pass1DirectWalker::walk_script_with_table`).
        if let Some(names) = ScriptNames::of(t, script, record.data) {
            let mask = self.scope_const_masks.last().copied().unwrap_or(0);
            let mut constants = false;
            if (mask & record.data.name_hash_mask) != 0 {
                for (name, nodes) in names.references() {
                    if (mask & (1u64 << (name.hash_code() & 63))) == 0 {
                        continue;
                    }
                    if let Some(global_consts) = self.global_consts {
                        if !global_consts.contains(name) {
                            continue;
                        }
                        constants = true;
                        for n in nodes {
                            if !n.get_boolean_prop(t, Prop::IS_CONSTANT_NAME)
                                && !NodeUtil::is_nonlocal_module_export_name(t, n)
                            {
                                check_state!(
                                    !self.assert_on_change,
                                    "The name %s is not annotated as constant.",
                                    name.to_string_lossy()
                                );
                                if let Some(log) = &mut self.verify_const_marks {
                                    log.push(n);
                                }
                                n.put_boolean_prop(t, Prop::IS_CONSTANT_NAME, true);
                            }
                        }
                    } else {
                        for n in nodes {
                            self.visit(t, n, None);
                            if !n.get_boolean_prop(t, Prop::IS_CONSTANT_NAME) {
                                break;
                            }
                            constants = true;
                        }
                    }
                }
            }
            if !constants && let Some(first) = record.generated {
                if let Some(global_consts) = self.global_consts {
                    let window_name = JsString::from("window");
                    constants = (mask & (1u64 << (window_name.hash_code() & 63))) != 0
                        && global_consts.contains(&window_name);
                } else {
                    let mut window = first;
                    while let Some(child) = window.get_first_child(t) {
                        window = child;
                    }
                    self.visit(t, window, None);
                    constants = window.get_boolean_prop(t, Prop::IS_CONSTANT_NAME);
                }
            }
            let first = if constants {
                record.generated.or(record.rest)
            } else {
                record.rest
            };
            t.traverse_script_suffix(script, parent, first, self);
            return false;
        }
        let facts = record.data;
        let suffix = record.generated.or(record.rest);
        if !facts.normalize_clean {
            return true;
        }
        let mask = self.scope_const_masks.last().copied().unwrap_or(0);
        if (mask & facts.name_hash_mask) != 0 {
            let mut child = script.get_first_child(t);
            for &record in facts.declarations {
                let statement = child.expect("recorded extern statement");
                child = statement.get_next(t);
                match declarations::kind(record) {
                    declarations::PROPERTY => {
                        let root = bare_root_name(t, statement.get_first_child(t).unwrap());
                        self.visit(t, root, root.get_parent(t));
                    }
                    declarations::FUNCTION => {
                        let fn_name = statement.get_first_child(t).unwrap();
                        self.visit(t, fn_name, Some(statement));
                    }
                    declarations::VARIABLE => {
                        let name = statement.get_first_child(t).unwrap();
                        if let Some(init) = name.get_first_child(t)
                            && (record & declarations::HAS_FUNCTION) == 0
                            && (init.is_name(t) || init.is_get_prop(t))
                        {
                            let root = bare_root_name(t, init);
                            self.visit(t, root, root.get_parent(t));
                        }
                        self.visit(t, name, Some(statement));
                    }
                    declarations::ASSIGNMENT => {
                        let assign = statement.get_first_child(t).unwrap();
                        let lhs = bare_root_name(t, assign.get_first_child(t).unwrap());
                        self.visit(t, lhs, lhs.get_parent(t));
                        let rhs = assign.get_second_child(t).unwrap();
                        if (record & declarations::HAS_FUNCTION) == 0
                            && (rhs.is_name(t) || rhs.is_get_prop(t))
                        {
                            let root = bare_root_name(t, rhs);
                            self.visit(t, root, root.get_parent(t));
                        }
                    }
                    _ => match declarations::clean_other(t, statement)
                        .expect("normalize_clean OTHER statement")
                    {
                        declarations::CleanOther::Empty => {}
                        declarations::CleanOther::Element(element)
                        | declarations::CleanOther::ElementStub(element, _) => {
                            for side in [
                                element.get_first_child(t).unwrap(),
                                element.get_second_child(t).unwrap(),
                            ] {
                                let root = bare_root_name(t, side);
                                self.visit(t, root, root.get_parent(t));
                            }
                        }
                    },
                }
            }
            debug_assert_eq!(child, suffix);
        }
        t.traverse_script_suffix(script, parent, suffix, self);
        false
    }

    // port: Normalize.PropagateConstantPropertyOverVars#visit
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, _parent: Option<NodeId>) {
        // Note: Constant properties annotations are not propagated.
        if !n.is_name(t)
            || n.get_string_ref(t).is_empty()
            || NodeUtil::is_nonlocal_module_export_name(t, n)
        {
            return;
        }
        if n.get_boolean_prop(t, Prop::IS_CONSTANT_NAME) {
            return;
        }

        let mask = self.scope_const_masks.last().copied().unwrap_or(0);
        let bit = 1u64 << (n.get_string_ref(t).hash_code() & 63);
        let var_is_const = if (mask & bit) != 0 {
            // Find the JSDocInfo for a top-level variable
            let scope = t.get_scope();
            let var = scope.get_var_of_node(t.get_compiler(), n);
            let compiler: &AbstractCompiler = t.get_compiler();

            match var {
                Some(var) => {
                    let idx = var.index();
                    let cached = self.var_const_cache.get(idx).copied().unwrap_or(0);
                    if cached != 0 {
                        cached == 2
                    } else {
                        let val = var.is_const(compiler)
                            || Normalize::is_function_expression_name_node(
                                compiler,
                                var.get_node(compiler),
                            )
                            || var
                                .get_jsdoc_info(compiler)
                                .is_some_and(|info| info.is_constant());
                        if self.var_const_cache.len() <= idx {
                            self.var_const_cache.resize(idx + 1, 0);
                        }
                        self.var_const_cache[idx] = if val { 2 } else { 1 };
                        val
                    }
                }
                None => false,
            }
        } else {
            false
        };

        let compiler: &AbstractCompiler = t.get_compiler();
        let should_be_constant = var_is_const
            || NodeUtil::is_constant_by_convention(compiler, compiler.get_coding_convention(), n);
        if should_be_constant {
            if self.assert_on_change {
                let name = n.get_string(t);
                panic!(
                    "Should be const but not marked as const.\n  name: {}\n  parent:{}",
                    name,
                    n.get_parent(t).unwrap().to_string_tree(t)
                );
            }
            if let Some(log) = &mut self.verify_const_marks {
                log.push(n);
            }
            n.put_boolean_prop(t, Prop::IS_CONSTANT_NAME, true);
        }
    }

    fn as_scoped_callback(&mut self) -> Option<&mut dyn ScopedCallback> {
        Some(self)
    }
}

/// Simplify the AST:
/// - VAR declarations split, so they represent exactly one child declaration.
/// - WHILEs are converted to FORs.
/// - FOR loop are initializers are moved out of the FOR structure.
/// - LABEL node of children other than LABEL, BLOCK, WHILE, FOR, or DO are moved into a block.
/// - Add constant annotations based on coding convention.
pub struct NormalizeStatements {
    ast_factory: Rc<AstFactory>,
    assert_on_change: bool,
    make_declared_names_unique: Option<MakeDeclaredNamesUnique>,
    rewrite_logical_assignment_operators_helper: RewriteLogicalAssignmentOperatorsHelper,
    /// Rust-only (`CLOSURE_RS_NORMALIZE_PASS1_FAST=verify`): optional log of nodes given
    /// `IS_CONSTANT_NAME = true` during serial Pass 1.
    verify_const_marks: Option<RefCell<Vec<NodeId>>>,
}

impl NormalizeStatements {
    /// Prefer using `Normalize` as a compiler pass instead of using this class directly.
    // port: Normalize.NormalizeStatements#NormalizeStatements
    pub fn new(
        compiler: &mut AbstractCompiler,
        assert_on_change: bool,
        make_declared_names_unique: Option<MakeDeclaredNamesUnique>,
    ) -> Self {
        let ast_factory = Rc::new(compiler.create_ast_factory());
        // Java passes compiler.getUniqueIdSupplier(); the helper reaches it through the compiler.
        let rewrite_logical_assignment_operators_helper =
            RewriteLogicalAssignmentOperatorsHelper::new(ast_factory.clone());
        Self {
            ast_factory,
            assert_on_change,
            make_declared_names_unique,
            rewrite_logical_assignment_operators_helper,
            verify_const_marks: None,
        }
    }

    // port: Normalize.NormalizeStatements#reportCodeChange
    fn report_code_change(
        &self,
        compiler: &mut AbstractCompiler,
        change_description: &str,
        n: NodeId,
    ) {
        if self.assert_on_change {
            panic!("Normalize constraints violated:\n{change_description}");
        }
        compiler.report_change_to_enclosing_scope(n);
    }

    /// Mark names and properties that are constants by convention.
    // port: Normalize.NormalizeStatements#annotateConstantsByConvention
    fn annotate_constants_by_convention(&self, compiler: &mut AbstractCompiler, n: NodeId) {
        check_state!(n.is_name(compiler));

        // Need to check that variables have not been renamed, to determine whether
        // coding conventions still apply.
        if compiler.get_life_cycle_stage().is_normalized_obfuscated()
            || NodeUtil::is_nonlocal_module_export_name(compiler, n)
        {
            return;
        }

        let shared: &AbstractCompiler = compiler;
        if !n.get_boolean_prop(shared, Prop::IS_CONSTANT_NAME)
            && NodeUtil::is_constant_by_convention(shared, shared.get_coding_convention(), n)
        {
            check_state!(
                !self.assert_on_change,
                "Not marked as constant when it should be: %s",
                n.to_string(compiler)
            );
            if let Some(log) = &self.verify_const_marks {
                log.borrow_mut().push(n);
            }
            n.put_boolean_prop(compiler, Prop::IS_CONSTANT_NAME, true);
        }
    }

    /// Annotate function names on function expressions to be unconditionally constant
    // port: Normalize.NormalizeStatements#annotateFunctionExpressionNameAsConstant
    fn annotate_function_expression_name_as_constant(&self, ast: &mut Ast, n: NodeId) {
        check_state!(
            n.is_name(ast),
            "Expected NAME node but got %s",
            n.get_token(ast)
        );
        if Normalize::is_function_expression_name_node(ast, Some(n)) {
            if let Some(log) = &self.verify_const_marks
                && !n.get_boolean_prop(ast, Prop::IS_CONSTANT_NAME)
            {
                log.borrow_mut().push(n);
            }
            n.put_boolean_prop(ast, Prop::IS_CONSTANT_NAME, true);
        }
    }

    /// Splits ES6 exports combined with variable, class, or function declarations.
    // port: Normalize.NormalizeStatements#splitExportDeclarations
    fn split_export_declarations(&self, compiler: &mut AbstractCompiler, module_body: NodeId) {
        let mut c = module_body.get_first_child(compiler);
        while let Some(cur) = c {
            let next = cur.get_next(compiler);
            if cur.is_export(compiler) {
                self.split_export_declaration(compiler, cur);
            }
            c = next;
        }
    }

    /// Splits an ES6 export combined with a variable, class, or function declaration.
    // port: Normalize.NormalizeStatements#splitExportDeclaration
    fn split_export_declaration(&self, compiler: &mut AbstractCompiler, n: NodeId) {
        if n.get_boolean_prop(compiler, Prop::EXPORT_DEFAULT) {
            return;
        }
        let c = n.get_first_child(compiler).unwrap();
        if NodeUtil::is_declaration(compiler, c) {
            c.detach(compiler);

            let export_specs = compiler.new_node(Token::EXPORT_SPECS).srcref(compiler, n);
            n.add_child_to_front(compiler, export_specs);
            if c.is_class(compiler) || c.is_function(compiler) {
                let name = c.get_first_child(compiler).unwrap();
                c.insert_before(compiler, n);
                Self::add_name_node_to_export_specs(compiler, export_specs, name);
            } else {
                NodeUtil::visit_lhs_nodes_in_node(
                    &mut **compiler,
                    c,
                    &mut |ast: &mut Ast, name: NodeId| {
                        Self::add_name_node_to_export_specs(ast, export_specs, name)
                    },
                );
                // Split up var declarations onto separate lines.
                let mut child = c.get_first_child(compiler);
                while let Some(cur) = child {
                    let next = cur.get_next(compiler);
                    cur.detach(compiler);
                    let token = c.get_token(compiler);
                    let new_declaration =
                        compiler.new_node_with_child(token, cur).srcref(compiler, n);
                    new_declaration.insert_before(compiler, n);
                    child = next;
                }
            }

            let parent = n.get_parent(compiler).unwrap();
            self.report_code_change(compiler, "combined export and declaration", parent);
        }
    }

    // port: Normalize.NormalizeStatements#addNameNodeToExportSpecs
    fn add_name_node_to_export_specs(ast: &mut Ast, export_specs: NodeId, name: NodeId) {
        let export_spec = ast.new_node(Token::EXPORT_SPEC).srcref(ast, name);
        let clone = name.clone_node(ast);
        export_spec.add_child_to_front(ast, clone);
        let clone = name.clone_node(ast);
        export_spec.add_child_to_front(ast, clone);
        export_specs.add_child_to_back(ast, export_spec);
    }

    /// Rewrite blockless arrow functions to have a block with a single return statement
    ///
    /// For example: `(x) => x` becomes `(x) => { return x; }`.
    ///
    /// This simplifies optimizations as they can now assume all functions have a BLOCK.
    // port: Normalize.NormalizeStatements#normalizeBlocklessFunction
    fn normalize_blockless_function(&self, compiler: &mut AbstractCompiler, n: NodeId) {
        check_state!(n.is_function(compiler), "%s", n.to_string(compiler));
        if !NodeUtil::get_function_body(compiler, n).is_block(compiler) {
            let return_value = NodeUtil::get_function_body(compiler, n);
            let detached = return_value.detach(compiler);
            let return_node = IR::return_node_with_expression(compiler, detached);
            let body = IR::block_with_child(compiler, return_node);
            body.srcref_tree_if_missing(compiler, return_value);
            n.add_child_to_back(compiler, body);
            self.report_code_change(compiler, "blockless arrow function", body);
        }
    }

    /// Do normalizations that introduce new siblings or parents.
    // port: Normalize.NormalizeStatements#doStatementNormalizations
    fn do_statement_normalizations(&self, compiler: &mut AbstractCompiler, n: NodeId) {
        // Rust-only (performance divergence): dispatch on `n.get_token` once per node (instead of
        // 7 separate token probes) and fuse `extract_for_initializer` + `split_var_declarations`
        // (and `move_named_functions` on class static blocks) into a single child scan when
        // `!self.assert_on_change`.
        match n.get_token(compiler) {
            Token::LABEL => {
                self.normalize_labels(compiler, n);
                self.extract_for_initializer(compiler, n, None, None);
            }
            Token::ROOT | Token::SCRIPT | Token::BLOCK | Token::MODULE_BODY => {
                if self.assert_on_change {
                    self.extract_for_initializer(compiler, n, None, None);
                    self.split_var_declarations(compiler, n);
                    if NodeUtil::is_class_static_block(compiler, n) {
                        self.move_named_functions(compiler, n);
                    }
                } else {
                    self.normalize_statement_block_children(compiler, n);
                }
                if n.is_module_body(compiler) {
                    // Split combined export declarations before traversing the module body's
                    // children so extracted declarations are visited and normalized (e.g.,
                    // blockless arrow functions, while loops, and destructuring declarations).
                    self.split_export_declarations(compiler, n);
                }
            }
            Token::FUNCTION => {
                self.normalize_blockless_function(compiler, n);
                let body = n.get_last_child(compiler).unwrap();
                self.move_named_functions(compiler, body);
            }
            Token::ASSIGN_BITOR
            | Token::ASSIGN_BITXOR
            | Token::ASSIGN_BITAND
            | Token::ASSIGN_LSH
            | Token::ASSIGN_RSH
            | Token::ASSIGN_URSH
            | Token::ASSIGN_ADD
            | Token::ASSIGN_SUB
            | Token::ASSIGN_MUL
            | Token::ASSIGN_DIV
            | Token::ASSIGN_MOD
            | Token::ASSIGN_EXPONENT => {
                // Logical assignments should be handled in visit(), not here
                self.normalize_assign_shorthand(compiler, n);
            }
            _ => {}
        }
    }

    /// Rust-only (performance divergence): single-pass fusion of `extract_for_initializer`,
    /// `split_var_declarations`, and (for class static blocks) `move_named_functions` over the
    /// children of a statement block `n`.
    fn normalize_statement_block_children(&self, compiler: &mut AbstractCompiler, n: NodeId) {
        let is_static_block = n.is_block(compiler) && NodeUtil::is_class_static_block(compiler, n);
        let mut insert_after: Option<NodeId> = None;
        let mut seen_non_fn_decl = false;

        let mut c = n.get_first_child(compiler);
        while let Some(cur) = c {
            let next = cur.get_next(compiler);
            match cur.get_token(compiler) {
                Token::LABEL => {
                    let prev = cur.get_previous(compiler);
                    self.extract_for_initializer(compiler, cur, Some(cur), Some(n));
                    // Split any VAR/LET/CONST extracted before `cur`.
                    let mut inserted = match prev {
                        Some(p) => p.get_next(compiler),
                        None => n.get_first_child(compiler),
                    };
                    while let Some(st) = inserted {
                        if st == cur {
                            break;
                        }
                        let st_next = st.get_next(compiler);
                        if NodeUtil::is_name_declaration(compiler, Some(st)) {
                            self.split_single_var_declaration(compiler, n, st);
                        }
                        inserted = st_next;
                    }
                    seen_non_fn_decl = true;
                }
                Token::FOR_IN | Token::FOR_OF | Token::FOR_AWAIT_OF => {
                    let first = cur.get_first_child(compiler).unwrap();
                    if first.is_var(compiler) {
                        let lhs = first.get_first_child(compiler).unwrap();
                        if lhs.is_destructuring_lhs(compiler) {
                            NodeUtil::visit_lhs_nodes_in_node(
                                &mut **compiler,
                                lhs,
                                &mut |ast: &mut Ast, name: NodeId| {
                                    check_state!(
                                        name.is_name(ast),
                                        "lhs in destructuring declaration should be a simple name. (%s)",
                                        name.to_string(ast)
                                    );
                                    let name_string = name.get_string(ast);
                                    let new_name = IR::name(ast, name_string).srcref(ast, name);
                                    let new_var = IR::var(ast, new_name).srcref(ast, name);
                                    new_var.insert_before(ast, cur);
                                },
                            );
                            let destructuring_pattern = lhs.remove_first_child(compiler).unwrap();
                            first.replace_with(compiler, destructuring_pattern);
                        } else {
                            let new_statement = first;
                            let name = new_statement
                                .get_first_child(compiler)
                                .unwrap()
                                .clone_node(compiler);
                            first.replace_with(compiler, name);
                            new_statement.insert_before(compiler, cur);
                        }
                        self.report_code_change(compiler, "FOR-IN var declaration", n);
                    }
                    seen_non_fn_decl = true;
                }
                Token::FOR => {
                    if !cur.get_first_child(compiler).unwrap().is_empty(compiler) {
                        let init = cur.get_first_child(compiler).unwrap();
                        if !(init.is_let(compiler)
                            || init.is_const(compiler)
                            || init.is_class(compiler)
                            || init.is_function(compiler))
                        {
                            let empty = IR::empty(compiler);
                            empty.srcref_if_missing(compiler, cur);
                            init.replace_with(compiler, empty);
                            let is_var = init.is_var(compiler);
                            let new_statement = if is_var {
                                init
                            } else {
                                NodeUtil::new_expr(compiler, init)
                            };
                            new_statement.insert_before(compiler, cur);
                            self.report_code_change(compiler, "FOR initializer", n);
                            if is_var {
                                self.split_single_var_declaration(compiler, n, new_statement);
                            }
                        }
                    }
                    seen_non_fn_decl = true;
                }
                Token::VAR | Token::LET | Token::CONST => {
                    self.split_single_var_declaration(compiler, n, cur);
                    seen_non_fn_decl = true;
                }
                Token::FUNCTION if is_static_block => {
                    if NodeUtil::is_function_declaration(compiler, cur) {
                        if seen_non_fn_decl {
                            cur.detach(compiler);
                            insert_after = Some(Self::add_to_front(compiler, n, cur, insert_after));
                            self.report_code_change(
                                compiler,
                                "Move function declaration not at top of function or class static block",
                                n,
                            );
                        } else {
                            insert_after = Some(cur);
                        }
                    } else {
                        seen_non_fn_decl = true;
                    }
                }
                _ => {
                    seen_non_fn_decl = true;
                }
            }
            c = next;
        }
    }

    #[inline]
    fn split_single_var_declaration(
        &self,
        compiler: &mut AbstractCompiler,
        parent: NodeId,
        cur: NodeId,
    ) {
        while cur.get_first_child(compiler) != cur.get_last_child(compiler) {
            let name = cur.get_first_child(compiler).unwrap();
            name.detach(compiler);
            let token = cur.get_token(compiler);
            let new_var = compiler
                .new_node_with_child(token, name)
                .srcref(compiler, parent);
            new_var.insert_before(compiler, cur);
            self.report_code_change(compiler, "VAR with multiple children", parent);
        }
    }

    /// Split a var destructuring declaration into stub declarations of individual LHS name nodes
    /// following by the destructuring pattern assignment.
    // port: Normalize.NormalizeStatements#normalizeDestructuringLhs
    fn normalize_destructuring_lhs(&self, compiler: &mut AbstractCompiler, n: NodeId) {
        if self.is_var_destructuring_declaration(compiler, n) {
            self.rewrite_var_destructuring_declaration(compiler, n);
        }
    }

    /// Is this a var destructuring LHS like `[a,b]` in `var [a,b] = ...`
    // port: Normalize.NormalizeStatements#isVarDestructuringDeclaration
    fn is_var_destructuring_declaration(&self, ast: &Ast, n: NodeId) -> bool {
        n.is_destructuring_lhs(ast) // `[a,b]`
            && (n.get_first_child(ast).unwrap().is_array_pattern(ast)
                || n.get_first_child(ast).unwrap().is_object_pattern(ast)) // `var [a,b] = [5,6];` or `var {a,b} = {a: 5, b: 6};`
            && n.get_parent(ast).unwrap().is_var(ast) // `var [a,b] = [5,6];`
    }

    /// Transforms a var destructuring array declarations into stub declarations of the
    /// individual lhs names within the array. For example:
    ///
    /// ```text
    ///    var [a, b = 3] = ....
    /// to:
    ///    var a; var b; [a, b = 3] = ...
    /// ```
    ///
    /// Same for object destructuring declarations. For example:
    ///
    /// ```text
    ///    var {a, b = 3} = ....
    /// to:
    ///    var a; var b; ({a, b = 3} = ...);
    /// ```
    ///
    /// Before this function is used, `extractForInitializer` has already run during pre-order
    /// traversal, so we need not worry about destructuring declarations in the for loop
    /// initializers (e.g. `for (var [a,b] ...)` is already rewritten before this). Also, export
    /// declarations are already handled in `splitExportDeclaration` during pre-order traversal.
    // port: Normalize.NormalizeStatements#rewriteVarDestructuringDeclaration
    fn rewrite_var_destructuring_declaration(
        &self,
        compiler: &mut AbstractCompiler,
        destructuring_lhs: NodeId,
    ) {
        check_state!(
            !destructuring_lhs
                .get_grandparent(compiler)
                .unwrap()
                .is_export(compiler),
            "Export destructuring declarations should be already handled in `splitExportDeclaration` during pre-order traversal."
        );
        let var = destructuring_lhs.get_parent(compiler).unwrap();

        // create a stub declaration for each name in the destructuring pattern
        NodeUtil::visit_lhs_nodes_in_node(
            &mut **compiler,
            destructuring_lhs,
            &mut |ast: &mut Ast, name: NodeId| {
                // Add a declaration outside the destructuring pattern for the given name.
                check_state!(
                    name.is_name(ast),
                    "lhs in destructuring declaration should be a simple name. (%s)",
                    name.to_string(ast)
                );
                let name_string = name.get_string(ast);
                let new_name = IR::name(ast, name_string).srcref(ast, name);
                if name.get_boolean_prop(ast, Prop::IS_CONSTANT_NAME) {
                    // if old name was a const, new name should be too
                    // e.g. when rewriting `{VALUE} = ...` the `VALUE` is const by coding
                    // convention
                    new_name.put_boolean_prop(ast, Prop::IS_CONSTANT_NAME, true);
                }
                let new_var = IR::var(ast, new_name).srcref(ast, name);
                new_var.insert_before(ast, var);
            },
        );

        // Transform destructuring var declaration to assignment. That is, `var [a, b] = ...` to
        // `[a, b] = ...` and `var {a, b} = ...` to `({a, b} = ...);`
        let destructuring_pattern = destructuring_lhs.remove_first_child(compiler).unwrap();
        check_state!(
            destructuring_pattern.is_destructuring_pattern(compiler),
            "Expected destructuring pattern."
        );

        let rhs = destructuring_lhs.remove_first_child(compiler).unwrap();
        let assign = self
            .ast_factory
            .create_assign(compiler, destructuring_pattern, rhs);
        assign.srcref(compiler, var);
        let expr = self.ast_factory.expr_result(compiler, assign);
        expr.srcref(compiler, var);

        var.replace_with(compiler, expr);
        destructuring_lhs.detach(compiler);
        self.report_code_change(compiler, "Var destructuring declaration rewritten", expr);
    }

    // TODO(johnlenz): Move this to NodeTypeNormalizer once the unit tests are
    // fixed.
    /// Limit the number of special cases where LABELs need to be handled. Only BLOCK and loops
    /// are allowed to be labeled. Loop labels must remain in place as the named continues are
    /// not allowed for labeled blocks.
    // port: Normalize.NormalizeStatements#normalizeLabels
    fn normalize_labels(&self, compiler: &mut AbstractCompiler, n: NodeId) {
        check_argument!(n.is_label(compiler));

        let last = n.get_last_child(compiler).unwrap();
        // TODO(moz): Avoid adding blocks for cases like "label: let x;"
        match last.get_token(compiler) {
            Token::LABEL
            | Token::BLOCK
            | Token::FOR
            | Token::FOR_IN
            | Token::FOR_OF
            | Token::FOR_AWAIT_OF
            | Token::WHILE
            | Token::DO => {}
            _ => {
                let block = IR::block(compiler);
                block.srcref_if_missing(compiler, last);
                last.replace_with(compiler, block);
                block.add_child_to_front(compiler, last);
                self.report_code_change(compiler, "LABEL normalization", n);
            }
        }
    }

    /// Bring the initializers out of FOR loops. These need to be placed before any associated
    /// LABEL nodes. This needs to be done from the top level label first so this is called as a
    /// pre-order callback (from shouldTraverse).
    ///
    /// `n`: The node to inspect.
    /// `before`: The node to insert the initializer before.
    /// `before_parent`: The parent of the node before which the initializer will be inserted.
    // port: Normalize.NormalizeStatements#extractForInitializer
    fn extract_for_initializer(
        &self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        before: Option<NodeId>,
        before_parent: Option<NodeId>,
    ) {
        let mut next;
        let mut c = n.get_first_child(compiler);
        while let Some(cur) = c {
            next = cur.get_next(compiler);
            let insert_before = before.unwrap_or(cur);
            let insert_before_parent = if before.is_none() {
                Some(n)
            } else {
                before_parent
            };
            match cur.get_token(compiler) {
                Token::LABEL => self.extract_for_initializer(
                    compiler,
                    cur,
                    Some(insert_before),
                    insert_before_parent,
                ),
                Token::FOR_IN | Token::FOR_OF | Token::FOR_AWAIT_OF => {
                    let first = cur.get_first_child(compiler).unwrap();
                    if first.is_var(compiler) {
                        let lhs = first.get_first_child(compiler).unwrap();
                        if lhs.is_destructuring_lhs(compiler) {
                            // Transform:
                            //    for (var [a, b = 3] in c) {}
                            // to:
                            //    var a; var b; for ([a, b = 3] in c) {}
                            NodeUtil::visit_lhs_nodes_in_node(
                                &mut **compiler,
                                lhs,
                                &mut |ast: &mut Ast, name: NodeId| {
                                    // Add a declaration outside the for loop for the given name.
                                    check_state!(
                                        name.is_name(ast),
                                        "lhs in destructuring declaration should be a simple name. (%s)",
                                        name.to_string(ast)
                                    );
                                    let name_string = name.get_string(ast);
                                    let new_name = IR::name(ast, name_string).srcref(ast, name);
                                    let new_var = IR::var(ast, new_name).srcref(ast, name);
                                    new_var.insert_before(ast, insert_before);
                                },
                            );

                            // Transform for (var [a, b]... ) to for ([a, b]...
                            let destructuring_pattern = lhs.remove_first_child(compiler).unwrap();
                            first.replace_with(compiler, destructuring_pattern);
                        } else {
                            // Transform:
                            //    for (var a in b) {}
                            // to:
                            //    var a; for (a in b) {};
                            let new_statement = first;
                            let name = new_statement
                                .get_first_child(compiler)
                                .unwrap()
                                .clone_node(compiler);
                            first.replace_with(compiler, name);
                            new_statement.insert_before(compiler, insert_before);
                        }
                        self.report_code_change(compiler, "FOR-IN var declaration", n);
                    }
                }
                Token::FOR => {
                    if !cur.get_first_child(compiler).unwrap().is_empty(compiler) {
                        let init = cur.get_first_child(compiler).unwrap();

                        if init.is_let(compiler)
                            || init.is_const(compiler)
                            || init.is_class(compiler)
                            || init.is_function(compiler)
                        {
                            c = next;
                            continue;
                        }

                        let empty = IR::empty(compiler);
                        empty.srcref_if_missing(compiler, cur);
                        init.replace_with(compiler, empty);

                        // Only VAR statements, and expressions are allowed,
                        // but are handled differently.
                        let new_statement = if init.is_var(compiler) {
                            init
                        } else {
                            NodeUtil::new_expr(compiler, init)
                        };

                        new_statement.insert_before(compiler, insert_before);
                        self.report_code_change(compiler, "FOR initializer", n);
                    }
                }
                _ => {}
            }
            c = next;
        }
    }

    /// Split a var (or let or const) node such as:
    ///
    /// var a, b;
    ///
    /// into individual statements:
    ///
    /// var a; var b;
    ///
    /// `n`: The whose children we should inspect.
    // port: Normalize.NormalizeStatements#splitVarDeclarations
    fn split_var_declarations(&self, compiler: &mut AbstractCompiler, n: NodeId) {
        let mut next;
        let mut c = n.get_first_child(compiler);
        while let Some(cur) = c {
            next = cur.get_next(compiler);
            if NodeUtil::is_name_declaration(compiler, Some(cur)) {
                if self.assert_on_change && !cur.has_children(compiler) {
                    panic!("Empty VAR node.");
                }

                while cur.get_first_child(compiler) != cur.get_last_child(compiler) {
                    let name = cur.get_first_child(compiler).unwrap();
                    name.detach(compiler);
                    let token = cur.get_token(compiler);
                    let new_var = compiler
                        .new_node_with_child(token, name)
                        .srcref(compiler, n);
                    new_var.insert_before(compiler, cur);
                    self.report_code_change(compiler, "VAR with multiple children", n);
                }
            }
            c = next;
        }
    }

    /// Move all the functions that are valid at the execution of the first statement of the
    /// function or static block to the beginning of the function definition or class static
    /// block.
    // port: Normalize.NormalizeStatements#moveNamedFunctions
    fn move_named_functions(&self, compiler: &mut AbstractCompiler, body: NodeId) {
        check_state!(
            body.get_parent(compiler).unwrap().is_function(compiler)
                || NodeUtil::is_class_static_block(compiler, body)
        );
        let mut insert_after = None;
        let mut current = body.get_first_child(compiler);
        // Skip any declarations at the beginning of the function body, they
        // are already in the right place.
        while let Some(cur) = current
            && NodeUtil::is_function_declaration(compiler, cur)
        {
            insert_after = Some(cur);
            current = cur.get_next(compiler);
        }

        // Find any remaining declarations and move them.
        while let Some(cur) = current {
            // Save off the next node as the current node maybe removed.
            let next = cur.get_next(compiler);
            if NodeUtil::is_function_declaration(compiler, cur) {
                // Remove the declaration from the body.
                cur.detach(compiler);

                // Read the function at the top of the function body (after any
                // previous declarations).
                insert_after = Some(Self::add_to_front(compiler, body, cur, insert_after));
                self.report_code_change(
                    compiler,
                    "Move function declaration not at top of function or class static block",
                    body,
                );
            }
            current = next;
        }
    }

    // port: Normalize.NormalizeStatements#normalizeAssignShorthand
    fn normalize_assign_shorthand(&self, compiler: &mut AbstractCompiler, shorthand: NodeId) {
        if Normalize::maybe_normalize_assign_shorthand(compiler, shorthand) {
            self.report_code_change(compiler, "assign shorthand", shorthand);
        }
    }

    /// `after`: The child node to insert the newChild after, or null if newChild should be added
    /// to the front of parent's child list.
    /// Returns the inserted child node.
    // port: Normalize.NormalizeStatements#addToFront
    fn add_to_front(
        ast: &mut Ast,
        parent: NodeId,
        new_child: NodeId,
        after: Option<NodeId>,
    ) -> NodeId {
        match after {
            None => parent.add_child_to_front(ast, new_child),
            Some(after) => new_child.insert_after(ast, after),
        }
        new_child
    }
}

impl ScopedCallback for NormalizeStatements {
    // port: Normalize.NormalizeStatements#enterScope
    fn enter_scope(&mut self, t: &mut NodeTraversal<'_>) {
        if let Some(make_declared_names_unique) = &mut self.make_declared_names_unique {
            make_declared_names_unique.enter_scope(t);
        }
    }

    // port: Normalize.NormalizeStatements#exitScope
    fn exit_scope(&mut self, t: &mut NodeTraversal<'_>) {
        if let Some(make_declared_names_unique) = &mut self.make_declared_names_unique {
            make_declared_names_unique.exit_scope(t);
        }
    }
}

impl Callback for NormalizeStatements {
    // port: Normalize.NormalizeStatements#shouldTraverse
    fn should_traverse(
        &mut self,
        t: &mut NodeTraversal<'_>,
        n: NodeId,
        parent: Option<NodeId>,
    ) -> bool {
        if let Some(make_declared_names_unique) = &mut self.make_declared_names_unique {
            let _unused = make_declared_names_unique.should_traverse(t, n, parent);
        }

        let old_parent = n.get_parent(t);
        self.do_statement_normalizations(t.get_compiler(), n);
        check_state!(
            n.get_parent(t) == old_parent,
            "n's parent changed during normalization. It needs to stay the same so that we properly visit any added nodes."
        );
        true
    }

    /// Rust-only (performance divergence): fast-path unchanged `normalize_clean` bundled extern
    /// prefixes directly over their declaration records, updating `ContextualRenamer` parameter
    /// counts in place without constructing per-stub scopes or traversing `GETPROP` / empty
    /// `BLOCK` subtrees.
    fn should_traverse_script(
        &mut self,
        t: &mut NodeTraversal<'_>,
        script: NodeId,
        parent: Option<NodeId>,
    ) -> bool {
        use crate::source_file::declarations;
        use closure_rhino::node::SnapshotUse;

        if !t.in_global_scope() {
            return self.should_traverse(t, script, parent);
        }
        let Some((facts, suffix)) = t.bundled_script_prefix(script, SnapshotUse::SyntaxAndNames)
        else {
            return self.should_traverse(t, script, parent);
        };
        if !facts.normalize_clean {
            return self.should_traverse(t, script, parent);
        }
        if let Some(renamer) = &self.make_declared_names_unique
            && !renamer.can_fast_path_plain_extern_stub_params()
        {
            return self.should_traverse(t, script, parent);
        }

        let mut suffix_after = suffix;
        if let Some(first_suffix) = suffix {
            let mut needs_script_norm = false;
            let mut cur = Some(first_suffix);
            while let Some(st) = cur {
                if matches!(
                    st.get_token(t),
                    Token::VAR
                        | Token::LET
                        | Token::CONST
                        | Token::FOR
                        | Token::FOR_IN
                        | Token::FOR_OF
                        | Token::FOR_AWAIT_OF
                        | Token::LABEL
                ) {
                    needs_script_norm = true;
                    break;
                }
                cur = st.get_next(t);
            }
            if needs_script_norm {
                let prev_last = first_suffix.get_previous(t);
                let old_parent = script.get_parent(t);
                self.do_statement_normalizations(t.get_compiler(), script);
                check_state!(
                    script.get_parent(t) == old_parent,
                    "n's parent changed during normalization. It needs to stay the same so that we properly visit any added nodes."
                );
                suffix_after = match prev_last {
                    Some(p) => p.get_next(t),
                    None => script.get_first_child(t),
                };
            }
        }

        let mut child = script.get_first_child(t);
        for &record in facts.declarations {
            let statement = child.expect("recorded extern statement");
            child = statement.get_next(t);
            match declarations::kind(record) {
                declarations::PROPERTY => {
                    let root = bare_root_name(t, statement.get_first_child(t).unwrap());
                    self.annotate_constants_by_convention(t.get_compiler(), root);
                }
                declarations::FUNCTION => {
                    let fn_name = statement.get_first_child(t).unwrap();
                    self.annotate_constants_by_convention(t.get_compiler(), fn_name);
                    if let Some(renamer) = &mut self.make_declared_names_unique {
                        renamer.process_plain_extern_stub_params(t, statement);
                    }
                    let params = fn_name.get_next(t).unwrap();
                    let mut p = params.get_first_child(t);
                    while let Some(param) = p {
                        self.annotate_constants_by_convention(t.get_compiler(), param);
                        p = param.get_next(t);
                    }
                }
                declarations::VARIABLE => {
                    let name = statement.get_first_child(t).unwrap();
                    if let Some(init) = name.get_first_child(t) {
                        if (record & declarations::HAS_FUNCTION) != 0 {
                            if let Some(renamer) = &mut self.make_declared_names_unique {
                                renamer.process_plain_extern_stub_params(t, init);
                            }
                            let params = init.get_second_child(t).unwrap();
                            let mut p = params.get_first_child(t);
                            while let Some(param) = p {
                                self.annotate_constants_by_convention(t.get_compiler(), param);
                                p = param.get_next(t);
                            }
                        } else if init.is_name(t) || init.is_get_prop(t) {
                            let root = bare_root_name(t, init);
                            self.annotate_constants_by_convention(t.get_compiler(), root);
                        }
                    }
                    self.annotate_constants_by_convention(t.get_compiler(), name);
                }
                declarations::ASSIGNMENT => {
                    let assign = statement.get_first_child(t).unwrap();
                    let lhs = bare_root_name(t, assign.get_first_child(t).unwrap());
                    self.annotate_constants_by_convention(t.get_compiler(), lhs);
                    let rhs = assign.get_second_child(t).unwrap();
                    if (record & declarations::HAS_FUNCTION) != 0 {
                        if let Some(renamer) = &mut self.make_declared_names_unique {
                            renamer.process_plain_extern_stub_params(t, rhs);
                        }
                        let params = rhs.get_second_child(t).unwrap();
                        let mut p = params.get_first_child(t);
                        while let Some(param) = p {
                            self.annotate_constants_by_convention(t.get_compiler(), param);
                            p = param.get_next(t);
                        }
                    } else if rhs.is_name(t) || rhs.is_get_prop(t) {
                        let root = bare_root_name(t, rhs);
                        self.annotate_constants_by_convention(t.get_compiler(), root);
                    }
                }
                _ => {
                    let (element, stub) = match declarations::clean_other(t, statement)
                        .expect("normalize_clean OTHER statement")
                    {
                        declarations::CleanOther::Empty => continue,
                        declarations::CleanOther::Element(element) => (element, None),
                        declarations::CleanOther::ElementStub(element, stub) => {
                            (element, Some(stub))
                        }
                    };
                    for side in [
                        element.get_first_child(t).unwrap(),
                        element.get_second_child(t).unwrap(),
                    ] {
                        let root = bare_root_name(t, side);
                        self.annotate_constants_by_convention(t.get_compiler(), root);
                    }
                    if let Some(stub) = stub {
                        if let Some(renamer) = &mut self.make_declared_names_unique {
                            renamer.process_plain_extern_stub_params(t, stub);
                        }
                        let params = stub.get_second_child(t).unwrap();
                        let mut p = params.get_first_child(t);
                        while let Some(param) = p {
                            self.annotate_constants_by_convention(t.get_compiler(), param);
                            p = param.get_next(t);
                        }
                    }
                }
            }
        }
        debug_assert_eq!(child, suffix_after);
        t.traverse_script_suffix(script, parent, suffix_after, self);
        false
    }

    // port: Normalize.NormalizeStatements#visit
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, parent: Option<NodeId>) {
        if let Some(make_declared_names_unique) = &mut self.make_declared_names_unique {
            make_declared_names_unique.visit(t, n, parent);
        }

        match n.get_token(t) {
            Token::WHILE => {
                let expr = n.get_first_child(t).unwrap();
                n.set_token(t, Token::FOR);
                let empty = IR::empty(t);
                empty.srcref_if_missing(t, n);
                empty.insert_before(t, expr);
                let empty_clone = empty.clone_node(t);
                empty_clone.insert_after(t, expr);
                self.report_code_change(t.get_compiler(), "WHILE node", n);
            }
            Token::NAME => {
                self.annotate_constants_by_convention(t.get_compiler(), n);
                self.annotate_function_expression_name_as_constant(t, n);
            }
            Token::DESTRUCTURING_LHS => self.normalize_destructuring_lhs(t.get_compiler(), n),
            Token::ASSIGN_OR | Token::ASSIGN_AND | Token::ASSIGN_COALESCE => self
                .rewrite_logical_assignment_operators_helper
                .visit_logical_assignment_operator(t, n),
            _ => {}
        }
    }

    fn as_scoped_callback(&mut self) -> Option<&mut dyn ScopedCallback> {
        Some(self)
    }
}

/// Rust-only helper: walk a bare `GETPROP` chain down to its root `NAME`.
#[inline]
fn bare_root_name(ast: &Ast, mut n: NodeId) -> NodeId {
    while n.is_get_prop(ast) {
        n = n.get_first_child(ast).unwrap();
    }
    n
}

/// ScopeCreator duplicate declaration handler.
struct DuplicateDeclarationHandler<'a> {
    // The enclosing Normalize (Java inner class): its astFactory and reportCodeChange.
    normalize: &'a Normalize,
    // Java's LinkedHashSet<Var> compares vars as ScopedNames: by name and scope root.
    has_ok_duplicate_declaration: IndexSet<(JsString, NodeId)>,
    /// Rust-only (`CLOSURE_RS_NORMALIZE_PASS2_PARALLEL=verify`): optional log of non-global
    /// duplicate VAR rewrites applied during serial Pass 2.
    verify_rewrites: Option<Rc<RefCell<Vec<DuplicateVarRewrite>>>>,
}

impl<'a> DuplicateDeclarationHandler<'a> {
    // port: Normalize.DuplicateDeclarationHandler#DuplicateDeclarationHandler
    fn new(normalize: &'a Normalize) -> Self {
        Self {
            normalize,
            has_ok_duplicate_declaration: IndexSet::<_>::default(),
            verify_rewrites: None,
        }
    }

    fn new_with_verify_log(
        normalize: &'a Normalize,
        log: Rc<RefCell<Vec<DuplicateVarRewrite>>>,
    ) -> Self {
        Self {
            normalize,
            has_ok_duplicate_declaration: IndexSet::<_>::default(),
            verify_rewrites: Some(log),
        }
    }

    /// Remove the parent VAR. There is only one case that need to be handled: "var a = b;" which
    /// is replaced with "a = b"
    ///
    /// Cases we don't need to handle are VARs with multiple children, which have already been
    /// split into separate declarations, so there is no need to handle that here; "for (var
    /// a;;);"/"for (var a of b)"/"for (var a in b)", which have been moved out of the loop; and
    /// "LABEL: var x;" which has been put in a BLOCK
    ///
    /// The result of this is that in each case the parent node is replaced which is generally
    /// dangerous in a traversal but is fine here with the scope creator, as the next node of
    /// interest is the parent's next sibling.
    // port: Normalize.DuplicateDeclarationHandler#replaceVarWithAssignment
    fn replace_var_with_assignment(
        &self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        parent: NodeId,
        grandparent: NodeId,
    ) {
        if let Some(log) = &self.verify_rewrites {
            log.borrow_mut().push(DuplicateVarRewrite {
                name_node: n,
                var_node: parent,
                grandparent,
            });
        }
        if n.has_children(compiler) {
            // The  *  is being initialize, preserve the new value.
            n.detach(compiler);
            // Convert "var name = value" to "name = value"
            let value = n.get_first_child(compiler).unwrap();
            value.detach(compiler);
            let replacement = self.normalize.ast_factory.create_assign(compiler, n, value);
            let info = parent.get_jsdoc_info(compiler);
            replacement.set_jsdoc_info(compiler, info);
            replacement.srcref_if_missing(compiler, parent);
            let statement = NodeUtil::new_expr(compiler, replacement);
            parent.replace_with(compiler, statement);
            self.normalize
                .report_code_change(compiler, "Duplicate VAR declaration", statement);
        } else {
            // It is an empty reference. Remove it.
            check_state!(
                NodeUtil::is_statement_block(compiler, grandparent),
                "%s",
                grandparent.to_string(compiler)
            );
            parent.detach(compiler);
            self.normalize
                .report_code_change(compiler, "Duplicate VAR declaration", grandparent);
        }
    }
}

impl RedeclarationHandler for DuplicateDeclarationHandler<'_> {
    /// Remove duplicate VAR declarations discovered during scope creation.
    // port: Normalize.DuplicateDeclarationHandler#onRedeclaration
    fn on_redeclaration(
        &mut self,
        compiler: &mut AbstractCompiler,
        s: ScopeId,
        name: &JsString,
        n: NodeId,
        input: Option<CompilerInput>,
    ) {
        check_state!(n.is_name(compiler));
        let parent = n.get_parent(compiler).unwrap();
        let v = s.get_var(compiler, name.clone()).unwrap();

        if s.is_global(compiler) {
            // We allow variables to be duplicate declared if one
            // declaration appears in source and the other in externs.
            // This deals with issues where a browser built-in is declared
            // in one browser but not in another.
            if v.is_extern(compiler) && !input.as_ref().unwrap().is_extern() {
                let key = (v.get_name(compiler), v.get_scope_root(compiler));
                if self.has_ok_duplicate_declaration.insert(key) {
                    return;
                }
            }
        }

        if parent.is_function(compiler) {
            if v.get_parent_node(compiler).unwrap().is_var(compiler) {
                s.undeclare(compiler, v);
                let v_input = v.get_input(compiler);
                s.declare(compiler, name.clone(), n, v_input);
                let name_node = v.get_name_node(compiler).unwrap();
                let parent_node = v.get_parent_node(compiler).unwrap();
                let grandparent = parent_node.get_parent(compiler).unwrap();
                self.replace_var_with_assignment(compiler, name_node, parent_node, grandparent);
            }
        } else if parent.is_var(compiler) {
            check_state!(parent.has_one_child(compiler));
            let grandparent = parent.get_parent(compiler).unwrap();
            self.replace_var_with_assignment(compiler, n, parent, grandparent);
        }
    }
}

/// Rust-only (performance divergence): parallel `Normalize` Pass 2 (`PropagateConstantPropertyOverVars`
/// and `DuplicateDeclarationHandler`) across `&Ast` workers without creating per-function arena
/// `SyntacticScope`s.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DuplicateVarRewrite {
    name_node: NodeId,
    var_node: NodeId,
    grandparent: NodeId,
}

const PASS2_IIFE_STMT_CHUNK: usize = 64;

struct IifeScopeHeader {
    /// Combined `fn_scope` + `body_scope` variables (`body_scope` shadows `fn_scope`), mapping
    /// variable name -> `is_const`.
    outer_vars: LookupMap<JsString, bool>,
    const_mask: u64,
    detached_vars: LookupSet<NodeId>,
    header_rewrites: Vec<DuplicateVarRewrite>,
    header_const_marks: Vec<NodeId>,
}

enum Pass2WorkUnit {
    WholeScript {
        script_idx: usize,
        script: NodeId,
    },
    ScriptStmtChunk {
        script_idx: usize,
        first: NodeId,
        count: usize,
    },
    IifeBodyChunk {
        script_idx: usize,
        header_idx: usize,
        first: NodeId,
        count: usize,
    },
}

struct Pass2UnitOutput {
    unit_idx: usize,
    rewrites: Vec<DuplicateVarRewrite>,
    const_marks: Vec<NodeId>,
}

impl Normalize {
    fn run_pass2_parallel(
        &self,
        compiler: &mut AbstractCompiler,
        global_root: NodeId,
        externs: NodeId,
        root: NodeId,
        verify: bool,
    ) {
        // 1. Build global scope serially (runs `DuplicateDeclarationHandler` across externs + root).
        let mut global_scope_creator = SyntacticScopeCreator::new_with_redeclaration_handler(
            Box::new(DuplicateDeclarationHandler::new(self)),
        );
        let global_scope = global_scope_creator.create_scope(compiler, global_root, None);

        // 2. Collect global constant names, 64-bit Bloom mask, and `var_const_cache` ONCE so
        // `externs`, `Pass2LocalWalker`, and any fallback script reuse the exact same table.
        let mut global_consts: LookupSet<JsString> = LookupSet::default();
        let mut global_const_mask = 0u64;
        let mut global_var_const_cache: Vec<u8> = Vec::new();
        for var in global_scope.get_var_iterable(compiler) {
            let idx = var.index();
            let is_const = var.is_const(compiler)
                || Normalize::is_function_expression_name_node(compiler, var.get_node(compiler))
                || var
                    .get_jsdoc_info(compiler)
                    .is_some_and(|info| info.is_constant());
            if global_var_const_cache.len() <= idx {
                global_var_const_cache.resize(idx + 1, 0);
            }
            global_var_const_cache[idx] = if is_const { 2 } else { 1 };
            if is_const {
                let name = var.get_name(compiler);
                global_const_mask |= 1u64 << (name.hash_code() & 63);
                global_consts.insert(name);
            }
        }

        // 3. Process externs serially (fast bundled-extern prefix skip), reusing the precomputed
        // global scope table (kept alive for any per-script fallback below).
        let mut propagate_reusable = PropagateConstantPropertyOverVars::new_with_global_cache(
            self.assert_on_change,
            global_scope,
            global_var_const_cache,
            global_const_mask,
            &global_consts,
        );
        if externs.is_root(compiler)
            && compiler
                .get_options()
                .get_synthetic_block_start_marker()
                .is_none()
        {
            let window_name = JsString::from("window");
            let window_is_const = (global_const_mask & (1u64 << (window_name.hash_code() & 63)))
                != 0
                && global_consts.contains(&window_name);
            let mut ext_child = externs.get_first_child(compiler);
            while let Some(script) = ext_child {
                ext_child = script.get_next(compiler);
                if script.is_script(compiler)
                    && let Some(record) = compiler
                        .parsed_script_record_with_generated::<BundledScript>(
                            script,
                            SnapshotUse::SyntaxAndNonParamNames,
                        )
                    && let Some(names) = ScriptNames::of(compiler, script, record.data)
                {
                    let mut constants = false;
                    if (global_const_mask & record.data.name_hash_mask) != 0 {
                        for (name, nodes) in names.references() {
                            if (global_const_mask & (1u64 << (name.hash_code() & 63))) == 0
                                || !global_consts.contains(name)
                            {
                                continue;
                            }
                            constants = true;
                            for n in nodes {
                                if !n.get_boolean_prop(compiler, Prop::IS_CONSTANT_NAME)
                                    && !NodeUtil::is_nonlocal_module_export_name(compiler, n)
                                {
                                    n.put_boolean_prop(compiler, Prop::IS_CONSTANT_NAME, true);
                                }
                            }
                        }
                    }
                    let mut st = if constants || window_is_const {
                        record.generated.or(record.rest)
                    } else {
                        record.rest
                    };
                    while let Some(s) = st {
                        st = s.get_next(compiler);
                        NodeTraversal::builder()
                            .set_compiler(compiler)
                            .set_callback(&mut propagate_reusable)
                            .set_scope_creator(&mut global_scope_creator)
                            .traverse_with_scope(s, global_scope);
                    }
                } else {
                    NodeTraversal::builder()
                        .set_compiler(compiler)
                        .set_callback(&mut propagate_reusable)
                        .set_scope_creator(&mut global_scope_creator)
                        .traverse_with_scope(script, global_scope);
                }
            }
        } else {
            NodeTraversal::builder()
                .set_compiler(compiler)
                .set_callback(&mut propagate_reusable)
                .set_scope_creator(&mut global_scope_creator)
                .traverse_with_scope(externs, global_scope);
        }

        // 4. Collect scripts under `root` and partition giant IIFEs into statement chunks.
        let mut scripts: Vec<NodeId> = Vec::new();
        if root.is_script(compiler) {
            scripts.push(root);
        } else {
            let mut child = root.get_first_child(compiler);
            while let Some(c) = child {
                scripts.push(c);
                child = c.get_next(compiler);
            }
        }
        if scripts.is_empty() {
            return;
        }

        let ast: &Ast = &compiler.ast;
        let convention: &dyn CodingConvention = compiler.get_coding_convention();
        let mut headers: Vec<Arc<IifeScopeHeader>> = Vec::new();
        let mut script_header: Vec<Option<usize>> = vec![None; scripts.len()];
        let mut units: Vec<Pass2WorkUnit> = Vec::new();

        for (script_idx, &script) in scripts.iter().enumerate() {
            if let Some((iife_fn, iife_call, iife_body)) = single_large_iife_in_script(ast, script)
                && let Some(header) = pre_scan_iife_header(
                    ast,
                    convention,
                    &global_consts,
                    global_const_mask,
                    iife_fn,
                    iife_call,
                    iife_body,
                )
            {
                let header_idx = headers.len();
                headers.push(Arc::new(header));
                script_header[script_idx] = Some(header_idx);
                let mut cur = iife_body.get_first_child(ast);
                while let Some(first) = cur {
                    let mut count = 0usize;
                    let mut c = Some(first);
                    while let Some(node) = c {
                        count += 1;
                        c = node.get_next(ast);
                        if count >= PASS2_IIFE_STMT_CHUNK {
                            break;
                        }
                    }
                    units.push(Pass2WorkUnit::IifeBodyChunk {
                        script_idx,
                        header_idx,
                        first,
                        count,
                    });
                    cur = c;
                }
                continue;
            }
            // Split large non-IIFE scripts (e.g. ES6 single-bundle modules) into top-level
            // statement chunks so single-script inputs also scale across workers.
            let mut stmt_count = 0usize;
            let mut c = script.get_first_child(ast);
            while let Some(node) = c {
                stmt_count += 1;
                if stmt_count >= PASS2_IIFE_STMT_CHUNK {
                    break;
                }
                c = node.get_next(ast);
            }
            if script.is_script(ast) && stmt_count >= PASS2_IIFE_STMT_CHUNK {
                let mut cur = script.get_first_child(ast);
                while let Some(first) = cur {
                    let mut count = 0usize;
                    let mut s = Some(first);
                    while let Some(node) = s {
                        count += 1;
                        s = node.get_next(ast);
                        if count >= PASS2_IIFE_STMT_CHUNK {
                            break;
                        }
                    }
                    units.push(Pass2WorkUnit::ScriptStmtChunk {
                        script_idx,
                        first,
                        count,
                    });
                    cur = s;
                }
            } else {
                units.push(Pass2WorkUnit::WholeScript { script_idx, script });
            }
        }

        let threads = parallel_thread_count_for_chars(
            units.len(),
            2,
            root_source_chars(&compiler.ast, root),
            250_000,
            8,
        );
        let run_unit = |idx: usize, unit: &Pass2WorkUnit| match *unit {
            Pass2WorkUnit::WholeScript { script_idx, script } => {
                let mut walker =
                    Pass2LocalWalker::new(ast, convention, &global_consts, global_const_mask, None);
                if walker.walk_global_subtree(script).is_err() {
                    return Some(Err((idx, script_idx)));
                }
                Some(Ok(Pass2UnitOutput {
                    unit_idx: idx,
                    rewrites: walker.rewrites,
                    const_marks: walker.const_marks,
                }))
            }
            Pass2WorkUnit::ScriptStmtChunk {
                script_idx,
                first,
                count,
            } => {
                let mut walker =
                    Pass2LocalWalker::new(ast, convention, &global_consts, global_const_mask, None);
                let mut cur = Some(first);
                let mut rem = count;
                while rem > 0
                    && let Some(stmt) = cur
                {
                    if walker.walk_global_subtree(stmt).is_err() {
                        return Some(Err((idx, script_idx)));
                    }
                    cur = stmt.get_next(ast);
                    rem -= 1;
                }
                Some(Ok(Pass2UnitOutput {
                    unit_idx: idx,
                    rewrites: walker.rewrites,
                    const_marks: walker.const_marks,
                }))
            }
            Pass2WorkUnit::IifeBodyChunk {
                script_idx,
                header_idx,
                first,
                count,
            } => {
                let header = &headers[header_idx];
                let mut walker = Pass2LocalWalker::new(
                    ast,
                    convention,
                    &global_consts,
                    global_const_mask,
                    Some(header),
                );
                let mut cur = Some(first);
                let mut rem = count;
                while rem > 0
                    && let Some(stmt) = cur
                {
                    if !header.detached_vars.contains(&stmt)
                        && walker.walk_local_node(stmt, stmt.get_parent(ast)).is_err()
                    {
                        return Some(Err((idx, script_idx)));
                    }
                    cur = stmt.get_next(ast);
                    rem -= 1;
                }
                Some(Ok(Pass2UnitOutput {
                    unit_idx: idx,
                    rewrites: walker.rewrites,
                    const_marks: walker.const_marks,
                }))
            }
        };

        let mut per_unit: Vec<Option<Pass2UnitOutput>> = (0..units.len()).map(|_| None).collect();
        let mut fallback_script: Vec<bool> = vec![false; scripts.len()];
        if threads >= 2 && units.len() >= 2 {
            let worker_batches = run_scoped_indexed("normalize-pass2", threads, &units, run_unit);
            for batch in worker_batches {
                for (_, res) in batch {
                    match res {
                        Ok(out) => {
                            let unit_idx = out.unit_idx;
                            per_unit[unit_idx] = Some(out);
                        }
                        Err((_, script_idx)) => fallback_script[script_idx] = true,
                    }
                }
            }
        } else {
            for (idx, unit) in units.iter().enumerate() {
                if let Some(res) = run_unit(idx, unit) {
                    match res {
                        Ok(out) => {
                            let unit_idx = out.unit_idx;
                            per_unit[unit_idx] = Some(out);
                        }
                        Err((_, script_idx)) => fallback_script[script_idx] = true,
                    }
                }
            }
        }

        if verify {
            let mut par_rewrites: Vec<DuplicateVarRewrite> = Vec::new();
            let mut par_consts: Vec<NodeId> = Vec::new();
            let all_parallel = fallback_script.iter().all(|&f| !f);
            if all_parallel {
                let mut cursor = 0usize;
                for (script_idx, header_opt) in script_header.iter().enumerate() {
                    let start = cursor;
                    while cursor < units.len() && unit_script_idx(&units[cursor]) == script_idx {
                        cursor += 1;
                    }
                    if let Some(h_idx) = *header_opt {
                        let h = &headers[h_idx];
                        par_rewrites.extend_from_slice(&h.header_rewrites);
                        par_consts.extend_from_slice(&h.header_const_marks);
                    }
                    for out in per_unit[start..cursor].iter().flatten() {
                        par_rewrites.extend_from_slice(&out.rewrites);
                        par_consts.extend_from_slice(&out.const_marks);
                    }
                }
            }

            let serial_rewrites_log = Rc::new(RefCell::new(Vec::new()));
            let mut propagate = PropagateConstantPropertyOverVars::new(self.assert_on_change);
            propagate.verify_const_marks = Some(Vec::new());
            let mut verify_scope_creator = SyntacticScopeCreator::new_with_redeclaration_handler(
                Box::new(DuplicateDeclarationHandler::new_with_verify_log(
                    self,
                    serial_rewrites_log.clone(),
                )),
            );
            NodeTraversal::builder()
                .set_compiler(compiler)
                .set_callback(&mut propagate)
                .set_scope_creator(&mut verify_scope_creator)
                .traverse_with_scope(root, global_scope);

            if all_parallel {
                let ser_rewrites = serial_rewrites_log.borrow();
                let ser_consts = propagate.verify_const_marks.unwrap_or_default();
                assert_eq!(
                    par_rewrites.len(),
                    ser_rewrites.len(),
                    "CLOSURE_RS_NORMALIZE_PASS2_PARALLEL=verify: duplicate var rewrite count mismatch (parallel={}, serial={})",
                    par_rewrites.len(),
                    ser_rewrites.len()
                );
                for (i, (p, s)) in par_rewrites.iter().zip(ser_rewrites.iter()).enumerate() {
                    assert_eq!(
                        p, s,
                        "CLOSURE_RS_NORMALIZE_PASS2_PARALLEL=verify: rewrite #{i} mismatch"
                    );
                }
                // Compare sets of marked const nodes (IIFE outer call args may be logged right
                // before vs after body statements; the set of nodes receiving IS_CONSTANT_NAME=true
                // must be 100% identical).
                let par_set: LookupSet<NodeId> = par_consts.iter().copied().collect();
                let ser_set: LookupSet<NodeId> = ser_consts.iter().copied().collect();
                assert_eq!(
                    par_set.len(),
                    ser_set.len(),
                    "CLOSURE_RS_NORMALIZE_PASS2_PARALLEL=verify: const mark count mismatch (parallel={}, serial={})",
                    par_set.len(),
                    ser_set.len()
                );
                for &n in &ser_consts {
                    assert!(
                        par_set.contains(&n),
                        "CLOSURE_RS_NORMALIZE_PASS2_PARALLEL=verify: parallel missed const mark on {}",
                        n.to_string_tree(compiler)
                    );
                }
            }
            return;
        }

        // 5. Apply rewrites and constant markings serially in exact script order; fall back
        // serially only for scripts that encountered unsupported constructs.
        let handler = DuplicateDeclarationHandler::new(self);
        let mut cursor = 0usize;
        for (script_idx, &script_node) in scripts.iter().enumerate() {
            let start = cursor;
            while cursor < units.len() && unit_script_idx(&units[cursor]) == script_idx {
                cursor += 1;
            }
            if fallback_script[script_idx] {
                NodeTraversal::builder()
                    .set_compiler(compiler)
                    .set_callback(&mut propagate_reusable)
                    .set_scope_creator(&mut global_scope_creator)
                    .traverse_with_scope(script_node, global_scope);
                continue;
            }
            if let Some(h_idx) = script_header[script_idx] {
                let h = &headers[h_idx];
                for &rw in &h.header_rewrites {
                    handler.replace_var_with_assignment(
                        compiler,
                        rw.name_node,
                        rw.var_node,
                        rw.grandparent,
                    );
                }
                for &n in &h.header_const_marks {
                    n.put_boolean_prop(compiler, Prop::IS_CONSTANT_NAME, true);
                }
            }
            for out in per_unit[start..cursor].iter().flatten() {
                for &rw in &out.rewrites {
                    handler.replace_var_with_assignment(
                        compiler,
                        rw.name_node,
                        rw.var_node,
                        rw.grandparent,
                    );
                }
                for &n in &out.const_marks {
                    n.put_boolean_prop(compiler, Prop::IS_CONSTANT_NAME, true);
                }
            }
        }
    }
}

#[inline]
fn unit_script_idx(unit: &Pass2WorkUnit) -> usize {
    match *unit {
        Pass2WorkUnit::WholeScript { script_idx, .. }
        | Pass2WorkUnit::ScriptStmtChunk { script_idx, .. }
        | Pass2WorkUnit::IifeBodyChunk { script_idx, .. } => script_idx,
    }
}

/// Returns `(iife_fn, iife_call, iife_body)` if `script` consists solely of one top-level IIFE
/// statement whose body has more than `PASS2_IIFE_STMT_CHUNK` statements.
fn single_large_iife_in_script(ast: &Ast, script: NodeId) -> Option<(NodeId, NodeId, NodeId)> {
    if !script.is_script(ast) {
        return None;
    }
    let stmt = script.get_first_child(ast)?;
    if stmt.get_next(ast).is_some() || !stmt.is_expr_result(ast) {
        return None;
    }
    let mut expr = stmt.get_first_child(ast)?;
    if matches!(
        expr.get_token(ast),
        Token::NOT | Token::POS | Token::NEG | Token::VOID | Token::BITNOT
    ) {
        expr = expr.get_first_child(ast)?;
    }
    if !expr.is_call(ast) {
        return None;
    }
    let callee = expr.get_first_child(ast)?;
    if !callee.is_function(ast) {
        return None;
    }
    let body = callee.get_last_child(ast)?;
    if !body.is_block(ast) {
        return None;
    }
    let mut count = 0usize;
    let mut cur = body.get_first_child(ast);
    while let Some(c) = cur {
        count += 1;
        if count > PASS2_IIFE_STMT_CHUNK {
            return Some((callee, expr, body));
        }
        cur = c.get_next(ast);
    }
    None
}

#[derive(Clone, Copy)]
struct LocalDeclSlot {
    name_node: NodeId,
    decl_parent: NodeId,
    is_param: bool,
    is_const: bool,
}

fn compute_decl_is_const(ast: &Ast, name_node: NodeId, decl_parent: NodeId) -> bool {
    decl_parent.is_const(ast)
        || Normalize::is_function_expression_name_node(ast, Some(name_node))
        || NodeUtil::get_best_jsdoc_info(ast, name_node).is_some_and(|info| info.is_constant())
}

fn pre_scan_iife_header(
    ast: &Ast,
    convention: &dyn CodingConvention,
    global_consts: &LookupSet<JsString>,
    global_const_mask: u64,
    iife_fn: NodeId,
    iife_call: NodeId,
    iife_body: NodeId,
) -> Option<IifeScopeHeader> {
    let mut header_rewrites = Vec::new();
    let mut detached_vars: LookupSet<NodeId> = LookupSet::default();

    // 1. Scan IIFE function scope (params + optional function expression name).
    let fn_name = iife_fn.get_first_child(ast)?;
    let params = fn_name.get_next(ast)?;
    let mut fn_slots: LookupMap<JsString, LocalDeclSlot> = LookupMap::default();
    let mut outer_vars: LookupMap<JsString, bool> = LookupMap::default();
    let mut const_mask = global_const_mask;
    let mut param = params.get_first_child(ast);
    while let Some(p) = param {
        if !p.is_name(ast) {
            return None; // default / rest / destructuring param -> fall back
        }
        let name = p.get_string_ref(ast);
        if *name != "arguments" && !fn_slots.contains_key(name) {
            let is_const = compute_decl_is_const(ast, p, params);
            if is_const {
                const_mask |= 1u64 << (name.hash_code() & 63);
            }
            outer_vars.insert(name.clone(), is_const);
            fn_slots.insert(
                name.clone(),
                LocalDeclSlot {
                    name_node: p,
                    decl_parent: params,
                    is_param: true,
                    is_const,
                },
            );
        }
        param = p.get_next(ast);
    }
    if !fn_name.get_string_ref(ast).is_empty() && NodeUtil::is_function_expression(ast, iife_fn) {
        let name = fn_name.get_string_ref(ast);
        if *name != "arguments" && !fn_slots.contains_key(name) {
            let is_const = compute_decl_is_const(ast, fn_name, iife_fn);
            if is_const {
                const_mask |= 1u64 << (name.hash_code() & 63);
            }
            outer_vars.insert(name.clone(), is_const);
            fn_slots.insert(
                name.clone(),
                LocalDeclSlot {
                    name_node: fn_name,
                    decl_parent: iife_fn,
                    is_param: false,
                    is_const,
                },
            );
        }
    }

    // 2. Scan IIFE body shallow hoist/block declarations.
    let mut body_slots: LookupMap<JsString, LocalDeclSlot> = LookupMap::default();
    scan_pass2_scope_decls(
        ast,
        iife_body,
        iife_body,
        true,
        true,
        true,
        Some(&fn_slots),
        &mut body_slots,
        Some(&mut outer_vars),
        &mut const_mask,
        &mut header_rewrites,
        &mut detached_vars,
    )
    .ok()?;

    // 4. Collect const marks for fn_name, params, and IIFE call arguments outside `iife_body`.
    let mut header_const_marks = Vec::new();
    let check_name_with_fn_scope = |n: NodeId, marks: &mut Vec<NodeId>| {
        if !n.is_name(ast)
            || n.get_string_ref(ast).is_empty()
            || n.get_boolean_prop(ast, Prop::IS_CONSTANT_NAME)
            || NodeUtil::is_nonlocal_module_export_name(ast, n)
        {
            return;
        }
        let name = n.get_string_ref(ast);
        let var_is_const = match fn_slots.get(name) {
            Some(slot) => slot.is_const,
            None => global_consts.contains(name),
        };
        if var_is_const || NodeUtil::is_constant_by_convention(ast, convention, n) {
            marks.push(n);
        }
    };
    check_name_with_fn_scope(fn_name, &mut header_const_marks);
    let mut p = params.get_first_child(ast);
    while let Some(param) = p {
        check_name_with_fn_scope(param, &mut header_const_marks);
        p = param.get_next(ast);
    }
    let mut arg = iife_fn.get_next(ast);
    while let Some(a) = arg {
        let mut arg_walker =
            Pass2LocalWalker::new(ast, convention, global_consts, global_const_mask, None);
        arg_walker.walk_global_subtree(a).ok()?;
        if !arg_walker.rewrites.is_empty() {
            return None;
        }
        header_const_marks.extend(arg_walker.const_marks);
        arg = a.get_next(ast);
    }
    // Check for any other children of iife_call (already walked fn_name/params/args).
    debug_assert_eq!(iife_call.get_first_child(ast), Some(iife_fn));

    Some(IifeScopeHeader {
        outer_vars,
        const_mask,
        detached_vars,
        header_rewrites,
        header_const_marks,
    })
}

struct Pass2ScopeFrame {
    slots: LookupMap<JsString, LocalDeclSlot>,
    const_mask: u64,
    is_function_scope: bool,
}

struct Pass2LocalWalker<'a> {
    ast: &'a Ast,
    convention: &'a dyn CodingConvention,
    global_consts: &'a LookupSet<JsString>,
    global_const_mask: u64,
    iife_header: Option<&'a IifeScopeHeader>,
    scopes: Vec<Pass2ScopeFrame>,
    detached_vars: LookupSet<NodeId>,
    rewrites: Vec<DuplicateVarRewrite>,
    const_marks: Vec<NodeId>,
}

impl<'a> Pass2LocalWalker<'a> {
    fn new(
        ast: &'a Ast,
        convention: &'a dyn CodingConvention,
        global_consts: &'a LookupSet<JsString>,
        global_const_mask: u64,
        iife_header: Option<&'a IifeScopeHeader>,
    ) -> Self {
        Self {
            ast,
            convention,
            global_consts,
            global_const_mask,
            iife_header,
            scopes: Vec::new(),
            detached_vars: LookupSet::default(),
            rewrites: Vec::new(),
            const_marks: Vec::new(),
        }
    }

    #[inline]
    fn current_const_mask(&self) -> u64 {
        if let Some(top) = self.scopes.last() {
            top.const_mask
        } else if let Some(h) = self.iife_header {
            h.const_mask
        } else {
            self.global_const_mask
        }
    }

    #[inline]
    fn resolve_var_is_const(&self, name: &JsString) -> bool {
        let mask = self.current_const_mask();
        let bit = 1u64 << (name.hash_code() & 63);
        if (mask & bit) == 0 {
            return false;
        }
        for frame in self.scopes.iter().rev() {
            if let Some(slot) = frame.slots.get(name) {
                return slot.is_const;
            }
        }
        if let Some(h) = self.iife_header
            && let Some(&is_const) = h.outer_vars.get(name)
        {
            return is_const;
        }
        self.global_consts.contains(name)
    }

    #[inline]
    fn visit_name(&mut self, n: NodeId) {
        let name = n.get_string_ref(self.ast);
        if name.is_empty()
            || n.get_boolean_prop(self.ast, Prop::IS_CONSTANT_NAME)
            || NodeUtil::is_nonlocal_module_export_name(self.ast, n)
        {
            return;
        }
        let should_be_constant = self.resolve_var_is_const(name)
            || NodeUtil::is_constant_by_convention(self.ast, self.convention, n);
        if should_be_constant {
            self.const_marks.push(n);
        }
    }

    fn walk_global_subtree(&mut self, n: NodeId) -> Result<(), ()> {
        let token = n.get_token(self.ast);
        match token {
            Token::NUMBER
            | Token::STRINGLIT
            | Token::THIS
            | Token::TRUE
            | Token::FALSE
            | Token::NULL
            | Token::EMPTY
            | Token::REGEXP
            | Token::TEMPLATELIT_STRING
            | Token::BIGINT
            | Token::BREAK
            | Token::CONTINUE
            | Token::DEBUGGER => return Ok(()),
            Token::NAME => {
                if let Some(mut c) = n.get_first_child(self.ast) {
                    loop {
                        self.walk_global_subtree(c)?;
                        let Some(next) = c.get_next(self.ast) else {
                            break;
                        };
                        c = next;
                    }
                }
                self.visit_name(n);
                return Ok(());
            }
            Token::GETPROP | Token::OPTCHAIN_GETPROP => {
                if let Some(c) = n.get_first_child(self.ast) {
                    self.walk_global_subtree(c)?;
                }
                return Ok(());
            }
            Token::WITH | Token::IMPORT | Token::EXPORT | Token::MODULE_BODY => return Err(()),
            Token::CLASS => return self.walk_class(n),
            Token::CLASS_MEMBERS => return self.walk_class_members(n),
            Token::CALL => {
                if n.get_first_child(self.ast)
                    .is_some_and(|c| c.is_name(self.ast) && c.get_string_ref(self.ast) == "eval")
                {
                    return Err(());
                }
            }
            Token::FUNCTION => {
                return self.walk_function(n, n.get_parent(self.ast));
            }
            Token::BLOCK => {
                if NodeUtil::creates_block_scope(self.ast, n) {
                    return self.walk_block_scoped(n);
                }
            }
            Token::FOR
            | Token::FOR_IN
            | Token::FOR_OF
            | Token::FOR_AWAIT_OF
            | Token::SWITCH_BODY => {
                return self.walk_block_scoped(n);
            }
            _ => {}
        }
        let mut child = n.get_first_child(self.ast);
        while let Some(c) = child {
            self.walk_global_subtree(c)?;
            child = c.get_next(self.ast);
        }
        Ok(())
    }

    fn walk_function(&mut self, n: NodeId, parent: Option<NodeId>) -> Result<(), ()> {
        let fn_name = n.get_first_child(self.ast).unwrap();
        let is_function_declaration =
            parent.is_some() && NodeUtil::is_function_declaration(self.ast, n);
        if is_function_declaration {
            if self.scopes.is_empty() && self.iife_header.is_none() {
                self.visit_name(fn_name);
            } else {
                self.walk_local_node(fn_name, Some(n))?;
            }
        }

        // Push FUNCTION scope (params + optional function expression name).
        let args = fn_name.get_next(self.ast).unwrap();
        let body = args.get_next(self.ast).unwrap();
        let mut slots: LookupMap<JsString, LocalDeclSlot> = LookupMap::default();
        let mut mask = self.current_const_mask();
        let mut supported = true;
        NodeUtil::visit_lhs_nodes_in_node_readonly(self.ast, args, &mut |p| {
            let decl_parent = p.get_parent(self.ast).unwrap();
            let name = p.get_string_ref(self.ast);
            if !p.is_name(self.ast) || (*name == "arguments" && decl_parent != args) {
                supported = false;
            } else if *name != "arguments" && !slots.contains_key(name) {
                let is_const = compute_decl_is_const(self.ast, p, args);
                if is_const {
                    mask |= 1u64 << (name.hash_code() & 63);
                }
                slots.insert(
                    name.clone(),
                    LocalDeclSlot {
                        name_node: p,
                        decl_parent,
                        is_param: true,
                        is_const,
                    },
                );
            }
        });
        if !supported {
            return Err(());
        }
        if !fn_name.get_string_ref(self.ast).is_empty()
            && NodeUtil::is_function_expression(self.ast, n)
        {
            let name = fn_name.get_string_ref(self.ast);
            if *name != "arguments" && !slots.contains_key(name) {
                let is_const = compute_decl_is_const(self.ast, fn_name, n);
                if is_const {
                    mask |= 1u64 << (name.hash_code() & 63);
                }
                slots.insert(
                    name.clone(),
                    LocalDeclSlot {
                        name_node: fn_name,
                        decl_parent: n,
                        is_param: false,
                        is_const,
                    },
                );
            }
        }
        self.scopes.push(Pass2ScopeFrame {
            slots,
            const_mask: mask,
            is_function_scope: true,
        });

        if !is_function_declaration {
            self.walk_local_node(fn_name, Some(n))?;
        }
        self.walk_local_node(args, Some(n))?;
        self.walk_local_node(body, Some(n))?;

        self.scopes.pop();
        Ok(())
    }

    fn walk_block_scoped(&mut self, n: NodeId) -> Result<(), ()> {
        let is_function_block = n.is_block(self.ast) && NodeUtil::is_function_block(self.ast, n);
        let hoist = is_function_block || NodeUtil::is_class_static_block(self.ast, n);
        let mut slots: LookupMap<JsString, LocalDeclSlot> = LookupMap::default();
        let parent_fn_slots: Option<&LookupMap<JsString, LocalDeclSlot>> = if is_function_block {
            self.scopes
                .last()
                .filter(|f| f.is_function_scope)
                .map(|f| &f.slots)
        } else {
            None
        };
        let mut mask = self.current_const_mask();
        scan_pass2_scope_decls(
            self.ast,
            n,
            n,
            hoist,
            true,
            is_function_block,
            parent_fn_slots,
            &mut slots,
            None,
            &mut mask,
            &mut self.rewrites,
            &mut self.detached_vars,
        )?;
        self.scopes.push(Pass2ScopeFrame {
            slots,
            const_mask: mask,
            is_function_scope: false,
        });

        let mut child = n.get_first_child(self.ast);
        if self.detached_vars.is_empty() {
            while let Some(c) = child {
                self.walk_local_node(c, Some(n))?;
                child = c.get_next(self.ast);
            }
        } else {
            while let Some(c) = child {
                if !self.detached_vars.contains(&c) {
                    self.walk_local_node(c, Some(n))?;
                }
                child = c.get_next(self.ast);
            }
        }

        self.scopes.pop();
        Ok(())
    }

    fn walk_class(&mut self, n: NodeId) -> Result<(), ()> {
        let class_name = n.get_first_child(self.ast).unwrap();
        let extends_clause = class_name.get_next(self.ast).unwrap();
        let body = extends_clause.get_next(self.ast).unwrap();
        let is_class_expr = NodeUtil::is_class_expression(self.ast, n);
        let in_global = self.scopes.is_empty() && self.iife_header.is_none();

        if in_global {
            self.walk_global_subtree(extends_clause)?;
            if !is_class_expr {
                self.walk_global_subtree(class_name)?;
            }
        } else {
            self.walk_local_node(extends_clause, Some(n))?;
            if !is_class_expr {
                self.walk_local_node(class_name, Some(n))?;
            }
        }

        let mut slots: LookupMap<JsString, LocalDeclSlot> = LookupMap::default();
        let mut mask = self.current_const_mask();
        if is_class_expr
            && !class_name.is_empty(self.ast)
            && !class_name.get_string_ref(self.ast).is_empty()
        {
            let name = class_name.get_string_ref(self.ast);
            if *name != "arguments" {
                let is_const = compute_decl_is_const(self.ast, class_name, n);
                if is_const {
                    mask |= 1u64 << (name.hash_code() & 63);
                }
                slots.insert(
                    name.clone(),
                    LocalDeclSlot {
                        name_node: class_name,
                        decl_parent: n,
                        is_param: false,
                        is_const,
                    },
                );
            }
        }
        self.scopes.push(Pass2ScopeFrame {
            slots,
            const_mask: mask,
            is_function_scope: false,
        });

        if is_class_expr {
            self.walk_local_node(class_name, Some(n))?;
        }
        self.walk_class_members(body)?;

        self.scopes.pop();
        Ok(())
    }

    fn walk_class_members(&mut self, n: NodeId) -> Result<(), ()> {
        let mut child = n.get_first_child(self.ast);
        while let Some(c) = child {
            if c.is_computed_prop(self.ast) || c.is_computed_field_def(self.ast) {
                self.walk_local_node(c.get_first_child(self.ast).unwrap(), Some(c))?;
            }
            child = c.get_next(self.ast);
        }
        let mut child = n.get_first_child(self.ast);
        while let Some(c) = child {
            match c.get_token(self.ast) {
                Token::COMPUTED_PROP => {
                    self.walk_local_node(c.get_last_child(self.ast).unwrap(), Some(c))?;
                }
                Token::COMPUTED_FIELD_DEF => {
                    let mask = self.current_const_mask();
                    self.scopes.push(Pass2ScopeFrame {
                        slots: LookupMap::default(),
                        const_mask: mask,
                        is_function_scope: false,
                    });
                    if c.has_two_children(self.ast) {
                        self.walk_local_node(c.get_last_child(self.ast).unwrap(), Some(c))?;
                    }
                    self.scopes.pop();
                }
                Token::MEMBER_FIELD_DEF => {
                    let mask = self.current_const_mask();
                    self.scopes.push(Pass2ScopeFrame {
                        slots: LookupMap::default(),
                        const_mask: mask,
                        is_function_scope: false,
                    });
                    if let Some(first) = c.get_first_child(self.ast) {
                        self.walk_local_node(first, Some(c))?;
                    }
                    self.scopes.pop();
                }
                Token::BLOCK
                | Token::MEMBER_FUNCTION_DEF
                | Token::MEMBER_VARIABLE_DEF
                | Token::GETTER_DEF
                | Token::SETTER_DEF => {
                    self.walk_local_node(c, Some(n))?;
                }
                _ => return Err(()),
            }
            child = c.get_next(self.ast);
        }
        Ok(())
    }

    fn walk_local_node(&mut self, n: NodeId, parent: Option<NodeId>) -> Result<(), ()> {
        let token = n.get_token(self.ast);
        match token {
            Token::NUMBER
            | Token::STRINGLIT
            | Token::THIS
            | Token::TRUE
            | Token::FALSE
            | Token::NULL
            | Token::EMPTY
            | Token::REGEXP
            | Token::TEMPLATELIT_STRING
            | Token::BIGINT
            | Token::BREAK
            | Token::CONTINUE
            | Token::DEBUGGER => return Ok(()),
            Token::NAME => {
                if let Some(mut c) = n.get_first_child(self.ast) {
                    if self.detached_vars.is_empty() {
                        loop {
                            self.walk_local_node(c, Some(n))?;
                            let Some(next) = c.get_next(self.ast) else {
                                break;
                            };
                            c = next;
                        }
                    } else {
                        loop {
                            if !self.detached_vars.contains(&c) {
                                self.walk_local_node(c, Some(n))?;
                            }
                            let Some(next) = c.get_next(self.ast) else {
                                break;
                            };
                            c = next;
                        }
                    }
                }
                self.visit_name(n);
                return Ok(());
            }
            Token::GETPROP | Token::OPTCHAIN_GETPROP => {
                if let Some(c) = n.get_first_child(self.ast) {
                    self.walk_local_node(c, Some(n))?;
                }
                return Ok(());
            }
            Token::WITH | Token::IMPORT | Token::EXPORT | Token::MODULE_BODY => return Err(()),
            Token::CLASS => return self.walk_class(n),
            Token::CLASS_MEMBERS => return self.walk_class_members(n),
            Token::CALL => {
                if n.get_first_child(self.ast)
                    .is_some_and(|c| c.is_name(self.ast) && c.get_string_ref(self.ast) == "eval")
                {
                    return Err(());
                }
            }
            Token::FUNCTION => {
                return self.walk_function(n, parent);
            }
            Token::BLOCK => {
                if NodeUtil::creates_block_scope(self.ast, n) {
                    return self.walk_block_scoped(n);
                }
            }
            Token::FOR
            | Token::FOR_IN
            | Token::FOR_OF
            | Token::FOR_AWAIT_OF
            | Token::SWITCH_BODY => {
                return self.walk_block_scoped(n);
            }
            _ => {}
        }
        let mut child = n.get_first_child(self.ast);
        if self.detached_vars.is_empty() {
            while let Some(c) = child {
                self.walk_local_node(c, Some(n))?;
                child = c.get_next(self.ast);
            }
        } else {
            while let Some(c) = child {
                if !self.detached_vars.contains(&c) {
                    self.walk_local_node(c, Some(n))?;
                }
                child = c.get_next(self.ast);
            }
        }
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn scan_pass2_scope_decls(
    ast: &Ast,
    n: NodeId,
    scope_root: NodeId,
    hoist_scope: bool,
    block_scope: bool,
    is_function_block: bool,
    parent_fn_slots: Option<&LookupMap<JsString, LocalDeclSlot>>,
    slots: &mut LookupMap<JsString, LocalDeclSlot>,
    mut outer_vars: Option<&mut LookupMap<JsString, bool>>,
    const_mask: &mut u64,
    rewrites: &mut Vec<DuplicateVarRewrite>,
    detached_vars: &mut LookupSet<NodeId>,
) -> Result<(), ()> {
    match n.get_token(ast) {
        Token::VAR => {
            if hoist_scope {
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    if !c.is_name(ast) {
                        declare_pass2_pattern_vars(
                            ast,
                            c,
                            n,
                            is_function_block,
                            parent_fn_slots,
                            slots,
                            outer_vars.as_deref_mut(),
                            const_mask,
                        )?;
                        child = c.get_next(ast);
                        continue;
                    }
                    declare_pass2_var(
                        ast,
                        c,
                        n,
                        is_function_block,
                        parent_fn_slots,
                        slots,
                        outer_vars.as_deref_mut(),
                        const_mask,
                        rewrites,
                        detached_vars,
                    )?;
                    child = c.get_next(ast);
                }
            }
            return Ok(());
        }
        Token::LET | Token::CONST => {
            if block_scope {
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    if !c.is_name(ast) {
                        declare_pass2_pattern_vars(
                            ast,
                            c,
                            n,
                            is_function_block,
                            parent_fn_slots,
                            slots,
                            outer_vars.as_deref_mut(),
                            const_mask,
                        )?;
                        child = c.get_next(ast);
                        continue;
                    }
                    declare_pass2_var(
                        ast,
                        c,
                        n,
                        is_function_block,
                        parent_fn_slots,
                        slots,
                        outer_vars.as_deref_mut(),
                        const_mask,
                        rewrites,
                        detached_vars,
                    )?;
                    child = c.get_next(ast);
                }
            }
            return Ok(());
        }
        Token::IMPORT | Token::EXPORT | Token::MODULE_BODY => return Err(()),
        Token::CLASS => {
            if NodeUtil::is_class_expression(ast, n) || !block_scope {
                return Ok(());
            }
            let class_name_node = n.get_first_child(ast).unwrap();
            if !class_name_node.get_string_ref(ast).is_empty() {
                declare_pass2_var(
                    ast,
                    class_name_node,
                    n,
                    is_function_block,
                    parent_fn_slots,
                    slots,
                    outer_vars.as_deref_mut(),
                    const_mask,
                    rewrites,
                    detached_vars,
                )?;
            }
            return Ok(());
        }
        Token::FUNCTION => {
            if NodeUtil::is_function_expression(ast, n) || !block_scope {
                return Ok(());
            }
            let fn_name_node = n.get_first_child(ast).unwrap();
            if !fn_name_node.get_string_ref(ast).is_empty() {
                declare_pass2_var(
                    ast,
                    fn_name_node,
                    n,
                    is_function_block,
                    parent_fn_slots,
                    slots,
                    outer_vars.as_deref_mut(),
                    const_mask,
                    rewrites,
                    detached_vars,
                )?;
            }
            return Ok(());
        }
        Token::CATCH => {
            if block_scope {
                let catch_var = n.get_first_child(ast).unwrap();
                if catch_var.is_name(ast) {
                    declare_pass2_var(
                        ast,
                        catch_var,
                        n,
                        is_function_block,
                        parent_fn_slots,
                        slots,
                        outer_vars.as_deref_mut(),
                        const_mask,
                        rewrites,
                        detached_vars,
                    )?;
                } else if !catch_var.is_empty(ast) {
                    declare_pass2_pattern_vars(
                        ast,
                        n,
                        n,
                        is_function_block,
                        parent_fn_slots,
                        slots,
                        outer_vars.as_deref_mut(),
                        const_mask,
                    )?;
                }
            }
            let block = n.get_second_child(ast).unwrap();
            return scan_pass2_scope_decls(
                ast,
                block,
                scope_root,
                hoist_scope,
                block_scope,
                is_function_block,
                parent_fn_slots,
                slots,
                outer_vars,
                const_mask,
                rewrites,
                detached_vars,
            );
        }
        _ => {}
    }

    let is_block_start = block_scope && n == scope_root;
    let entering_new_block = !is_block_start && NodeUtil::creates_block_scope(ast, n);
    if entering_new_block && !hoist_scope {
        return Ok(());
    }
    if NodeUtil::is_shallow_statement_tree(ast, Some(n)) {
        let mut child = n.get_first_child(ast);
        while let Some(current) = child {
            scan_pass2_scope_decls(
                ast,
                current,
                scope_root,
                hoist_scope,
                if entering_new_block {
                    false
                } else {
                    block_scope
                },
                is_function_block,
                parent_fn_slots,
                slots,
                outer_vars.as_deref_mut(),
                const_mask,
                rewrites,
                detached_vars,
            )?;
            child = current.get_next(ast);
        }
    }
    Ok(())
}

/// Declares the names of a destructuring pattern: those that `lhs`, a DESTRUCTURING_LHS or CATCH of
/// the declaration `declaration`, assigns. A name that is declared already keeps its declaration, as
/// `DuplicateDeclarationHandler` does nothing for a name in a pattern.
#[allow(clippy::too_many_arguments)]
fn declare_pass2_pattern_vars(
    ast: &Ast,
    lhs: NodeId,
    declaration: NodeId,
    is_function_block: bool,
    parent_fn_slots: Option<&LookupMap<JsString, LocalDeclSlot>>,
    slots: &mut LookupMap<JsString, LocalDeclSlot>,
    mut outer_vars: Option<&mut LookupMap<JsString, bool>>,
    const_mask: &mut u64,
) -> Result<(), ()> {
    let mut result = Ok(());
    NodeUtil::visit_lhs_nodes_in_node_readonly(ast, lhs, &mut |name_node| {
        if !name_node.is_name(ast) || name_node.get_string_ref(ast) == "arguments" {
            result = Err(());
            return;
        }
        let name = name_node.get_string_ref(ast);
        let is_shadowed_param = is_function_block
            && parent_fn_slots
                .and_then(|slots| slots.get(name))
                .is_some_and(|slot| slot.is_param);
        if is_shadowed_param || slots.contains_key(name) {
            return;
        }
        let is_const = compute_decl_is_const(ast, name_node, declaration);
        if is_const {
            *const_mask |= 1u64 << (name.hash_code() & 63);
        }
        if let Some(outer_vars) = outer_vars.as_deref_mut() {
            outer_vars.insert(name.clone(), is_const);
        }
        slots.insert(
            name.clone(),
            LocalDeclSlot {
                name_node,
                decl_parent: name_node.get_parent(ast).unwrap(),
                is_param: false,
                is_const,
            },
        );
    });
    result
}

#[allow(clippy::too_many_arguments)]
fn declare_pass2_var(
    ast: &Ast,
    name_node: NodeId,
    decl_parent: NodeId,
    is_function_block: bool,
    parent_fn_slots: Option<&LookupMap<JsString, LocalDeclSlot>>,
    slots: &mut LookupMap<JsString, LocalDeclSlot>,
    outer_vars: Option<&mut LookupMap<JsString, bool>>,
    const_mask: &mut u64,
    rewrites: &mut Vec<DuplicateVarRewrite>,
    detached_vars: &mut LookupSet<NodeId>,
) -> Result<(), ()> {
    let name = name_node.get_string_ref(ast);
    let existing = slots.get(name).copied();
    if let Some(ex) = existing
        && ex.name_node == name_node
    {
        return Ok(());
    }
    let shadowed_param = is_function_block
        && parent_fn_slots
            .and_then(|pf| pf.get(name))
            .is_some_and(|p| p.is_param);
    let is_arguments_redecl = is_function_block && *name == "arguments";

    if existing.is_some() || shadowed_param || is_arguments_redecl {
        if decl_parent.is_function(ast) {
            if is_arguments_redecl && existing.is_none() {
                return Err(());
            }
            if let Some(ex) = existing
                && ex.decl_parent.is_var(ast)
            {
                let grandparent = ex.decl_parent.get_parent(ast).unwrap();
                rewrites.push(DuplicateVarRewrite {
                    name_node: ex.name_node,
                    var_node: ex.decl_parent,
                    grandparent,
                });
                if !ex.name_node.has_children(ast) {
                    detached_vars.insert(ex.decl_parent);
                }
                let is_const = compute_decl_is_const(ast, name_node, decl_parent);
                if is_const {
                    *const_mask |= 1u64 << (name.hash_code() & 63);
                }
                if let Some(ov) = outer_vars {
                    ov.insert(name.clone(), is_const);
                }
                slots.insert(
                    name.clone(),
                    LocalDeclSlot {
                        name_node,
                        decl_parent,
                        is_param: false,
                        is_const,
                    },
                );
            }
        } else if decl_parent.is_var(ast) {
            if !decl_parent.has_one_child(ast) {
                return Err(());
            }
            let grandparent = decl_parent.get_parent(ast).unwrap();
            rewrites.push(DuplicateVarRewrite {
                name_node,
                var_node: decl_parent,
                grandparent,
            });
            if !name_node.has_children(ast) {
                detached_vars.insert(decl_parent);
            }
        }
    } else {
        let is_const = compute_decl_is_const(ast, name_node, decl_parent);
        if is_const {
            *const_mask |= 1u64 << (name.hash_code() & 63);
        }
        if let Some(ov) = outer_vars {
            ov.insert(name.clone(), is_const);
        }
        slots.insert(
            name.clone(),
            LocalDeclSlot {
                name_node,
                decl_parent,
                is_param: false,
                is_const,
            },
        );
    }
    Ok(())
}

// ============================================================================
// Rust-only (performance divergence): Normalize Pass 1 scope-free direct walker
// and parallel read-only `&Ast` pre-scan (`CLOSURE_RS_NORMALIZE_PASS1_FAST`).
// ============================================================================

const PASS1_STMT_CHUNK: usize = 256;
const PASS1_IIFE_MIN_STMTS: usize = 64;
const PASS1_LOCAL_LINEAR_LIMIT: usize = 12;

#[derive(Clone, Copy)]
struct SlotRef {
    node: NodeId,
    change_scope: NodeId,
    is_const_conv: bool,
    is_fn_decl_name: bool,
}

#[derive(Clone, Copy)]
struct IifeSlotRef {
    iife_slot: u32,
    node: NodeId,
    change_scope: NodeId,
    is_const_conv: bool,
    is_fn_decl_name: bool,
}

#[derive(Clone, Copy)]
enum Pass1StructuralOp {
    NormalizeBlocklessFn(NodeId),
    MoveNamedFunctions(NodeId),
    ExtractForInit { parent: NodeId, for_node: NodeId },
    ExtractForInVar { parent: NodeId, for_node: NodeId },
    SplitVarDecl { parent: NodeId, var_node: NodeId },
    AssignShorthand(NodeId),
    WhileToFor(NodeId),
}

#[derive(Clone, Copy)]
enum Pass1PlanEvent {
    ScopeAlloc { decl_start: u32, decl_len: u32 },
    DirectWalkStmt { stmt: NodeId, parent: NodeId },
}

#[derive(Default)]
struct Pass1UnitPlan {
    events: Vec<Pass1PlanEvent>,
    decls: Vec<JsString>,
    local_refs: Vec<(u32, SlotRef)>,
    iife_refs: Vec<IifeSlotRef>,
    const_marks: Vec<NodeId>,
    structural_ops: Vec<Pass1StructuralOp>,
    had_direct_walk: bool,
    has_numbered_name: bool,
}

struct IifePass1Header {
    fn_node: NodeId,
    fn_name: NodeId,
    params: NodeId,
    body: NodeId,
    needs_move_named_fns: bool,
    fn_decls: Vec<JsString>,
    body_decls: Vec<JsString>,
    has_numbered_name: bool,
    /// Visible local names inside `iife_body`: `0..fn_decls.len()` are `fn_scope`,
    /// `fn_decls.len()..` are `body_scope` (which shadows non-param `fn_name`).
    name_to_iife_slot: LookupMap<JsString, u32>,
    last_unit_idx: usize,
}

enum Pass1WorkUnit {
    WholeScript {
        script: NodeId,
    },
    ScriptStmtSlice {
        script: NodeId,
        start: usize,
        end: usize,
    },
    SingleNode {
        script: NodeId,
        node: NodeId,
        parent: NodeId,
    },
    IifeBodySlice {
        script: NodeId,
        header_idx: usize,
        start: usize,
        end: usize,
    },
    PostVisitGlobalName {
        node: NodeId,
    },
    DirectScript {
        script: NodeId,
        parent: NodeId,
    },
}

#[inline]
fn creates_block_scope_pass1(ast: &Ast, n: NodeId, may_contain_synthetic_blocks: bool) -> bool {
    match n.get_token(ast) {
        Token::BLOCK => {
            if may_contain_synthetic_blocks && n.is_synthetic_block(ast) {
                return false;
            }
            n.get_parent(ast).is_some_and(|parent| {
                !NodeUtil::is_switch_case(ast, parent) && !parent.is_catch(ast)
            })
        }
        Token::FOR
        | Token::FOR_IN
        | Token::FOR_OF
        | Token::FOR_AWAIT_OF
        | Token::SWITCH_BODY
        | Token::CLASS => true,
        _ => false,
    }
}

#[inline]
fn block_needs_move_named_fns(ast: &Ast, body: NodeId) -> bool {
    let mut seen_non_fn = false;
    let mut cur = body.get_first_child(ast);
    while let Some(c) = cur {
        if NodeUtil::is_function_declaration(ast, c) {
            if seen_non_fn {
                return true;
            }
        } else {
            seen_non_fn = true;
        }
        cur = c.get_next(ast);
    }
    false
}

/// Scans declarations for a single local scope directly on `&Ast`, mirroring
/// `SyntacticScopeCreator.ScopeScanner#scanVars`. When `post_move_fns` is true on `scope_root`,
/// scans direct `is_function_declaration` children before remaining children so declaration order
/// matches post-`move_named_functions`.
#[allow(clippy::too_many_arguments)]
fn scan_pass1_scope_decls(
    ast: &Ast,
    n: NodeId,
    scope_root: NodeId,
    hoist: bool,
    block: bool,
    post_move_fns: bool,
    may_contain_synthetic_blocks: bool,
    declare: &mut impl FnMut(NodeId),
) {
    if n == scope_root && post_move_fns {
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            if NodeUtil::is_function_declaration(ast, c) {
                scan_pass1_scope_decls(
                    ast,
                    c,
                    scope_root,
                    hoist,
                    block,
                    false,
                    may_contain_synthetic_blocks,
                    declare,
                );
            }
            child = c.get_next(ast);
        }
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            if !NodeUtil::is_function_declaration(ast, c) {
                scan_pass1_scope_decls(
                    ast,
                    c,
                    scope_root,
                    hoist,
                    block,
                    false,
                    may_contain_synthetic_blocks,
                    declare,
                );
            }
            child = c.get_next(ast);
        }
        return;
    }

    match n.get_token(ast) {
        Token::VAR => {
            if hoist {
                NodeUtil::visit_lhs_nodes_in_node_readonly(ast, n, declare);
            }
            return;
        }
        Token::LET | Token::CONST => {
            if block {
                NodeUtil::visit_lhs_nodes_in_node_readonly(ast, n, declare);
            }
            return;
        }
        Token::IMPORT => {
            if hoist {
                NodeUtil::visit_lhs_nodes_in_node_readonly(ast, n, declare);
            }
            return;
        }
        Token::EXPORT => {
            if let Some(decl) = n.get_first_child(ast) {
                scan_pass1_scope_decls(
                    ast,
                    decl,
                    scope_root,
                    hoist,
                    block,
                    false,
                    may_contain_synthetic_blocks,
                    declare,
                );
            }
            return;
        }
        Token::FUNCTION => {
            if NodeUtil::is_function_expression(ast, n) || !block {
                return;
            }
            if let Some(fn_name) = n.get_first_child(ast)
                && !fn_name.get_string_ref(ast).is_empty()
            {
                declare(fn_name);
            }
            return;
        }
        Token::CLASS => {
            if NodeUtil::is_class_expression(ast, n) || !block {
                return;
            }
            if let Some(class_name) = n.get_first_child(ast)
                && !class_name.get_string_ref(ast).is_empty()
            {
                declare(class_name);
            }
            return;
        }
        Token::CATCH => {
            if block {
                NodeUtil::visit_lhs_nodes_in_node_readonly(ast, n, declare);
            }
            if let Some(catch_block) = n.get_second_child(ast) {
                scan_pass1_scope_decls(
                    ast,
                    catch_block,
                    scope_root,
                    hoist,
                    block,
                    false,
                    may_contain_synthetic_blocks,
                    declare,
                );
            }
            return;
        }
        Token::MODULE_BODY if n != scope_root => return,
        _ => {}
    }

    let is_block_start = block && n == scope_root;
    let entering_new_block =
        !is_block_start && creates_block_scope_pass1(ast, n, may_contain_synthetic_blocks);
    if entering_new_block && !hoist {
        return;
    }
    if NodeUtil::is_shallow_statement_tree(ast, Some(n)) {
        let child_block = if entering_new_block { false } else { block };
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            scan_pass1_scope_decls(
                ast,
                c,
                scope_root,
                hoist,
                child_block,
                false,
                may_contain_synthetic_blocks,
                declare,
            );
            child = c.get_next(ast);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_scope_decls_dedup(
    ast: &Ast,
    scope_root: NodeId,
    is_fn_scope: bool,
    is_fn_block_scope: bool,
    is_static_block: bool,
    post_move_fns: bool,
    may_contain_synthetic_blocks: bool,
    parent_params: Option<&LookupSet<JsString>>,
    out_decls: &mut Vec<JsString>,
    mut out_params: Option<&mut LookupSet<JsString>>,
) {
    out_decls.clear();
    let mut big_seen: Option<LookupSet<JsString>> = None;
    let mut push_decl = |node: NodeId, is_param: bool| {
        if !(node.is_name(ast) || node.is_import_star(ast)) {
            return;
        }
        let name = node.get_string_ref(ast);
        if name.is_empty() || *name == MakeDeclaredNamesUnique::ARGUMENTS {
            return;
        }
        if is_fn_block_scope && parent_params.is_some_and(|pp| pp.contains(name)) {
            return;
        }
        if let Some(seen) = &mut big_seen {
            if !seen.insert(name.clone()) {
                return;
            }
        } else {
            if out_decls.iter().any(|existing| existing == name) {
                return;
            }
            if out_decls.len() >= PASS1_LOCAL_LINEAR_LIMIT {
                let mut seen = LookupSet::with_capacity(PASS1_LOCAL_LINEAR_LIMIT * 2);
                for existing in out_decls.iter() {
                    seen.insert(existing.clone());
                }
                seen.insert(name.clone());
                big_seen = Some(seen);
            }
        }
        let owned = name.clone();
        if is_param && let Some(pp) = out_params.as_deref_mut() {
            pp.insert(owned.clone());
        }
        out_decls.push(owned);
    };

    match scope_root.get_token(ast) {
        Token::FUNCTION => {
            let fn_name = scope_root.get_first_child(ast).unwrap();
            let args = fn_name.get_next(ast).unwrap();
            NodeUtil::visit_lhs_nodes_in_node_readonly(ast, args, &mut |lhs| push_decl(lhs, true));
            if !fn_name.get_string_ref(ast).is_empty()
                && NodeUtil::is_function_expression(ast, scope_root)
            {
                push_decl(fn_name, false);
            }
        }
        Token::CLASS => {
            let class_name = scope_root.get_first_child(ast).unwrap();
            if !class_name.is_empty(ast) && NodeUtil::is_class_expression(ast, scope_root) {
                push_decl(class_name, false);
            }
        }
        Token::MODULE_BODY => {
            scan_pass1_scope_decls(
                ast,
                scope_root,
                scope_root,
                true,
                true,
                false,
                may_contain_synthetic_blocks,
                &mut |lhs| push_decl(lhs, false),
            );
        }
        Token::BLOCK => {
            let hoist = is_fn_block_scope || is_static_block;
            scan_pass1_scope_decls(
                ast,
                scope_root,
                scope_root,
                hoist,
                true,
                post_move_fns,
                may_contain_synthetic_blocks,
                &mut |lhs| push_decl(lhs, false),
            );
        }
        Token::FOR | Token::FOR_IN | Token::FOR_OF | Token::FOR_AWAIT_OF | Token::SWITCH_BODY => {
            scan_pass1_scope_decls(
                ast,
                scope_root,
                scope_root,
                false,
                true,
                false,
                may_contain_synthetic_blocks,
                &mut |lhs| push_decl(lhs, false),
            );
        }
        Token::COMPUTED_FIELD_DEF | Token::MEMBER_FIELD_DEF => {}
        _ => {}
    }
    let _ = is_fn_scope;
}

/// Direct scope-free Pass 1 walker: performs `NormalizeStatements` + `FlatContextualRenamer`
/// directly on `&mut AbstractCompiler` with zero `SyntacticScope`/`VarId` arena allocations.
struct Pass1DirectWalker<'a> {
    norm: &'a NormalizeStatements,
    renamer: &'a mut FlatContextualRenamer,
    annotate_by_convention: bool,
    may_contain_synthetic_blocks: bool,
    current_script: Option<NodeId>,
    current_change_scope: Option<NodeId>,
    param_stack: Vec<Option<LookupSet<JsString>>>,
    scratch_decls: Vec<JsString>,
}

impl<'a> Pass1DirectWalker<'a> {
    fn new(
        norm: &'a NormalizeStatements,
        renamer: &'a mut FlatContextualRenamer,
        annotate_by_convention: bool,
        may_contain_synthetic_blocks: bool,
    ) -> Self {
        Self {
            norm,
            renamer,
            annotate_by_convention,
            may_contain_synthetic_blocks,
            current_script: None,
            current_change_scope: None,
            param_stack: Vec::new(),
            scratch_decls: Vec::new(),
        }
    }

    fn walk_root_scripts(&mut self, compiler: &mut AbstractCompiler, container: NodeId) {
        let mut child = container.get_first_child(compiler);
        while let Some(c) = child {
            let next = c.get_next(compiler);
            if c.is_script(compiler) {
                self.walk_script(compiler, c, Some(container));
            } else {
                self.walk_node(compiler, c, Some(container));
            }
            child = next;
        }
    }

    fn walk_script(
        &mut self,
        compiler: &mut AbstractCompiler,
        script: NodeId,
        parent: Option<NodeId>,
    ) {
        let prev_script = self.current_script;
        let prev_change = self.current_change_scope;
        self.current_script = Some(script);
        self.current_change_scope = Some(script);

        if !self.may_contain_synthetic_blocks
            && self.renamer.can_fast_path_plain_extern_stub_params()
            && let Some(record) = compiler.parsed_script_record_with_generated::<BundledScript>(
                script,
                SnapshotUse::SyntaxAndNames,
            )
            && let Some(names) = ScriptNames::of(compiler, script, record.data)
        {
            self.walk_script_with_table(compiler, script, names, record.generated, record.rest);
            self.current_script = prev_script;
            self.current_change_scope = prev_change;
            return;
        }

        // Fast-path unchanged `normalize_clean` bundled extern prefixes, matching
        // `NormalizeStatements::should_traverse_script`.
        if !self.may_contain_synthetic_blocks
            && self.renamer.can_fast_path_plain_extern_stub_params()
            && let Some((facts, suffix)) =
                compiler.parsed_script_record::<BundledScript>(script, SnapshotUse::SyntaxAndNames)
            && facts.normalize_clean
        {
            self.walk_bundled_extern_script(compiler, script, facts, suffix);
            self.current_script = prev_script;
            self.current_change_scope = prev_change;
            return;
        }

        self.norm.do_statement_normalizations(compiler, script);
        let mut child = script.get_first_child(compiler);
        while let Some(c) = child {
            let next = c.get_next(compiler);
            self.walk_node(compiler, c, Some(script));
            child = next;
        }
        let _ = parent;
        self.current_script = prev_script;
        self.current_change_scope = prev_change;
    }

    /// Rust-only (performance divergence): Java walks the bundled externs. Of an unchanged script
    /// with a `NodeTable`, this pass only marks the NAMEs that are constant by convention, which
    /// depends on the name alone, and renames the parameters, each declared once by its own
    /// function and referenced by nothing. The table lists both. The statements that
    /// DeclaredGlobalExternsOnWindow appended are assignments and property reads of `window` and
    /// of names that the script uses too, so they need a walk only if one of these is constant.
    fn walk_script_with_table(
        &mut self,
        compiler: &mut AbstractCompiler,
        script: NodeId,
        names: ScriptNames,
        generated: Option<NodeId>,
        rest: Option<NodeId>,
    ) {
        let rest = self.normalize_new_statements(compiler, script, rest);
        let mut generated_constants = false;
        if self.annotate_by_convention {
            for (name, nodes) in names.references() {
                if compiler.get_coding_convention().is_constant(name) {
                    generated_constants = true;
                    for n in nodes {
                        self.norm.annotate_constants_by_convention(compiler, n);
                    }
                }
            }
            generated_constants |= generated.is_some()
                && compiler
                    .get_coding_convention()
                    .is_constant(&JsString::from("window"));
        }
        let renamed_may_be_constant = !compiler
            .get_coding_convention()
            .numbered_names_are_not_constant();
        let mut renamed = 0;
        for (param, index) in names.params() {
            let new_name = self
                .renamer
                .allocate_extern_param_name(param.get_string_ref(compiler), index);
            let is_new = new_name.is_some();
            if let Some(new_name) = new_name {
                param.set_string(compiler, new_name);
                renamed += 1;
            }
            if self.annotate_by_convention
                && (!is_new || renamed_may_be_constant)
                && compiler
                    .get_coding_convention()
                    .is_constant(param.get_string_ref(compiler))
            {
                param.put_boolean_prop(compiler, Prop::IS_CONSTANT_NAME, true);
            }
        }
        compiler.report_changes_to_change_scope(script, renamed);
        let mut next = if generated_constants {
            generated.or(rest)
        } else {
            rest
        };
        while let Some(statement) = next {
            next = statement.get_next(compiler);
            self.walk_node(compiler, statement, Some(script));
        }
    }

    /// Does the statement normalizations of a script whose statements before `suffix` need none,
    /// and returns the first statement after those.
    fn normalize_new_statements(
        &mut self,
        compiler: &mut AbstractCompiler,
        script: NodeId,
        suffix: Option<NodeId>,
    ) -> Option<NodeId> {
        let mut suffix_after = suffix;
        if let Some(first_suffix) = suffix {
            let mut needs_script_norm = false;
            let mut cur = Some(first_suffix);
            while let Some(st) = cur {
                if matches!(
                    st.get_token(compiler),
                    Token::VAR
                        | Token::LET
                        | Token::CONST
                        | Token::FOR
                        | Token::FOR_IN
                        | Token::FOR_OF
                        | Token::FOR_AWAIT_OF
                        | Token::LABEL
                ) {
                    needs_script_norm = true;
                    break;
                }
                cur = st.get_next(compiler);
            }
            if needs_script_norm {
                let prev_last = first_suffix.get_previous(compiler);
                self.norm.do_statement_normalizations(compiler, script);
                suffix_after = match prev_last {
                    Some(p) => p.get_next(compiler),
                    None => script.get_first_child(compiler),
                };
            }
        }
        suffix_after
    }

    fn walk_bundled_extern_script(
        &mut self,
        compiler: &mut AbstractCompiler,
        script: NodeId,
        facts: &'static BundledScript,
        suffix: Option<NodeId>,
    ) {
        let suffix_after = self.normalize_new_statements(compiler, script, suffix);

        let mut child = script.get_first_child(compiler);
        for &record in facts.declarations {
            let statement = child.expect("recorded extern statement");
            child = statement.get_next(compiler);
            match declarations::kind(record) {
                declarations::PROPERTY => {
                    let root =
                        bare_root_name(compiler, statement.get_first_child(compiler).unwrap());
                    self.norm.annotate_constants_by_convention(compiler, root);
                }
                declarations::FUNCTION => {
                    let fn_name = statement.get_first_child(compiler).unwrap();
                    self.norm
                        .annotate_constants_by_convention(compiler, fn_name);
                    self.process_plain_stub_params(compiler, statement);
                    let params = fn_name.get_next(compiler).unwrap();
                    let mut p = params.get_first_child(compiler);
                    while let Some(param) = p {
                        self.norm.annotate_constants_by_convention(compiler, param);
                        p = param.get_next(compiler);
                    }
                }
                declarations::VARIABLE => {
                    let name = statement.get_first_child(compiler).unwrap();
                    if let Some(init) = name.get_first_child(compiler) {
                        if (record & declarations::HAS_FUNCTION) != 0 {
                            self.process_plain_stub_params(compiler, init);
                            let params = init.get_second_child(compiler).unwrap();
                            let mut p = params.get_first_child(compiler);
                            while let Some(param) = p {
                                self.norm.annotate_constants_by_convention(compiler, param);
                                p = param.get_next(compiler);
                            }
                        } else if init.is_name(compiler) || init.is_get_prop(compiler) {
                            let root = bare_root_name(compiler, init);
                            self.norm.annotate_constants_by_convention(compiler, root);
                        }
                    }
                    self.norm.annotate_constants_by_convention(compiler, name);
                }
                declarations::ASSIGNMENT => {
                    let assign = statement.get_first_child(compiler).unwrap();
                    let lhs = bare_root_name(compiler, assign.get_first_child(compiler).unwrap());
                    self.norm.annotate_constants_by_convention(compiler, lhs);
                    let rhs = assign.get_second_child(compiler).unwrap();
                    if (record & declarations::HAS_FUNCTION) != 0 {
                        self.process_plain_stub_params(compiler, rhs);
                        let params = rhs.get_second_child(compiler).unwrap();
                        let mut p = params.get_first_child(compiler);
                        while let Some(param) = p {
                            self.norm.annotate_constants_by_convention(compiler, param);
                            p = param.get_next(compiler);
                        }
                    } else if rhs.is_name(compiler) || rhs.is_get_prop(compiler) {
                        let root = bare_root_name(compiler, rhs);
                        self.norm.annotate_constants_by_convention(compiler, root);
                    }
                }
                _ => {
                    let (element, stub) = match declarations::clean_other(compiler, statement)
                        .expect("normalize_clean OTHER statement")
                    {
                        declarations::CleanOther::Empty => continue,
                        declarations::CleanOther::Element(element) => (element, None),
                        declarations::CleanOther::ElementStub(element, stub) => {
                            (element, Some(stub))
                        }
                    };
                    for side in [
                        element.get_first_child(compiler).unwrap(),
                        element.get_second_child(compiler).unwrap(),
                    ] {
                        let root = bare_root_name(compiler, side);
                        self.norm.annotate_constants_by_convention(compiler, root);
                    }
                    if let Some(stub) = stub {
                        self.process_plain_stub_params(compiler, stub);
                        let params = stub.get_second_child(compiler).unwrap();
                        let mut p = params.get_first_child(compiler);
                        while let Some(param) = p {
                            self.norm.annotate_constants_by_convention(compiler, param);
                            p = param.get_next(compiler);
                        }
                    }
                }
            }
        }
        debug_assert_eq!(child, suffix_after);
        let mut cur = suffix_after;
        while let Some(c) = cur {
            let next = c.get_next(compiler);
            self.walk_node(compiler, c, Some(script));
            cur = next;
        }
    }

    fn process_plain_stub_params(&mut self, compiler: &mut AbstractCompiler, fn_node: NodeId) {
        let params = fn_node.get_second_child(compiler).unwrap();
        let mut param = params.get_first_child(compiler);
        while let Some(p) = param {
            let new_name = self
                .renamer
                .allocate_unique_name(p.get_string_ref(compiler));
            if let Some(new_name) = new_name {
                p.set_string(compiler, new_name);
                if let Some(cs) = self.current_change_scope {
                    compiler.report_change_to_change_scope(cs);
                }
            }
            param = p.get_next(compiler);
        }
    }

    /// Normalizes and walks a single direct statement `stmt` of a statement block `parent`
    /// (used for rare `DirectWalkStmt` fallbacks inside a parallel chunk, where `parent` itself
    /// has already entered its scope on `self.renamer`).
    fn walk_single_block_stmt(
        &mut self,
        compiler: &mut AbstractCompiler,
        parent: NodeId,
        stmt: NodeId,
    ) {
        let prev_before = stmt.get_previous(compiler);
        match stmt.get_token(compiler) {
            Token::LABEL => {
                self.norm
                    .extract_for_initializer(compiler, stmt, Some(stmt), Some(parent));
                let mut inserted = match prev_before {
                    Some(p) => p.get_next(compiler),
                    None => parent.get_first_child(compiler),
                };
                while let Some(st) = inserted {
                    if st == stmt {
                        break;
                    }
                    let st_next = st.get_next(compiler);
                    if NodeUtil::is_name_declaration(compiler, Some(st)) {
                        self.norm.split_single_var_declaration(compiler, parent, st);
                    }
                    inserted = st_next;
                }
            }
            Token::FOR_IN | Token::FOR_OF | Token::FOR_AWAIT_OF => {
                let first = stmt.get_first_child(compiler).unwrap();
                if first.is_var(compiler) {
                    let lhs = first.get_first_child(compiler).unwrap();
                    if lhs.is_destructuring_lhs(compiler) {
                        NodeUtil::visit_lhs_nodes_in_node(
                            &mut **compiler,
                            lhs,
                            &mut |ast: &mut Ast, name: NodeId| {
                                let name_string = name.get_string(ast);
                                let new_name = IR::name(ast, name_string).srcref(ast, name);
                                let new_var = IR::var(ast, new_name).srcref(ast, name);
                                new_var.insert_before(ast, stmt);
                            },
                        );
                        let destructuring_pattern = lhs.remove_first_child(compiler).unwrap();
                        first.replace_with(compiler, destructuring_pattern);
                    } else {
                        let new_statement = first;
                        let name = new_statement
                            .get_first_child(compiler)
                            .unwrap()
                            .clone_node(compiler);
                        first.replace_with(compiler, name);
                        new_statement.insert_before(compiler, stmt);
                    }
                    self.norm
                        .report_code_change(compiler, "FOR-IN var declaration", parent);
                }
            }
            Token::FOR => {
                if !stmt.get_first_child(compiler).unwrap().is_empty(compiler) {
                    let init = stmt.get_first_child(compiler).unwrap();
                    if !(init.is_let(compiler)
                        || init.is_const(compiler)
                        || init.is_class(compiler)
                        || init.is_function(compiler))
                    {
                        let empty = IR::empty(compiler);
                        empty.srcref_if_missing(compiler, stmt);
                        init.replace_with(compiler, empty);
                        let is_var = init.is_var(compiler);
                        let new_statement = if is_var {
                            init
                        } else {
                            NodeUtil::new_expr(compiler, init)
                        };
                        new_statement.insert_before(compiler, stmt);
                        self.norm
                            .report_code_change(compiler, "FOR initializer", parent);
                        if is_var {
                            self.norm
                                .split_single_var_declaration(compiler, parent, new_statement);
                        }
                    }
                }
            }
            Token::VAR | Token::LET | Token::CONST => {
                self.norm
                    .split_single_var_declaration(compiler, parent, stmt);
            }
            _ => {}
        }

        // Walk any statements inserted right before `stmt` (e.g. extracted `for` initializers or
        // split `var` declarations) followed by `stmt` itself, matching `NodeTraversal`.
        let mut cur = match prev_before {
            Some(p) => p.get_next(compiler),
            None => parent.get_first_child(compiler),
        };
        while let Some(st) = cur {
            let next = st.get_next(compiler);
            self.walk_node(compiler, st, Some(parent));
            if st == stmt {
                break;
            }
            cur = next;
        }
    }

    fn walk_node(&mut self, compiler: &mut AbstractCompiler, n: NodeId, parent: Option<NodeId>) {
        match n.get_token(compiler) {
            Token::SCRIPT => {
                self.walk_script(compiler, n, parent);
                return;
            }
            Token::FUNCTION => {
                let prev_change = self.current_change_scope;
                self.current_change_scope = Some(n);
                self.norm.do_statement_normalizations(compiler, n);
                let fn_name = n.get_first_child(compiler).unwrap();
                let is_decl = parent.is_some() && NodeUtil::is_function_declaration(compiler, n);
                if is_decl {
                    self.walk_node(compiler, fn_name, Some(n));
                }
                let args = fn_name.get_next(compiler).unwrap();
                let body = args.get_next(compiler).unwrap();
                let mut params_set = args.has_children(compiler).then(LookupSet::default);
                collect_scope_decls_dedup(
                    compiler,
                    n,
                    true,
                    false,
                    false,
                    false,
                    self.may_contain_synthetic_blocks,
                    None,
                    &mut self.scratch_decls,
                    params_set.as_mut(),
                );
                self.renamer.enter_scope_names(&self.scratch_decls);
                self.param_stack.push(params_set);

                if !is_decl {
                    self.walk_node(compiler, fn_name, Some(n));
                }
                self.walk_node(compiler, args, Some(n));
                self.walk_node(compiler, body, Some(n));

                self.param_stack.pop();
                self.renamer.exit_local_scope();
                self.current_change_scope = prev_change;
                return;
            }
            Token::MODULE_BODY => {
                collect_scope_decls_dedup(
                    compiler,
                    n,
                    false,
                    false,
                    false,
                    false,
                    self.may_contain_synthetic_blocks,
                    None,
                    &mut self.scratch_decls,
                    None,
                );
                self.renamer.enter_scope_names(&self.scratch_decls);
                self.norm.do_statement_normalizations(compiler, n);
                let mut child = n.get_first_child(compiler);
                while let Some(c) = child {
                    let next = c.get_next(compiler);
                    self.walk_node(compiler, c, Some(n));
                    child = next;
                }
                self.renamer.exit_local_scope();
                return;
            }
            Token::CLASS => {
                let class_name = n.get_first_child(compiler).unwrap();
                let extends_clause = class_name.get_next(compiler).unwrap();
                let body = extends_clause.get_next(compiler).unwrap();
                let is_expr = NodeUtil::is_class_expression(compiler, n);
                self.walk_node(compiler, extends_clause, Some(n));
                if !is_expr {
                    self.walk_node(compiler, class_name, Some(n));
                }
                collect_scope_decls_dedup(
                    compiler,
                    n,
                    false,
                    false,
                    false,
                    false,
                    self.may_contain_synthetic_blocks,
                    None,
                    &mut self.scratch_decls,
                    None,
                );
                self.renamer.enter_scope_names(&self.scratch_decls);
                if is_expr {
                    self.walk_node(compiler, class_name, Some(n));
                }
                self.walk_node(compiler, body, Some(n));
                self.renamer.exit_local_scope();
                return;
            }
            Token::CLASS_MEMBERS => {
                let mut child = n.get_first_child(compiler);
                while let Some(c) = child {
                    let next = c.get_next(compiler);
                    if c.is_computed_prop(compiler) || c.is_computed_field_def(compiler) {
                        self.walk_node(compiler, c.get_first_child(compiler).unwrap(), Some(c));
                    }
                    child = next;
                }
                let mut child = n.get_first_child(compiler);
                while let Some(c) = child {
                    let next = c.get_next(compiler);
                    match c.get_token(compiler) {
                        Token::COMPUTED_PROP => {
                            self.walk_node(compiler, c.get_last_child(compiler).unwrap(), Some(c));
                        }
                        Token::COMPUTED_FIELD_DEF => {
                            self.renamer.enter_empty_scope();
                            if c.has_two_children(compiler) {
                                self.walk_node(
                                    compiler,
                                    c.get_last_child(compiler).unwrap(),
                                    Some(c),
                                );
                            }
                            self.renamer.exit_local_scope();
                        }
                        Token::MEMBER_FIELD_DEF => {
                            self.renamer.enter_empty_scope();
                            let mut fc = c.get_first_child(compiler);
                            while let Some(fchild) = fc {
                                let fnext = fchild.get_next(compiler);
                                self.walk_node(compiler, fchild, Some(c));
                                fc = fnext;
                            }
                            self.renamer.exit_local_scope();
                        }
                        _ => {
                            self.walk_node(compiler, c, Some(n));
                        }
                    }
                    child = next;
                }
                return;
            }
            _ => {}
        }

        self.norm.do_statement_normalizations(compiler, n);
        let creates_block =
            creates_block_scope_pass1(compiler, n, self.may_contain_synthetic_blocks);
        if creates_block {
            let is_fn_block = n.is_block(compiler) && NodeUtil::is_function_block(compiler, n);
            let is_static_block =
                n.is_block(compiler) && NodeUtil::is_class_static_block(compiler, n);
            let parent_params = if is_fn_block {
                self.param_stack.last().and_then(|opt| opt.as_ref())
            } else {
                None
            };
            collect_scope_decls_dedup(
                compiler,
                n,
                false,
                is_fn_block,
                is_static_block,
                false,
                self.may_contain_synthetic_blocks,
                parent_params,
                &mut self.scratch_decls,
                None,
            );
            self.renamer.enter_scope_names(&self.scratch_decls);
        }

        let mut child = n.get_first_child(compiler);
        while let Some(c) = child {
            let next = c.get_next(compiler);
            self.walk_node(compiler, c, Some(n));
            child = next;
        }

        if creates_block {
            self.renamer.exit_local_scope();
        }
        self.visit_post(compiler, n, parent);
    }

    #[inline]
    fn visit_post(&mut self, compiler: &mut AbstractCompiler, n: NodeId, parent: Option<NodeId>) {
        match n.get_token(compiler) {
            Token::NAME => {
                if !NodeUtil::is_nonlocal_module_export_name(compiler, n)
                    && let Some(new_name) = self
                        .renamer
                        .get_replacement_name_ref(n.get_string_ref(compiler))
                        .cloned()
                {
                    n.set_string(compiler, new_name);
                    if let Some(cs) = self.current_change_scope {
                        compiler.report_change_to_change_scope(cs);
                    }
                    if let Some(parent) = parent
                        && parent.is_function(compiler)
                        && NodeUtil::is_function_declaration(compiler, parent)
                    {
                        compiler.report_change_to_enclosing_scope(parent);
                    }
                }
                if self.annotate_by_convention {
                    self.norm.annotate_constants_by_convention(compiler, n);
                }
                self.norm
                    .annotate_function_expression_name_as_constant(compiler, n);
            }
            Token::IMPORT_STAR => {
                if let Some(new_name) = self
                    .renamer
                    .get_replacement_name_ref(n.get_string_ref(compiler))
                    .cloned()
                {
                    n.set_string(compiler, new_name);
                    if let Some(cs) = self.current_change_scope {
                        compiler.report_change_to_change_scope(cs);
                    }
                }
            }
            Token::WHILE => {
                let expr = n.get_first_child(compiler).unwrap();
                n.set_token(compiler, Token::FOR);
                let empty = IR::empty(compiler);
                empty.srcref_if_missing(compiler, n);
                empty.insert_before(compiler, expr);
                let empty_clone = empty.clone_node(compiler);
                empty_clone.insert_after(compiler, expr);
                self.norm.report_code_change(compiler, "WHILE node", n);
            }
            Token::DESTRUCTURING_LHS => {
                self.norm.normalize_destructuring_lhs(compiler, n);
            }
            Token::ASSIGN_OR | Token::ASSIGN_AND | Token::ASSIGN_COALESCE => {
                rewrite_logical_assignment_direct(
                    compiler,
                    &self.norm.ast_factory,
                    self.current_script,
                    n,
                );
            }
            _ => {}
        }
    }
}

/// Direct `&mut AbstractCompiler` port of `RewriteLogicalAssignmentOperatorsHelper::visit_logical_assignment_operator`.
fn rewrite_logical_assignment_direct(
    compiler: &mut AbstractCompiler,
    ast_factory: &AstFactory,
    current_script: Option<NodeId>,
    logical_assignment: NodeId,
) {
    const TEMP_VAR_NAME_PREFIX: &str = "$jscomp$logical$assign$tmp";
    const TEMP_INDEX_VAR_NAME_PREFIX: &str = "$jscomp$logical$assign$tmpindex";

    let enclosing_function = NodeUtil::get_enclosing_function(compiler, logical_assignment);
    if let Some(enclosing_function) = enclosing_function
        && !NodeUtil::get_function_body(compiler, enclosing_function).is_block(compiler)
    {
        let return_value = NodeUtil::get_function_body(compiler, enclosing_function);
        let detached = return_value.detach(compiler);
        let return_node = IR::return_node_with_expression(compiler, detached);
        let body = IR::block_with_child(compiler, return_node)
            .srcref_tree_if_missing(compiler, return_value);
        enclosing_function.add_child_to_back(compiler, body);
        compiler.report_change_to_enclosing_scope(body);
    }

    let mut enclosing_statement = NodeUtil::get_enclosing_statement(compiler, logical_assignment);
    while enclosing_statement
        .unwrap()
        .get_parent(compiler)
        .unwrap()
        .is_label(compiler)
    {
        enclosing_statement = enclosing_statement.unwrap().get_parent(compiler);
    }

    let mut left = check_not_null!(logical_assignment.remove_first_child(compiler));
    let right = logical_assignment
        .get_last_child(compiler)
        .unwrap()
        .detach(compiler);
    while left.is_cast(compiler) {
        left = check_not_null!(left.remove_first_child(compiler));
    }

    let replacement = if left.is_name(compiler) {
        let assign_to_rhs = ast_factory
            .create_assign(compiler, left, right)
            .srcref(compiler, right);
        let op = NodeUtil::get_op_from_assignment_op(compiler, logical_assignment);
        let left_clone = left.clone_node(compiler);
        compiler
            .new_node_with_children2(op, left_clone, assign_to_rhs)
            .copy_type_from(compiler, logical_assignment)
            .srcref(compiler, logical_assignment)
    } else {
        check_state!(
            left.is_get_prop(compiler) || left.is_get_elem(compiler),
            "%s",
            left.to_string(compiler)
        );
        let script = current_script
            .or_else(|| NodeUtil::get_enclosing_script(compiler, logical_assignment))
            .expect("logical assignment script");
        let input_id = script.get_input_id(compiler).expect("script input id");
        let input = compiler
            .get_input(&input_id)
            .expect("compiler input")
            .clone();
        let unique_id = compiler.get_unique_id_supplier().get_unique_id(&input);
        let temp_var_name = format!("{TEMP_VAR_NAME_PREFIX}{unique_id}");
        let enclosing_stmt = check_not_null!(enclosing_statement);

        let object_node = check_not_null!(left.remove_first_child(compiler));
        let r#let = ast_factory
            .create_single_let_name_declaration(compiler, temp_var_name.as_str())
            .srcref_tree(compiler, logical_assignment);
        r#let.insert_before(compiler, enclosing_stmt);

        let object_type = AstFactory::type_node(object_node);
        let temp_name = ast_factory
            .create_name(compiler, temp_var_name.as_str(), object_type)
            .srcref(compiler, object_node);
        let assign_temp = ast_factory
            .create_assign(compiler, temp_name, object_node)
            .srcref(compiler, object_node);

        let (new_lhs, assign_to_rhs) = if left.is_get_prop(compiler) {
            let property_name = left.get_string(compiler);
            let temp_name_clone = temp_name.clone_node(compiler);
            let left_type = AstFactory::type_node(left);
            let temp_prop = ast_factory
                .create_get_prop(compiler, temp_name_clone, property_name.clone(), left_type)
                .srcref(compiler, right);
            let assign_to_rhs = ast_factory
                .create_assign(compiler, temp_prop, right)
                .srcref(compiler, right);
            let left_type = AstFactory::type_node(left);
            let new_lhs = ast_factory
                .create_get_prop(compiler, assign_temp, property_name, left_type)
                .srcref(compiler, left);
            (new_lhs, assign_to_rhs)
        } else {
            let temp_index_var_name = format!("{TEMP_INDEX_VAR_NAME_PREFIX}{unique_id}");
            let index_expr_node = left.get_last_child(compiler).unwrap().detach(compiler);
            let let_index = ast_factory
                .create_single_let_name_declaration(compiler, temp_index_var_name.as_str())
                .srcref_tree(compiler, logical_assignment);
            let_index.insert_before(compiler, enclosing_stmt);

            let index_type = AstFactory::type_node(index_expr_node);
            let temp_index_name = ast_factory
                .create_name(compiler, temp_index_var_name.as_str(), index_type)
                .srcref(compiler, index_expr_node);
            let assign_temp_index = ast_factory
                .create_assign(compiler, temp_index_name, index_expr_node)
                .srcref(compiler, index_expr_node);

            let temp_name_clone = temp_name.clone_node(compiler);
            let temp_index_name_clone = temp_index_name.clone_node(compiler);
            let temp_elem = ast_factory
                .create_get_elem(compiler, temp_name_clone, temp_index_name_clone)
                .copy_type_from(compiler, left)
                .srcref(compiler, right);
            let assign_to_rhs = ast_factory
                .create_assign(compiler, temp_elem, right)
                .srcref(compiler, right);
            let new_lhs = ast_factory
                .create_get_elem(compiler, assign_temp, assign_temp_index)
                .copy_type_from(compiler, left)
                .srcref(compiler, left);
            (new_lhs, assign_to_rhs)
        };

        NodeUtil::add_feature_to_script(compiler, script, Feature::LET_DECLARATIONS);
        let op = NodeUtil::get_op_from_assignment_op(compiler, logical_assignment);
        compiler
            .new_node_with_children2(op, new_lhs, assign_to_rhs)
            .copy_type_from(compiler, logical_assignment)
            .srcref(compiler, logical_assignment)
    };

    logical_assignment.replace_with(compiler, replacement);
    compiler.report_change_to_enclosing_scope(check_not_null!(enclosing_statement));
}

// ============================================================================
// Parallel read-only `&Ast` pre-scanner for Normalize Pass 1
// ============================================================================

fn pass1_callee_iife_fn(ast: &Ast, callee: NodeId) -> Option<NodeId> {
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

fn is_splittable_pass1_iife_fn(ast: &Ast, fn_node: NodeId) -> Option<NodeId> {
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
        p = param.get_next(ast);
    }
    let mut count = 0usize;
    let mut c = body.get_first_child(ast);
    while let Some(st) = c {
        count += 1;
        if count > PASS1_IIFE_MIN_STMTS {
            return Some(body);
        }
        c = st.get_next(ast);
    }
    None
}

/// Unwraps a top-level IIFE call statement for Pass 1 splitting.
/// Returns `(call, assign_lhs, var_name_post)`.
fn unwrap_pass1_iife_stmt(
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
                let has_large = pass1_callee_iife_fn(ast, callee)
                    .and_then(|f| is_splittable_pass1_iife_fn(ast, f))
                    .is_some()
                    || {
                        let mut arg = callee.get_next(ast);
                        let mut found = false;
                        while let Some(a) = arg {
                            if is_splittable_pass1_iife_fn(ast, a).is_some() {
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

fn build_iife_pass1_header(
    ast: &Ast,
    fn_node: NodeId,
    body: NodeId,
    may_contain_synthetic_blocks: bool,
) -> (IifePass1Header, Vec<NodeId>) {
    let fn_name = fn_node.get_first_child(ast).unwrap();
    let params = fn_name.get_next(ast).unwrap();
    let needs_move_named_fns = block_needs_move_named_fns(ast, body);

    let mut fn_decls = Vec::new();
    let mut param_names = params.has_children(ast).then(LookupSet::default);
    collect_scope_decls_dedup(
        ast,
        fn_node,
        true,
        false,
        false,
        false,
        may_contain_synthetic_blocks,
        None,
        &mut fn_decls,
        param_names.as_mut(),
    );

    let mut body_decls = Vec::new();
    collect_scope_decls_dedup(
        ast,
        body,
        false,
        true,
        false,
        needs_move_named_fns,
        may_contain_synthetic_blocks,
        param_names.as_ref(),
        &mut body_decls,
        None,
    );

    let mut has_numbered_name = false;
    let mut name_to_iife_slot = LookupMap::with_capacity(fn_decls.len() + body_decls.len());
    for (idx, name) in fn_decls.iter().enumerate() {
        if is_numbered_name(name) {
            has_numbered_name = true;
        }
        name_to_iife_slot.insert(name.clone(), idx as u32);
    }
    let fn_len = fn_decls.len();
    for (idx, name) in body_decls.iter().enumerate() {
        if is_numbered_name(name) {
            has_numbered_name = true;
        }
        name_to_iife_slot.insert(name.clone(), (fn_len + idx) as u32);
    }

    // Collect body statements in exact post-`move_named_functions` order.
    let mut body_stmts = Vec::new();
    if needs_move_named_fns {
        let mut c = body.get_first_child(ast);
        while let Some(st) = c {
            if NodeUtil::is_function_declaration(ast, st) {
                body_stmts.push(st);
            }
            c = st.get_next(ast);
        }
        let mut c = body.get_first_child(ast);
        while let Some(st) = c {
            if !NodeUtil::is_function_declaration(ast, st) {
                body_stmts.push(st);
            }
            c = st.get_next(ast);
        }
    } else {
        let mut c = body.get_first_child(ast);
        while let Some(st) = c {
            body_stmts.push(st);
            c = st.get_next(ast);
        }
    }

    (
        IifePass1Header {
            fn_node,
            fn_name,
            params,
            body,
            needs_move_named_fns,
            fn_decls,
            body_decls,
            has_numbered_name,
            name_to_iife_slot,
            last_unit_idx: 0,
        },
        body_stmts,
    )
}

struct Pass1PreScanner<'a> {
    ast: &'a Ast,
    convention: &'a dyn CodingConvention,
    annotate_by_convention: bool,
    may_contain_synthetic_blocks: bool,
    iife_header: Option<&'a IifePass1Header>,
    current_change_scope: NodeId,
    /// Flat active local variable binding (`name -> innermost local_slot_id`), restored via
    /// `undo_log` on scope exit (zero per-name `Vec` allocations).
    local_slots: LookupMap<JsString, u32>,
    undo_log: Vec<(JsString, Option<u32>)>,
    param_stack: Vec<Option<LookupSet<JsString>>>,
    scratch_decls: Vec<JsString>,
    plan: Pass1UnitPlan,
}

impl<'a> Pass1PreScanner<'a> {
    fn new(
        ast: &'a Ast,
        convention: &'a dyn CodingConvention,
        annotate_by_convention: bool,
        may_contain_synthetic_blocks: bool,
        iife_header: Option<&'a IifePass1Header>,
        initial_change_scope: NodeId,
    ) -> Self {
        Self {
            ast,
            convention,
            annotate_by_convention,
            may_contain_synthetic_blocks,
            iife_header,
            current_change_scope: initial_change_scope,
            local_slots: LookupMap::default(),
            undo_log: Vec::new(),
            param_stack: Vec::new(),
            scratch_decls: Vec::new(),
            plan: Pass1UnitPlan::default(),
        }
    }

    #[inline]
    fn pop_bindings_to(&mut self, mark: usize) {
        while self.undo_log.len() > mark {
            let (name, prev) = self.undo_log.pop().unwrap();
            match prev {
                Some(prev_slot) => {
                    self.local_slots.insert(name, prev_slot);
                }
                None => {
                    self.local_slots.remove(&name);
                }
            }
        }
    }

    fn push_local_scope(&mut self, decls: &[JsString]) -> usize {
        let mark = self.undo_log.len();
        if decls.is_empty() {
            return mark;
        }
        let decl_start = self.plan.decls.len() as u32;
        let decl_len = decls.len() as u32;
        self.plan.events.push(Pass1PlanEvent::ScopeAlloc {
            decl_start,
            decl_len,
        });
        for name in decls {
            if is_numbered_name(name) {
                self.plan.has_numbered_name = true;
            }
            let slot_id = self.plan.decls.len() as u32;
            self.plan.decls.push(name.clone());
            let prev = self.local_slots.insert(name.clone(), slot_id);
            self.undo_log.push((name.clone(), prev));
        }
        mark
    }

    /// Scans a single direct statement `stmt` of statement block `parent` transactionally: if an
    /// unsupported construct is encountered, rolls back all plan entries for `stmt` and records
    /// `Pass1PlanEvent::DirectWalkStmt { stmt, parent }`.
    fn scan_block_stmt_transactional(&mut self, stmt: NodeId, parent: NodeId) {
        let events_mark = self.plan.events.len();
        let decls_mark = self.plan.decls.len();
        let local_refs_mark = self.plan.local_refs.len();
        let iife_refs_mark = self.plan.iife_refs.len();
        let const_marks_mark = self.plan.const_marks.len();
        let ops_mark = self.plan.structural_ops.len();
        let undo_mark = self.undo_log.len();
        let param_mark = self.param_stack.len();
        let cs_mark = self.current_change_scope;

        if self.scan_block_child_stmt(stmt, parent).is_err() {
            self.current_change_scope = cs_mark;
            self.pop_bindings_to(undo_mark);
            self.param_stack.truncate(param_mark);
            self.plan.events.truncate(events_mark);
            self.plan.decls.truncate(decls_mark);
            self.plan.local_refs.truncate(local_refs_mark);
            self.plan.iife_refs.truncate(iife_refs_mark);
            self.plan.const_marks.truncate(const_marks_mark);
            self.plan.structural_ops.truncate(ops_mark);
            self.plan
                .events
                .push(Pass1PlanEvent::DirectWalkStmt { stmt, parent });
            self.plan.had_direct_walk = true;
            if !self.plan.has_numbered_name && subtree_has_numbered_name(self.ast, stmt) {
                self.plan.has_numbered_name = true;
            }
        }
    }

    fn scan_block_child_stmt(&mut self, stmt: NodeId, parent: NodeId) -> Result<(), ()> {
        // Mirror `normalize_statement_block_children` pre-order structural ops on `stmt`.
        match stmt.get_token(self.ast) {
            Token::VAR | Token::LET | Token::CONST => {
                if stmt.get_first_child(self.ast) != stmt.get_last_child(self.ast) {
                    self.plan
                        .structural_ops
                        .push(Pass1StructuralOp::SplitVarDecl {
                            parent,
                            var_node: stmt,
                        });
                }
            }
            Token::FOR => {
                let first = stmt.get_first_child(self.ast).unwrap();
                if !first.is_empty(self.ast)
                    && !(first.is_let(self.ast)
                        || first.is_const(self.ast)
                        || first.is_class(self.ast)
                        || first.is_function(self.ast))
                {
                    if first.is_var(self.ast) {
                        let mut c = first.get_first_child(self.ast);
                        while let Some(ch) = c {
                            if ch.is_destructuring_lhs(self.ast) {
                                return Err(());
                            }
                            c = ch.get_next(self.ast);
                        }
                    }
                    self.plan
                        .structural_ops
                        .push(Pass1StructuralOp::ExtractForInit {
                            parent,
                            for_node: stmt,
                        });
                }
            }
            Token::FOR_IN | Token::FOR_OF | Token::FOR_AWAIT_OF => {
                let first = stmt.get_first_child(self.ast).unwrap();
                if first.is_var(self.ast) {
                    let lhs = first.get_first_child(self.ast).unwrap();
                    if lhs.is_destructuring_lhs(self.ast) {
                        return Err(());
                    }
                    self.plan
                        .structural_ops
                        .push(Pass1StructuralOp::ExtractForInVar {
                            parent,
                            for_node: stmt,
                        });
                }
            }
            Token::LABEL => {
                let last = stmt.get_last_child(self.ast).unwrap();
                let safe_label = match last.get_token(self.ast) {
                    Token::BLOCK | Token::DO | Token::WHILE => true,
                    Token::FOR => {
                        let init = last.get_first_child(self.ast).unwrap();
                        init.is_empty(self.ast)
                            || init.is_let(self.ast)
                            || init.is_const(self.ast)
                            || init.is_class(self.ast)
                            || init.is_function(self.ast)
                    }
                    Token::FOR_IN | Token::FOR_OF | Token::FOR_AWAIT_OF => {
                        !last.get_first_child(self.ast).unwrap().is_var(self.ast)
                    }
                    _ => false,
                };
                if !safe_label {
                    return Err(());
                }
            }
            _ => {}
        }
        self.scan_node(stmt, Some(parent))
    }

    fn scan_statement_block_children(
        &mut self,
        block: NodeId,
        post_move_fns: bool,
    ) -> Result<(), ()> {
        if post_move_fns {
            let mut c = block.get_first_child(self.ast);
            while let Some(st) = c {
                if NodeUtil::is_function_declaration(self.ast, st) {
                    self.scan_block_child_stmt(st, block)?;
                }
                c = st.get_next(self.ast);
            }
            let mut c = block.get_first_child(self.ast);
            while let Some(st) = c {
                if !NodeUtil::is_function_declaration(self.ast, st) {
                    self.scan_block_child_stmt(st, block)?;
                }
                c = st.get_next(self.ast);
            }
        } else {
            let mut c = block.get_first_child(self.ast);
            while let Some(st) = c {
                self.scan_block_child_stmt(st, block)?;
                c = st.get_next(self.ast);
            }
        }
        Ok(())
    }

    #[inline]
    fn record_name_or_import_star(&mut self, n: NodeId, parent: Option<NodeId>, is_name: bool) {
        let name = n.get_string_ref(self.ast);
        let is_fn_expr_name =
            is_name && Normalize::is_function_expression_name_node(self.ast, Some(n));
        if is_fn_expr_name && !n.get_boolean_prop(self.ast, Prop::IS_CONSTANT_NAME) {
            self.plan.const_marks.push(n);
        }
        let is_const_conv = is_name
            && !is_fn_expr_name
            && self.annotate_by_convention
            && !NodeUtil::is_nonlocal_module_export_name(self.ast, n)
            && !n.get_boolean_prop(self.ast, Prop::IS_CONSTANT_NAME)
            && NodeUtil::is_constant_by_convention(self.ast, self.convention, n);

        let can_rename =
            !(is_name && NodeUtil::is_nonlocal_module_export_name(self.ast, n)) && !name.is_empty();
        if can_rename {
            let is_fn_decl_name = is_name
                && parent.is_some_and(|p| {
                    p.is_function(self.ast) && NodeUtil::is_function_declaration(self.ast, p)
                });
            if let Some(&slot_id) = self.local_slots.get(name) {
                self.plan.local_refs.push((
                    slot_id,
                    SlotRef {
                        node: n,
                        change_scope: self.current_change_scope,
                        is_const_conv,
                        is_fn_decl_name,
                    },
                ));
                return;
            }
            if let Some(h) = self.iife_header
                && let Some(&iife_slot) = h.name_to_iife_slot.get(name)
            {
                self.plan.iife_refs.push(IifeSlotRef {
                    iife_slot,
                    node: n,
                    change_scope: self.current_change_scope,
                    is_const_conv,
                    is_fn_decl_name,
                });
                return;
            }
        }
        if is_const_conv {
            self.plan.const_marks.push(n);
        }
    }

    fn scan_node(&mut self, n: NodeId, parent: Option<NodeId>) -> Result<(), ()> {
        let token = n.get_token(self.ast);
        match token {
            Token::NUMBER
            | Token::STRINGLIT
            | Token::THIS
            | Token::TRUE
            | Token::FALSE
            | Token::NULL
            | Token::EMPTY
            | Token::REGEXP
            | Token::TEMPLATELIT_STRING
            | Token::BIGINT
            | Token::BREAK
            | Token::CONTINUE
            | Token::DEBUGGER => return Ok(()),
            Token::GETPROP | Token::OPTCHAIN_GETPROP => {
                if let Some(c) = n.get_first_child(self.ast) {
                    self.scan_node(c, Some(n))?;
                }
                return Ok(());
            }
            Token::EXPORT
            | Token::MODULE_BODY
            | Token::ASSIGN_OR
            | Token::ASSIGN_AND
            | Token::ASSIGN_COALESCE => return Err(()),
            Token::DESTRUCTURING_LHS => {
                if parent.is_some_and(|p| p.is_var(self.ast)) {
                    return Err(());
                }
            }
            Token::LABEL => {
                let last = n.get_last_child(self.ast).unwrap();
                let safe = match last.get_token(self.ast) {
                    Token::BLOCK | Token::DO | Token::WHILE => true,
                    Token::FOR => {
                        let init = last.get_first_child(self.ast).unwrap();
                        init.is_empty(self.ast)
                            || init.is_let(self.ast)
                            || init.is_const(self.ast)
                            || init.is_class(self.ast)
                            || init.is_function(self.ast)
                    }
                    Token::FOR_IN | Token::FOR_OF | Token::FOR_AWAIT_OF => {
                        !last.get_first_child(self.ast).unwrap().is_var(self.ast)
                    }
                    _ => false,
                };
                if !safe {
                    return Err(());
                }
            }
            Token::FUNCTION => {
                let fn_name = n.get_first_child(self.ast).unwrap();
                let args = fn_name.get_next(self.ast).unwrap();
                let body = args.get_next(self.ast).unwrap();
                let is_blockless = !body.is_block(self.ast);
                if is_blockless {
                    self.plan
                        .structural_ops
                        .push(Pass1StructuralOp::NormalizeBlocklessFn(n));
                }
                let needs_move = !is_blockless && block_needs_move_named_fns(self.ast, body);
                if needs_move {
                    self.plan
                        .structural_ops
                        .push(Pass1StructuralOp::MoveNamedFunctions(body));
                }
                let prev_cs = self.current_change_scope;
                self.current_change_scope = n;
                let is_decl = parent.is_some() && NodeUtil::is_function_declaration(self.ast, n);
                if is_decl {
                    self.scan_node(fn_name, Some(n))?;
                }
                let mut params_set = args.has_children(self.ast).then(LookupSet::default);
                let mut decls = std::mem::take(&mut self.scratch_decls);
                collect_scope_decls_dedup(
                    self.ast,
                    n,
                    true,
                    false,
                    false,
                    false,
                    self.may_contain_synthetic_blocks,
                    None,
                    &mut decls,
                    params_set.as_mut(),
                );
                let mark = self.push_local_scope(&decls);
                self.scratch_decls = decls;
                self.param_stack.push(params_set);

                if !is_decl {
                    self.scan_node(fn_name, Some(n))?;
                }
                self.scan_node(args, Some(n))?;
                if is_blockless {
                    self.scan_node(body, Some(n))?;
                } else {
                    self.scan_function_or_static_block(body, true, false, needs_move)?;
                }

                self.param_stack.pop();
                self.pop_bindings_to(mark);
                self.current_change_scope = prev_cs;
                return Ok(());
            }
            Token::CLASS => {
                let class_name = n.get_first_child(self.ast).unwrap();
                let extends_clause = class_name.get_next(self.ast).unwrap();
                let body = extends_clause.get_next(self.ast).unwrap();
                let is_expr = NodeUtil::is_class_expression(self.ast, n);
                self.scan_node(extends_clause, Some(n))?;
                if !is_expr {
                    self.scan_node(class_name, Some(n))?;
                }
                let mut decls = std::mem::take(&mut self.scratch_decls);
                collect_scope_decls_dedup(
                    self.ast,
                    n,
                    false,
                    false,
                    false,
                    false,
                    self.may_contain_synthetic_blocks,
                    None,
                    &mut decls,
                    None,
                );
                let mark = self.push_local_scope(&decls);
                self.scratch_decls = decls;
                if is_expr {
                    self.scan_node(class_name, Some(n))?;
                }
                self.scan_node(body, Some(n))?;
                self.pop_bindings_to(mark);
                return Ok(());
            }
            Token::CLASS_MEMBERS => {
                let mut child = n.get_first_child(self.ast);
                while let Some(c) = child {
                    if c.is_computed_prop(self.ast) || c.is_computed_field_def(self.ast) {
                        self.scan_node(c.get_first_child(self.ast).unwrap(), Some(c))?;
                    }
                    child = c.get_next(self.ast);
                }
                let mut child = n.get_first_child(self.ast);
                while let Some(c) = child {
                    match c.get_token(self.ast) {
                        Token::COMPUTED_PROP => {
                            self.scan_node(c.get_last_child(self.ast).unwrap(), Some(c))?;
                        }
                        Token::COMPUTED_FIELD_DEF => {
                            if c.has_two_children(self.ast) {
                                self.scan_node(c.get_last_child(self.ast).unwrap(), Some(c))?;
                            }
                        }
                        Token::MEMBER_FIELD_DEF => {
                            let mut fc = c.get_first_child(self.ast);
                            while let Some(fchild) = fc {
                                self.scan_node(fchild, Some(c))?;
                                fc = fchild.get_next(self.ast);
                            }
                        }
                        Token::BLOCK => {
                            let needs_move = block_needs_move_named_fns(self.ast, c);
                            if needs_move {
                                self.plan
                                    .structural_ops
                                    .push(Pass1StructuralOp::MoveNamedFunctions(c));
                            }
                            self.scan_function_or_static_block(c, false, true, needs_move)?;
                        }
                        _ => {
                            self.scan_node(c, Some(n))?;
                        }
                    }
                    child = c.get_next(self.ast);
                }
                return Ok(());
            }
            Token::BLOCK => {
                let creates_block =
                    creates_block_scope_pass1(self.ast, n, self.may_contain_synthetic_blocks);
                if creates_block {
                    let mut decls = std::mem::take(&mut self.scratch_decls);
                    collect_scope_decls_dedup(
                        self.ast,
                        n,
                        false,
                        false,
                        false,
                        false,
                        self.may_contain_synthetic_blocks,
                        None,
                        &mut decls,
                        None,
                    );
                    let mark = self.push_local_scope(&decls);
                    self.scratch_decls = decls;
                    self.scan_statement_block_children(n, false)?;
                    self.pop_bindings_to(mark);
                } else {
                    self.scan_statement_block_children(n, false)?;
                }
                return Ok(());
            }
            Token::FOR
            | Token::FOR_IN
            | Token::FOR_OF
            | Token::FOR_AWAIT_OF
            | Token::SWITCH_BODY => {
                let mut decls = std::mem::take(&mut self.scratch_decls);
                collect_scope_decls_dedup(
                    self.ast,
                    n,
                    false,
                    false,
                    false,
                    false,
                    self.may_contain_synthetic_blocks,
                    None,
                    &mut decls,
                    None,
                );
                let mark = self.push_local_scope(&decls);
                self.scratch_decls = decls;
                let mut child = n.get_first_child(self.ast);
                while let Some(c) = child {
                    self.scan_node(c, Some(n))?;
                    child = c.get_next(self.ast);
                }
                self.pop_bindings_to(mark);
                return Ok(());
            }
            Token::ASSIGN_BITOR
            | Token::ASSIGN_BITXOR
            | Token::ASSIGN_BITAND
            | Token::ASSIGN_LSH
            | Token::ASSIGN_RSH
            | Token::ASSIGN_URSH
            | Token::ASSIGN_ADD
            | Token::ASSIGN_SUB
            | Token::ASSIGN_MUL
            | Token::ASSIGN_DIV
            | Token::ASSIGN_MOD
            | Token::ASSIGN_EXPONENT => {
                if n.get_first_child(self.ast).unwrap().is_name(self.ast) {
                    self.plan
                        .structural_ops
                        .push(Pass1StructuralOp::AssignShorthand(n));
                }
            }
            Token::NAME => {
                if let Some(mut c) = n.get_first_child(self.ast) {
                    loop {
                        self.scan_node(c, Some(n))?;
                        let Some(next) = c.get_next(self.ast) else {
                            break;
                        };
                        c = next;
                    }
                }
                self.record_name_or_import_star(n, parent, true);
                return Ok(());
            }
            Token::IMPORT_STAR => {
                self.record_name_or_import_star(n, parent, false);
                return Ok(());
            }
            _ => {}
        }

        let mut child = n.get_first_child(self.ast);
        while let Some(c) = child {
            self.scan_node(c, Some(n))?;
            child = c.get_next(self.ast);
        }

        if token == Token::WHILE {
            self.plan
                .structural_ops
                .push(Pass1StructuralOp::WhileToFor(n));
        }
        Ok(())
    }

    fn scan_function_or_static_block(
        &mut self,
        body: NodeId,
        is_fn_block: bool,
        is_static_block: bool,
        post_move_fns: bool,
    ) -> Result<(), ()> {
        let parent_params = if is_fn_block {
            self.param_stack.last().and_then(|opt| opt.as_ref())
        } else {
            None
        };
        let mut decls = std::mem::take(&mut self.scratch_decls);
        collect_scope_decls_dedup(
            self.ast,
            body,
            false,
            is_fn_block,
            is_static_block,
            post_move_fns,
            self.may_contain_synthetic_blocks,
            parent_params,
            &mut decls,
            None,
        );
        let mark = self.push_local_scope(&decls);
        self.scratch_decls = decls;
        self.scan_statement_block_children(body, post_move_fns)?;
        self.pop_bindings_to(mark);
        Ok(())
    }
}

fn push_pass1_root_units(
    ast: &Ast,
    script: NodeId,
    may_contain_synthetic_blocks: bool,
    headers: &mut Vec<Arc<IifePass1Header>>,
    stmts: &mut Vec<NodeId>,
    units: &mut Vec<Pass1WorkUnit>,
) {
    let Some(first) = script.get_first_child(ast) else {
        return;
    };
    if first.is_module_body(ast) {
        units.push(Pass1WorkUnit::DirectScript {
            script,
            parent: script.get_parent(ast).unwrap(),
        });
        return;
    }

    let mut run_start = stmts.len();
    let flush_run = |run_start: &mut usize, stmts: &[NodeId], units: &mut Vec<Pass1WorkUnit>| {
        let mut offset = *run_start;
        while offset < stmts.len() {
            let end = (offset + PASS1_STMT_CHUNK).min(stmts.len());
            units.push(Pass1WorkUnit::ScriptStmtSlice {
                script,
                start: offset,
                end,
            });
            offset = end;
        }
        *run_start = stmts.len();
    };

    let mut cur = Some(first);
    while let Some(stmt) = cur {
        if let Some((call, assign_lhs, var_name_post)) = unwrap_pass1_iife_stmt(ast, stmt) {
            flush_run(&mut run_start, stmts, units);
            if let Some(lhs) = assign_lhs {
                units.push(Pass1WorkUnit::SingleNode {
                    script,
                    node: lhs,
                    parent: lhs.get_parent(ast).unwrap(),
                });
            }
            let callee = call.get_first_child(ast).unwrap();
            let push_fn = |fn_node: NodeId,
                           orig: NodeId,
                           orig_parent: NodeId,
                           headers: &mut Vec<Arc<IifePass1Header>>,
                           stmts: &mut Vec<NodeId>,
                           units: &mut Vec<Pass1WorkUnit>| {
                if let Some(body) = is_splittable_pass1_iife_fn(ast, fn_node) {
                    let (mut header, body_stmts) =
                        build_iife_pass1_header(ast, fn_node, body, may_contain_synthetic_blocks);
                    let header_idx = headers.len();
                    let b_start = stmts.len();
                    stmts.extend(body_stmts);
                    let mut offset = b_start;
                    while offset < stmts.len() {
                        let end = (offset + PASS1_STMT_CHUNK).min(stmts.len());
                        header.last_unit_idx = units.len();
                        units.push(Pass1WorkUnit::IifeBodySlice {
                            script,
                            header_idx,
                            start: offset,
                            end,
                        });
                        offset = end;
                    }
                    headers.push(Arc::new(header));
                } else {
                    units.push(Pass1WorkUnit::SingleNode {
                        script,
                        node: orig,
                        parent: orig_parent,
                    });
                }
            };
            if let Some(fn_node) = pass1_callee_iife_fn(ast, callee) {
                push_fn(fn_node, callee, call, headers, stmts, units);
            } else {
                units.push(Pass1WorkUnit::SingleNode {
                    script,
                    node: callee,
                    parent: call,
                });
            }
            let mut arg = callee.get_next(ast);
            while let Some(a) = arg {
                push_fn(a, a, call, headers, stmts, units);
                arg = a.get_next(ast);
            }
            if let Some(var_name) = var_name_post {
                units.push(Pass1WorkUnit::PostVisitGlobalName { node: var_name });
            }
            run_start = stmts.len();
            cur = stmt.get_next(ast);
            continue;
        }
        stmts.push(stmt);
        cur = stmt.get_next(ast);
    }
    flush_run(&mut run_start, stmts, units);
}

/// Rust-only (performance divergence): collects all global variable names directly from
/// `externs` (using `ScriptNames::globals` for unchanged bundled scripts) and `root` (skipping
/// function bodies), bypassing `SyntacticScopeCreator` in Pass 1. Bails out (`None`) on
/// `MODULE_BODY`, non-2-child `CATCH`, or `goog.provide`/`goog.loadModule`.
fn collect_pass1_global_names_direct(
    ast: &Ast,
    global_root: NodeId,
    externs: NodeId,
    root: NodeId,
) -> Option<Vec<JsString>> {
    if !global_root.is_root(ast) || !externs.is_root(ast) {
        return None;
    }
    let check_goog = ast.has_seen_name(closure_rhino::node::WatchedName::Goog);
    let mut vars: Vec<JsString> = Vec::with_capacity(2048);

    fn declare_lhs(ast: &Ast, n: NodeId, vars: &mut Vec<JsString>) {
        if n.has_one_child(ast)
            && let Some(first) = n.get_first_child(ast)
            && first.is_name(ast)
        {
            vars.push(first.get_string(ast));
        } else {
            NodeUtil::visit_lhs_nodes_in_node_readonly(ast, n, &mut |lhs| {
                vars.push(lhs.get_string(ast));
            });
        }
    }

    fn scan_node(
        ast: &Ast,
        n: NodeId,
        in_block_scope: bool,
        check_goog: bool,
        vars: &mut Vec<JsString>,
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
                    vars.push(fn_name.get_string(ast));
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
                    vars.push(class_name.get_string(ast));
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
                    let child_block = if entering_new_block {
                        false
                    } else {
                        in_block_scope
                    };
                    let mut c = n.get_first_child(ast);
                    while let Some(cur) = c {
                        if !scan_node(ast, cur, child_block, check_goog, vars) {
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
                vars.push(name_node.get_string(ast));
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
    if !scan_node(ast, root, true, check_goog, &mut vars) {
        return None;
    }
    Some(vars)
}

impl Normalize {
    fn run_pass1_fast(
        &self,
        compiler: &mut AbstractCompiler,
        global_root: NodeId,
        externs: NodeId,
        root: NodeId,
        verify: bool,
    ) {
        let annotate_by_convention = !compiler.get_life_cycle_stage().is_normalized_obfuscated();
        let may_contain_synthetic_blocks = compiler
            .get_options()
            .get_synthetic_block_start_marker()
            .is_some();

        // 1. Reserve global variable names in `FlatContextualRenamer` directly via
        // `ScriptNames::globals` for unchanged bundled externs + top-level hoisted var scan,
        // avoiding a throwaway `SyntacticScope` that Pass 1 mutations immediately invalidate.
        let mut renamer = FlatContextualRenamer::new();
        let direct_globals = (!verify)
            .then(|| collect_pass1_global_names_direct(&compiler.ast, global_root, externs, root))
            .flatten();
        if let Some(names) = direct_globals {
            for name in &names {
                renamer.reserve_global_name(name);
            }
        } else {
            let mut global_scope_creator = SyntacticScopeCreator::new();
            let global_scope = global_scope_creator.create_scope(compiler, global_root, None);
            if verify
                && let Some(direct) =
                    collect_pass1_global_names_direct(&compiler.ast, global_root, externs, root)
            {
                let direct_set: LookupSet<JsString> = direct.into_iter().collect();
                let mut scope_count = 0usize;
                for v in global_scope.get_var_iterable(compiler) {
                    let n = v.get_name(compiler);
                    assert!(
                        direct_set.contains(&n),
                        "CLOSURE_RS_NORMALIZE_FAST=verify: direct pass1 globals missing {n}"
                    );
                    scope_count += 1;
                }
                assert_eq!(
                    direct_set.len(),
                    scope_count,
                    "CLOSURE_RS_NORMALIZE_FAST=verify: direct pass1 globals count mismatch"
                );
            }
            for v in global_scope.get_var_iterable(compiler) {
                renamer.reserve_global_name(&v.get_name(compiler));
            }
        }
        renamer.push_global_frame();

        if verify {
            self.run_pass1_verify(
                compiler,
                externs,
                root,
                renamer,
                annotate_by_convention,
                may_contain_synthetic_blocks,
            );
            return;
        }

        let norm = NormalizeStatements::new(compiler, false, None);

        // 2. Process `externs` serially using the scope-free walker (preserving fast bundled
        // extern prefix skip).
        {
            let mut walker = Pass1DirectWalker::new(
                &norm,
                &mut renamer,
                annotate_by_convention,
                may_contain_synthetic_blocks,
            );
            walker.walk_root_scripts(compiler, externs);
        }

        // 3. Gate parallel pre-scan strictly on user-code size so small jobs stay serial on the
        // scope-free direct walker with zero thread spawns or intermediate plan allocations.
        let work_chars = root_source_chars(&compiler.ast, root);
        if work_chars < crate::parallel_parse::LONG_PASS_MIN_CHARS {
            let mut walker = Pass1DirectWalker::new(
                &norm,
                &mut renamer,
                annotate_by_convention,
                may_contain_synthetic_blocks,
            );
            if root.is_root(compiler) {
                walker.walk_root_scripts(compiler, root);
            } else {
                walker.walk_node(compiler, root, root.get_parent(compiler));
            }
            return;
        }

        // 4. Partition `root` scripts (+ split giant IIFEs for dominant scripts) and pre-scan in
        // parallel on `&Ast`.
        let mut headers: Vec<Arc<IifePass1Header>> = Vec::new();
        let mut stmts: Vec<NodeId> = Vec::new();
        let mut units: Vec<Pass1WorkUnit> = Vec::new();
        {
            let ast = &compiler.ast;
            if root.is_root(ast) {
                let mut script_nodes: Vec<NodeId> = Vec::new();
                let mut child = root.get_first_child(ast);
                while let Some(c) = child {
                    script_nodes.push(c);
                    child = c.get_next(ast);
                }
                let many_scripts = script_nodes.len() >= 32;
                for c in script_nodes {
                    if c.is_script(ast) {
                        let script_chars = c.get_length(ast).max(0) as usize;
                        let is_dominant =
                            !many_scripts || script_chars.saturating_mul(8) >= work_chars;
                        if !is_dominant {
                            if let Some(first) = c.get_first_child(ast) {
                                if first.is_module_body(ast) {
                                    units.push(Pass1WorkUnit::DirectScript {
                                        script: c,
                                        parent: root,
                                    });
                                } else {
                                    units.push(Pass1WorkUnit::WholeScript { script: c });
                                }
                            }
                        } else {
                            push_pass1_root_units(
                                ast,
                                c,
                                may_contain_synthetic_blocks,
                                &mut headers,
                                &mut stmts,
                                &mut units,
                            );
                        }
                    } else {
                        units.push(Pass1WorkUnit::DirectScript {
                            script: c,
                            parent: root,
                        });
                    }
                }
            } else if root.is_script(ast) {
                push_pass1_root_units(
                    ast,
                    root,
                    may_contain_synthetic_blocks,
                    &mut headers,
                    &mut stmts,
                    &mut units,
                );
            } else {
                units.push(Pass1WorkUnit::DirectScript {
                    script: root,
                    parent: root.get_parent(ast).unwrap(),
                });
            }
        }

        let threads =
            crate::parallel_parse::parallel_thread_count_for_long_pass(units.len(), 2, work_chars);
        if threads < 2 || units.len() < 2 {
            let mut walker = Pass1DirectWalker::new(
                &norm,
                &mut renamer,
                annotate_by_convention,
                may_contain_synthetic_blocks,
            );
            if root.is_root(compiler) {
                walker.walk_root_scripts(compiler, root);
            } else {
                walker.walk_node(compiler, root, root.get_parent(compiler));
            }
            return;
        }

        let plans = run_pass1_prescan_workers(
            &compiler.ast,
            compiler.get_coding_convention(),
            annotate_by_convention,
            may_contain_synthetic_blocks,
            &headers,
            &stmts,
            &units,
            threads,
        );

        // 5. Replay plans serially in exact unit order, assigning `FlatContextualRenamer` counters
        // in exact pre-order and applying mutations on main thread.
        replay_pass1_plans(
            compiler,
            &norm,
            &mut renamer,
            annotate_by_convention,
            may_contain_synthetic_blocks,
            &headers,
            &units,
            plans,
            threads,
        );
    }

    fn run_pass1_verify(
        &self,
        compiler: &mut AbstractCompiler,
        externs: NodeId,
        root: NodeId,
        mut sim_renamer: FlatContextualRenamer,
        annotate_by_convention: bool,
        may_contain_synthetic_blocks: bool,
    ) {
        let max_orig_idx = compiler.ast.node_count() as usize;

        // 1. Simulate read-only pre-scan across `externs` + `root` BEFORE serial Pass 1 mutates.
        let mut sim_renames: LookupMap<NodeId, JsString> = LookupMap::default();
        let mut sim_const_marks: IndexSet<NodeId> = IndexSet::default();
        let mut all_prescanned = true;
        {
            let ast = &compiler.ast;
            let convention = compiler.get_coding_convention();

            // Simulate externs.
            let mut ext_child = externs.get_first_child(ast);
            while let Some(c) = ext_child {
                if c.is_script(ast)
                    && !may_contain_synthetic_blocks
                    && sim_renamer.can_fast_path_plain_extern_stub_params()
                    && let Some((facts, suffix)) = compiler
                        .parsed_script_record::<BundledScript>(c, SnapshotUse::SyntaxAndNames)
                    && facts.normalize_clean
                {
                    simulate_bundled_extern_script(
                        ast,
                        convention,
                        annotate_by_convention,
                        c,
                        facts,
                        &mut sim_renamer,
                        &mut sim_renames,
                        &mut sim_const_marks,
                    );
                    if let Some(first_suffix) = suffix {
                        let mut scanner = Pass1PreScanner::new(
                            ast,
                            convention,
                            annotate_by_convention,
                            may_contain_synthetic_blocks,
                            None,
                            c,
                        );
                        let mut st = Some(first_suffix);
                        while let Some(s) = st {
                            scanner.scan_block_stmt_transactional(s, c);
                            st = s.get_next(ast);
                        }
                        if scanner.plan.had_direct_walk {
                            all_prescanned = false;
                            break;
                        }
                        simulate_plan_apply(
                            ast,
                            convention,
                            annotate_by_convention,
                            &scanner.plan,
                            None,
                            &mut sim_renamer,
                            &mut sim_renames,
                            &mut sim_const_marks,
                        );
                    }
                } else if c.is_script(ast) {
                    let mut scanner = Pass1PreScanner::new(
                        ast,
                        convention,
                        annotate_by_convention,
                        may_contain_synthetic_blocks,
                        None,
                        c,
                    );
                    let mut st = c.get_first_child(ast);
                    while let Some(s) = st {
                        scanner.scan_block_stmt_transactional(s, c);
                        st = s.get_next(ast);
                    }
                    if scanner.plan.had_direct_walk {
                        all_prescanned = false;
                        break;
                    }
                    simulate_plan_apply(
                        ast,
                        convention,
                        annotate_by_convention,
                        &scanner.plan,
                        None,
                        &mut sim_renamer,
                        &mut sim_renames,
                        &mut sim_const_marks,
                    );
                } else {
                    all_prescanned = false;
                    break;
                }
                ext_child = c.get_next(ast);
            }

            if all_prescanned {
                let mut headers: Vec<Arc<IifePass1Header>> = Vec::new();
                let mut stmts: Vec<NodeId> = Vec::new();
                let mut units: Vec<Pass1WorkUnit> = Vec::new();
                if root.is_root(ast) {
                    let work_chars = root_source_chars(ast, root);
                    let mut script_nodes: Vec<NodeId> = Vec::new();
                    let mut child = root.get_first_child(ast);
                    while let Some(c) = child {
                        script_nodes.push(c);
                        child = c.get_next(ast);
                    }
                    let many_scripts = script_nodes.len() >= 32;
                    for c in script_nodes {
                        if c.is_script(ast) {
                            let script_chars = c.get_length(ast).max(0) as usize;
                            let is_dominant =
                                !many_scripts || script_chars.saturating_mul(8) >= work_chars;
                            if !is_dominant {
                                if let Some(first) = c.get_first_child(ast) {
                                    if first.is_module_body(ast) {
                                        all_prescanned = false;
                                        break;
                                    }
                                    units.push(Pass1WorkUnit::WholeScript { script: c });
                                }
                            } else {
                                push_pass1_root_units(
                                    ast,
                                    c,
                                    may_contain_synthetic_blocks,
                                    &mut headers,
                                    &mut stmts,
                                    &mut units,
                                );
                            }
                        } else {
                            all_prescanned = false;
                            break;
                        }
                    }
                } else if root.is_script(ast) {
                    push_pass1_root_units(
                        ast,
                        root,
                        may_contain_synthetic_blocks,
                        &mut headers,
                        &mut stmts,
                        &mut units,
                    );
                } else {
                    all_prescanned = false;
                }

                if all_prescanned && !units.is_empty() {
                    let threads = parallel_thread_count(units.len(), 1, 8).max(1);
                    let plans = run_pass1_prescan_workers(
                        ast,
                        convention,
                        annotate_by_convention,
                        may_contain_synthetic_blocks,
                        &headers,
                        &stmts,
                        &units,
                        threads,
                    );
                    let can_fast_alloc = !sim_renamer.has_numbered_name()
                        && !headers.iter().any(|h| h.has_numbered_name)
                        && !units
                            .iter()
                            .any(|u| matches!(u, Pass1WorkUnit::DirectScript { .. }))
                        && !plans
                            .iter()
                            .flatten()
                            .any(|p| p.had_direct_walk || p.has_numbered_name);
                    if can_fast_alloc {
                        let (iife_allocs, unit_slot_offsets, all_local_slots, gen_strings) =
                            allocate_pass1_names_no_sep(
                                None,
                                &mut sim_renamer,
                                &headers,
                                &units,
                                &plans,
                                threads,
                            );
                        let mut active_iife: Option<usize> = None;
                        for (u_idx, (unit, plan_opt)) in units.iter().zip(plans.iter()).enumerate()
                        {
                            match *unit {
                                Pass1WorkUnit::DirectScript { .. } => unreachable!(),
                                Pass1WorkUnit::PostVisitGlobalName { node } => {
                                    if annotate_by_convention
                                        && !node.get_boolean_prop(ast, Prop::IS_CONSTANT_NAME)
                                        && NodeUtil::is_constant_by_convention(
                                            ast, convention, node,
                                        )
                                    {
                                        sim_const_marks.insert(node);
                                    }
                                }
                                Pass1WorkUnit::IifeBodySlice { header_idx, .. } => {
                                    if active_iife != Some(header_idx) {
                                        let h = &headers[header_idx];
                                        let (fn_map, _) = iife_allocs[header_idx].as_ref().unwrap();
                                        if !h.fn_name.get_boolean_prop(ast, Prop::IS_CONSTANT_NAME)
                                        {
                                            sim_const_marks.insert(h.fn_name);
                                        }
                                        if !h.fn_name.get_string_ref(ast).is_empty()
                                            && let Some(&gen_idx) =
                                                fn_map.get(h.fn_name.get_string_ref(ast))
                                            && gen_idx != u32::MAX
                                        {
                                            sim_renames.insert(
                                                h.fn_name,
                                                gen_strings[gen_idx as usize].clone(),
                                            );
                                        }
                                        let mut p = h.params.get_first_child(ast);
                                        while let Some(param) = p {
                                            let renamed = fn_map
                                                .get(param.get_string_ref(ast))
                                                .copied()
                                                .filter(|&g| g != u32::MAX)
                                                .map(|g| &gen_strings[g as usize]);
                                            if let Some(new_name) = renamed {
                                                sim_renames.insert(param, new_name.clone());
                                            }
                                            if annotate_by_convention
                                                && !param
                                                    .get_boolean_prop(ast, Prop::IS_CONSTANT_NAME)
                                            {
                                                let is_const = match renamed {
                                                    Some(s) => convention.is_constant(s),
                                                    None => NodeUtil::is_constant_by_convention(
                                                        ast, convention, param,
                                                    ),
                                                };
                                                if is_const {
                                                    sim_const_marks.insert(param);
                                                }
                                            }
                                            p = param.get_next(ast);
                                        }
                                        active_iife = Some(header_idx);
                                    }
                                    if let Some(plan) = plan_opt {
                                        let off = unit_slot_offsets[u_idx];
                                        let local_ids =
                                            &all_local_slots[off..off + plan.decls.len()];
                                        let iife_ids = &iife_allocs[header_idx].as_ref().unwrap().1;
                                        simulate_plan_apply_prealloc(
                                            ast,
                                            convention,
                                            annotate_by_convention,
                                            plan,
                                            local_ids,
                                            Some(iife_ids),
                                            &gen_strings,
                                            &mut sim_renames,
                                            &mut sim_const_marks,
                                        );
                                    }
                                    if headers[header_idx].last_unit_idx == u_idx {
                                        active_iife = None;
                                    }
                                }
                                Pass1WorkUnit::WholeScript { .. }
                                | Pass1WorkUnit::ScriptStmtSlice { .. }
                                | Pass1WorkUnit::SingleNode { .. } => {
                                    if let Some(plan) = plan_opt {
                                        let off = unit_slot_offsets[u_idx];
                                        let local_ids =
                                            &all_local_slots[off..off + plan.decls.len()];
                                        simulate_plan_apply_prealloc(
                                            ast,
                                            convention,
                                            annotate_by_convention,
                                            plan,
                                            local_ids,
                                            None,
                                            &gen_strings,
                                            &mut sim_renames,
                                            &mut sim_const_marks,
                                        );
                                    }
                                }
                            }
                        }
                    } else {
                        let mut active_iife: Option<(usize, Vec<Option<JsString>>)> = None;
                        for (u_idx, (unit, plan_opt)) in units.iter().zip(plans.iter()).enumerate()
                        {
                            match *unit {
                                Pass1WorkUnit::DirectScript { .. } => {
                                    all_prescanned = false;
                                    break;
                                }
                                Pass1WorkUnit::PostVisitGlobalName { node } => {
                                    if annotate_by_convention
                                        && !node.get_boolean_prop(ast, Prop::IS_CONSTANT_NAME)
                                        && NodeUtil::is_constant_by_convention(
                                            ast, convention, node,
                                        )
                                    {
                                        sim_const_marks.insert(node);
                                    }
                                }
                                Pass1WorkUnit::IifeBodySlice { header_idx, .. } => {
                                    if active_iife.as_ref().is_none_or(|(h, _)| *h != header_idx) {
                                        let h = &headers[header_idx];
                                        let mut repls = Vec::with_capacity(
                                            h.fn_decls.len() + h.body_decls.len(),
                                        );
                                        sim_renamer
                                            .enter_scope_names_collecting(&h.fn_decls, &mut repls);
                                        // Simulate fn_name & plain params of IIFE.
                                        if !h.fn_name.get_boolean_prop(ast, Prop::IS_CONSTANT_NAME)
                                        {
                                            sim_const_marks.insert(h.fn_name);
                                        }
                                        if !h.fn_name.get_string_ref(ast).is_empty()
                                            && let Some(new_name) = sim_renamer
                                                .get_replacement_name_ref(
                                                    h.fn_name.get_string_ref(ast),
                                                )
                                        {
                                            sim_renames.insert(h.fn_name, new_name.clone());
                                        }
                                        let mut p = h.params.get_first_child(ast);
                                        while let Some(param) = p {
                                            let renamed = sim_renamer
                                                .get_replacement_name_ref(param.get_string_ref(ast))
                                                .cloned();
                                            if let Some(new_name) = &renamed {
                                                sim_renames.insert(param, new_name.clone());
                                            }
                                            if annotate_by_convention
                                                && !param
                                                    .get_boolean_prop(ast, Prop::IS_CONSTANT_NAME)
                                            {
                                                let is_const = match &renamed {
                                                    Some(s) => convention.is_constant(s),
                                                    None => NodeUtil::is_constant_by_convention(
                                                        ast, convention, param,
                                                    ),
                                                };
                                                if is_const {
                                                    sim_const_marks.insert(param);
                                                }
                                            }
                                            p = param.get_next(ast);
                                        }
                                        sim_renamer.enter_scope_names_collecting(
                                            &h.body_decls,
                                            &mut repls,
                                        );
                                        active_iife = Some((header_idx, repls));
                                    }
                                    let Some(plan) = plan_opt else {
                                        continue;
                                    };
                                    if plan.had_direct_walk {
                                        all_prescanned = false;
                                        break;
                                    }
                                    let iife_repls = &active_iife.as_ref().unwrap().1;
                                    simulate_plan_apply(
                                        ast,
                                        convention,
                                        annotate_by_convention,
                                        plan,
                                        Some(iife_repls),
                                        &mut sim_renamer,
                                        &mut sim_renames,
                                        &mut sim_const_marks,
                                    );
                                    if headers[header_idx].last_unit_idx == u_idx {
                                        sim_renamer.exit_local_scope();
                                        sim_renamer.exit_local_scope();
                                        active_iife = None;
                                    }
                                }
                                Pass1WorkUnit::WholeScript { .. }
                                | Pass1WorkUnit::ScriptStmtSlice { .. }
                                | Pass1WorkUnit::SingleNode { .. } => {
                                    let Some(plan) = plan_opt else {
                                        continue;
                                    };
                                    if plan.had_direct_walk {
                                        all_prescanned = false;
                                        break;
                                    }
                                    simulate_plan_apply(
                                        ast,
                                        convention,
                                        annotate_by_convention,
                                        plan,
                                        None,
                                        &mut sim_renamer,
                                        &mut sim_renames,
                                        &mut sim_const_marks,
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }

        // 2. Run exact serial Pass 1 with verify logs enabled.
        let mut serial_mdnu = MakeDeclaredNamesUnique::builder()
            .with_assert_on_change(self.assert_on_change)
            .build();
        serial_mdnu.enable_verify_renames();
        let mut normalize_statements =
            NormalizeStatements::new(compiler, self.assert_on_change, Some(serial_mdnu));
        normalize_statements.verify_const_marks = Some(RefCell::new(Vec::new()));
        NodeTraversal::traverse_roots(compiler, &mut normalize_statements, externs, root);

        if all_prescanned {
            let ser_renames_raw = normalize_statements
                .make_declared_names_unique
                .as_mut()
                .unwrap()
                .take_verify_renames();
            let mut ser_renames: LookupMap<NodeId, JsString> = LookupMap::default();
            for (n, new_name) in &ser_renames_raw {
                if n.arena_index() < max_orig_idx {
                    ser_renames.insert(*n, new_name.clone());
                }
            }
            assert_eq!(
                sim_renames.len(),
                ser_renames.len(),
                "CLOSURE_RS_NORMALIZE_PASS1_FAST=verify: rename count mismatch (fast={}, serial={})",
                sim_renames.len(),
                ser_renames.len()
            );
            for (n, new_name) in &ser_renames_raw {
                if n.arena_index() < max_orig_idx {
                    let sim = sim_renames.get(n);
                    assert_eq!(
                        sim,
                        Some(new_name),
                        "CLOSURE_RS_NORMALIZE_PASS1_FAST=verify: rename mismatch on {} (fast={sim:?}, serial={new_name})",
                        n.to_string_tree(compiler)
                    );
                }
            }
            let ser_const_raw = normalize_statements
                .verify_const_marks
                .take()
                .unwrap()
                .into_inner();
            let mut ser_const_marks: LookupSet<NodeId> = LookupSet::default();
            for n in &ser_const_raw {
                if n.arena_index() < max_orig_idx {
                    ser_const_marks.insert(*n);
                }
            }
            for n in &ser_const_raw {
                if n.arena_index() < max_orig_idx {
                    assert!(
                        sim_const_marks.contains(n),
                        "CLOSURE_RS_NORMALIZE_PASS1_FAST=verify: fast missed IS_CONSTANT_NAME on {}",
                        n.to_string_tree(compiler)
                    );
                }
            }
            if sim_const_marks.len() != ser_const_marks.len() {
                let extra = sim_const_marks
                    .iter()
                    .find(|n| !ser_const_marks.contains(*n))
                    .copied();
                let extra_desc = extra.map(|n| {
                    let parent = n.get_parent(compiler).map(|p| p.get_token(compiler));
                    format!(
                        "{} (parent={parent:?}, str={:?})",
                        n.to_string_tree(compiler),
                        n.get_string_ref(compiler)
                    )
                });
                panic!(
                    "CLOSURE_RS_NORMALIZE_PASS1_FAST=verify: IS_CONSTANT_NAME count mismatch (fast={}, serial={}, first_extra={extra_desc:?})",
                    sim_const_marks.len(),
                    ser_const_marks.len()
                );
            }
            if let Some(ser_flat) = normalize_statements
                .make_declared_names_unique
                .as_ref()
                .and_then(MakeDeclaredNamesUnique::flat_renamer)
            {
                assert_eq!(
                    sim_renamer.name_usage_len(),
                    ser_flat.name_usage_len(),
                    "CLOSURE_RS_NORMALIZE_PASS1_FAST=verify: renamer name_usage table size mismatch (fast={}, serial={})",
                    sim_renamer.name_usage_len(),
                    ser_flat.name_usage_len()
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_pass1_prescan_workers(
    ast: &Ast,
    convention: &dyn CodingConvention,
    annotate_by_convention: bool,
    may_contain_synthetic_blocks: bool,
    headers: &[Arc<IifePass1Header>],
    stmts: &[NodeId],
    units: &[Pass1WorkUnit],
    threads: usize,
) -> Vec<Option<Pass1UnitPlan>> {
    let run_one = |unit: &Pass1WorkUnit| -> Option<Pass1UnitPlan> {
        match *unit {
            Pass1WorkUnit::WholeScript { script } => {
                let mut scanner = Pass1PreScanner::new(
                    ast,
                    convention,
                    annotate_by_convention,
                    may_contain_synthetic_blocks,
                    None,
                    script,
                );
                let mut cur = script.get_first_child(ast);
                while let Some(stmt) = cur {
                    scanner.scan_block_stmt_transactional(stmt, script);
                    cur = stmt.get_next(ast);
                }
                Some(scanner.plan)
            }
            Pass1WorkUnit::ScriptStmtSlice { script, start, end } => {
                let mut scanner = Pass1PreScanner::new(
                    ast,
                    convention,
                    annotate_by_convention,
                    may_contain_synthetic_blocks,
                    None,
                    script,
                );
                for &stmt in &stmts[start..end] {
                    scanner.scan_block_stmt_transactional(stmt, script);
                }
                Some(scanner.plan)
            }
            Pass1WorkUnit::SingleNode {
                script,
                node,
                parent,
            } => {
                let mut scanner = Pass1PreScanner::new(
                    ast,
                    convention,
                    annotate_by_convention,
                    may_contain_synthetic_blocks,
                    None,
                    script,
                );
                if scanner.scan_node(node, Some(parent)).is_err() {
                    scanner.plan = Pass1UnitPlan::default();
                    scanner
                        .plan
                        .events
                        .push(Pass1PlanEvent::DirectWalkStmt { stmt: node, parent });
                    scanner.plan.had_direct_walk = true;
                    if subtree_has_numbered_name(ast, node) {
                        scanner.plan.has_numbered_name = true;
                    }
                }
                Some(scanner.plan)
            }
            Pass1WorkUnit::IifeBodySlice {
                header_idx,
                start,
                end,
                ..
            } => {
                let header = &headers[header_idx];
                let mut scanner = Pass1PreScanner::new(
                    ast,
                    convention,
                    annotate_by_convention,
                    may_contain_synthetic_blocks,
                    Some(header),
                    header.fn_node,
                );
                for &stmt in &stmts[start..end] {
                    scanner.scan_block_stmt_transactional(stmt, header.body);
                }
                Some(scanner.plan)
            }
            Pass1WorkUnit::PostVisitGlobalName { .. } | Pass1WorkUnit::DirectScript { .. } => None,
        }
    };

    let mut out: Vec<Option<Pass1UnitPlan>> = (0..units.len()).map(|_| None).collect();
    if threads < 2 || units.len() < 2 {
        for (idx, unit) in units.iter().enumerate() {
            out[idx] = run_one(unit);
        }
        return out;
    }
    let batches = run_scoped_indexed("normalize-pass1", threads, units, |_, unit| run_one(unit));
    for batch in batches {
        for (idx, plan) in batch {
            out[idx] = Some(plan);
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn apply_pass1_plan(
    compiler: &mut AbstractCompiler,
    norm: &NormalizeStatements,
    renamer: &mut FlatContextualRenamer,
    annotate_by_convention: bool,
    may_contain_synthetic_blocks: bool,
    script: NodeId,
    iife_change_scope: Option<NodeId>,
    iife_repls: Option<&[Option<JsString>]>,
    plan: Pass1UnitPlan,
    local_repls: &mut Vec<Option<JsString>>,
    changed_scopes: &mut LookupSet<NodeId>,
) {
    local_repls.clear();
    local_repls.reserve(plan.decls.len());

    // 1. Allocate `FlatContextualRenamer` counters in exact pre-order (interleaving any rare
    // `DirectWalkStmt` at its exact statement position).
    if !plan.had_direct_walk {
        for name in &plan.decls {
            local_repls.push(renamer.allocate_unique_name(name));
        }
    } else {
        for &ev in &plan.events {
            match ev {
                Pass1PlanEvent::ScopeAlloc {
                    decl_start,
                    decl_len,
                } => {
                    let s = decl_start as usize;
                    let e = s + decl_len as usize;
                    for name in &plan.decls[s..e] {
                        local_repls.push(renamer.allocate_unique_name(name));
                    }
                }
                Pass1PlanEvent::DirectWalkStmt { stmt, parent } => {
                    let mut walker = Pass1DirectWalker::new(
                        norm,
                        renamer,
                        annotate_by_convention,
                        may_contain_synthetic_blocks,
                    );
                    walker.current_script = Some(script);
                    walker.current_change_scope = iife_change_scope.or(Some(script));
                    if NodeUtil::is_statement_block(compiler, parent) {
                        walker.walk_single_block_stmt(compiler, parent, stmt);
                    } else {
                        walker.walk_node(compiler, stmt, Some(parent));
                    }
                }
            }
        }
    }

    // 2. Apply local-slot renames & convention-based `IS_CONSTANT_NAME` marks.
    let mut last_cs: Option<NodeId> = None;
    for &(slot_id, sr) in &plan.local_refs {
        if let Some(new_name) = &local_repls[slot_id as usize] {
            sr.node.set_string(compiler, new_name.clone());
            if last_cs != Some(sr.change_scope) {
                last_cs = Some(sr.change_scope);
                if changed_scopes.insert(sr.change_scope) {
                    compiler.report_change_to_change_scope(sr.change_scope);
                }
            }
            if sr.is_fn_decl_name
                && let Some(parent) = sr.node.get_parent(compiler)
            {
                compiler.report_change_to_enclosing_scope(parent);
            }
            if sr.is_const_conv {
                let shared: &AbstractCompiler = compiler;
                if NodeUtil::is_constant_by_convention(
                    shared,
                    shared.get_coding_convention(),
                    sr.node,
                ) {
                    sr.node
                        .put_boolean_prop(compiler, Prop::IS_CONSTANT_NAME, true);
                }
            }
        } else if sr.is_const_conv {
            sr.node
                .put_boolean_prop(compiler, Prop::IS_CONSTANT_NAME, true);
        }
    }

    // 3. Apply split-IIFE outer-slot renames & convention-based `IS_CONSTANT_NAME` marks.
    if let Some(iife_repls) = iife_repls {
        for &ir in &plan.iife_refs {
            if let Some(new_name) = &iife_repls[ir.iife_slot as usize] {
                ir.node.set_string(compiler, new_name.clone());
                if last_cs != Some(ir.change_scope) {
                    last_cs = Some(ir.change_scope);
                    if changed_scopes.insert(ir.change_scope) {
                        compiler.report_change_to_change_scope(ir.change_scope);
                    }
                }
                if ir.is_fn_decl_name
                    && let Some(parent) = ir.node.get_parent(compiler)
                {
                    compiler.report_change_to_enclosing_scope(parent);
                }
                if ir.is_const_conv {
                    let shared: &AbstractCompiler = compiler;
                    if NodeUtil::is_constant_by_convention(
                        shared,
                        shared.get_coding_convention(),
                        ir.node,
                    ) {
                        ir.node
                            .put_boolean_prop(compiler, Prop::IS_CONSTANT_NAME, true);
                    }
                }
            } else if ir.is_const_conv {
                ir.node
                    .put_boolean_prop(compiler, Prop::IS_CONSTANT_NAME, true);
            }
        }
    }

    // 4. Apply unconditional `IS_CONSTANT_NAME = true` marks BEFORE structural ops that clone
    // `NAME`s (`AssignShorthand`, `ExtractForInVar`) so cloned nodes inherit `IS_CONSTANT_NAME`.
    for &n in &plan.const_marks {
        n.put_boolean_prop(compiler, Prop::IS_CONSTANT_NAME, true);
    }

    // 5. Apply structural normalizations in recorded order.
    apply_pass1_structural_ops(compiler, norm, &plan.structural_ops);
}

fn apply_pass1_structural_ops(
    compiler: &mut AbstractCompiler,
    norm: &NormalizeStatements,
    structural_ops: &[Pass1StructuralOp],
) {
    for op in structural_ops {
        match *op {
            Pass1StructuralOp::NormalizeBlocklessFn(fn_node) => {
                norm.normalize_blockless_function(compiler, fn_node);
            }
            Pass1StructuralOp::MoveNamedFunctions(body) => {
                norm.move_named_functions(compiler, body);
            }
            Pass1StructuralOp::ExtractForInit { parent, for_node } => {
                let init = for_node.get_first_child(compiler).unwrap();
                let empty = IR::empty(compiler);
                empty.srcref_if_missing(compiler, for_node);
                init.replace_with(compiler, empty);
                let is_var = init.is_var(compiler);
                let new_statement = if is_var {
                    init
                } else {
                    NodeUtil::new_expr(compiler, init)
                };
                new_statement.insert_before(compiler, for_node);
                norm.report_code_change(compiler, "FOR initializer", parent);
                if is_var {
                    norm.split_single_var_declaration(compiler, parent, new_statement);
                }
            }
            Pass1StructuralOp::ExtractForInVar { parent, for_node } => {
                let first = for_node.get_first_child(compiler).unwrap();
                let name = first
                    .get_first_child(compiler)
                    .unwrap()
                    .clone_node(compiler);
                first.replace_with(compiler, name);
                first.insert_before(compiler, for_node);
                norm.report_code_change(compiler, "FOR-IN var declaration", parent);
            }
            Pass1StructuralOp::SplitVarDecl { parent, var_node } => {
                norm.split_single_var_declaration(compiler, parent, var_node);
            }
            Pass1StructuralOp::AssignShorthand(shorthand) => {
                norm.normalize_assign_shorthand(compiler, shorthand);
            }
            Pass1StructuralOp::WhileToFor(while_node) => {
                let expr = while_node.get_first_child(compiler).unwrap();
                while_node.set_token(compiler, Token::FOR);
                let empty = IR::empty(compiler);
                empty.srcref_if_missing(compiler, while_node);
                empty.insert_before(compiler, expr);
                let empty_clone = empty.clone_node(compiler);
                empty_clone.insert_after(compiler, expr);
                norm.report_code_change(compiler, "WHILE node", while_node);
            }
        }
    }
}

fn subtree_has_numbered_name(ast: &Ast, n: NodeId) -> bool {
    if matches!(n.get_token(ast), Token::NAME | Token::IMPORT_STAR)
        && is_numbered_name(n.get_string_ref(ast))
    {
        return true;
    }
    let mut child = n.get_first_child(ast);
    while let Some(c) = child {
        if subtree_has_numbered_name(ast, c) {
            return true;
        }
        child = c.get_next(ast);
    }
    false
}

/// Rust-only (performance divergence): two-phase counter assignment + parallel `<name>$jscomp$<id>`
/// formatting/interning when NO reserved or declared name in the compilation is an
/// `is_numbered_name`.
/// Phase 1 assigns exact pre-order counters without bloating `FlatContextualRenamer::name_usage`
/// with generated strings (interleaving any rare non-IIFE `DirectWalkStmt` at its exact position);
/// Phase 2 formats and interns the unique strings across worker threads.
type IifeNoSepAllocs = Vec<Option<(LookupMap<JsString, u32>, Vec<u32>)>>;

struct DirectWalkCtx<'a> {
    compiler: &'a mut AbstractCompiler,
    norm: &'a NormalizeStatements,
    annotate_by_convention: bool,
    may_contain_synthetic_blocks: bool,
}

fn allocate_pass1_names_no_sep(
    mut direct_ctx: Option<DirectWalkCtx<'_>>,
    renamer: &mut FlatContextualRenamer,
    headers: &[Arc<IifePass1Header>],
    units: &[Pass1WorkUnit],
    plans: &[Option<Pass1UnitPlan>],
    threads: usize,
) -> (IifeNoSepAllocs, Vec<usize>, Vec<u32>, Vec<JsString>) {
    renamer.set_no_separator_mode(true);
    let total_plan_decls: usize = plans.iter().flatten().map(|p| p.decls.len()).sum();
    let mut pending_gen: Vec<(JsString, i32)> = Vec::with_capacity(total_plan_decls);
    let mut iife_allocs: IifeNoSepAllocs = (0..headers.len()).map(|_| None).collect();
    let mut unit_slot_offsets: Vec<usize> = vec![0; units.len()];
    let mut all_local_slots: Vec<u32> = Vec::with_capacity(total_plan_decls);

    for (u_idx, unit) in units.iter().enumerate() {
        if let Pass1WorkUnit::IifeBodySlice { header_idx, .. } = *unit
            && iife_allocs[header_idx].is_none()
        {
            let h = &headers[header_idx];
            let mut repl_ids = Vec::with_capacity(h.fn_decls.len() + h.body_decls.len());
            let mut fn_seen: LookupMap<JsString, u32> = LookupMap::with_capacity(h.fn_decls.len());
            for name in &h.fn_decls {
                if *name == MakeDeclaredNamesUnique::ARGUMENTS || fn_seen.contains_key(name) {
                    repl_ids.push(u32::MAX);
                    continue;
                }
                let id = renamer.allocate_unique_id_no_sep(name);
                let gen_idx = if id == 0 {
                    u32::MAX
                } else {
                    let idx = pending_gen.len() as u32;
                    pending_gen.push((name.clone(), id));
                    idx
                };
                fn_seen.insert(name.clone(), gen_idx);
                repl_ids.push(gen_idx);
            }
            let mut body_seen: LookupSet<&JsString> = LookupSet::with_capacity(h.body_decls.len());
            for name in &h.body_decls {
                if *name == MakeDeclaredNamesUnique::ARGUMENTS || !body_seen.insert(name) {
                    repl_ids.push(u32::MAX);
                    continue;
                }
                let id = renamer.allocate_unique_id_no_sep(name);
                let gen_idx = if id == 0 {
                    u32::MAX
                } else {
                    let idx = pending_gen.len() as u32;
                    pending_gen.push((name.clone(), id));
                    idx
                };
                repl_ids.push(gen_idx);
            }
            iife_allocs[header_idx] = Some((fn_seen, repl_ids));
        }
        if let Some(plan) = &plans[u_idx] {
            unit_slot_offsets[u_idx] = all_local_slots.len();
            if !plan.had_direct_walk {
                for name in &plan.decls {
                    let id = renamer.allocate_unique_id_no_sep(name);
                    if id == 0 {
                        all_local_slots.push(u32::MAX);
                    } else {
                        let idx = pending_gen.len() as u32;
                        pending_gen.push((name.clone(), id));
                        all_local_slots.push(idx);
                    }
                }
            } else {
                let script = match *unit {
                    Pass1WorkUnit::WholeScript { script }
                    | Pass1WorkUnit::ScriptStmtSlice { script, .. }
                    | Pass1WorkUnit::SingleNode { script, .. } => script,
                    _ => unreachable!("had_direct_walk only allowed on non-IIFE units"),
                };
                for &ev in &plan.events {
                    match ev {
                        Pass1PlanEvent::ScopeAlloc {
                            decl_start,
                            decl_len,
                        } => {
                            let s = decl_start as usize;
                            let e = s + decl_len as usize;
                            for name in &plan.decls[s..e] {
                                let id = renamer.allocate_unique_id_no_sep(name);
                                if id == 0 {
                                    all_local_slots.push(u32::MAX);
                                } else {
                                    let idx = pending_gen.len() as u32;
                                    pending_gen.push((name.clone(), id));
                                    all_local_slots.push(idx);
                                }
                            }
                        }
                        Pass1PlanEvent::DirectWalkStmt { stmt, parent } => {
                            let ctx = direct_ctx
                                .as_mut()
                                .expect("DirectWalkStmt requires DirectWalkCtx");
                            let mut walker = Pass1DirectWalker::new(
                                ctx.norm,
                                renamer,
                                ctx.annotate_by_convention,
                                ctx.may_contain_synthetic_blocks,
                            );
                            walker.current_script = Some(script);
                            walker.current_change_scope = Some(script);
                            if NodeUtil::is_statement_block(ctx.compiler, parent) {
                                walker.walk_single_block_stmt(ctx.compiler, parent, stmt);
                            } else {
                                walker.walk_node(ctx.compiler, stmt, Some(parent));
                            }
                        }
                    }
                }
            }
        }
    }
    renamer.set_no_separator_mode(false);

    // Cap string-interning parallelism at 2 threads (and only above 16K strings) because
    // `RhinoStringPool` contention on `NEXT_INTERNED_ID` / `INTERNED_CHUNKS` makes 4-8 threads
    // slower than 2 threads, while smaller compiles are fastest serially.
    let gen_threads = if pending_gen.len() >= 16_384 {
        threads.min(2)
    } else {
        1
    };
    let gen_strings: Vec<JsString> = if gen_threads >= 2 {
        let chunk_size = (pending_gen.len() / (gen_threads * 4)).max(256);
        let mut ranges: Vec<(usize, usize)> = Vec::new();
        let mut pos = 0usize;
        while pos < pending_gen.len() {
            let end = (pos + chunk_size).min(pending_gen.len());
            ranges.push((pos, end));
            pos = end;
        }
        let pending_ref = &pending_gen;
        let batches = run_scoped_indexed(
            "normalize-pass1-names",
            gen_threads,
            &ranges,
            |_, &(s, e)| {
                let mut out = Vec::with_capacity(e - s);
                for (name, id) in &pending_ref[s..e] {
                    out.push(ContextualRenamer::get_unique_name(name, *id));
                }
                Some(out)
            },
        );
        let mut per_chunk: Vec<Option<Vec<JsString>>> = vec![None; ranges.len()];
        for batch in batches {
            for (idx, chunk) in batch {
                per_chunk[idx] = Some(chunk);
            }
        }
        let mut out = Vec::with_capacity(pending_gen.len());
        for chunk in per_chunk.into_iter().flatten() {
            out.extend(chunk);
        }
        out
    } else {
        pending_gen
            .iter()
            .map(|(name, id)| ContextualRenamer::get_unique_name(name, *id))
            .collect()
    };

    (iife_allocs, unit_slot_offsets, all_local_slots, gen_strings)
}

#[allow(clippy::too_many_arguments)]
fn apply_pass1_plan_prealloc(
    compiler: &mut AbstractCompiler,
    norm: &NormalizeStatements,
    plan: Pass1UnitPlan,
    local_gen_ids: &[u32],
    iife_gen_ids: Option<&[u32]>,
    gen_strings: &[JsString],
    changed_scopes: &mut LookupSet<NodeId>,
) {
    let numbered_not_const = compiler
        .get_coding_convention()
        .numbered_names_are_not_constant();
    let mut last_cs: Option<NodeId> = None;
    let mut report_cs = |compiler: &mut AbstractCompiler, cs: NodeId| {
        if last_cs != Some(cs) {
            last_cs = Some(cs);
            if changed_scopes.insert(cs) {
                compiler.report_change_to_change_scope(cs);
            }
        }
    };

    for &(slot_id, sr) in &plan.local_refs {
        let gen_idx = local_gen_ids[slot_id as usize];
        if gen_idx != u32::MAX {
            sr.node
                .set_string(compiler, gen_strings[gen_idx as usize].clone());
            report_cs(compiler, sr.change_scope);
            if sr.is_fn_decl_name
                && let Some(parent) = sr.node.get_parent(compiler)
            {
                if let Some(cs) = ChangeTracker::get_enclosing_change_scope_root(
                    &compiler.ast,
                    parent.get_parent(&compiler.ast),
                ) {
                    report_cs(compiler, cs);
                } else {
                    compiler.report_change_to_enclosing_scope(parent);
                }
            }
            if sr.is_const_conv && !numbered_not_const {
                let shared: &AbstractCompiler = compiler;
                if NodeUtil::is_constant_by_convention(
                    shared,
                    shared.get_coding_convention(),
                    sr.node,
                ) {
                    sr.node
                        .put_boolean_prop(compiler, Prop::IS_CONSTANT_NAME, true);
                }
            }
        } else if sr.is_const_conv {
            sr.node
                .put_boolean_prop(compiler, Prop::IS_CONSTANT_NAME, true);
        }
    }

    if let Some(iife_gen_ids) = iife_gen_ids {
        for &ir in &plan.iife_refs {
            let gen_idx = iife_gen_ids[ir.iife_slot as usize];
            if gen_idx != u32::MAX {
                ir.node
                    .set_string(compiler, gen_strings[gen_idx as usize].clone());
                report_cs(compiler, ir.change_scope);
                if ir.is_fn_decl_name
                    && let Some(parent) = ir.node.get_parent(compiler)
                {
                    if let Some(cs) = ChangeTracker::get_enclosing_change_scope_root(
                        &compiler.ast,
                        parent.get_parent(&compiler.ast),
                    ) {
                        report_cs(compiler, cs);
                    } else {
                        compiler.report_change_to_enclosing_scope(parent);
                    }
                }
                if ir.is_const_conv && !numbered_not_const {
                    let shared: &AbstractCompiler = compiler;
                    if NodeUtil::is_constant_by_convention(
                        shared,
                        shared.get_coding_convention(),
                        ir.node,
                    ) {
                        ir.node
                            .put_boolean_prop(compiler, Prop::IS_CONSTANT_NAME, true);
                    }
                }
            } else if ir.is_const_conv {
                ir.node
                    .put_boolean_prop(compiler, Prop::IS_CONSTANT_NAME, true);
            }
        }
    }

    for &n in &plan.const_marks {
        n.put_boolean_prop(compiler, Prop::IS_CONSTANT_NAME, true);
    }

    apply_pass1_structural_ops(compiler, norm, &plan.structural_ops);
}

#[allow(clippy::too_many_arguments)]
fn replay_pass1_plans(
    compiler: &mut AbstractCompiler,
    norm: &NormalizeStatements,
    renamer: &mut FlatContextualRenamer,
    annotate_by_convention: bool,
    may_contain_synthetic_blocks: bool,
    headers: &[Arc<IifePass1Header>],
    units: &[Pass1WorkUnit],
    mut plans: Vec<Option<Pass1UnitPlan>>,
    threads: usize,
) {
    let can_fast_alloc = !renamer.has_numbered_name()
        && !headers.iter().any(|h| h.has_numbered_name)
        && !units
            .iter()
            .any(|u| matches!(u, Pass1WorkUnit::DirectScript { .. }))
        && !plans.iter().flatten().any(|p| p.has_numbered_name)
        && !units.iter().enumerate().any(|(u_idx, u)| {
            matches!(u, Pass1WorkUnit::IifeBodySlice { .. })
                && plans[u_idx].as_ref().is_some_and(|p| p.had_direct_walk)
        });
    if can_fast_alloc {
        let (iife_allocs, unit_slot_offsets, all_local_slots, gen_strings) =
            allocate_pass1_names_no_sep(
                Some(DirectWalkCtx {
                    compiler,
                    norm,
                    annotate_by_convention,
                    may_contain_synthetic_blocks,
                }),
                renamer,
                headers,
                units,
                &plans,
                threads,
            );
        let mut changed_scopes: LookupSet<NodeId> = LookupSet::default();
        let mut active_iife: Option<usize> = None;
        for (u_idx, unit) in units.iter().enumerate() {
            match *unit {
                Pass1WorkUnit::DirectScript { .. } => unreachable!(),
                Pass1WorkUnit::PostVisitGlobalName { node } => {
                    if annotate_by_convention {
                        norm.annotate_constants_by_convention(compiler, node);
                    }
                }
                Pass1WorkUnit::IifeBodySlice { header_idx, .. } => {
                    if active_iife != Some(header_idx) {
                        let h = &headers[header_idx];
                        if h.needs_move_named_fns {
                            norm.move_named_functions(compiler, h.body);
                        }
                        let (fn_map, _) = iife_allocs[header_idx].as_ref().unwrap();
                        if !h.fn_name.get_string_ref(compiler).is_empty()
                            && let Some(&gen_idx) = fn_map.get(h.fn_name.get_string_ref(compiler))
                            && gen_idx != u32::MAX
                        {
                            h.fn_name
                                .set_string(compiler, gen_strings[gen_idx as usize].clone());
                            if changed_scopes.insert(h.fn_node) {
                                compiler.report_change_to_change_scope(h.fn_node);
                            }
                        }
                        if annotate_by_convention {
                            norm.annotate_constants_by_convention(compiler, h.fn_name);
                        }
                        norm.annotate_function_expression_name_as_constant(compiler, h.fn_name);
                        let mut p = h.params.get_first_child(compiler);
                        while let Some(param) = p {
                            if let Some(&gen_idx) = fn_map.get(param.get_string_ref(compiler))
                                && gen_idx != u32::MAX
                            {
                                param.set_string(compiler, gen_strings[gen_idx as usize].clone());
                                if changed_scopes.insert(h.fn_node) {
                                    compiler.report_change_to_change_scope(h.fn_node);
                                }
                            }
                            if annotate_by_convention {
                                norm.annotate_constants_by_convention(compiler, param);
                            }
                            p = param.get_next(compiler);
                        }
                        active_iife = Some(header_idx);
                    }
                    if let Some(plan) = plans[u_idx].take() {
                        let off = unit_slot_offsets[u_idx];
                        let local_ids = &all_local_slots[off..off + plan.decls.len()];
                        let iife_ids = &iife_allocs[header_idx].as_ref().unwrap().1;
                        apply_pass1_plan_prealloc(
                            compiler,
                            norm,
                            plan,
                            local_ids,
                            Some(iife_ids),
                            &gen_strings,
                            &mut changed_scopes,
                        );
                    }
                    if headers[header_idx].last_unit_idx == u_idx {
                        active_iife = None;
                    }
                }
                Pass1WorkUnit::WholeScript { .. }
                | Pass1WorkUnit::ScriptStmtSlice { .. }
                | Pass1WorkUnit::SingleNode { .. } => {
                    if let Some(plan) = plans[u_idx].take() {
                        let off = unit_slot_offsets[u_idx];
                        let local_ids = &all_local_slots[off..off + plan.decls.len()];
                        apply_pass1_plan_prealloc(
                            compiler,
                            norm,
                            plan,
                            local_ids,
                            None,
                            &gen_strings,
                            &mut changed_scopes,
                        );
                    }
                }
            }
        }
        return;
    }

    let mut local_repls: Vec<Option<JsString>> = Vec::new();
    let mut changed_scopes: LookupSet<NodeId> = LookupSet::default();
    let mut active_iife: Option<(usize, Vec<Option<JsString>>)> = None;

    for (u_idx, unit) in units.iter().enumerate() {
        match *unit {
            Pass1WorkUnit::DirectScript { script, parent } => {
                let mut walker = Pass1DirectWalker::new(
                    norm,
                    renamer,
                    annotate_by_convention,
                    may_contain_synthetic_blocks,
                );
                if script.is_script(compiler) {
                    walker.walk_script(compiler, script, Some(parent));
                } else {
                    walker.walk_node(compiler, script, Some(parent));
                }
            }
            Pass1WorkUnit::PostVisitGlobalName { node } => {
                if annotate_by_convention {
                    norm.annotate_constants_by_convention(compiler, node);
                }
            }
            Pass1WorkUnit::IifeBodySlice {
                script, header_idx, ..
            } => {
                if active_iife.as_ref().is_none_or(|(h, _)| *h != header_idx) {
                    let h = &headers[header_idx];
                    if h.needs_move_named_fns {
                        norm.move_named_functions(compiler, h.body);
                    }
                    let mut repls = Vec::with_capacity(h.fn_decls.len() + h.body_decls.len());
                    renamer.enter_scope_names_collecting(&h.fn_decls, &mut repls);
                    // Process `fn_name` & plain `params` of the IIFE in `fn_scope`.
                    if !h.fn_name.get_string_ref(compiler).is_empty()
                        && let Some(new_name) = renamer
                            .get_replacement_name_ref(h.fn_name.get_string_ref(compiler))
                            .cloned()
                    {
                        h.fn_name.set_string(compiler, new_name);
                        compiler.report_change_to_change_scope(h.fn_node);
                    }
                    if annotate_by_convention {
                        norm.annotate_constants_by_convention(compiler, h.fn_name);
                    }
                    norm.annotate_function_expression_name_as_constant(compiler, h.fn_name);
                    let mut p = h.params.get_first_child(compiler);
                    while let Some(param) = p {
                        if let Some(new_name) = renamer
                            .get_replacement_name_ref(param.get_string_ref(compiler))
                            .cloned()
                        {
                            param.set_string(compiler, new_name);
                            compiler.report_change_to_change_scope(h.fn_node);
                        }
                        if annotate_by_convention {
                            norm.annotate_constants_by_convention(compiler, param);
                        }
                        p = param.get_next(compiler);
                    }
                    renamer.enter_scope_names_collecting(&h.body_decls, &mut repls);
                    active_iife = Some((header_idx, repls));
                }
                if let Some(plan) = plans[u_idx].take() {
                    let iife_fn = headers[header_idx].fn_node;
                    let iife_repls = &active_iife.as_ref().unwrap().1;
                    apply_pass1_plan(
                        compiler,
                        norm,
                        renamer,
                        annotate_by_convention,
                        may_contain_synthetic_blocks,
                        script,
                        Some(iife_fn),
                        Some(iife_repls),
                        plan,
                        &mut local_repls,
                        &mut changed_scopes,
                    );
                }
                if headers[header_idx].last_unit_idx == u_idx {
                    renamer.exit_local_scope();
                    renamer.exit_local_scope();
                    active_iife = None;
                }
            }
            Pass1WorkUnit::WholeScript { script }
            | Pass1WorkUnit::ScriptStmtSlice { script, .. }
            | Pass1WorkUnit::SingleNode { script, .. } => {
                if let Some(plan) = plans[u_idx].take() {
                    apply_pass1_plan(
                        compiler,
                        norm,
                        renamer,
                        annotate_by_convention,
                        may_contain_synthetic_blocks,
                        script,
                        None,
                        None,
                        plan,
                        &mut local_repls,
                        &mut changed_scopes,
                    );
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn simulate_bundled_extern_script(
    ast: &Ast,
    convention: &dyn CodingConvention,
    annotate_by_convention: bool,
    script: NodeId,
    facts: &'static BundledScript,
    sim_renamer: &mut FlatContextualRenamer,
    sim_renames: &mut LookupMap<NodeId, JsString>,
    sim_const_marks: &mut IndexSet<NodeId>,
) {
    let mut check_const = |n: NodeId, renamed: Option<&JsString>| {
        if !annotate_by_convention || n.get_boolean_prop(ast, Prop::IS_CONSTANT_NAME) {
            return;
        }
        let is_const = match renamed {
            Some(s) => convention.is_constant(s),
            None => NodeUtil::is_constant_by_convention(ast, convention, n),
        };
        if is_const {
            sim_const_marks.insert(n);
        }
    };
    let sim_params = |fn_node: NodeId,
                      sim_renamer: &mut FlatContextualRenamer,
                      sim_renames: &mut LookupMap<NodeId, JsString>,
                      check_const: &mut dyn FnMut(NodeId, Option<&JsString>)| {
        let params = fn_node.get_second_child(ast).unwrap();
        let mut p = params.get_first_child(ast);
        while let Some(param) = p {
            let new_name = sim_renamer.allocate_unique_name(param.get_string_ref(ast));
            if let Some(ref nn) = new_name {
                sim_renames.insert(param, nn.clone());
            }
            check_const(param, new_name.as_ref());
            p = param.get_next(ast);
        }
    };

    let mut child = script.get_first_child(ast);
    for &record in facts.declarations {
        let statement = child.expect("recorded extern statement");
        child = statement.get_next(ast);
        match declarations::kind(record) {
            declarations::PROPERTY => {
                let root = bare_root_name(ast, statement.get_first_child(ast).unwrap());
                check_const(root, None);
            }
            declarations::FUNCTION => {
                let fn_name = statement.get_first_child(ast).unwrap();
                check_const(fn_name, None);
                sim_params(statement, sim_renamer, sim_renames, &mut check_const);
            }
            declarations::VARIABLE => {
                let name = statement.get_first_child(ast).unwrap();
                if let Some(init) = name.get_first_child(ast) {
                    if (record & declarations::HAS_FUNCTION) != 0 {
                        sim_params(init, sim_renamer, sim_renames, &mut check_const);
                    } else if init.is_name(ast) || init.is_get_prop(ast) {
                        let root = bare_root_name(ast, init);
                        check_const(root, None);
                    }
                }
                check_const(name, None);
            }
            declarations::ASSIGNMENT => {
                let assign = statement.get_first_child(ast).unwrap();
                let lhs = bare_root_name(ast, assign.get_first_child(ast).unwrap());
                check_const(lhs, None);
                let rhs = assign.get_second_child(ast).unwrap();
                if (record & declarations::HAS_FUNCTION) != 0 {
                    sim_params(rhs, sim_renamer, sim_renames, &mut check_const);
                } else if rhs.is_name(ast) || rhs.is_get_prop(ast) {
                    let root = bare_root_name(ast, rhs);
                    check_const(root, None);
                }
            }
            _ => {
                let (element, stub) = match declarations::clean_other(ast, statement)
                    .expect("normalize_clean OTHER statement")
                {
                    declarations::CleanOther::Empty => continue,
                    declarations::CleanOther::Element(element) => (element, None),
                    declarations::CleanOther::ElementStub(element, stub) => (element, Some(stub)),
                };
                for side in [
                    element.get_first_child(ast).unwrap(),
                    element.get_second_child(ast).unwrap(),
                ] {
                    let root = bare_root_name(ast, side);
                    check_const(root, None);
                }
                if let Some(stub) = stub {
                    sim_params(stub, sim_renamer, sim_renames, &mut check_const);
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn simulate_plan_apply(
    ast: &Ast,
    convention: &dyn CodingConvention,
    annotate_by_convention: bool,
    plan: &Pass1UnitPlan,
    iife_repls: Option<&[Option<JsString>]>,
    sim_renamer: &mut FlatContextualRenamer,
    sim_renames: &mut LookupMap<NodeId, JsString>,
    sim_const_marks: &mut IndexSet<NodeId>,
) {
    let mut local_repls = Vec::with_capacity(plan.decls.len());
    for name in &plan.decls {
        local_repls.push(sim_renamer.allocate_unique_name(name));
    }
    for &(slot_id, sr) in &plan.local_refs {
        if let Some(new_name) = &local_repls[slot_id as usize] {
            sim_renames.insert(sr.node, new_name.clone());
            if sr.is_const_conv && annotate_by_convention && convention.is_constant(new_name) {
                sim_const_marks.insert(sr.node);
            }
        } else if sr.is_const_conv {
            sim_const_marks.insert(sr.node);
        }
    }
    if let Some(iife_repls) = iife_repls {
        for &ir in &plan.iife_refs {
            if let Some(new_name) = &iife_repls[ir.iife_slot as usize] {
                sim_renames.insert(ir.node, new_name.clone());
                if ir.is_const_conv && annotate_by_convention && convention.is_constant(new_name) {
                    sim_const_marks.insert(ir.node);
                }
            } else if ir.is_const_conv {
                sim_const_marks.insert(ir.node);
            }
        }
    }
    for &n in &plan.const_marks {
        if !n.get_boolean_prop(ast, Prop::IS_CONSTANT_NAME) {
            sim_const_marks.insert(n);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn simulate_plan_apply_prealloc(
    ast: &Ast,
    convention: &dyn CodingConvention,
    annotate_by_convention: bool,
    plan: &Pass1UnitPlan,
    local_gen_ids: &[u32],
    iife_gen_ids: Option<&[u32]>,
    gen_strings: &[JsString],
    sim_renames: &mut LookupMap<NodeId, JsString>,
    sim_const_marks: &mut IndexSet<NodeId>,
) {
    for &(slot_id, sr) in &plan.local_refs {
        let gen_idx = local_gen_ids[slot_id as usize];
        if gen_idx != u32::MAX {
            let new_name = &gen_strings[gen_idx as usize];
            sim_renames.insert(sr.node, new_name.clone());
            if sr.is_const_conv && annotate_by_convention && convention.is_constant(new_name) {
                sim_const_marks.insert(sr.node);
            }
        } else if sr.is_const_conv {
            sim_const_marks.insert(sr.node);
        }
    }
    if let Some(iife_gen_ids) = iife_gen_ids {
        for &ir in &plan.iife_refs {
            let gen_idx = iife_gen_ids[ir.iife_slot as usize];
            if gen_idx != u32::MAX {
                let new_name = &gen_strings[gen_idx as usize];
                sim_renames.insert(ir.node, new_name.clone());
                if ir.is_const_conv && annotate_by_convention && convention.is_constant(new_name) {
                    sim_const_marks.insert(ir.node);
                }
            } else if ir.is_const_conv {
                sim_const_marks.insert(ir.node);
            }
        }
    }
    for &n in &plan.const_marks {
        if !n.get_boolean_prop(ast, Prop::IS_CONSTANT_NAME) {
            sim_const_marks.insert(n);
        }
    }
}
