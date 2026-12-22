/*
 * Copyright 2004 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/GatherRawExports.java,
//   src/com/google/javascript/jscomp/NodeTraversal.java.

//! Port of GatherRawExports.java.
//!
//! Collect known properties on the global windows object to avoid creating global variable names
//! that conflict with these names. This pass runs after property renaming but before variable
//! renaming.
//!
//! This is a best effort pass and does not guarantee that there are no conflicts.
//!
//! This is not required if the global variables are isolated from global scope
//! (isolation_mode=IIFE) or equivalent.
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
use closure_rhino::fast_hash::IndexSet;
use closure_rhino::{
    check_state,
    js_string::JsString,
    node::{Ast, NodeId},
};

pub struct GatherRawExports {
    exported_variables: IndexSet<JsString>,
}

impl GatherRawExports {
    // TODO(johnlenz): "goog$global" should be part of a coding convention.
    // Note: GatherRawExports runs after property renaming and
    // collapse properties, so the two entries here protect goog.global in the
    // two common cases "collapse properties and renaming on" or both off
    // but not the case where only property renaming is on.
    // port: GatherRawExports#GLOBAL_THIS_NAMES
    const GLOBAL_THIS_NAMES: [&'static str; 8] = [
        "window",
        "globalThis",
        "top",
        "self",
        "goog$global",
        "goog.global",
        "$jscomp.global",
        "$jscomp$global",
    ];

    // port: GatherRawExports#GatherRawExports
    pub fn new() -> Self {
        Self {
            exported_variables: IndexSet::<_>::default(),
        }
    }

    // port: GatherRawExports#process
    pub fn process(&mut self, compiler: &mut AbstractCompiler, _externs: NodeId, root: NodeId) {
        check_state!(compiler.get_life_cycle_stage().is_normalized());
        // Rust-only (performance divergence): walk `root` directly in post-order while tracking
        // whether the current node is in the global hoist scope, instead of running `NodeTraversal`
        // and calling `matches_qualified_name` eight times on every property access. Parallelize
        // read-only discovery across scripts and split giant IIFEs when user-code volume is large.
        let mode = quick_pass_fast_mode();
        let ast = &compiler.ast;
        if mode == QuickPassFastMode::Off {
            self.walk_direct(ast, root, true);
            return;
        }
        let work_chars = root_source_chars(ast, root);
        if work_chars < 500_000 {
            self.walk_direct(ast, root, true);
            return;
        }
        let units = collect_split_postorder_units(ast, root, true);
        let threads = parallel_thread_count_for_chars(units.len(), 4, work_chars, 250_000, 8);
        let found =
            collect_postorder_in_parallel("closure-raw-exports", threads, &units, |item, out| {
                if item.descend {
                    Self::walk_direct_into(ast, item.node, item.in_global_hoist, out);
                } else {
                    Self::check_node_direct(ast, item.node, item.in_global_hoist, out);
                }
            });
        if mode == QuickPassFastMode::Verify {
            let mut expected = self.exported_variables.clone();
            let mut serial = Vec::new();
            Self::walk_direct_into(ast, root, true, &mut serial);
            expected.extend(serial);
            self.exported_variables.extend(found);
            assert!(
                self.exported_variables.iter().eq(expected.iter()),
                "CLOSURE_RS_QUICK_PASSES_FAST=verify: GatherRawExports parallel mismatch"
            );
        } else {
            self.exported_variables.extend(found);
        }
    }

    #[inline]
    fn check_node_direct(ast: &Ast, n: NodeId, in_global_hoist: bool, out: &mut Vec<JsString>) {
        use closure_rhino::token::Token;
        match n.get_token(ast) {
            Token::GETPROP | Token::OPTCHAIN_GETPROP => {
                if let Some(target) = n.get_first_child(ast)
                    && Self::is_global_this_object_direct(ast, target, in_global_hoist)
                {
                    out.push(n.get_string(ast));
                }
            }
            Token::GETELEM | Token::OPTCHAIN_GETELEM => {
                if let Some(target) = n.get_first_child(ast)
                    && let Some(key) = target.get_next(ast)
                    && key.is_string_lit(ast)
                    && Self::is_global_this_object_direct(ast, target, in_global_hoist)
                {
                    out.push(key.get_string(ast));
                }
            }
            _ => {}
        }
    }

    /// Whether the child `child` of a node with the token `parent` is the value of a class field:
    /// `NodeTraversal` gives it a hoist scope of its own.
    #[inline]
    fn is_class_field_value(ast: &Ast, parent: closure_rhino::token::Token, child: NodeId) -> bool {
        use closure_rhino::token::Token;
        match parent {
            Token::MEMBER_FIELD_DEF => true,
            // The first child is the name.
            Token::COMPUTED_FIELD_DEF => {
                child.get_parent(ast).unwrap().get_first_child(ast) != Some(child)
            }
            _ => false,
        }
    }

    fn walk_direct_into(ast: &Ast, n: NodeId, in_global_hoist: bool, out: &mut Vec<JsString>) {
        use closure_rhino::token::Token;
        let tok = n.get_token(ast);
        let child_hoist = match tok {
            Token::FUNCTION | Token::MODULE_BODY => false,
            Token::BLOCK if NodeUtil::is_class_static_block(ast, n) => false,
            _ => in_global_hoist,
        };
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            let next = c.get_next(ast);
            let hoist = child_hoist && !Self::is_class_field_value(ast, tok, c);
            Self::walk_direct_into(ast, c, hoist, out);
            child = next;
        }
        Self::check_node_direct(ast, n, in_global_hoist, out);
    }

    fn walk_direct(&mut self, ast: &Ast, n: NodeId, in_global_hoist: bool) {
        use closure_rhino::token::Token;
        let tok = n.get_token(ast);
        let child_hoist = match tok {
            Token::FUNCTION | Token::MODULE_BODY => false,
            Token::BLOCK if NodeUtil::is_class_static_block(ast, n) => false,
            _ => in_global_hoist,
        };
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            let next = c.get_next(ast);
            let hoist = child_hoist && !Self::is_class_field_value(ast, tok, c);
            self.walk_direct(ast, c, hoist);
            child = next;
        }
        match tok {
            Token::GETPROP | Token::OPTCHAIN_GETPROP => {
                if let Some(target) = n.get_first_child(ast)
                    && Self::is_global_this_object_direct(ast, target, in_global_hoist)
                {
                    self.exported_variables.insert(n.get_string(ast));
                }
            }
            Token::GETELEM | Token::OPTCHAIN_GETELEM => {
                if let Some(target) = n.get_first_child(ast)
                    && let Some(key) = target.get_next(ast)
                    && key.is_string_lit(ast)
                    && Self::is_global_this_object_direct(ast, target, in_global_hoist)
                {
                    self.exported_variables.insert(key.get_string(ast));
                }
            }
            _ => {}
        }
    }

    #[inline]
    fn is_global_this_object_direct(
        ast: &closure_rhino::node::Ast,
        n: NodeId,
        in_global_hoist: bool,
    ) -> bool {
        use closure_rhino::token::Token;
        match n.get_token(ast) {
            Token::THIS => in_global_hoist,
            Token::NAME => {
                let s = n.get_string_ref(ast);
                let units = s.as_units();
                match units.first().copied() {
                    Some(0x77 /* w */) => s == "window",
                    Some(0x67 /* g */) => s == "globalThis" || s == "goog$global",
                    Some(0x74 /* t */) => s == "top",
                    Some(0x73 /* s */) => s == "self",
                    Some(0x24 /* $ */) => s == "$jscomp$global",
                    _ => false,
                }
            }
            Token::GETPROP => {
                if n.get_string_ref(ast) != "global" {
                    return false;
                }
                let Some(recv) = n.get_first_child(ast) else {
                    return false;
                };
                if !recv.is_name(ast) {
                    return false;
                }
                let r = recv.get_string_ref(ast);
                r == "goog" || r == "$jscomp"
            }
            _ => false,
        }
    }

    // port: GatherRawExports#isGlobalThisObject
    fn is_global_this_object(t: &mut NodeTraversal<'_>, n: NodeId) -> bool {
        // We should consider using scopes or types to check for references to the "global this".
        if n.is_this(t) {
            return t.in_global_hoist_scope();
        } else if n.is_qualified_name(t) {
            let items = Self::GLOBAL_THIS_NAMES.len();
            for i in 0..items {
                if n.matches_qualified_name(t, Self::GLOBAL_THIS_NAMES[i]) {
                    return true;
                }
            }
        }
        false
    }

    // port: GatherRawExports#getExportedVariableNames
    pub fn get_exported_variable_names(&self) -> &IndexSet<JsString> {
        &self.exported_variables
    }
}

impl Default for GatherRawExports {
    fn default() -> Self {
        Self::new()
    }
}

impl CompilerPass for GatherRawExports {
    fn process(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, root: NodeId) {
        GatherRawExports::process(self, compiler, externs, root);
    }
}

impl Callback for GatherRawExports {
    // port: NodeTraversal.AbstractPostOrderCallback#shouldTraverse
    fn should_traverse(
        &mut self,
        _t: &mut NodeTraversal<'_>,
        _n: NodeId,
        _parent: Option<NodeId>,
    ) -> bool {
        true
    }

    // port: GatherRawExports#visit
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, _parent: Option<NodeId>) {
        if NodeUtil::is_normal_or_opt_chain_get(t, n)
            && Self::is_global_this_object(t, n.get_first_child(t).unwrap())
        {
            if NodeUtil::is_normal_or_opt_chain_get_prop(t, n) {
                self.exported_variables.insert(n.get_string(t));
            } else if NodeUtil::is_normal_or_opt_chain_get(t, n)
                && n.get_second_child(t).unwrap().is_string_lit(t)
            {
                self.exported_variables
                    .insert(n.get_second_child(t).unwrap().get_string(t));
            }
        }
    }
}
