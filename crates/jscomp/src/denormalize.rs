/*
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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 9e36fe5:
//   src/com/google/javascript/jscomp/Denormalize.java.

//! Port of Denormalize.java.
//!
//! The goal with this pass is to reverse the simplifications done in the normalization pass that
//! are not handled by other passes (such as CollapseVariableDeclarations) to avoid making the
//! resulting code larger.
//!
//! Currently this pass only does a few things:
//!
//! 1. Push statements into for-loop initializer. This: `var a = 0; for(;a<0;a++) {}` becomes:
//!    `for(var a = 0;a<0;a++) {}`
//!
//! 2. Fold assignments like `x = x + 1` into `x += 1`
//!
//! 3. Inline 'var' keyword. For instance: `var x; if (y) { x = 0; }` becomes
//!    `if (y) { var x = 0; }`, effectively undoing what HoistVarsOutOfBlocks does.
use crate::{
    AbstractCompiler,
    abstract_scope::ImplicitVar,
    change_tracker::ChangeTracker,
    compiler_pass::CompilerPass,
    evaluation_order::EvaluationOrder,
    node_traversal::{Callback, NodeTraversal},
    node_util::NodeUtil,
    parallel_parse::{
        parallel_thread_count, parallel_thread_count_for_chars, root_source_chars,
        run_scoped_indexed,
    },
    reference_collector::{Behavior, ReferenceCollector},
    reference_map::ReferenceMap,
    syntactic_scope_creator::SyntacticScopeCreator,
};
use closure_parsing::parser::feature_set::{Feature, FeatureSet};
use closure_rhino::{
    check_state,
    fast_hash::{IndexSet, LookupMap, LookupSet},
    ir::IR,
    js_string::JsString,
    node::{Ast, NodeId},
    token::Token,
};
use std::sync::{Arc, LazyLock};

#[derive(Clone, Copy, PartialEq, Eq)]
enum CandidatesMode {
    Off,
    On,
    Verify,
}

/// `CLOSURE_RS_DENORMALIZE_CANDIDATES=off` collects the references of every variable;
/// `=verify` also checks the candidates against a walk of the whole tree.
static CANDIDATES_MODE: LazyLock<CandidatesMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_DENORMALIZE_CANDIDATES").as_deref() {
            Ok("off") => CandidatesMode::Off,
            Ok("verify") => CandidatesMode::Verify,
            _ => CandidatesMode::On,
        },
    );

#[derive(Clone, Copy, PartialEq, Eq)]
enum DenormalizeParallelMode {
    Off,
    On,
    Verify,
}

/// Rust-only (performance divergence): `CLOSURE_RS_DENORMALIZE_PARALLEL=off` runs serial
/// `NodeTraversal` + `ReferenceCollector`; `=verify` runs both the `&Ast` parallel/direct path
/// and the serial path and asserts identical Pass 1 and Pass 2 rewrites.
static DENORMALIZE_PARALLEL_MODE: LazyLock<DenormalizeParallelMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_DENORMALIZE_PARALLEL").as_deref() {
            Ok("off") => DenormalizeParallelMode::Off,
            Ok("verify") => DenormalizeParallelMode::Verify,
            _ => DenormalizeParallelMode::On,
        },
    );

/// Rust-only (performance divergence): what the reference collection of step 3 needs. Java
/// collects the references of every variable, but a scope exit changes a function body only for a
/// variable that a `var` statement declares there without a value (the `declaration` of
/// `after_exit_scope`), and only that variable's references are read. So only the spellings of such
/// declarations are resolved, and functions without one are skipped (`Behavior::needs_name`,
/// `can_skip_function_with_no_needed_names`, `can_skip_global_function_if_no_pending_hoist`). The
/// names of function declarations are resolved too, so that the collector jumps to hoisted
/// functions as before and the scope exits, and their code change reports, come in Java's order.
#[derive(Default)]
struct Candidates {
    /// The `var` nodes seen by the first traversal.
    vars: Vec<NodeId>,
    /// The spellings to resolve: of the declarations without a value, of function declarations.
    names: IndexSet<JsString>,
    /// The functions whose body may declare a variable without a value.
    functions: IndexSet<NodeId>,
    /// Those functions and every function around one.
    enclosing_functions: IndexSet<NodeId>,
}

impl Candidates {
    /// Records the declarations without a value among `vars` that lie in a function.
    fn finish(&mut self, ast: &Ast) {
        for var in std::mem::take(&mut self.vars) {
            if !var.is_var(ast) {
                continue;
            }
            let mut uninitialized = false;
            let mut child = var.get_first_child(ast);
            while let Some(c) = child {
                if c.is_name(ast) && !c.has_children(ast) {
                    uninitialized = true;
                    self.names.insert(c.get_string(ast));
                }
                child = c.get_next(ast);
            }
            if uninitialized {
                self.add_function_around(ast, var);
            }
        }
    }

    fn add_function_around(&mut self, ast: &Ast, n: NodeId) {
        let mut node = n.get_parent(ast);
        let mut first = true;
        while let Some(current) = node {
            if current.is_function(ast) {
                if first {
                    self.functions.insert(current);
                    first = false;
                }
                if !self.enclosing_functions.insert(current) {
                    break;
                }
            }
            node = current.get_parent(ast);
        }
    }

    /// Panics unless every declaration without a value in a function below `root` is a candidate.
    fn verify(&self, ast: &Ast, root: NodeId) {
        let mut pending = vec![root];
        while let Some(n) = pending.pop() {
            if n.is_var(ast) {
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    if c.is_name(ast) && !c.has_children(ast) {
                        let mut function = n.get_parent(ast);
                        while let Some(f) = function
                            && !f.is_function(ast)
                        {
                            function = f.get_parent(ast);
                        }
                        if let Some(function) = function {
                            assert!(
                                self.names.contains(c.get_string_ref(ast))
                                    && self.functions.contains(&function)
                                    && self.enclosing_functions.contains(&function),
                                "Denormalize candidates miss {}",
                                n.to_string_tree(ast)
                            );
                        }
                    }
                    child = c.get_next(ast);
                }
            }
            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                pending.push(c);
                child = c.get_next(ast);
            }
        }
    }
}

pub struct Denormalize {
    output_feature_set: FeatureSet,
    candidates: Option<Candidates>,
    /// Rust-only (`CLOSURE_RS_DENORMALIZE_PARALLEL=verify`): logs serial Pass 1 rewrites.
    verify_pass1_log: Option<Vec<Pass1Rewrite>>,
    /// Rust-only (`CLOSURE_RS_DENORMALIZE_PARALLEL=verify`): logs serial Pass 2 rewrites
    /// `(fn_body, decl_name_node, assign_lhs_node)`.
    verify_pass2_log: Option<Vec<(NodeId, NodeId, NodeId)>>,
}

impl Denormalize {
    // port: Denormalize#Denormalize
    pub fn new(_compiler: &AbstractCompiler, output_feature_set: FeatureSet) -> Self {
        Self {
            output_feature_set,
            candidates: None,
            verify_pass1_log: None,
            verify_pass2_log: None,
        }
    }

    /// Rust-only: the `outputFeatureSet` field the test harness reads reflectively.
    pub fn get_output_feature_set(&self) -> FeatureSet {
        self.output_feature_set
    }

    // port: Denormalize#process
    pub fn process(&mut self, compiler: &mut AbstractCompiler, _externs: NodeId, root: NodeId) {
        // Don't inline the VAR declaration if this compilation involves old-style ctemplates.
        let inline_vars = compiler
            .get_options()
            .get_synthetic_block_start_marker()
            .is_none();
        let par_mode = *DENORMALIZE_PARALLEL_MODE;
        if par_mode == DenormalizeParallelMode::Off {
            self.process_serial(compiler, root, inline_vars);
            return;
        }
        if par_mode == DenormalizeParallelMode::Verify {
            self.process_verify(compiler, root, inline_vars);
            return;
        }
        self.process_parallel(compiler, root, inline_vars);
    }

    fn process_serial(&mut self, compiler: &mut AbstractCompiler, root: NodeId, inline_vars: bool) {
        self.candidates =
            (inline_vars && *CANDIDATES_MODE != CandidatesMode::Off).then(Candidates::default);
        NodeTraversal::traverse(compiler, root, self);
        if inline_vars {
            if let Some(candidates) = &mut self.candidates {
                candidates.finish(compiler);
                if *CANDIDATES_MODE == CandidatesMode::Verify {
                    candidates.verify(compiler, root);
                }
            }
            let mut scope_creator = SyntacticScopeCreator::new();
            let mut collector = ReferenceCollector::new(compiler, &mut *self, &mut scope_creator);
            collector.reuse_reference_sites();
            collector.process(compiler, root);
        }
        self.candidates = None;
    }

    fn process_parallel(
        &mut self,
        compiler: &mut AbstractCompiler,
        root: NodeId,
        inline_vars: bool,
    ) {
        let rewrites = self.discover_pass1(compiler, root, false);
        self.apply_pass1_rewrites(compiler, &rewrites);
        if inline_vars {
            let fn_edits = discover_pass2(compiler, root, false);
            apply_pass2_edits(compiler, &fn_edits);
        }
    }

    fn process_verify(&mut self, compiler: &mut AbstractCompiler, root: NodeId, inline_vars: bool) {
        // 1. Discover Pass 1 rewrites on read-only `&Ast` before serial Pass 1 mutates.
        let par_pass1 = self.discover_pass1(compiler, root, true);
        self.verify_pass1_log = Some(Vec::new());
        self.candidates =
            (inline_vars && *CANDIDATES_MODE != CandidatesMode::Off).then(Candidates::default);
        NodeTraversal::traverse(compiler, root, self);
        let ser_pass1 = self.verify_pass1_log.take().unwrap_or_default();
        assert_eq!(
            par_pass1,
            ser_pass1,
            "CLOSURE_RS_DENORMALIZE_PARALLEL=verify: Pass 1 rewrite mismatch (parallel={}, serial={})",
            par_pass1.len(),
            ser_pass1.len()
        );

        if inline_vars {
            // 2. Discover Pass 2 edits on post-Pass-1 `&Ast` before serial Pass 2 mutates.
            let par_pass2 = discover_pass2(compiler, root, true);
            if let Some(candidates) = &mut self.candidates {
                candidates.finish(compiler);
                if *CANDIDATES_MODE == CandidatesMode::Verify {
                    candidates.verify(compiler, root);
                }
            }
            self.verify_pass2_log = Some(Vec::new());
            let mut scope_creator = SyntacticScopeCreator::new();
            let mut collector = ReferenceCollector::new(compiler, &mut *self, &mut scope_creator);
            collector.reuse_reference_sites();
            collector.process(compiler, root);
            let ser_pass2 = self.verify_pass2_log.take().unwrap_or_default();

            let mut par_flat: Vec<(NodeId, NodeId, NodeId)> = Vec::new();
            for edit in &par_pass2 {
                for &(decl, assign_lhs) in &edit.edits {
                    par_flat.push((edit.fn_body, decl, assign_lhs));
                }
            }
            let par_set: LookupSet<(NodeId, NodeId, NodeId)> = par_flat.iter().copied().collect();
            let ser_set: LookupSet<(NodeId, NodeId, NodeId)> = ser_pass2.iter().copied().collect();
            assert_eq!(
                par_flat.len(),
                par_set.len(),
                "CLOSURE_RS_DENORMALIZE_PARALLEL=verify: duplicate Pass 2 edits in parallel path"
            );
            assert_eq!(
                par_set.len(),
                ser_set.len(),
                "CLOSURE_RS_DENORMALIZE_PARALLEL=verify: Pass 2 edit count mismatch (parallel={}, serial={})",
                par_set.len(),
                ser_set.len()
            );
            for item in &ser_pass2 {
                assert!(
                    par_set.contains(item),
                    "CLOSURE_RS_DENORMALIZE_PARALLEL=verify: parallel Pass 2 missed edit {:?} in {}",
                    item,
                    item.0.to_string_tree(compiler)
                );
            }
        }
        self.candidates = None;
    }

    /// Collapse VARs and EXPR_RESULT node into FOR loop initializers where possible.
    // port: Denormalize#maybeCollapseIntoForStatements
    fn maybe_collapse_into_for_statements(
        &mut self,
        t: &mut NodeTraversal<'_>,
        n: NodeId,
        parent: Option<NodeId>,
    ) {
        // Only SCRIPT, BLOCK, and LABELs can have FORs that can be collapsed into.
        // LABELs are not supported here.
        let Some(parent) = parent else {
            return;
        };
        if !NodeUtil::is_statement_block(t, parent) {
            return;
        }

        // Is the current node something that can be in a for loop initializer?
        if !n.is_expr_result(t) && !n.is_var(t) {
            return;
        }

        // Is the next statement a valid FOR?
        let Some(next_sibling) = n.get_next(t) else {
            return;
        };
        if next_sibling.is_for_in(t) || next_sibling.is_for_of(t) {
            let for_node = next_sibling;
            let for_var = for_node.get_first_child(t).unwrap();
            if for_var.is_name(t) && n.is_var(t) && n.has_one_child(t) {
                let name = n.get_first_child(t).unwrap();
                if !name.has_children(t) && for_var.get_string(t) == name.get_string(t) {
                    if let Some(log) = &mut self.verify_pass1_log {
                        log.push(Pass1Rewrite {
                            kind: Pass1RewriteKind::CollapseForInOrOf,
                            node: n,
                            parent,
                            script: None,
                        });
                    }
                    // OK, the names match, and the var declaration does not have an
                    // initializer. Move it into the loop.
                    n.detach(t);
                    for_var.replace_with(t, n);
                    t.get_compiler().report_change_to_enclosing_scope(parent);
                }
            }
        } else if next_sibling.is_vanilla_for(t)
            && next_sibling.get_first_child(t).unwrap().is_empty(t)
        {
            // Does the current node contain an in operator?  If so, embedding
            // the expression in a for loop can cause some JavaScript parsers (such
            // as the PlayStation 3's browser based on Access's NetFront
            // browser) to fail to parse the code.
            // See bug 1778863 for details.
            if NodeUtil::has(t, n, &|ast, node| node.is_in(ast), &|_, _| true) {
                return;
            }

            if let Some(log) = &mut self.verify_pass1_log {
                log.push(Pass1Rewrite {
                    kind: Pass1RewriteKind::CollapseVanillaFor,
                    node: n,
                    parent,
                    script: None,
                });
            }

            // Move the current node into the FOR loop initializer.
            let for_node = next_sibling;
            let old_initializer = for_node.get_first_child(t).unwrap();
            n.detach(t);

            let new_initializer = if n.is_var(t) {
                n
            } else {
                // Extract the expression from EXPR_RESULT node.
                check_state!(n.has_one_child(t), "%s", n.to_string(t));
                let new_initializer = n.get_first_child(t).unwrap();
                new_initializer.detach(t);
                new_initializer
            };

            old_initializer.replace_with(t, new_initializer);

            t.get_compiler().report_change_to_enclosing_scope(for_node);
        }
    }

    // port: Denormalize#maybeCollapseAssignShorthand
    fn maybe_collapse_assign_shorthand(
        &mut self,
        t: &mut NodeTraversal<'_>,
        n: NodeId,
        parent: Option<NodeId>,
    ) {
        if !Self::is_collapsable_assign(t, n) {
            return;
        }

        let op = n.get_last_child(t).unwrap();
        let assign_op = Self::get_assign_op_from_op(t, op);
        if n.get_first_child(t).unwrap().get_string(t)
            == op.get_first_child(t).unwrap().get_string(t)
        {
            let parent = parent.unwrap();
            if let Some(log) = &mut self.verify_pass1_log {
                log.push(Pass1Rewrite {
                    kind: Pass1RewriteKind::CollapseAssign,
                    node: n,
                    parent,
                    script: None,
                });
            }
            op.set_token(t, assign_op);
            let op_detached = op.detach(t);
            let info = n.get_jsdoc_info(t);
            op_detached.set_jsdoc_info(t, info);
            n.replace_with(t, op_detached);
            t.get_compiler().report_change_to_enclosing_scope(parent);
        }
    }

    // port: Denormalize#maybeCollapseLogicalAssignShorthand
    fn maybe_collapse_logical_assign_shorthand(
        &mut self,
        t: &mut NodeTraversal<'_>,
        n: NodeId,
        parent: Option<NodeId>,
    ) {
        if !self.is_collapsable_logical_assign(t, n) {
            return;
        }

        let op = n.get_last_child(t).unwrap();
        let assign_op = Self::get_assign_op_from_op(t, n);
        if n.get_first_child(t).unwrap().get_string(t)
            == op.get_first_child(t).unwrap().get_string(t)
        {
            let parent = parent.unwrap();
            let script = t.get_current_script().unwrap();
            if let Some(log) = &mut self.verify_pass1_log {
                log.push(Pass1Rewrite {
                    kind: Pass1RewriteKind::CollapseLogicalAssign,
                    node: n,
                    parent,
                    script: Some(script),
                });
            }
            op.set_token(t, assign_op);
            let op_detached = op.detach(t);
            let info = n.get_jsdoc_info(t);
            op_detached.set_jsdoc_info(t, info);
            n.replace_with(t, op_detached);
            NodeUtil::add_feature_to_script(t.get_compiler(), script, Feature::LOGICAL_ASSIGNMENT);
            t.get_compiler().report_change_to_enclosing_scope(parent);
        }
    }

    // port: Denormalize#isCollapsableAssign
    fn is_collapsable_assign(ast: &Ast, n: NodeId) -> bool {
        n.is_assign(ast)
            && n.get_first_child(ast).unwrap().is_name(ast)
            && Self::has_corresponding_assignment_op(ast, n.get_last_child(ast).unwrap())
            && n.get_last_child(ast)
                .unwrap()
                .get_first_child(ast)
                .unwrap()
                .is_name(ast)
    }

    // port: Denormalize#isCollapsableLogicalAssign
    fn is_collapsable_logical_assign(&self, ast: &Ast, n: NodeId) -> bool {
        self.output_feature_set.has(Feature::LOGICAL_ASSIGNMENT)
            && (n.is_or(ast) || n.is_and(ast) || n.is_nullish_coalesce(ast))
            && n.get_first_child(ast).unwrap().is_name(ast)
            && n.get_last_child(ast).unwrap().is_assign(ast)
            && n.get_last_child(ast)
                .unwrap()
                .get_first_child(ast)
                .unwrap()
                .is_name(ast)
    }

    // port: Denormalize#getAssignOpFromOp
    fn get_assign_op_from_op(ast: &Ast, n: NodeId) -> Token {
        match n.get_token(ast) {
            Token::BITOR => Token::ASSIGN_BITOR,
            Token::BITXOR => Token::ASSIGN_BITXOR,
            Token::BITAND => Token::ASSIGN_BITAND,
            Token::LSH => Token::ASSIGN_LSH,
            Token::RSH => Token::ASSIGN_RSH,
            Token::URSH => Token::ASSIGN_URSH,
            Token::ADD => Token::ASSIGN_ADD,
            Token::SUB => Token::ASSIGN_SUB,
            Token::MUL => Token::ASSIGN_MUL,
            Token::EXPONENT => Token::ASSIGN_EXPONENT,
            Token::DIV => Token::ASSIGN_DIV,
            Token::MOD => Token::ASSIGN_MOD,
            Token::OR => Token::ASSIGN_OR,
            Token::AND => Token::ASSIGN_AND,
            Token::COALESCE => Token::ASSIGN_COALESCE,
            _ => panic!(
                "IllegalStateException: Unexpected operator: {}",
                n.to_string(ast)
            ),
        }
    }

    // port: Denormalize#hasCorrespondingAssignmentOp
    fn has_corresponding_assignment_op(ast: &Ast, n: NodeId) -> bool {
        matches!(
            n.get_token(ast),
            Token::BITOR
                | Token::BITXOR
                | Token::BITAND
                | Token::LSH
                | Token::RSH
                | Token::URSH
                | Token::ADD
                | Token::SUB
                | Token::MUL
                | Token::DIV
                | Token::MOD
        )
    }
}

impl CompilerPass for Denormalize {
    fn process(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, root: NodeId) {
        Denormalize::process(self, compiler, externs, root);
    }
}

impl Callback for Denormalize {
    // port: Denormalize#shouldTraverse
    fn should_traverse(
        &mut self,
        _t: &mut NodeTraversal<'_>,
        _n: NodeId,
        _parent: Option<NodeId>,
    ) -> bool {
        true
    }

    // port: Denormalize#visit
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, parent: Option<NodeId>) {
        if let Some(candidates) = &mut self.candidates {
            match n.get_token(t) {
                Token::VAR => candidates.vars.push(n),
                Token::FUNCTION if NodeUtil::is_function_declaration(t, n) => {
                    let name = n.get_first_child(t).unwrap();
                    candidates.names.insert(name.get_string(t));
                }
                _ => {}
            }
        }
        self.maybe_collapse_into_for_statements(t, n, parent);
        self.maybe_collapse_logical_assign_shorthand(t, n, parent);
        self.maybe_collapse_assign_shorthand(t, n, parent);
    }
}

impl Behavior for Denormalize {
    // Rust-only (performance divergence): the exit of a function body's scope moves the `var` of a
    // variable of that scope onto its first assignment there, inside the body.
    fn scope_exits_change_only_their_scopes(&self) -> bool {
        true
    }

    // Rust-only (performance divergence): see `Candidates`.
    fn needs_name(&self, ast: &Ast, node: NodeId) -> bool {
        self.candidates.as_ref().is_none_or(|candidates| {
            let name = node.get_string_ref(ast);
            candidates.names.contains(name) || ImplicitVar::of(name).is_some()
        })
    }

    // Rust-only (performance divergence): see `Candidates`.
    fn can_skip_function_with_no_needed_names(&self, _ast: &Ast, fn_node: NodeId) -> bool {
        self.candidates
            .as_ref()
            .is_some_and(|candidates| !candidates.functions.contains(&fn_node))
    }

    // Rust-only (performance divergence): see `Candidates`; a global variable is never changed.
    fn can_skip_global_function_if_no_pending_hoist(
        &self,
        _compiler: &mut AbstractCompiler,
        fn_node: NodeId,
    ) -> bool {
        self.candidates
            .as_ref()
            .is_some_and(|candidates| !candidates.enclosing_functions.contains(&fn_node))
    }

    /// Implements step 3 (inlining the var keyword).
    // port: Denormalize#afterExitScope
    fn after_exit_scope(&mut self, t: &mut NodeTraversal<'_>, reference_map: &dyn ReferenceMap) {
        let scope_root = t.get_scope_root().unwrap();
        if scope_root.is_block(t) && scope_root.get_parent(t).unwrap().is_function(t) {
            let mut changed = false;
            let scope = t.get_scope();
            for v in scope.get_var_iterable(t.get_compiler()) {
                let references = match reference_map.get_references(v) {
                    Some(references) => references,
                    // Rust-only (performance divergence): a variable whose name was not resolved
                    // has no declaration without a value (see `Candidates`).
                    None if self.candidates.is_some() => continue,
                    None => panic!("NullPointerException"),
                };
                let mut declaration = None;
                let mut assign = None;
                for r in references {
                    if r.is_var_declaration(t)
                        && NodeUtil::is_statement(t, r.get_node().get_parent(t).unwrap())
                        && !r.is_initializing_declaration(t)
                    {
                        declaration = Some(r);
                    } else if assign.is_none()
                        && r.is_simple_assignment_to_name(t)
                        && r.get_scope()
                            .unwrap()
                            .get_closest_hoist_scope(t.get_compiler())
                            == Some(scope)
                    {
                        assign = Some(r);
                    }
                }

                if let (Some(declaration), Some(assign)) = (declaration, assign) {
                    let lhs = assign.get_node();
                    let assign_node = lhs.get_parent(t).unwrap();
                    if assign_node.get_parent(t).unwrap().is_expr_result(t) {
                        if let Some(log) = &mut self.verify_pass2_log {
                            log.push((scope_root, declaration.get_node(), lhs));
                        }
                        let rhs = lhs.get_next(t).unwrap();
                        let expr_result = assign_node.get_parent(t).unwrap();
                        let lhs = lhs.detach(t);
                        let rhs = rhs.detach(t);
                        let new_var = IR::var_with_value(t, lhs, rhs);
                        expr_result.replace_with(t, new_var);
                        let var = declaration.get_node().get_parent(t).unwrap();
                        check_state!(var.is_var(t), "%s", var.to_string(t));
                        NodeUtil::remove_child(t, var, declaration.get_node());
                        changed = true;
                    }
                }
            }

            if changed {
                t.report_code_change();
            }
        }
    }
}

const DENORM_STMT_CHUNK: usize = 64;
const DENORM_SPLIT_MIN_STMTS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(clippy::enum_variant_names)]
enum Pass1RewriteKind {
    CollapseForInOrOf,
    CollapseVanillaFor,
    CollapseLogicalAssign,
    CollapseAssign,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Pass1Rewrite {
    kind: Pass1RewriteKind,
    node: NodeId,
    parent: NodeId,
    script: Option<NodeId>,
}

enum Pass1Unit {
    SiblingRange {
        script: Option<NodeId>,
        parent: Option<NodeId>,
        first: NodeId,
        count: usize,
    },
    PostVisitNode {
        script: Option<NodeId>,
        node: NodeId,
        parent: Option<NodeId>,
    },
}

fn will_collapse_assign_shorthand(ast: &Ast, n: NodeId) -> bool {
    if !Denormalize::is_collapsable_assign(ast, n) {
        return false;
    }
    let op = n.get_last_child(ast).unwrap();
    n.get_first_child(ast).unwrap().get_string_ref(ast)
        == op.get_first_child(ast).unwrap().get_string_ref(ast)
}

fn has_more_than_n_children(ast: &Ast, container: NodeId, limit: usize) -> bool {
    let mut count = 0usize;
    let mut cur = container.get_first_child(ast);
    while let Some(c) = cur {
        count += 1;
        if count > limit {
            return true;
        }
        cur = c.get_next(ast);
    }
    false
}

/// Checks if `callee` is a direct `FUNCTION` or `fn.call` / `fn.apply`.
fn callee_iife_fn(ast: &Ast, callee: NodeId) -> Option<NodeId> {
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

fn is_large_fn_with_block_body(ast: &Ast, fn_node: NodeId) -> Option<NodeId> {
    if !fn_node.is_function(ast) {
        return None;
    }
    let body = fn_node.get_last_child(ast)?;
    if body.is_block(ast) && has_more_than_n_children(ast, body, DENORM_SPLIT_MIN_STMTS) {
        Some(body)
    } else {
        None
    }
}

/// Unwraps a top-level statement wrapping a `CALL` whose callee or an argument is a giant
/// function (e.g. `(function(){...})()`, `!function(){...}()`, `var x = (function(){...})()`,
/// `x = (function(){...})()`, `(function(g, f){...})(this, function(){...})`).
/// Returns `(call, optional_assign_lhs, optional_assign_node)`.
fn unwrap_splittable_call_stmt(
    ast: &Ast,
    stmt: NodeId,
) -> Option<(NodeId, Option<NodeId>, Option<NodeId>)> {
    let expr = match stmt.get_token(ast) {
        Token::EXPR_RESULT => stmt.get_first_child(ast)?,
        Token::VAR => {
            if !stmt.has_one_child(ast) {
                return None;
            }
            let name = stmt.get_first_child(ast)?;
            if !name.is_name(ast) {
                return None;
            }
            name.get_first_child(ast)?
        }
        _ => return None,
    };
    let mut cur = expr;
    let mut assign_lhs = None;
    let mut assign_node = None;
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
                assign_node = Some(cur);
                cur = cur.get_last_child(ast)?;
            }
            Token::CALL => {
                let callee = cur.get_first_child(ast)?;
                let has_large = callee_iife_fn(ast, callee)
                    .and_then(|f| is_large_fn_with_block_body(ast, f))
                    .is_some()
                    || {
                        let mut arg = callee.get_next(ast);
                        let mut found = false;
                        while let Some(a) = arg {
                            if is_large_fn_with_block_body(ast, a).is_some() {
                                found = true;
                                break;
                            }
                            arg = a.get_next(ast);
                        }
                        found
                    };
                return has_large.then_some((cur, assign_lhs, assign_node));
            }
            _ => return None,
        }
    }
    None
}

fn push_pass1_stmt_chunks(
    ast: &Ast,
    script: Option<NodeId>,
    parent: Option<NodeId>,
    first_child: Option<NodeId>,
    units: &mut Vec<Pass1Unit>,
    depth: u8,
) {
    let mut run_first: Option<NodeId> = None;
    let mut run_count = 0usize;
    let flush = |first: &mut Option<NodeId>, count: &mut usize, units: &mut Vec<Pass1Unit>| {
        if let Some(f) = first.take() {
            units.push(Pass1Unit::SiblingRange {
                script,
                parent,
                first: f,
                count: *count,
            });
            *count = 0;
        }
    };
    let mut cur = first_child;
    while let Some(stmt) = cur {
        if depth < 3
            && let Some((call, assign_lhs, assign_node)) = unwrap_splittable_call_stmt(ast, stmt)
        {
            flush(&mut run_first, &mut run_count, units);
            if let Some(lhs) = assign_lhs {
                units.push(Pass1Unit::SiblingRange {
                    script,
                    parent: assign_node,
                    first: lhs,
                    count: 1,
                });
            }
            let callee = call.get_first_child(ast).unwrap();
            let push_fn_or_node =
                |node: NodeId, node_parent: NodeId, units: &mut Vec<Pass1Unit>| {
                    if let Some(fn_node) = callee_iife_fn(ast, node)
                        && let Some(body) = is_large_fn_with_block_body(ast, fn_node)
                    {
                        let fn_name = fn_node.get_first_child(ast).unwrap();
                        units.push(Pass1Unit::SiblingRange {
                            script,
                            parent: Some(fn_node),
                            first: fn_name,
                            count: 2, // fn_name + param_list
                        });
                        push_pass1_stmt_chunks(
                            ast,
                            script,
                            Some(body),
                            body.get_first_child(ast),
                            units,
                            depth + 1,
                        );
                    } else {
                        units.push(Pass1Unit::SiblingRange {
                            script,
                            parent: Some(node_parent),
                            first: node,
                            count: 1,
                        });
                    }
                };
            push_fn_or_node(callee, call, units);
            let mut arg = callee.get_next(ast);
            while let Some(a) = arg {
                if let Some(body) = is_large_fn_with_block_body(ast, a) {
                    let fn_name = a.get_first_child(ast).unwrap();
                    units.push(Pass1Unit::SiblingRange {
                        script,
                        parent: Some(a),
                        first: fn_name,
                        count: 2,
                    });
                    push_pass1_stmt_chunks(
                        ast,
                        script,
                        Some(body),
                        body.get_first_child(ast),
                        units,
                        depth + 1,
                    );
                } else {
                    units.push(Pass1Unit::SiblingRange {
                        script,
                        parent: Some(call),
                        first: a,
                        count: 1,
                    });
                }
                arg = a.get_next(ast);
            }
            if let Some(assign) = assign_node {
                units.push(Pass1Unit::PostVisitNode {
                    script,
                    node: assign,
                    parent: assign.get_parent(ast),
                });
            }
            units.push(Pass1Unit::PostVisitNode {
                script,
                node: stmt,
                parent,
            });
            cur = stmt.get_next(ast);
            continue;
        }
        if run_first.is_none() {
            run_first = Some(stmt);
        }
        run_count += 1;
        if run_count >= DENORM_STMT_CHUNK {
            flush(&mut run_first, &mut run_count, units);
        }
        cur = stmt.get_next(ast);
    }
    flush(&mut run_first, &mut run_count, units);
}

impl Denormalize {
    fn discover_pass1(
        &self,
        compiler: &AbstractCompiler,
        root: NodeId,
        force_parallel_verify: bool,
    ) -> Vec<Pass1Rewrite> {
        let ast: &Ast = &compiler.ast;
        let allow_logical_assign = self.output_feature_set.has(Feature::LOGICAL_ASSIGNMENT);
        let mut units: Vec<Pass1Unit> = Vec::new();
        if root.is_root(ast) {
            let mut script = root.get_first_child(ast);
            while let Some(s) = script {
                if s.is_script(ast) {
                    push_pass1_stmt_chunks(
                        ast,
                        Some(s),
                        Some(s),
                        s.get_first_child(ast),
                        &mut units,
                        0,
                    );
                } else {
                    units.push(Pass1Unit::SiblingRange {
                        script: None,
                        parent: Some(root),
                        first: s,
                        count: 1,
                    });
                }
                script = s.get_next(ast);
            }
        } else if root.is_script(ast) {
            push_pass1_stmt_chunks(
                ast,
                Some(root),
                Some(root),
                root.get_first_child(ast),
                &mut units,
                0,
            );
        } else {
            units.push(Pass1Unit::SiblingRange {
                script: NodeUtil::get_enclosing_script(ast, root),
                parent: root.get_parent(ast),
                first: root,
                count: 1,
            });
        }

        if units.is_empty() {
            return Vec::new();
        }

        let threads = if force_parallel_verify {
            parallel_thread_count(units.len(), 1, 8).max(1)
        } else {
            parallel_thread_count_for_chars(
                units.len(),
                2,
                root_source_chars(ast, root),
                500_000,
                8,
            )
        };

        if threads < 2 || units.len() < 2 {
            let mut out = Vec::new();
            for unit in &units {
                scan_pass1_unit(ast, allow_logical_assign, unit, &mut out);
            }
            return out;
        }

        let batches = run_scoped_indexed("denorm-pass1", threads, &units, |_, unit| {
            let mut local = Vec::new();
            scan_pass1_unit(ast, allow_logical_assign, unit, &mut local);
            (!local.is_empty()).then_some(local)
        });
        let mut per_unit: Vec<Option<Vec<Pass1Rewrite>>> = vec![None; units.len()];
        let mut total = 0usize;
        for batch in batches {
            for (idx, local) in batch {
                total += local.len();
                per_unit[idx] = Some(local);
            }
        }
        let mut out = Vec::with_capacity(total);
        for local in per_unit.into_iter().flatten() {
            out.extend(local);
        }
        out
    }

    fn apply_pass1_rewrites(&self, compiler: &mut AbstractCompiler, rewrites: &[Pass1Rewrite]) {
        // Rust-only (performance divergence): deduplicate change-scope reports across Pass 1
        // rewrites so repeated collapses inside the same function/script record a change once.
        let mut last_cs: Option<NodeId> = None;
        let mut reported_cs: LookupSet<NodeId> = LookupSet::default();
        let mut report_enclosing = |compiler: &mut AbstractCompiler, n: NodeId| {
            let cs = if n.is_script(compiler) {
                Some(n)
            } else {
                ChangeTracker::get_enclosing_change_scope_root(
                    &compiler.ast,
                    n.get_parent(compiler),
                )
            };
            if let Some(cs) = cs {
                if last_cs != Some(cs) {
                    last_cs = Some(cs);
                    if reported_cs.insert(cs) {
                        compiler.report_change_to_change_scope(cs);
                    }
                }
            } else {
                compiler.report_change_to_enclosing_scope(n);
            }
        };

        for &rw in rewrites {
            match rw.kind {
                Pass1RewriteKind::CollapseForInOrOf => {
                    let n = rw.node;
                    let parent = rw.parent;
                    let Some(next_sibling) = n.get_next(compiler) else {
                        continue;
                    };
                    if !(next_sibling.is_for_in(compiler) || next_sibling.is_for_of(compiler)) {
                        continue;
                    }
                    let for_var = next_sibling.get_first_child(compiler).unwrap();
                    if for_var.is_name(compiler) && n.is_var(compiler) && n.has_one_child(compiler)
                    {
                        let name = n.get_first_child(compiler).unwrap();
                        if !name.has_children(compiler)
                            && for_var.get_string_ref(compiler) == name.get_string_ref(compiler)
                        {
                            n.detach(compiler);
                            for_var.replace_with(compiler, n);
                            report_enclosing(compiler, parent);
                        }
                    }
                }
                Pass1RewriteKind::CollapseVanillaFor => {
                    let n = rw.node;
                    let Some(for_node) = n.get_next(compiler) else {
                        continue;
                    };
                    if !for_node.is_vanilla_for(compiler)
                        || !for_node
                            .get_first_child(compiler)
                            .unwrap()
                            .is_empty(compiler)
                    {
                        continue;
                    }
                    let old_initializer = for_node.get_first_child(compiler).unwrap();
                    n.detach(compiler);
                    let new_initializer = if n.is_var(compiler) {
                        n
                    } else {
                        check_state!(n.has_one_child(compiler), "%s", n.to_string(compiler));
                        let new_initializer = n.get_first_child(compiler).unwrap();
                        new_initializer.detach(compiler);
                        new_initializer
                    };
                    old_initializer.replace_with(compiler, new_initializer);
                    report_enclosing(compiler, for_node);
                }
                Pass1RewriteKind::CollapseLogicalAssign => {
                    let n = rw.node;
                    if !self.is_collapsable_logical_assign(compiler, n) {
                        continue;
                    }
                    let op = n.get_last_child(compiler).unwrap();
                    if n.get_first_child(compiler)
                        .unwrap()
                        .get_string_ref(compiler)
                        != op
                            .get_first_child(compiler)
                            .unwrap()
                            .get_string_ref(compiler)
                    {
                        continue;
                    }
                    let assign_op = Self::get_assign_op_from_op(compiler, n);
                    op.set_token(compiler, assign_op);
                    let op_detached = op.detach(compiler);
                    let info = n.get_jsdoc_info(compiler);
                    op_detached.set_jsdoc_info(compiler, info);
                    n.replace_with(compiler, op_detached);
                    let script = rw
                        .script
                        .or_else(|| NodeUtil::get_enclosing_script(compiler, rw.parent))
                        .unwrap();
                    NodeUtil::add_feature_to_script(compiler, script, Feature::LOGICAL_ASSIGNMENT);
                    report_enclosing(compiler, rw.parent);
                }
                Pass1RewriteKind::CollapseAssign => {
                    let n = rw.node;
                    if !Self::is_collapsable_assign(compiler, n) {
                        continue;
                    }
                    let op = n.get_last_child(compiler).unwrap();
                    if n.get_first_child(compiler)
                        .unwrap()
                        .get_string_ref(compiler)
                        != op
                            .get_first_child(compiler)
                            .unwrap()
                            .get_string_ref(compiler)
                    {
                        continue;
                    }
                    let assign_op = Self::get_assign_op_from_op(compiler, op);
                    op.set_token(compiler, assign_op);
                    let op_detached = op.detach(compiler);
                    let info = n.get_jsdoc_info(compiler);
                    op_detached.set_jsdoc_info(compiler, info);
                    n.replace_with(compiler, op_detached);
                    report_enclosing(compiler, rw.parent);
                }
            }
        }
    }
}

fn scan_pass1_unit(
    ast: &Ast,
    allow_logical_assign: bool,
    unit: &Pass1Unit,
    out: &mut Vec<Pass1Rewrite>,
) {
    match *unit {
        Pass1Unit::SiblingRange {
            script,
            parent,
            first,
            count,
        } => {
            let mut cur = Some(first);
            let mut rem = count;
            while rem > 0
                && let Some(node) = cur
            {
                scan_pass1_node(ast, allow_logical_assign, script, node, parent, out);
                cur = node.get_next(ast);
                rem -= 1;
            }
        }
        Pass1Unit::PostVisitNode {
            script,
            node,
            parent,
        } => {
            check_pass1_node_post(ast, allow_logical_assign, script, node, parent, out);
        }
    }
}

fn scan_pass1_node(
    ast: &Ast,
    allow_logical_assign: bool,
    script: Option<NodeId>,
    n: NodeId,
    parent: Option<NodeId>,
    out: &mut Vec<Pass1Rewrite>,
) {
    let token = n.get_token(ast);
    match token {
        Token::CLASS => {
            let class_name = n.get_first_child(ast).unwrap();
            let extends_clause = class_name.get_next(ast).unwrap();
            let body = extends_clause.get_next(ast).unwrap();
            scan_pass1_node(
                ast,
                allow_logical_assign,
                script,
                extends_clause,
                Some(n),
                out,
            );
            scan_pass1_node(ast, allow_logical_assign, script, class_name, Some(n), out);
            scan_pass1_node(ast, allow_logical_assign, script, body, Some(n), out);
            return;
        }
        Token::CLASS_MEMBERS => {
            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                if c.is_computed_prop(ast) || c.is_computed_field_def(ast) {
                    scan_pass1_node(
                        ast,
                        allow_logical_assign,
                        script,
                        c.get_first_child(ast).unwrap(),
                        Some(c),
                        out,
                    );
                }
                child = c.get_next(ast);
            }
            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                match c.get_token(ast) {
                    Token::COMPUTED_PROP => {
                        scan_pass1_node(
                            ast,
                            allow_logical_assign,
                            script,
                            c.get_last_child(ast).unwrap(),
                            Some(c),
                            out,
                        );
                    }
                    Token::COMPUTED_FIELD_DEF => {
                        if c.has_two_children(ast) {
                            scan_pass1_node(
                                ast,
                                allow_logical_assign,
                                script,
                                c.get_last_child(ast).unwrap(),
                                Some(c),
                                out,
                            );
                        }
                    }
                    _ => {
                        scan_pass1_node(ast, allow_logical_assign, script, c, Some(n), out);
                    }
                }
                child = c.get_next(ast);
            }
            return;
        }
        Token::SCRIPT => {
            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                scan_pass1_node(ast, allow_logical_assign, Some(n), c, Some(n), out);
                child = c.get_next(ast);
            }
            return;
        }
        _ => {}
    }
    let mut child = n.get_first_child(ast);
    while let Some(c) = child {
        scan_pass1_node(ast, allow_logical_assign, script, c, Some(n), out);
        child = c.get_next(ast);
    }
    check_pass1_node_post(ast, allow_logical_assign, script, n, parent, out);
}

#[inline]
fn check_pass1_node_post(
    ast: &Ast,
    allow_logical_assign: bool,
    script: Option<NodeId>,
    n: NodeId,
    parent: Option<NodeId>,
    out: &mut Vec<Pass1Rewrite>,
) {
    match n.get_token(ast) {
        Token::EXPR_RESULT | Token::VAR => {
            let Some(parent) = parent else {
                return;
            };
            if !NodeUtil::is_statement_block(ast, parent) {
                return;
            }
            let Some(next) = n.get_next(ast) else {
                return;
            };
            if next.is_for_in(ast) || next.is_for_of(ast) {
                if n.is_var(ast) && n.has_one_child(ast) {
                    let for_var = next.get_first_child(ast).unwrap();
                    let name = n.get_first_child(ast).unwrap();
                    if for_var.is_name(ast)
                        && !name.has_children(ast)
                        && for_var.get_string_ref(ast) == name.get_string_ref(ast)
                    {
                        out.push(Pass1Rewrite {
                            kind: Pass1RewriteKind::CollapseForInOrOf,
                            node: n,
                            parent,
                            script: None,
                        });
                    }
                }
            } else if next.is_vanilla_for(ast)
                && next.get_first_child(ast).unwrap().is_empty(ast)
                && !NodeUtil::has(ast, n, &|ast, node| node.is_in(ast), &|_, _| true)
            {
                out.push(Pass1Rewrite {
                    kind: Pass1RewriteKind::CollapseVanillaFor,
                    node: n,
                    parent,
                    script: None,
                });
            }
        }
        Token::OR | Token::AND | Token::COALESCE => {
            if !allow_logical_assign {
                return;
            }
            let first = n.get_first_child(ast).unwrap();
            if !first.is_name(ast) {
                return;
            }
            let op = n.get_last_child(ast).unwrap();
            if !op.is_assign(ast) {
                return;
            }
            let op_lhs = op.get_first_child(ast).unwrap();
            if !op_lhs.is_name(ast) || first.get_string_ref(ast) != op_lhs.get_string_ref(ast) {
                return;
            }
            // If `op` collapses to `ASSIGN_<OP>` before `n` is visited in post-order,
            // `n`'s RHS will no longer be `Token::ASSIGN`.
            if will_collapse_assign_shorthand(ast, op) {
                return;
            }
            if let Some(parent) = parent {
                out.push(Pass1Rewrite {
                    kind: Pass1RewriteKind::CollapseLogicalAssign,
                    node: n,
                    parent,
                    script,
                });
            }
        }
        Token::ASSIGN => {
            if will_collapse_assign_shorthand(ast, n)
                && let Some(parent) = parent
            {
                out.push(Pass1Rewrite {
                    kind: Pass1RewriteKind::CollapseAssign,
                    node: n,
                    parent,
                    script: None,
                });
            }
        }
        _ => {}
    }
}

/// Rust-only (performance divergence): Pass 2 var-inlining edits for one function body.
struct FnVarInlineEdits {
    fn_node: NodeId,
    fn_body: NodeId,
    /// `(decl_name_node, assign_lhs_node)` pairs to inline inside `fn_body`.
    edits: Vec<(NodeId, NodeId)>,
}

struct IifePass2Header {
    fn_node: NodeId,
    fn_body: NodeId,
    candidates: LookupMap<JsString, u32>,
}

enum Pass2Unit {
    /// Walk `count` sibling nodes starting at `first`, analyzing every `FUNCTION` inside them.
    GlobalRange { first: NodeId, count: usize },
    /// Walk `count` sibling statements inside a split giant IIFE's `body`, updating partial
    /// `(last_decl, first_assign)` slots for `headers[header_idx]` and analyzing all nested
    /// functions.
    IifeBodyChunk {
        header_idx: usize,
        first: NodeId,
        count: usize,
    },
    /// Analyze a single `FUNCTION` body root directly (for unit tests passing a function `BLOCK`).
    SingleFnBlock { fn_node: NodeId, fn_body: NodeId },
}

type SlotDeclAssign = (Option<NodeId>, Option<NodeId>);

struct Pass2ChunkOutput {
    fn_edits: Vec<FnVarInlineEdits>,
    iife_partial: Option<(usize, Vec<SlotDeclAssign>)>,
}

fn collect_fn_param_names<'a>(ast: &'a Ast, params: NodeId, out: &mut LookupSet<&'a JsString>) {
    if !params.has_children(ast) {
        return;
    }
    NodeUtil::visit_lhs_nodes_in_node_readonly(ast, params, &mut |lhs| {
        if lhs.is_name(ast) {
            let s = lhs.get_string_ref(ast);
            if !s.is_empty() {
                out.insert(s);
            }
        }
    });
}

/// Shallowly scans a function body's hoist scope for uninitialized `var` statements
/// (`NodeUtil::is_statement(ast, var)` with child `NAME` having `!has_children`).
fn scan_uninit_var_candidates<'a>(ast: &'a Ast, n: NodeId, out: &mut Vec<&'a JsString>) {
    match n.get_token(ast) {
        Token::VAR => {
            if NodeUtil::is_statement(ast, n) {
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    if c.is_name(ast) && !c.has_children(ast) {
                        let s = c.get_string_ref(ast);
                        if !s.is_empty() {
                            out.push(s);
                        }
                    }
                    child = c.get_next(ast);
                }
            }
            return;
        }
        Token::FUNCTION | Token::CLASS | Token::LET | Token::CONST | Token::IMPORT => return,
        Token::BLOCK if NodeUtil::is_class_static_block(ast, n) => return,
        Token::CATCH => {
            if let Some(catch_block) = n.get_second_child(ast) {
                scan_uninit_var_candidates(ast, catch_block, out);
            }
            return;
        }
        Token::EXPORT => {
            if let Some(first) = n.get_first_child(ast) {
                scan_uninit_var_candidates(ast, first, out);
            }
            return;
        }
        _ => {}
    }
    if NodeUtil::is_shallow_statement_tree(ast, Some(n)) {
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            scan_uninit_var_candidates(ast, c, out);
            child = c.get_next(ast);
        }
    }
}

fn build_iife_pass2_header(ast: &Ast, fn_node: NodeId, fn_body: NodeId) -> IifePass2Header {
    let mut raw_cands: Vec<&JsString> = Vec::new();
    scan_uninit_var_candidates(ast, fn_body, &mut raw_cands);
    let mut candidates: LookupMap<JsString, u32> = LookupMap::default();
    if !raw_cands.is_empty() {
        let params = fn_node.get_second_child(ast).unwrap();
        let mut param_names: LookupSet<&JsString> = LookupSet::default();
        collect_fn_param_names(ast, params, &mut param_names);
        for name in raw_cands {
            if *name == "arguments" || param_names.contains(name) || candidates.contains_key(name) {
                continue;
            }
            let idx = candidates.len() as u32;
            candidates.insert(name.clone(), idx);
        }
    }
    IifePass2Header {
        fn_node,
        fn_body,
        candidates,
    }
}

fn push_pass2_global_chunks(
    ast: &Ast,
    first_child: Option<NodeId>,
    headers: &mut Vec<Arc<IifePass2Header>>,
    units: &mut Vec<Pass2Unit>,
) {
    let mut run_first: Option<NodeId> = None;
    let mut run_count = 0usize;
    let flush = |first: &mut Option<NodeId>, count: &mut usize, units: &mut Vec<Pass2Unit>| {
        if let Some(f) = first.take() {
            units.push(Pass2Unit::GlobalRange {
                first: f,
                count: *count,
            });
            *count = 0;
        }
    };
    let mut cur = first_child;
    while let Some(stmt) = cur {
        if let Some((call, assign_lhs, _)) = unwrap_splittable_call_stmt(ast, stmt) {
            flush(&mut run_first, &mut run_count, units);
            if let Some(lhs) = assign_lhs {
                units.push(Pass2Unit::GlobalRange {
                    first: lhs,
                    count: 1,
                });
            }
            let callee = call.get_first_child(ast).unwrap();
            let push_fn = |fn_node: NodeId,
                           headers: &mut Vec<Arc<IifePass2Header>>,
                           units: &mut Vec<Pass2Unit>| {
                let body = fn_node.get_last_child(ast).unwrap();
                let params = fn_node.get_second_child(ast).unwrap();
                if params.has_children(ast) {
                    units.push(Pass2Unit::GlobalRange {
                        first: params,
                        count: 1,
                    });
                }
                let header_idx = headers.len();
                headers.push(Arc::new(build_iife_pass2_header(ast, fn_node, body)));
                let mut s = body.get_first_child(ast);
                while let Some(chunk_first) = s {
                    let mut count = 0usize;
                    let mut c = Some(chunk_first);
                    while let Some(node) = c {
                        count += 1;
                        c = node.get_next(ast);
                        if count >= DENORM_STMT_CHUNK {
                            break;
                        }
                    }
                    units.push(Pass2Unit::IifeBodyChunk {
                        header_idx,
                        first: chunk_first,
                        count,
                    });
                    s = c;
                }
            };
            if let Some(fn_node) = callee_iife_fn(ast, callee)
                && is_large_fn_with_block_body(ast, fn_node).is_some()
            {
                push_fn(fn_node, headers, units);
            } else {
                units.push(Pass2Unit::GlobalRange {
                    first: callee,
                    count: 1,
                });
            }
            let mut arg = callee.get_next(ast);
            while let Some(a) = arg {
                if is_large_fn_with_block_body(ast, a).is_some() {
                    push_fn(a, headers, units);
                } else {
                    units.push(Pass2Unit::GlobalRange { first: a, count: 1 });
                }
                arg = a.get_next(ast);
            }
            cur = stmt.get_next(ast);
            continue;
        }
        if run_first.is_none() {
            run_first = Some(stmt);
        }
        run_count += 1;
        if run_count >= DENORM_STMT_CHUNK {
            flush(&mut run_first, &mut run_count, units);
        }
        cur = stmt.get_next(ast);
    }
    flush(&mut run_first, &mut run_count, units);
}

fn discover_pass2(
    compiler: &AbstractCompiler,
    root: NodeId,
    force_parallel_verify: bool,
) -> Vec<FnVarInlineEdits> {
    let ast: &Ast = &compiler.ast;
    let mut headers: Vec<Arc<IifePass2Header>> = Vec::new();
    let mut units: Vec<Pass2Unit> = Vec::new();

    if root.is_root(ast) {
        let mut script = root.get_first_child(ast);
        while let Some(s) = script {
            if s.is_script(ast) {
                push_pass2_global_chunks(ast, s.get_first_child(ast), &mut headers, &mut units);
            } else {
                units.push(Pass2Unit::GlobalRange { first: s, count: 1 });
            }
            script = s.get_next(ast);
        }
    } else if root.is_script(ast) {
        push_pass2_global_chunks(ast, root.get_first_child(ast), &mut headers, &mut units);
    } else if root.is_block(ast) && root.get_parent(ast).is_some_and(|p| p.is_function(ast)) {
        units.push(Pass2Unit::SingleFnBlock {
            fn_node: root.get_parent(ast).unwrap(),
            fn_body: root,
        });
    } else {
        units.push(Pass2Unit::GlobalRange {
            first: root,
            count: 1,
        });
    }

    if units.is_empty() {
        return Vec::new();
    }

    let threads = if force_parallel_verify {
        parallel_thread_count(units.len(), 1, 8).max(1)
    } else {
        parallel_thread_count_for_chars(units.len(), 2, root_source_chars(ast, root), 500_000, 8)
    };

    let run_unit = |unit: &Pass2Unit| -> Pass2ChunkOutput {
        let mut fn_edits = Vec::new();
        let mut iife_partial = None;
        match *unit {
            Pass2Unit::GlobalRange { first, count } => {
                let mut cur = Some(first);
                let mut rem = count;
                while rem > 0
                    && let Some(node) = cur
                {
                    find_and_analyze_functions(ast, node, &mut fn_edits);
                    cur = node.get_next(ast);
                    rem -= 1;
                }
            }
            Pass2Unit::IifeBodyChunk {
                header_idx,
                first,
                count,
            } => {
                let header = &headers[header_idx];
                if header.candidates.is_empty() {
                    let mut cur = Some(first);
                    let mut rem = count;
                    while rem > 0
                        && let Some(node) = cur
                    {
                        find_and_analyze_functions(ast, node, &mut fn_edits);
                        cur = node.get_next(ast);
                        rem -= 1;
                    }
                } else {
                    let n_cands = header.candidates.len();
                    let mut slots = vec![(None, None); n_cands];
                    let mut shadow_counts = vec![0u32; n_cands];
                    let mut shadow_undo = Vec::new();
                    let mut cur = Some(first);
                    let mut rem = count;
                    while rem > 0
                        && let Some(stmt) = cur
                    {
                        walk_body_for_vars(
                            ast,
                            stmt,
                            Some(header.fn_body),
                            &|name| header.candidates.get(name).copied(),
                            &mut slots,
                            &mut shadow_counts,
                            &mut shadow_undo,
                            &mut fn_edits,
                        );
                        cur = stmt.get_next(ast);
                        rem -= 1;
                    }
                    iife_partial = Some((header_idx, slots));
                }
            }
            Pass2Unit::SingleFnBlock { fn_node, fn_body } => {
                analyze_function_body_only(ast, fn_node, fn_body, &mut fn_edits);
            }
        }
        Pass2ChunkOutput {
            fn_edits,
            iife_partial,
        }
    };

    let mut per_unit: Vec<Option<Pass2ChunkOutput>> = (0..units.len()).map(|_| None).collect();
    if threads < 2 || units.len() < 2 {
        for (idx, unit) in units.iter().enumerate() {
            per_unit[idx] = Some(run_unit(unit));
        }
    } else {
        let batches = run_scoped_indexed("denorm-pass2", threads, &units, |_, unit| {
            let out = run_unit(unit);
            (!out.fn_edits.is_empty() || out.iife_partial.is_some()).then_some(out)
        });
        for batch in batches {
            for (idx, out) in batch {
                per_unit[idx] = Some(out);
            }
        }
    }

    let mut merged_iife: Vec<Option<Vec<SlotDeclAssign>>> = headers
        .iter()
        .map(|h| (!h.candidates.is_empty()).then(|| vec![(None, None); h.candidates.len()]))
        .collect();
    let mut all_edits: Vec<FnVarInlineEdits> = Vec::new();
    for out in per_unit.into_iter().flatten() {
        all_edits.extend(out.fn_edits);
        if let Some((h_idx, partial)) = out.iife_partial
            && let Some(merged) = &mut merged_iife[h_idx]
        {
            for (dst, (d, a)) in merged.iter_mut().zip(partial) {
                if let Some(d) = d {
                    dst.0 = Some(d);
                }
                if dst.1.is_none() {
                    dst.1 = a;
                }
            }
        }
    }
    for (h_idx, merged) in merged_iife.into_iter().enumerate() {
        if let Some(slots) = merged {
            let mut edits = Vec::new();
            for (decl, assign_lhs) in slots {
                if let (Some(decl), Some(lhs)) = (decl, assign_lhs)
                    && lhs
                        .get_parent(ast)
                        .and_then(|p| p.get_parent(ast))
                        .is_some_and(|gp| gp.is_expr_result(ast))
                {
                    edits.push((decl, lhs));
                }
            }
            if !edits.is_empty() {
                all_edits.push(FnVarInlineEdits {
                    fn_node: headers[h_idx].fn_node,
                    fn_body: headers[h_idx].fn_body,
                    edits,
                });
            }
        }
    }
    all_edits
}

fn find_and_analyze_functions(ast: &Ast, n: NodeId, out: &mut Vec<FnVarInlineEdits>) {
    if n.is_function(ast) {
        analyze_function(ast, n, out);
        return;
    }
    let mut child = n.get_first_child(ast);
    while let Some(c) = child {
        find_and_analyze_functions(ast, c, out);
        child = c.get_next(ast);
    }
}

fn analyze_function(ast: &Ast, fn_node: NodeId, out: &mut Vec<FnVarInlineEdits>) {
    let fn_name = fn_node.get_first_child(ast).unwrap();
    let params = fn_name.get_next(ast).unwrap();
    let body = params.get_next(ast).unwrap();
    if params.has_children(ast) {
        find_and_analyze_functions(ast, params, out);
    }
    if !body.is_block(ast) {
        find_and_analyze_functions(ast, body, out);
        return;
    }
    analyze_function_body_only(ast, fn_node, body, out);
}

fn analyze_function_body_only(
    ast: &Ast,
    fn_node: NodeId,
    body: NodeId,
    out: &mut Vec<FnVarInlineEdits>,
) {
    let mut raw_cands: Vec<&JsString> = Vec::new();
    scan_uninit_var_candidates(ast, body, &mut raw_cands);
    if raw_cands.is_empty() {
        let mut child = body.get_first_child(ast);
        while let Some(c) = child {
            find_and_analyze_functions(ast, c, out);
            child = c.get_next(ast);
        }
        return;
    }

    let params = fn_node.get_second_child(ast).unwrap();
    let mut param_names: LookupSet<&JsString> = LookupSet::default();
    collect_fn_param_names(ast, params, &mut param_names);

    let mut candidates: LookupMap<&JsString, u32> = LookupMap::with_capacity(raw_cands.len());
    for name in raw_cands {
        if *name == "arguments" || param_names.contains(name) || candidates.contains_key(name) {
            continue;
        }
        let idx = candidates.len() as u32;
        candidates.insert(name, idx);
    }
    if candidates.is_empty() {
        let mut child = body.get_first_child(ast);
        while let Some(c) = child {
            find_and_analyze_functions(ast, c, out);
            child = c.get_next(ast);
        }
        return;
    }

    let n_cands = candidates.len();
    let mut slots: Vec<(Option<NodeId>, Option<NodeId>)> = vec![(None, None); n_cands];
    let mut shadow_counts: Vec<u32> = vec![0u32; n_cands];
    let mut shadow_undo: Vec<u32> = Vec::new();
    let lookup = |name: &JsString| candidates.get(name).copied();

    let mut child = body.get_first_child(ast);
    while let Some(c) = child {
        walk_body_for_vars(
            ast,
            c,
            Some(body),
            &lookup,
            &mut slots,
            &mut shadow_counts,
            &mut shadow_undo,
            out,
        );
        child = c.get_next(ast);
    }

    let mut edits = Vec::new();
    for (decl, assign_lhs) in slots {
        if let (Some(decl), Some(lhs)) = (decl, assign_lhs)
            && lhs
                .get_parent(ast)
                .and_then(|p| p.get_parent(ast))
                .is_some_and(|gp| gp.is_expr_result(ast))
        {
            edits.push((decl, lhs));
        }
    }
    if !edits.is_empty() {
        out.push(FnVarInlineEdits {
            fn_node,
            fn_body: body,
            edits,
        });
    }
}

fn scan_block_shadows(
    ast: &Ast,
    n: NodeId,
    scope_root: NodeId,
    lookup: &impl Fn(&JsString) -> Option<u32>,
    shadow_counts: &mut [u32],
    shadow_undo: &mut Vec<u32>,
) {
    match n.get_token(ast) {
        Token::LET | Token::CONST => {
            NodeUtil::visit_lhs_nodes_in_node_readonly(ast, n, &mut |lhs| {
                if lhs.is_name(ast)
                    && let Some(idx) = lookup(lhs.get_string_ref(ast))
                {
                    shadow_counts[idx as usize] += 1;
                    shadow_undo.push(idx);
                }
            });
            return;
        }
        Token::FUNCTION => {
            if !NodeUtil::is_function_expression(ast, n)
                && let Some(fn_name) = n.get_first_child(ast)
                && let Some(idx) = lookup(fn_name.get_string_ref(ast))
            {
                shadow_counts[idx as usize] += 1;
                shadow_undo.push(idx);
            }
            return;
        }
        Token::CLASS => {
            if !NodeUtil::is_class_expression(ast, n)
                && let Some(class_name) = n.get_first_child(ast)
                && let Some(idx) = lookup(class_name.get_string_ref(ast))
            {
                shadow_counts[idx as usize] += 1;
                shadow_undo.push(idx);
            }
            return;
        }
        Token::CATCH => {
            NodeUtil::visit_lhs_nodes_in_node_readonly(ast, n, &mut |lhs| {
                if lhs.is_name(ast)
                    && let Some(idx) = lookup(lhs.get_string_ref(ast))
                {
                    shadow_counts[idx as usize] += 1;
                    shadow_undo.push(idx);
                }
            });
            if let Some(block) = n.get_second_child(ast) {
                scan_block_shadows(ast, block, scope_root, lookup, shadow_counts, shadow_undo);
            }
            return;
        }
        Token::EXPORT => {
            if let Some(first) = n.get_first_child(ast) {
                scan_block_shadows(ast, first, scope_root, lookup, shadow_counts, shadow_undo);
            }
            return;
        }
        Token::VAR | Token::IMPORT => return,
        _ => {}
    }
    if n != scope_root && NodeUtil::creates_block_scope(ast, n) {
        return;
    }
    if NodeUtil::is_shallow_statement_tree(ast, Some(n)) {
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            scan_block_shadows(ast, c, scope_root, lookup, shadow_counts, shadow_undo);
            child = c.get_next(ast);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn walk_body_for_vars(
    ast: &Ast,
    n: NodeId,
    parent: Option<NodeId>,
    lookup: &impl Fn(&JsString) -> Option<u32>,
    slots: &mut [(Option<NodeId>, Option<NodeId>)],
    shadow_counts: &mut [u32],
    shadow_undo: &mut Vec<u32>,
    out_edits: &mut Vec<FnVarInlineEdits>,
) {
    match n.get_token(ast) {
        Token::FUNCTION => {
            // Nested function is a distinct hoist scope; analyze it for its own body vars.
            analyze_function(ast, n, out_edits);
            return;
        }
        Token::BLOCK if NodeUtil::is_class_static_block(ast, n) => {
            // Class static block is a distinct hoist scope; only analyze nested functions inside.
            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                find_and_analyze_functions(ast, c, out_edits);
                child = c.get_next(ast);
            }
            return;
        }
        Token::CLASS => {
            let class_name = n.get_first_child(ast).unwrap();
            let extends_clause = class_name.get_next(ast).unwrap();
            let body = extends_clause.get_next(ast).unwrap();
            let is_expr = NodeUtil::is_class_expression(ast, n);
            walk_body_for_vars(
                ast,
                extends_clause,
                Some(n),
                lookup,
                slots,
                shadow_counts,
                shadow_undo,
                out_edits,
            );
            let mark = shadow_undo.len();
            if is_expr
                && !class_name.is_empty(ast)
                && let Some(idx) = lookup(class_name.get_string_ref(ast))
            {
                shadow_counts[idx as usize] += 1;
                shadow_undo.push(idx);
            }
            walk_body_for_vars(
                ast,
                body,
                Some(n),
                lookup,
                slots,
                shadow_counts,
                shadow_undo,
                out_edits,
            );
            while shadow_undo.len() > mark {
                let idx = shadow_undo.pop().unwrap();
                shadow_counts[idx as usize] -= 1;
            }
            return;
        }
        Token::CLASS_MEMBERS => {
            // Match NodeTraversal#handleClassMembers: computed keys first, then member values.
            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                if c.is_computed_prop(ast) || c.is_computed_field_def(ast) {
                    walk_body_for_vars(
                        ast,
                        c.get_first_child(ast).unwrap(),
                        Some(c),
                        lookup,
                        slots,
                        shadow_counts,
                        shadow_undo,
                        out_edits,
                    );
                }
                child = c.get_next(ast);
            }
            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                match c.get_token(ast) {
                    Token::COMPUTED_PROP => {
                        walk_body_for_vars(
                            ast,
                            c.get_last_child(ast).unwrap(),
                            Some(c),
                            lookup,
                            slots,
                            shadow_counts,
                            shadow_undo,
                            out_edits,
                        );
                    }
                    Token::COMPUTED_FIELD_DEF => {
                        if c.has_two_children(ast) {
                            walk_body_for_vars(
                                ast,
                                c.get_last_child(ast).unwrap(),
                                Some(c),
                                lookup,
                                slots,
                                shadow_counts,
                                shadow_undo,
                                out_edits,
                            );
                        }
                    }
                    _ => {
                        walk_body_for_vars(
                            ast,
                            c,
                            Some(n),
                            lookup,
                            slots,
                            shadow_counts,
                            shadow_undo,
                            out_edits,
                        );
                    }
                }
                child = c.get_next(ast);
            }
            return;
        }
        Token::DEFAULT_VALUE | Token::DESTRUCTURING_LHS | Token::ASSIGN
            if EvaluationOrder::evaluates_last_child_first(ast, n) =>
        {
            let first = n.get_first_child(ast).unwrap();
            if let Some(second) = first.get_next(ast) {
                walk_body_for_vars(
                    ast,
                    second,
                    Some(n),
                    lookup,
                    slots,
                    shadow_counts,
                    shadow_undo,
                    out_edits,
                );
            }
            walk_body_for_vars(
                ast,
                first,
                Some(n),
                lookup,
                slots,
                shadow_counts,
                shadow_undo,
                out_edits,
            );
            return;
        }
        Token::NAME => {
            // Post-order: visit any initializer child (e.g. `var y = (x = 1)`) first.
            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                walk_body_for_vars(
                    ast,
                    c,
                    Some(n),
                    lookup,
                    slots,
                    shadow_counts,
                    shadow_undo,
                    out_edits,
                );
                child = c.get_next(ast);
            }
            if let Some(parent) = parent {
                if parent.is_var(ast) && !n.has_children(ast) && NodeUtil::is_statement(ast, parent)
                {
                    if let Some(idx) = lookup(n.get_string_ref(ast))
                        && shadow_counts[idx as usize] == 0
                    {
                        slots[idx as usize].0 = Some(n);
                    }
                } else if parent.is_assign(ast)
                    && parent.get_first_child(ast) == Some(n)
                    && let Some(idx) = lookup(n.get_string_ref(ast))
                    && shadow_counts[idx as usize] == 0
                    && slots[idx as usize].1.is_none()
                {
                    slots[idx as usize].1 = Some(n);
                }
            }
            return;
        }
        Token::BLOCK
        | Token::FOR
        | Token::FOR_IN
        | Token::FOR_OF
        | Token::FOR_AWAIT_OF
        | Token::SWITCH_BODY
            if NodeUtil::creates_block_scope(ast, n) =>
        {
            let mark = shadow_undo.len();
            scan_block_shadows(ast, n, n, lookup, shadow_counts, shadow_undo);
            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                walk_body_for_vars(
                    ast,
                    c,
                    Some(n),
                    lookup,
                    slots,
                    shadow_counts,
                    shadow_undo,
                    out_edits,
                );
                child = c.get_next(ast);
            }
            while shadow_undo.len() > mark {
                let idx = shadow_undo.pop().unwrap();
                shadow_counts[idx as usize] -= 1;
            }
            return;
        }
        _ => {}
    }

    let mut child = n.get_first_child(ast);
    while let Some(c) = child {
        walk_body_for_vars(
            ast,
            c,
            Some(n),
            lookup,
            slots,
            shadow_counts,
            shadow_undo,
            out_edits,
        );
        child = c.get_next(ast);
    }
}

fn apply_pass2_edits(compiler: &mut AbstractCompiler, fn_edits: &[FnVarInlineEdits]) {
    for fn_edit in fn_edits {
        for &(decl_node, lhs) in &fn_edit.edits {
            let assign_node = lhs.get_parent(compiler).unwrap();
            let expr_result = assign_node.get_parent(compiler).unwrap();
            check_state!(expr_result.is_expr_result(compiler));
            let rhs = lhs.get_next(compiler).unwrap();
            let lhs = lhs.detach(compiler);
            let rhs = rhs.detach(compiler);
            let new_var = IR::var_with_value(compiler, lhs, rhs);
            expr_result.replace_with(compiler, new_var);
            let var = decl_node.get_parent(compiler).unwrap();
            check_state!(var.is_var(compiler), "%s", var.to_string(compiler));
            NodeUtil::remove_child(compiler, var, decl_node);
        }
        compiler.report_change_to_change_scope(fn_edit.fn_node);
    }
}
