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
//   src/com/google/javascript/jscomp/CollapseAnonymousFunctions.java,
//   src/com/google/javascript/jscomp/NodeTraversal.java.

//! Port of CollapseAnonymousFunctions.java.
//!
//! Collapses anonymous function expressions into named function declarations, i.e. the
//! following:
//!
//! ```text
//! var f = function() {}
//! ```
//!
//! becomes:
//!
//! ```text
//! function f() {}
//! ```
//!
//! This reduces the generated code size but changes the semantics because f will be defined
//! before its definition is reached. Also, in ES6+, "var f" is visible in the entire function
//! scope, whereas "function f" is block scoped, which may cause issues.
use crate::{
    AbstractCompiler,
    compiler_pass::CompilerPass,
    convert_to_dotted_properties::{
        QuickPassFastMode, collect_postorder_in_parallel, collect_split_postorder_units,
        quick_pass_fast_mode,
    },
    node_traversal::{Callback, NodeTraversal},
    node_util::NodeUtil,
    parallel_parse::{parallel_thread_count_for_chars, root_source_chars},
};
use closure_rhino::{
    check_argument,
    js_string::JsString,
    node::{Ast, NodeId},
    token::Token,
};

pub struct CollapseAnonymousFunctions;

impl CollapseAnonymousFunctions {
    // port: CollapseAnonymousFunctions#CollapseAnonymousFunctions
    pub fn new(compiler: &AbstractCompiler) -> Self {
        check_argument!(compiler.get_life_cycle_stage().is_normalized());
        Self
    }

    #[inline]
    fn is_collapsible(ast: &Ast, n: NodeId) -> bool {
        if !(n.is_var(ast) || n.is_let(ast) || n.is_const(ast)) {
            return false;
        }
        let Some(parent) = n.get_parent(ast) else {
            return false;
        };
        let valid_parent = parent.is_script(ast)
            || (parent.is_block(ast)
                && parent.get_parent(ast).is_some_and(|gp| gp.is_function(ast)));
        if !valid_parent {
            return false;
        }
        let name = n.get_only_child(ast);
        if !name.is_name(ast) {
            return false;
        }
        let Some(value) = name.get_first_child(ast) else {
            return false;
        };
        value.is_function(ast)
            && !value.is_arrow_function(ast)
            && !Self::is_recursive_function(ast, value)
    }

