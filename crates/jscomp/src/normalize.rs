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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 89e9466:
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
    coding_convention::CodingConvention,
    compiler_input::CompilerInput,
    compiler_pass::CompilerPass,
    make_declared_names_unique::MakeDeclaredNamesUnique,
    node_traversal::{Callback, NodeTraversal, ScopedCallback},
    node_util::NodeUtil,
    parallel_parse::{parallel_thread_count_for_chars, root_source_chars, run_scoped_indexed},
    rewrite_logical_assignment_operators_helper::RewriteLogicalAssignmentOperatorsHelper,
    scope::ScopeId,
    syntactic_scope_creator::{RedeclarationHandler, SyntacticScopeCreator},
};
use closure_rhino::fast_hash::{IndexSet, LookupMap, LookupSet};
use closure_rhino::{
    check_argument, check_state,
    ir::IR,
    js_string::JsString,
    node::{Ast, NodeId, Prop},
    token::Token,
};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, LazyLock};

/// Rust-only (performance divergence): see `Normalize::process`.
static NORMALIZE_SCOPE_ROUND: LazyLock<bool> =
    LazyLock::new(|| std::env::var("CLOSURE_RS_NORMALIZE_SCOPE_ROUND").as_deref() != Ok("off"));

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
        let renamer = MakeDeclaredNamesUnique::builder()
            .with_assert_on_change(self.assert_on_change)
            .build();
        let mut normalize_statements =
            NormalizeStatements::new(compiler, self.assert_on_change, Some(renamer));
        NodeTraversal::traverse_roots(compiler, &mut normalize_statements, externs, root);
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

        let pass2_mode = *NORMALIZE_PASS2_PARALLEL;
        let global_root = root.get_parent(compiler);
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
struct PropagateConstantPropertyOverVars {
    assert_on_change: bool,
    /// Rust-only (performance divergence): caches per-VarId constant status (0 = unknown,
    /// 1 = not constant, 2 = constant) so repeated references to the same variable avoid
    /// re-checking JSDoc and AST structure.
    var_const_cache: Vec<u8>,
    /// Rust-only (performance divergence): per-scope cumulative 64-bit Bloom bitmask of constant
    /// variable names declared in the current scope chain, skipping `scope.get_var_of_node` for
    /// non-matching `NAME`s.
    scope_const_masks: Vec<u64>,
    /// Rust-only (performance divergence): optional verification log for
    /// `CLOSURE_RS_NORMALIZE_PASS2_PARALLEL=verify`.
    verify_const_marks: Option<Vec<NodeId>>,
}

impl PropagateConstantPropertyOverVars {
    // port: Normalize.PropagateConstantPropertyOverVars#PropagateConstantPropertyOverVars
    fn new(forbid_changes: bool) -> Self {
        Self {
            assert_on_change: forbid_changes,
            var_const_cache: Vec::new(),
            scope_const_masks: Vec::new(),
            verify_const_marks: None,
        }
    }
}

