/*
 * Copyright 2004 The Closure Compiler Authors.
 * Copyright 2023 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/NodeTraversal.java,
//   src/com/google/javascript/jscomp/RemovePropertyRenamingCalls.java.

//! Port of RemovePropertyRenamingCalls.java.
//!
//! Replaces all calls to property-renaming functions like JSCompiler_renameProperty with the
//! string literal property name.
//!
//! Intended for use when `RenameProperties` isn't running, since this functionality is also baked
//! into `RenameProperties`.
use crate::{
    AbstractCompiler,
    coding_convention::CodingConvention,
    compiler_pass::CompilerPass,
    node_traversal::{Callback, NodeTraversal},
    node_util::NodeUtil,
    parallel_parse,
};
use closure_rhino::node::{Ast, NodeId};
use closure_rhino::token::Token;
use std::sync::LazyLock;

/// Rust-only (performance divergence): controls the parallel `&Ast` scan in
/// `RemovePropertyRenamingCalls` (`CLOSURE_RS_REMOVE_PROP_RENAME_FAST=off|verify`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum FastMode {
    On,
    Off,
    Verify,
}

static FAST_MODE: LazyLock<FastMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_REMOVE_PROP_RENAME_FAST").as_deref() {
            Ok("off") => FastMode::Off,
            Ok("verify") => FastMode::Verify,
            _ => FastMode::On,
        },
    );

pub struct RemovePropertyRenamingCalls;

impl RemovePropertyRenamingCalls {
    // port: RemovePropertyRenamingCalls#RemovePropertyRenamingCalls
    pub fn new() -> Self {
        Self
    }

    // port: RemovePropertyRenamingCalls#process
    pub fn process(&mut self, compiler: &mut AbstractCompiler, _externs: NodeId, root: NodeId) {
        let mode = *FAST_MODE;
        if mode == FastMode::Off {
            NodeTraversal::traverse(compiler, root, &mut RemoveCompilerPropertyRenamingCallback);
            return;
        }
        if !compiler.has_seen_token(Token::CALL) {
            return;
        }
        // Rust-only (performance divergence): `is_property_rename_function` is pure on `&Ast`,
        // so scan scripts in parallel to collect matching CALL nodes in post-order and apply
        // replacements serially.
        let calls = collect_property_renaming_calls(compiler, root);
        if mode == FastMode::Verify {
            let mut serial_calls = Vec::new();
            collect_in_subtree(
                compiler,
                compiler.get_coding_convention(),
                root,
                &mut serial_calls,
            );
            assert_eq!(
                calls, serial_calls,
                "CLOSURE_RS_REMOVE_PROP_RENAME_FAST=verify: parallel scan mismatch"
            );
        }
        for call in calls {
            RemoveCompilerPropertyRenamingCallback::replace_property_renaming_call(compiler, call);
        }
    }
}

fn collect_property_renaming_calls(compiler: &AbstractCompiler, root: NodeId) -> Vec<NodeId> {
    let ast: &Ast = compiler;
    let cc: &dyn CodingConvention = compiler.get_coding_convention();
    let units = parallel_parse::statement_units(ast, root);
    if units.len() < 4 {
        let mut out = Vec::new();
        collect_in_subtree(ast, cc, root, &mut out);
        return out;
    }
    let threads = parallel_parse::parallel_thread_count_for_chars(
        units.len(),
        4,
        parallel_parse::root_source_chars(ast, root),
        750_000,
        8,
    );
    if threads < 2 {
        let mut out = Vec::new();
        collect_in_subtree(ast, cc, root, &mut out);
        return out;
    }
    let buckets =
        parallel_parse::run_scoped_indexed("remove-prop-rename", threads, &units, |_idx, &unit| {
            let mut local = Vec::new();
            collect_in_subtree(ast, cc, unit, &mut local);
            if local.is_empty() { None } else { Some(local) }
        });
    let mut indexed: Vec<(usize, Vec<NodeId>)> = Vec::new();
    for bucket in buckets {
        indexed.extend(bucket);
    }
    indexed.sort_unstable_by_key(|(idx, _)| *idx);
    let mut out = Vec::new();
    for (_, list) in indexed {
        out.extend(list);
    }
    out
}

fn collect_in_subtree(ast: &Ast, cc: &dyn CodingConvention, root: NodeId, out: &mut Vec<NodeId>) {
    let mut stack = vec![(root, false)];
    while let Some((n, visited)) = stack.pop() {
        if visited {
            let fn_ = n.get_first_child(ast).unwrap();
            if cc.is_property_rename_function(ast, fn_) {
                out.push(n);
            }
            continue;
        }
        let mut child = n.get_first_child(ast);
        if child.is_none() {
            continue;
        }
        if n.is_call(ast) {
            stack.push((n, true));
        }
        let start = stack.len();
        while let Some(c) = child {
            stack.push((c, false));
            child = c.get_next(ast);
        }
        stack[start..].reverse();
    }
}

impl Default for RemovePropertyRenamingCalls {
    fn default() -> Self {
        Self::new()
    }
}

impl CompilerPass for RemovePropertyRenamingCalls {
    fn process(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, root: NodeId) {
        RemovePropertyRenamingCalls::process(self, compiler, externs, root);
    }
}

struct RemoveCompilerPropertyRenamingCallback;

impl RemoveCompilerPropertyRenamingCallback {
    /// Replaces JSCompiler_renameProperty("bar", obj) with "bar"
    // port: RemovePropertyRenamingCalls.RemoveCompilerPropertyRenamingCallback#replacePropertyRenamingCall
    fn replace_property_renaming_call(compiler: &mut AbstractCompiler, call_node: NodeId) {
        let prop_name = NodeUtil::get_argument_for_call_or_new(compiler, call_node, 0);
        if let Some(prop_name) = prop_name {
            let detached = prop_name.detach(compiler);
            call_node.replace_with(compiler, detached);
            compiler.report_change_to_enclosing_scope(prop_name);
        }
    }
}

impl Callback for RemoveCompilerPropertyRenamingCallback {
    // port: NodeTraversal.AbstractPostOrderCallback#shouldTraverse
    fn should_traverse(
        &mut self,
        _t: &mut NodeTraversal<'_>,
        _n: NodeId,
        _parent: Option<NodeId>,
    ) -> bool {
        true
    }

    // port: RemovePropertyRenamingCalls.RemoveCompilerPropertyRenamingCallback#visit
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, _parent: Option<NodeId>) {
        if n.is_call(t) {
            let fn_ = n.get_first_child(t).unwrap();
            let compiler = t.get_compiler();
            if compiler
                .get_coding_convention()
                .is_property_rename_function(compiler, fn_)
            {
                Self::replace_property_renaming_call(compiler, n);
            }
        }
    }
}