    fn walk_subtree(ast: &Ast, n: NodeId, in_top_level_block: bool, out: &mut Vec<NodeId>) {
        match n.get_token(ast) {
            Token::SCRIPT => {
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    let next = c.get_next(ast);
                    Self::walk_subtree(ast, c, true, out);
                    child = next;
                }
            }
            Token::FUNCTION => {
                let name = n.get_first_child(ast).unwrap();
                let params = name.get_next(ast).unwrap();
                let body = params.get_next(ast).unwrap();
                Self::walk_subtree(ast, name, false, out);
                Self::walk_subtree(ast, params, false, out);
                if body.is_block(ast) {
                    let mut child = body.get_first_child(ast);
                    while let Some(c) = child {
                        let next = c.get_next(ast);
                        Self::walk_subtree(ast, c, true, out);
                        child = next;
                    }
                } else {
                    Self::walk_subtree(ast, body, false, out);
                }
            }
            Token::CLASS_MEMBERS => {
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    let next = c.get_next(ast);
                    if c.is_computed_prop(ast) || c.is_computed_field_def(ast) {
                        Self::walk_subtree(ast, c.get_first_child(ast).unwrap(), false, out);
                    }
                    child = next;
                }
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    let next = c.get_next(ast);
                    match c.get_token(ast) {
                        Token::COMPUTED_PROP => {
                            Self::walk_subtree(ast, c.get_last_child(ast).unwrap(), false, out);
                        }
                        Token::COMPUTED_FIELD_DEF => {
                            if c.has_two_children(ast) {
                                Self::walk_subtree(ast, c.get_last_child(ast).unwrap(), false, out);
                            }
                        }
                        _ => Self::walk_subtree(ast, c, false, out),
                    }
                    child = next;
                }
            }
            Token::VAR | Token::LET | Token::CONST if in_top_level_block => {
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    let next = c.get_next(ast);
                    Self::walk_subtree(ast, c, false, out);
                    child = next;
                }
                let name = n.get_only_child(ast);
                if name.is_name(ast)
                    && let Some(value) = name.get_first_child(ast)
                    && value.is_function(ast)
                    && !value.is_arrow_function(ast)
                    && !Self::is_recursive_function(ast, value)
                {
                    out.push(n);
                }
            }
            _ => {
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    let next = c.get_next(ast);
                    Self::walk_subtree(ast, c, false, out);
                    child = next;
                }
            }
        }
    }

    #[inline]
    fn is_in_top_level_block(ast: &Ast, n: NodeId) -> bool {
        let Some(parent) = n.get_parent(ast) else {
            return false;
        };
        parent.is_script(ast)
            || (parent.is_block(ast)
                && parent.get_parent(ast).is_some_and(|gp| gp.is_function(ast)))
    }

    fn gather_fast(ast: &Ast, root: NodeId) -> Vec<NodeId> {
        let work_chars = root_source_chars(ast, root);
        if work_chars < 500_000 {
            let mut out = Vec::new();
            Self::walk_subtree(ast, root, Self::is_in_top_level_block(ast, root), &mut out);
            return out;
        }
        let units = collect_split_postorder_units(ast, root, true);
        let threads = parallel_thread_count_for_chars(units.len(), 4, work_chars, 250_000, 8);
        collect_postorder_in_parallel("closure-collapse-anon", threads, &units, |item, out| {
            if item.descend {
                Self::walk_subtree(
                    ast,
                    item.node,
                    Self::is_in_top_level_block(ast, item.node),
                    out,
                );
            } else if Self::is_collapsible(ast, item.node) {
                out.push(item.node);
            }
        })
    }

    fn apply_collapse(compiler: &mut AbstractCompiler, n: NodeId) {
        let parent = n.get_parent(compiler).unwrap();
        let in_global_scope = parent.is_script(compiler);
        let change_scope = if in_global_scope {
            parent
        } else {
            parent.get_parent(compiler).unwrap()
        };
        let name = n.get_only_child(compiler);
        let value = name.get_first_child(compiler).unwrap();
        let fn_name = value.get_first_child(compiler).unwrap();
        if fn_name.get_boolean_prop(compiler, NodeId::IS_CONSTANT_NAME)
            && !name.get_boolean_prop(compiler, NodeId::IS_CONSTANT_NAME)
        {
            fn_name.put_boolean_prop(compiler, NodeId::IS_CONSTANT_NAME, false);
        }
        let name_string = name.get_string(compiler);
        fn_name.set_string(compiler, name_string);
        NodeUtil::copy_name_annotations(compiler, name, fn_name);
        value.detach(compiler);
        n.replace_with(compiler, value);

        // Renormalize the code.
        if !in_global_scope && NodeUtil::is_hoisted_function_declaration(compiler, value) {
            let detached = value.detach(compiler);
            parent.add_child_to_front(compiler, detached);
        }

        // report changes to both the change scopes
        compiler.report_change_to_change_scope(value);
        compiler.report_change_to_change_scope(change_scope);
    }

    // port: CollapseAnonymousFunctions#process
    pub fn process(&mut self, compiler: &mut AbstractCompiler, _externs: NodeId, root: NodeId) {
        let mode = quick_pass_fast_mode();
        if mode == QuickPassFastMode::Off {
            NodeTraversal::traverse(compiler, root, self);
            return;
        }
        let candidates = Self::gather_fast(&compiler.ast, root);
        if mode == QuickPassFastMode::Verify {
            struct VerifyCollector(Vec<NodeId>);
            impl Callback for VerifyCollector {
                fn should_traverse(
                    &mut self,
                    _t: &mut NodeTraversal<'_>,
                    _n: NodeId,
                    _parent: Option<NodeId>,
                ) -> bool {
                    true
                }
                fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, _parent: Option<NodeId>) {
                    if CollapseAnonymousFunctions::is_collapsible(t, n) {
                        self.0.push(n);
                    }
                }
            }
            let mut verifier = VerifyCollector(Vec::new());
            NodeTraversal::traverse(compiler, root, &mut verifier);
            assert_eq!(
                candidates, verifier.0,
                "CLOSURE_RS_QUICK_PASSES_FAST=verify: CollapseAnonymousFunctions candidate mismatch"
            );
        }
        for n in candidates {
            Self::apply_collapse(compiler, n);
        }
    }

    // port: CollapseAnonymousFunctions#isRecursiveFunction
    fn is_recursive_function(ast: &Ast, function: NodeId) -> bool {
        let name = function.get_first_child(ast).unwrap();
        if name.get_string_ref(ast).is_empty() {
            return false;
        }
        let args = name.get_next(ast).unwrap();
        let body = args.get_next(ast).unwrap();
        Self::contains_name(ast, body, name.get_string_ref(ast))
    }

    // port: CollapseAnonymousFunctions#containsName
    fn contains_name(ast: &Ast, n: NodeId, name: &JsString) -> bool {
        if n.is_name(ast) && n.get_string_ref(ast) == name {
            return true;
        }

        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            if Self::contains_name(ast, c, name) {
                return true;
            }
            child = c.get_next(ast);
        }
        false
    }
}

