/*
 * Copyright 2004 The Closure Compiler Authors.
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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit ab8910a:
//   src/com/google/javascript/jscomp/ClosureCodeRemoval.java,
//   src/com/google/javascript/jscomp/NodeTraversal.java.

//! Port of `ClosureCodeRemoval.java`.
#![allow(clippy::collapsible_if)] // Keep Java's control flow.

use crate::abstract_compiler::AbstractCompiler;
use crate::coding_convention::AssertionFunctionLookup;
use crate::combined_compiler_pass::CombinedCompilerPass;
use crate::compiler_pass::CompilerPass;
use crate::node_traversal::{Callback, NodeTraversal};
use crate::node_util::NodeUtil;
use crate::parallel_parse;
use closure_rhino::check_state;
use closure_rhino::fast_hash::LookupSet;
use closure_rhino::js_string::JsString;
use closure_rhino::jsdoc_info::Bit;
use closure_rhino::node::{Ast, NodeId, WatchedName};
use closure_rhino::token::Token;

/// Name used to denote an abstract function
// port: ClosureCodeRemoval#ABSTRACT_METHOD_NAME
pub const ABSTRACT_METHOD_NAME: &str = "goog.abstractMethod";

/// `CLOSURE_RS_CLOSURE_CODE_REMOVAL_WALK=off` finds the removable code with a `NodeTraversal`;
/// `=verify` finds it both ways and compares.
static WALK_MODE: std::sync::LazyLock<Option<bool>> = std::sync::LazyLock::new(|| {
    match std::env::var("CLOSURE_RS_CLOSURE_CODE_REMOVAL_WALK").as_deref() {
        Ok("off") => None,
        Ok("verify") => Some(true),
        _ => Some(false),
    }
});

/// Compiler pass that removes Closure-specific code patterns.
///
/// Currently does the following:
///
/// - Instead of setting abstract methods to a function that throws an informative error, this
///   pass allows some binary size reduction by removing these methods altogether for production
///   builds.
/// - Remove calls to assertion functions (like goog.asserts.assert). If the return value of the
///   assertion function is used, then the first argument (the asserted value) will be directly
///   inlined. Otherwise, the entire call will be removed. It is well-known that this is not
///   provably safe, much like the equivalent assert statement in Java.
pub struct ClosureCodeRemoval {
    remove_abstract_methods: bool,
    remove_assertion_calls: bool,

    /// List of names referenced in successive generations of finding referenced nodes.
    abstract_method_assignment_nodes: Vec<RemovableAssignment>,

    /// List of member function definition nodes annotated with @abstract.
    abstract_member_function_nodes: Vec<NodeId>,

    /// List of assertion functions.
    assertion_calls: Vec<NodeId>,
}

/// Utility class to track a node and its parent.
struct RemovableAssignment {
    /// The node
    node: NodeId,

    /// Its parent
    parent: NodeId,

    /// Full chain of ASSIGN ancestors
    assign_ancestors: Vec<NodeId>,

    /// The last ancestor
    last_ancestor: Option<NodeId>,
}

impl RemovableAssignment {
    /// Data structure for information about a removable assignment.
    ///
    /// `name_node` The LHS, `assign_node` The parent ASSIGN node
    // port: ClosureCodeRemoval.RemovableAssignment#RemovableAssignment
    fn new(ast: &Ast, name_node: NodeId, assign_node: NodeId) -> Self {
        let mut assign_ancestors = Vec::new();
        let mut ancestor = assign_node;
        loop {
            ancestor = ancestor.get_parent(ast).unwrap();
            assign_ancestors.push(ancestor);
            if !(ancestor.is_assign(ast)
                && ancestor
                    .get_first_child(ast)
                    .unwrap()
                    .is_qualified_name(ast))
            {
                break;
            }
        }
        let last_ancestor = ancestor.get_parent(ast);
        Self {
            node: name_node,
            parent: assign_node,
            assign_ancestors,
            last_ancestor,
        }
    }

    /// Remove this node.
    // port: ClosureCodeRemoval.RemovableAssignment#remove
    fn remove(&self, compiler: &mut AbstractCompiler) {
        let rhs = self.node.get_next(compiler).unwrap();
        let mut last = self.parent;
        for &ancestor in &self.assign_ancestors {
            if ancestor.is_expr_result(compiler) {
                ancestor.detach(compiler);
                NodeUtil::mark_functions_deleted(compiler, ancestor);
            } else {
                rhs.detach(compiler);
                last.replace_with(compiler, rhs);
            }
            last = ancestor;
        }
        compiler.report_change_to_enclosing_scope(
            self.last_ancestor.expect("ClosureCodeRemoval lastAncestor"),
        );
    }
}

/// Identifies all assignments of the abstract method to a variable and all methods annotated with
/// "@abstract" in their JSDoc.
struct FindAbstractMethods {
    check_goog_abstract: bool,
    check_jsdoc_abstract: bool,
    abstract_method_assignment_nodes: Vec<RemovableAssignment>,
    abstract_member_function_nodes: Vec<NodeId>,
}

impl Callback for FindAbstractMethods {
    // port: NodeTraversal.AbstractPostOrderCallback#shouldTraverse
    fn should_traverse(
        &mut self,
        _t: &mut NodeTraversal<'_>,
        _n: NodeId,
        _parent: Option<NodeId>,
    ) -> bool {
        true
    }

    // port: ClosureCodeRemoval.FindAbstractMethods#visit
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, parent: Option<NodeId>) {
        self.visit_node(t, n, parent);
    }
}

impl FindAbstractMethods {
    // port: ClosureCodeRemoval.FindAbstractMethods#visit
    fn visit_node(&mut self, t: &Ast, n: NodeId, parent: Option<NodeId>) {
        match n.get_token(t) {
            Token::ASSIGN => {
                // Rust-only (performance divergence): check `check_goog_abstract` + RHS property
                // name before `is_qualified_name`, and borrow JSDoc via `get_jsdoc_info_ref`
                // instead of cloning `Arc<JSDocInfo>` twice per assignment.
                let value_node = n.get_last_child(t).unwrap();
                if self.check_goog_abstract
                    && value_node.is_get_prop(t)
                    && value_node.get_string_ref(t) == "abstractMethod"
                    && n.get_first_child(t).unwrap().is_qualified_name(t)
                    && value_node.matches_qualified_name(t, ABSTRACT_METHOD_NAME)
                {
                    // Foo.prototype.bar = goog.abstractMethod
                    self.abstract_method_assignment_nodes
                        .push(RemovableAssignment::new(
                            t,
                            n.get_first_child(t).unwrap(),
                            n,
                        ));
                } else if self.check_jsdoc_abstract
                    && let Some(jsdoc) = n.get_jsdoc_info_ref(t)
                    && jsdoc.is_abstract()
                    && NodeUtil::is_empty_function_expression(t, value_node)
                    && !jsdoc.is_constructor()
                {
                    // @abstract
                    self.abstract_method_assignment_nodes
                        .push(RemovableAssignment::new(
                            t,
                            n.get_first_child(t).unwrap(),
                            n,
                        ));
                }
            }
            Token::MEMBER_FUNCTION_DEF
                if self.check_jsdoc_abstract
                    && parent.unwrap().is_class_members(t)
                    && n.get_jsdoc_info_ref(t).is_some_and(|j| j.is_abstract()) =>
            {
                self.abstract_member_function_nodes.push(n);
            }
            _ => {}
        }
    }
}

/// Identifies all assertion calls.
struct FindAssertionCalls {
    assertion_names: AssertionFunctionLookup,
    assertion_calls: Vec<NodeId>,
}

impl FindAssertionCalls {
    // port: ClosureCodeRemoval.FindAssertionCalls#FindAssertionCalls
    fn new(compiler: &AbstractCompiler) -> Self {
        Self {
            assertion_names: AssertionFunctionLookup::of(
                compiler.get_coding_convention().get_assertion_functions(),
            ),
            assertion_calls: Vec::new(),
        }
    }
}

impl Callback for FindAssertionCalls {
    // port: NodeTraversal.AbstractPostOrderCallback#shouldTraverse
    fn should_traverse(
        &mut self,
        _t: &mut NodeTraversal<'_>,
        _n: NodeId,
        _parent: Option<NodeId>,
    ) -> bool {
        true
    }

    // port: ClosureCodeRemoval.FindAssertionCalls#visit
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, _parent: Option<NodeId>) {
        self.visit_node(t.get_compiler(), n);
    }
}

impl FindAssertionCalls {
    // port: ClosureCodeRemoval.FindAssertionCalls#visit
    fn visit_node(&mut self, compiler: &AbstractCompiler, n: NodeId) {
        if !n.is_call(compiler) {
            return;
        }

        let callee = n.get_first_child(compiler).unwrap();

        let (registry, ast) = (compiler.type_registry_if_present(), &compiler.ast);
        if self
            .assertion_names
            .lookup_by_callee_with_optional_registry(ast, registry, callee)
            .is_some() // type-based
            || (callee.has_color(ast)
                && callee.get_color_ref(ast).is_some_and(|c| c.is_closure_assert()))
        {
            // color-based
            self.assertion_calls.push(n);
        }
    }
}

impl ClosureCodeRemoval {
    /// Creates a Closure code remover.
    ///
    /// `remove_abstract_methods` Remove declarations of abstract methods.
    /// `remove_assertion_calls` Remove calls to goog.assert functions.
    // port: ClosureCodeRemoval#ClosureCodeRemoval
    pub fn new(
        _compiler: &AbstractCompiler,
        remove_abstract_methods: bool,
        remove_assertion_calls: bool,
    ) -> Self {
        Self {
            remove_abstract_methods,
            remove_assertion_calls,
            abstract_method_assignment_nodes: Vec::new(),
            abstract_member_function_nodes: Vec::new(),
            assertion_calls: Vec::new(),
        }
    }
}

impl CompilerPass for ClosureCodeRemoval {
    // port: ClosureCodeRemoval#process
    fn process(&mut self, compiler: &mut AbstractCompiler, _externs: NodeId, root: NodeId) {
        check_state!(compiler.get_life_cycle_stage().is_normalized());
        // Rust-only (performance divergence): split the `FindAbstractMethods` and
        // `FindAssertionCalls` arena gates independently so e.g. `@abstract` alone never forces
        // `FindAssertionCalls` to run on every CALL when no assertion function can match.
        let precompiled = compiler.get_options().get_merged_precompiled_libraries();
        let goog = compiler.has_seen_name(WatchedName::Goog)
            || compiler.has_seen_name(WatchedName::GoogColonPrefix)
            || compiler.has_seen_jsdoc_bit(Bit::PROVIDE_GOOG);
        let check_goog_abstract = precompiled || compiler.has_seen_name(WatchedName::Goog);
        let check_jsdoc_abstract = precompiled || compiler.has_seen_jsdoc_bit(Bit::ABSTRACT);
        let run_abstract =
            self.remove_abstract_methods && (check_goog_abstract || check_jsdoc_abstract);
        let has_custom_assert_name = compiler
            .get_coding_convention()
            .get_assertion_functions()
            .iter()
            .any(|s| {
                s.get_function_name()
                    .is_some_and(|name| !name.starts_with("goog."))
            });
        let check_assert_names = self.remove_assertion_calls && (goog || has_custom_assert_name);
        let check_assert_types = self.remove_assertion_calls
            && compiler.type_registry_if_present().is_some()
            && compiler.ast.has_types()
            && (precompiled || compiler.has_seen_jsdoc_closure_primitive());
        // Note: a deserialized TypedAST (e.g. multistage compilation) can carry `Color`s with
        // `is_closure_assert()` without preserving `@closurePrimitive` JSDoc in the arena, so
        // gate the O(1) color check on `ast.has_types()` (which is true whenever any Color exists).
        let check_assert_colors = self.remove_assertion_calls
            && compiler.ast.has_types()
            && (compiler.has_optimization_colors()
                || compiler.type_registry_if_present().is_none());
        let run_asserts = check_assert_names || check_assert_types || check_assert_colors;

        let mut find_abstract_methods = FindAbstractMethods {
            check_goog_abstract,
            check_jsdoc_abstract,
            abstract_method_assignment_nodes: std::mem::take(
                &mut self.abstract_method_assignment_nodes,
            ),
            abstract_member_function_nodes: std::mem::take(
                &mut self.abstract_member_function_nodes,
            ),
        };
        let mut find_assertion_calls = self.remove_assertion_calls.then(|| FindAssertionCalls {
            assertion_calls: std::mem::take(&mut self.assertion_calls),
            ..FindAssertionCalls::new(compiler)
        });
        let verify = *WALK_MODE == Some(true);
        let (mut traversed_abstract, mut traversed_asserts) = (None, None);
        if verify {
            let mut abstract_methods = FindAbstractMethods {
                check_goog_abstract: true,
                check_jsdoc_abstract: true,
                abstract_method_assignment_nodes: Vec::new(),
                abstract_member_function_nodes: Vec::new(),
            };
            let mut assertion_calls = self
                .remove_assertion_calls
                .then(|| FindAssertionCalls::new(compiler));
            let mut passes: Vec<&mut dyn Callback> = Vec::new();
            if self.remove_abstract_methods {
                passes.push(&mut abstract_methods);
            }
            if let Some(pass) = assertion_calls.as_mut() {
                passes.push(pass);
            }
            CombinedCompilerPass::traverse(compiler, root, passes);
            traversed_abstract = Some(abstract_methods);
            traversed_asserts = Some(assertion_calls.map(|pass| pass.assertion_calls));
        }
        if WALK_MODE.is_some() {
            // Rust-only (performance divergence): both finders only read the tree and report
            // nothing. When only `&Ast` is needed (no type registry for assertion calls, or
            // assertion calls gated off), fan out statement units across worker threads in
            // parallel and merge results in exact post-order.
            if run_abstract || run_asserts {
                let can_parallel = !check_assert_types;
                let units = if can_parallel {
                    parallel_parse::statement_units(&compiler.ast, root)
                } else {
                    Vec::new()
                };
                let threads = if can_parallel {
                    parallel_parse::parallel_thread_count_for_chars(
                        units.len(),
                        4,
                        parallel_parse::root_source_chars(&compiler.ast, root),
                        750_000,
                        8,
                    )
                } else {
                    1
                };
                if can_parallel && threads >= 2 {
                    let ast: &Ast = &compiler.ast;
                    let assertion_lookup = check_assert_names
                        .then(|| find_assertion_calls.as_ref().map(|p| &p.assertion_names))
                        .flatten();
                    // Rust-only (performance divergence): pre-collect terminal names of all
                    // coding-convention assertion functions (e.g. `assert`, `assertNumber`) so
                    // 99.99% of `CALL`s are rejected via a zero-alloc `&JsString` lookup instead
                    // of allocating `callee.get_qualified_name(ast)` on every call.
                    let assert_last_names: LookupSet<JsString> = if check_assert_names {
                        compiler
                            .get_coding_convention()
                            .get_assertion_functions()
                            .iter()
                            .filter_map(|s| s.get_function_name())
                            .map(|name| {
                                let dot = name.last_index_of_char(u16::from(b'.'));
                                if dot >= 0 {
                                    name.substring((dot + 1) as usize, name.length())
                                } else {
                                    name.clone()
                                }
                            })
                            .collect()
                    } else {
                        LookupSet::default()
                    };
                    let check_assert_names_active =
                        assertion_lookup.is_some() && !assert_last_names.is_empty();
                    let buckets = parallel_parse::run_scoped_indexed(
                        "closure-code-removal",
                        threads,
                        &units,
                        |_idx, &unit| {
                            let mut local_abs = FindAbstractMethods {
                                check_goog_abstract,
                                check_jsdoc_abstract,
                                abstract_method_assignment_nodes: Vec::new(),
                                abstract_member_function_nodes: Vec::new(),
                            };
                            let mut local_asserts: Vec<NodeId> = Vec::new();
                            walk_closure_code_removal_unit(
                                ast,
                                unit,
                                unit.get_parent(ast),
                                run_abstract,
                                run_asserts,
                                check_assert_names_active,
                                check_assert_colors,
                                assertion_lookup,
                                &assert_last_names,
                                &mut local_abs,
                                &mut local_asserts,
                            );
                            if local_abs.abstract_method_assignment_nodes.is_empty()
                                && local_abs.abstract_member_function_nodes.is_empty()
                                && local_asserts.is_empty()
                            {
                                None
                            } else {
                                Some((
                                    local_abs.abstract_method_assignment_nodes,
                                    local_abs.abstract_member_function_nodes,
                                    local_asserts,
                                ))
                            }
                        },
                    );
                    let mut indexed = Vec::new();
                    for bucket in buckets {
                        indexed.extend(bucket);
                    }
                    indexed.sort_unstable_by_key(|(idx, _)| *idx);
                    for (_, (assigns, members, asserts)) in indexed {
                        find_abstract_methods
                            .abstract_method_assignment_nodes
                            .extend(assigns);
                        find_abstract_methods
                            .abstract_member_function_nodes
                            .extend(members);
                        if let Some(pass) = find_assertion_calls.as_mut() {
                            pass.assertion_calls.extend(asserts);
                        }
                    }
                } else {
                    let ast: &AbstractCompiler = compiler;
                    let mut pending = vec![(root, None, false)];
                    while let Some((n, parent, children_done)) = pending.pop() {
                        if children_done {
                            if run_abstract {
                                find_abstract_methods.visit_node(ast, n, parent);
                            }
                            if run_asserts && let Some(pass) = find_assertion_calls.as_mut() {
                                pass.visit_node(ast, n);
                            }
                            continue;
                        }
                        let mut child = n.get_first_child(ast);
                        if child.is_none() {
                            continue;
                        }
                        let tok = n.get_token(ast);
                        if (run_abstract
                            && matches!(tok, Token::ASSIGN | Token::MEMBER_FUNCTION_DEF))
                            || (run_asserts && tok == Token::CALL)
                        {
                            pending.push((n, parent, true));
                        }
                        let first = pending.len();
                        while let Some(c) = child {
                            pending.push((c, Some(n), false));
                            child = c.get_next(ast);
                        }
                        pending[first..].reverse();
                    }
                }
            }
        } else {
            let mut passes: Vec<&mut dyn Callback> = Vec::new();
            if self.remove_abstract_methods {
                passes.push(&mut find_abstract_methods);
            }
            if let Some(pass) = find_assertion_calls.as_mut() {
                passes.push(pass);
            }
            CombinedCompilerPass::traverse(compiler, root, passes);
        }
        if let (Some(abstract_methods), Some(asserts)) = (traversed_abstract, traversed_asserts) {
            let nodes =
                |list: &[RemovableAssignment]| list.iter().map(|a| a.node).collect::<Vec<_>>();
            assert!(
                nodes(&abstract_methods.abstract_method_assignment_nodes)
                    == nodes(&find_abstract_methods.abstract_method_assignment_nodes)
                    && abstract_methods.abstract_member_function_nodes
                        == find_abstract_methods.abstract_member_function_nodes
                    && asserts
                        == find_assertion_calls
                            .as_ref()
                            .map(|p| p.assertion_calls.clone()),
                "ClosureCodeRemoval: the walk found other nodes than the traversal \
                 (run_abstract={run_abstract}, run_asserts={run_asserts}, \
                  prim={}, reg={}, abs={:?} vs {:?}, mem={:?} vs {:?}, asserts={:?} vs {:?})",
                compiler.has_seen_jsdoc_closure_primitive(),
                compiler.type_registry_if_present().is_some(),
                nodes(&abstract_methods.abstract_method_assignment_nodes),
                nodes(&find_abstract_methods.abstract_method_assignment_nodes),
                abstract_methods.abstract_member_function_nodes,
                find_abstract_methods.abstract_member_function_nodes,
                asserts,
                find_assertion_calls.as_ref().map(|p| &p.assertion_calls),
            );
        }
        self.abstract_method_assignment_nodes =
            find_abstract_methods.abstract_method_assignment_nodes;
        self.abstract_member_function_nodes = find_abstract_methods.abstract_member_function_nodes;
        if let Some(pass) = find_assertion_calls {
            self.assertion_calls = pass.assertion_calls;
        }

        for assignment in &self.abstract_method_assignment_nodes {
            assignment.remove(compiler);
        }

        for &member_function in &self.abstract_member_function_nodes {
            let first = member_function.get_first_child(compiler).unwrap();
            compiler.report_function_deleted(first);
            let parent = member_function.get_parent(compiler).unwrap();
            member_function.detach(compiler);
            compiler.report_change_to_enclosing_scope(parent);
        }

        for &call in &self.assertion_calls {
            // If the assertion is an expression, just strip the whole thing.
            compiler.report_change_to_enclosing_scope(call);
            let parent = call.get_parent(compiler).unwrap();
            if parent.is_expr_result(compiler) {
                parent.detach(compiler);
                NodeUtil::mark_functions_deleted(compiler, parent);
            } else {
                // Otherwise, replace the assertion with its first argument,
                // which is the return value of the assertion.
                let first_arg = call.get_second_child(compiler);
                match first_arg {
                    None => {
                        let undefined = NodeUtil::new_undefined_node(compiler, Some(call));
                        call.replace_with(compiler, undefined);
                    }
                    Some(first_arg) => {
                        let replacement = first_arg.detach(compiler);
                        replacement.copy_type_from(compiler, call);
                        call.replace_with(compiler, replacement);
                    }
                }
                NodeUtil::mark_functions_deleted(compiler, call);
            }
        }
    }
}

/// Rust-only (performance divergence): zero-allocation recursive post-order walk over one
/// statement unit for `ClosureCodeRemoval`, mirroring `NodeTraversal` (including `CLASS` and
/// `CLASS_MEMBERS` child order).
#[allow(clippy::too_many_arguments)]
fn walk_closure_code_removal_unit(
    ast: &Ast,
    n: NodeId,
    parent: Option<NodeId>,
    run_abstract: bool,
    run_asserts: bool,
    check_assert_names: bool,
    check_assert_colors: bool,
    assertion_lookup: Option<&AssertionFunctionLookup>,
    assert_last_names: &LookupSet<JsString>,
    local_abs: &mut FindAbstractMethods,
    local_asserts: &mut Vec<NodeId>,
) {
    let tok = n.get_token(ast);
    match tok {
        Token::CLASS => {
            let class_name = n.get_first_child(ast).unwrap();
            let extends_clause = class_name.get_next(ast).unwrap();
            let body = extends_clause.get_next(ast).unwrap();
            walk_closure_code_removal_unit(
                ast,
                extends_clause,
                Some(n),
                run_abstract,
                run_asserts,
                check_assert_names,
                check_assert_colors,
                assertion_lookup,
                assert_last_names,
                local_abs,
                local_asserts,
            );
            walk_closure_code_removal_unit(
                ast,
                class_name,
                Some(n),
                run_abstract,
                run_asserts,
                check_assert_names,
                check_assert_colors,
                assertion_lookup,
                assert_last_names,
                local_abs,
                local_asserts,
            );
            walk_closure_code_removal_unit(
                ast,
                body,
                Some(n),
                run_abstract,
                run_asserts,
                check_assert_names,
                check_assert_colors,
                assertion_lookup,
                assert_last_names,
                local_abs,
                local_asserts,
            );
            return;
        }
        Token::CLASS_MEMBERS => {
            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                let c_tok = c.get_token(ast);
                if matches!(c_tok, Token::COMPUTED_PROP | Token::COMPUTED_FIELD_DEF) {
                    walk_closure_code_removal_unit(
                        ast,
                        c.get_first_child(ast).unwrap(),
                        Some(c),
                        run_abstract,
                        run_asserts,
                        check_assert_names,
                        check_assert_colors,
                        assertion_lookup,
                        assert_last_names,
                        local_abs,
                        local_asserts,
                    );
                }
                child = c.get_next(ast);
            }
            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                let c_tok = c.get_token(ast);
                if matches!(c_tok, Token::COMPUTED_PROP | Token::COMPUTED_FIELD_DEF) {
                    if c_tok == Token::COMPUTED_PROP || c.has_two_children(ast) {
                        walk_closure_code_removal_unit(
                            ast,
                            c.get_last_child(ast).unwrap(),
                            Some(c),
                            run_abstract,
                            run_asserts,
                            check_assert_names,
                            check_assert_colors,
                            assertion_lookup,
                            assert_last_names,
                            local_abs,
                            local_asserts,
                        );
                    }
                } else {
                    walk_closure_code_removal_unit(
                        ast,
                        c,
                        Some(n),
                        run_abstract,
                        run_asserts,
                        check_assert_names,
                        check_assert_colors,
                        assertion_lookup,
                        assert_last_names,
                        local_abs,
                        local_asserts,
                    );
                }
                child = c.get_next(ast);
            }
            return;
        }
        _ => {
            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                walk_closure_code_removal_unit(
                    ast,
                    c,
                    Some(n),
                    run_abstract,
                    run_asserts,
                    check_assert_names,
                    check_assert_colors,
                    assertion_lookup,
                    assert_last_names,
                    local_abs,
                    local_asserts,
                );
                child = c.get_next(ast);
            }
        }
    }

    if run_abstract && matches!(tok, Token::ASSIGN | Token::MEMBER_FUNCTION_DEF) {
        local_abs.visit_node(ast, n, parent);
    }
    if run_asserts && tok == Token::CALL {
        let callee = n.get_first_child(ast).unwrap();
        let matched_name = check_assert_names
            && matches!(callee.get_token(ast), Token::NAME | Token::GETPROP)
            && assert_last_names.contains(callee.get_string_ref(ast))
            && assertion_lookup.is_some_and(|lookup| {
                lookup
                    .lookup_by_callee_with_optional_registry(ast, None, callee)
                    .is_some()
            });
        let matched_color = check_assert_colors
            && callee
                .get_color_ref(ast)
                .is_some_and(|c| c.is_closure_assert());
        if matched_name || matched_color {
            local_asserts.push(n);
        }
    }
}