impl ScopedCallback for PropagateConstantPropertyOverVars {
    // port: Normalize.PropagateConstantPropertyOverVars#enterScope
    fn enter_scope(&mut self, t: &mut NodeTraversal<'_>) {
        // Cause the scope to be created, which will cause duplicate
        // to be found.
        let scope = t.get_scope();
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

impl Callback for PropagateConstantPropertyOverVars {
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
        let Some((facts, suffix)) =
            t.bundled_script_prefix(script, SnapshotUse::SyntaxAndNonParamNames)
        else {
            return true;
        };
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
        if !n.is_name(t) || n.get_string_ref(t).is_empty() {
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
        if compiler.get_life_cycle_stage().is_normalized_obfuscated() {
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
            n.put_boolean_prop(ast, Prop::IS_CONSTANT_NAME, true);
        }
    }

    /// Splits ES6 export combined with a variable or function declaration.
    // port: Normalize.NormalizeStatements#splitExportDeclaration
    fn split_export_declaration(&self, compiler: &mut AbstractCompiler, n: NodeId) {
        if n.get_boolean_prop(compiler, Prop::EXPORT_DEFAULT) {
            return;
        }
        let mut destructuring_lhs_nodes = Vec::new();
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
                    if cur.is_destructuring_lhs(compiler) {
                        // `export {a, b} = ...` changed to `var {a,b} = ...; export {a, b};`
                        // Hence we must normalize the destructuring declaration.
                        destructuring_lhs_nodes.push(cur);
                    }
                    child = next;
                }
            }

            // normalize the newly added destructuring var declarations
            for destructuring_lhs_node in destructuring_lhs_nodes {
                self.normalize_destructuring_lhs(compiler, destructuring_lhs_node);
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
            }
            Token::FUNCTION => {
                self.normalize_blockless_function(compiler, n);
                let body = n.get_last_child(compiler).unwrap();
                self.move_named_functions(compiler, body);
            }
            Token::EXPORT => {
                // Perform the split in pre-order traversal to accurately normalize destructuring
                // declarations.
                self.split_export_declaration(compiler, n);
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
            Token::ARRAYLIT
            | Token::CALL
            | Token::PARAM_LIST
            | Token::NEW
            | Token::OBJECTLIT
            | Token::OPTCHAIN_CALL => n.set_trailing_comma(t, false),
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

        // 2. Process externs serially (fast bundled-extern prefix skip).
        {
            let mut propagate_externs =
                PropagateConstantPropertyOverVars::new(self.assert_on_change);
            NodeTraversal::builder()
                .set_compiler(compiler)
                .set_callback(&mut propagate_externs)
                .set_scope_creator(&mut global_scope_creator)
                .traverse_with_scope(externs, global_scope);
        }

        // 3. Collect global constant names + 64-bit Bloom mask.
        let mut global_consts: LookupSet<JsString> = LookupSet::default();
        let mut global_const_mask = 0u64;
        for var in global_scope.get_var_iterable(compiler) {
            let is_const = var.is_const(compiler)
                || Normalize::is_function_expression_name_node(compiler, var.get_node(compiler))
                || var
                    .get_jsdoc_info(compiler)
                    .is_some_and(|info| info.is_constant());
            if is_const {
                let name = var.get_name(compiler);
                global_const_mask |= 1u64 << (name.hash_code() & 63);
                global_consts.insert(name);
            }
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
            500_000,
            8,
        );
        if !verify && (threads < 2 || units.len() < 2) {
            let mut propagate = PropagateConstantPropertyOverVars::new(self.assert_on_change);
            NodeTraversal::builder()
                .set_compiler(compiler)
                .set_callback(&mut propagate)
                .set_scope_creator(&mut global_scope_creator)
                .traverse_with_scope(root, global_scope);
            return;
        }
        let worker_batches =
            run_scoped_indexed(
                "normalize-pass2",
                threads,
                &units,
                |idx, unit| match *unit {
                    Pass2WorkUnit::WholeScript { script_idx, script } => {
                        let mut walker = Pass2LocalWalker::new(
                            ast,
                            convention,
                            &global_consts,
                            global_const_mask,
                            None,
                        );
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
                        let mut walker = Pass2LocalWalker::new(
                            ast,
                            convention,
                            &global_consts,
                            global_const_mask,
                            None,
                        );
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
                },
            );

        let mut per_unit: Vec<Option<Pass2UnitOutput>> = (0..units.len()).map(|_| None).collect();
        let mut fallback_script: Vec<bool> = vec![false; scripts.len()];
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
                let mut propagate = PropagateConstantPropertyOverVars::new(self.assert_on_change);
                NodeTraversal::builder()
                    .set_compiler(compiler)
                    .set_callback(&mut propagate)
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
        if name.is_empty() || n.get_boolean_prop(self.ast, Prop::IS_CONSTANT_NAME) {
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
            Token::WITH
            | Token::DESTRUCTURING_LHS
            | Token::ARRAY_PATTERN
            | Token::OBJECT_PATTERN
            | Token::IMPORT
            | Token::EXPORT
            | Token::MODULE_BODY => return Err(()),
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
            _ => {}
        }
        if NodeUtil::creates_block_scope(self.ast, n) {
            return self.walk_block_scoped(n);
        }
        let mut child = n.get_first_child(self.ast);
        while let Some(c) = child {
            self.walk_global_subtree(c)?;
            child = c.get_next(self.ast);
        }
        if token == Token::NAME {
            self.visit_name(n);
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
        let mut param = args.get_first_child(self.ast);
        while let Some(p) = param {
            if !p.is_name(self.ast) {
                return Err(());
            }
            let name = p.get_string_ref(self.ast);
            if *name != "arguments" && !slots.contains_key(name) {
                let is_const = compute_decl_is_const(self.ast, p, args);
                if is_const {
                    mask |= 1u64 << (name.hash_code() & 63);
                }
                slots.insert(
                    name.clone(),
                    LocalDeclSlot {
                        name_node: p,
                        decl_parent: args,
                        is_param: true,
                        is_const,
                    },
                );
            }
            param = p.get_next(self.ast);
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
        while let Some(c) = child {
            if !self.detached_vars.contains(&c) {
                self.walk_local_node(c, Some(n))?;
            }
            child = c.get_next(self.ast);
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
            Token::WITH
            | Token::DESTRUCTURING_LHS
            | Token::ARRAY_PATTERN
            | Token::OBJECT_PATTERN
            | Token::IMPORT
            | Token::EXPORT
            | Token::MODULE_BODY => return Err(()),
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
            _ => {}
        }
        if NodeUtil::creates_block_scope(self.ast, n) {
            return self.walk_block_scoped(n);
        }
        let mut child = n.get_first_child(self.ast);
        while let Some(c) = child {
            if !self.detached_vars.contains(&c) {
                self.walk_local_node(c, Some(n))?;
            }
            child = c.get_next(self.ast);
        }
        if token == Token::NAME {
            self.visit_name(n);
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
                        return Err(());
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
                        return Err(());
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
                    return Err(());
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