impl CompilerPass for CollapseAnonymousFunctions {
    fn process(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, root: NodeId) {
        CollapseAnonymousFunctions::process(self, compiler, externs, root);
    }
}

impl Callback for CollapseAnonymousFunctions {
    // port: NodeTraversal.AbstractPostOrderCallback#shouldTraverse
    fn should_traverse(
        &mut self,
        _t: &mut NodeTraversal<'_>,
        _n: NodeId,
        _parent: Option<NodeId>,
    ) -> bool {
        true
    }

    // port: CollapseAnonymousFunctions#visit
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, parent: Option<NodeId>) {
        if !(n.is_var(t) || n.is_let(t) || n.is_const(t)) {
            return;
        }

        // It is only safe to collapse anonymous functions that appear
        // at top-level blocks.  In other cases the difference between
        // variable and function declarations can lead to problems or
        // expose subtle bugs in browser implementation as function
        // definitions are added to scopes before the start of execution.

        let parent = parent.unwrap();
        let grandparent = parent.get_parent(t);
        if !(parent.is_script(t)
            || (grandparent.is_some_and(|grandparent| grandparent.is_function(t))
                && parent.is_block(t)))
        {
            return;
        }

        // Need to store the next name in case the current name is removed from
        // the linked list.
        let name = n.get_only_child(t);

        // Don't collapse if the lhs is a destructuring pattern.
        if !name.is_name(t) {
            return;
        }

        let value = name.get_first_child(t);
        if let Some(value) = value
            && value.is_function(t)
            && !value.is_arrow_function(t)
            && !Self::is_recursive_function(t, value)
        {
            let fn_name = value.get_first_child(t).unwrap();
            if fn_name.get_boolean_prop(t, NodeId::IS_CONSTANT_NAME)
                && !name.get_boolean_prop(t, NodeId::IS_CONSTANT_NAME)
            {
                // When the LHS name `f` is already a const `const f = function() {};`, then we must
                // preserve its constness during this rewriting to `function f() {}`.
                // When the LHS name `f` is non-const `var f = function() {}` or
                // `let f = function() {}`, we must reset the constness as the function will no
                // longer be an RHS function expression during this rewriting to `function f() {}`
                fn_name.put_boolean_prop(t, NodeId::IS_CONSTANT_NAME, false);
            }
            let name_string = name.get_string(t);
            fn_name.set_string(t, name_string);
            NodeUtil::copy_name_annotations(t, name, fn_name);
            value.detach(t);
            n.replace_with(t, value);

            // Renormalize the code.
            if !t.in_global_scope() && NodeUtil::is_hoisted_function_declaration(t, value) {
                let detached = value.detach(t);
                parent.add_child_to_front(t, detached);
            }

            // report changes to both the change scopes
            t.get_compiler().report_change_to_change_scope(value);
            t.report_code_change();
        }
    }
}
