/*
 * Copyright 2016 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/DeadPropertyAssignmentElimination.java.

//! Port of `DeadPropertyAssignmentElimination.java`.
//!
//! An optimization pass that finds and removes dead property assignments within functions and
//! classes.
//!
//! This pass does not currently use the control-flow graph. It makes the following assumptions:
//!
//! - Functions with inner functions or non-static class field initializers are not processed.
//! - All properties are read whenever entering a block node. Dead assignments within a block are
//!   processed.
//! - Conditionally executed expressions (see `EvaluationOrder::is_conditional_child`) and
//!   optional chains are not processed (it's assumed they read everything)
//! - Switch blocks are not processed (it's assumed they read everything)
//! - Any reference to a property getter/setter is treated like a call that escapes all props.
//! - If there's an Object.definePropert{y,ies} call where the object or property name is aliased
//!   then the optimization does not run at all.
//! - Properties names defined in externs will not be pruned.
use crate::{
    AbstractCompiler,
    accessor_summary::PropertyAccessKind,
    change_tracker::ChangeTracker,
    compiler_pass::CompilerPass,
    evaluation_order::EvaluationOrder,
    function_vars::{callee_iife_function, lpt_char_runs, splittable_iife_body, unwrap_iife_call},
    node_util::NodeUtil,
    parallel_parse::ParallelAnalysisMode,
};
use closure_rhino::fast_hash::{IndexMap, IndexSet, LookupMap, LookupSet};
use closure_rhino::{
    check_argument, check_not_null, check_state,
    js_string::JsString,
    node::{Ast, NodeId, TokenSet},
    token::Token,
};
use std::collections::VecDeque;
use std::sync::LazyLock;

/// `CLOSURE_RS_DPAE_FAST=off` disables the incremental changed-scope lookup, Run 1 parallel
/// leaf discovery/analysis, and zero-alloc `FindCandidateAssignmentTraversal` fast paths;
/// `=verify` runs both paths and panics if the ordered list of removable writes differs.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DpaeFastMode {
    Off,
    On,
    Verify,
}

static DPAE_FAST_MODE: LazyLock<DpaeFastMode> =
    LazyLock::new(|| match std::env::var("CLOSURE_RS_DPAE_FAST").as_deref() {
        Ok("off") => DpaeFastMode::Off,
        Ok("verify") => DpaeFastMode::Verify,
        _ => DpaeFastMode::On,
    });

static THIS_STR: LazyLock<JsString> = LazyLock::new(|| JsString::from("this"));
static SUPER_STR: LazyLock<JsString> = LazyLock::new(|| JsString::from("super"));

const DPAE_TIMELINE: &str = "DeadPropertyAssignmentElimination.changed";
const IIFE_SPLIT_MIN_CHARS: usize = 16_000;
const IIFE_SPLIT_MAX_DEPTH: u8 = 4;

pub struct DeadPropertyAssignmentElimination;

impl Default for DeadPropertyAssignmentElimination {
    fn default() -> Self {
        Self::new()
    }
}

impl DeadPropertyAssignmentElimination {
    // port: DeadPropertyAssignmentElimination#DeadPropertyAssignmentElimination
    pub fn new() -> Self {
        Self
    }
}

impl CompilerPass for DeadPropertyAssignmentElimination {
    // port: DeadPropertyAssignmentElimination#process
    fn process(&mut self, compiler: &mut AbstractCompiler, _externs: NodeId, _root: NodeId) {
        check_state!(compiler.get_life_cycle_stage().is_normalized());
        let extern_props = check_not_null!(
            compiler.get_extern_property_set_js().cloned(),
            "GatherExternProperties must run before DeadPropertyAssignmentElimination"
        );
        check_not_null!(
            compiler.get_accessor_summary(),
            "GatherGettersAndSetters must run before DeadPropertyAssignmentElimination"
        );

        let js_root = compiler.get_js_root().unwrap();
        let fast_mode = *DPAE_FAST_MODE;
        let all_writes = if fast_mode == DpaeFastMode::Off {
            self.collect_and_analyze_legacy(compiler, js_root, &extern_props)
        } else {
            let fast_writes = self.collect_and_analyze_fast(compiler, js_root, &extern_props);
            if fast_mode == DpaeFastMode::Verify {
                let ref_writes = self.collect_and_analyze_legacy(compiler, js_root, &extern_props);
                assert_eq!(
                    fast_writes, ref_writes,
                    "CLOSURE_RS_DPAE_FAST=verify: fast removable writes differ from legacy path"
                );
            }
            fast_writes
        };

        let mut mutated = false;
        for lhs in all_writes {
            mutated = true;
            let rhs = lhs.get_next(compiler).unwrap();
            let assign_node = lhs.get_parent(compiler).unwrap();
            if assign_node.is_assign(compiler) {
                // replace "a.b.c = <expr>" with "<expr>"
                rhs.detach(compiler);
                assign_node.replace_with(compiler, rhs);
                compiler.report_change_to_enclosing_scope(rhs);
            } else {
                check_state!(NodeUtil::is_assignment_op(compiler, assign_node));
                // replace "a.b.c += <expr>" with "a.b.c + expr"
                let op_type = NodeUtil::get_op_from_assignment_op(compiler, assign_node);
                assign_node.set_token(compiler, op_type);
                compiler.report_change_to_enclosing_scope(assign_node);
            }
        }

        if fast_mode != DpaeFastMode::Off && mutated {
            // Advance our timeline marker past mutations we just reported so the next run in the
            // same optimization loop only sees scopes modified by subsequent passes.
            let _ = compiler
                .get_change_tracker()
                .get_changed_scope_nodes_for_pass(DPAE_TIMELINE);
        }
    }
}

impl DeadPropertyAssignmentElimination {
    /// Rust-only (performance divergence): fast candidate discovery and analysis:
    /// - On Runs 2+ in an optimization loop (`scope_change_cutoff` is `Some`), queries the
    ///   `ChangeTracker` timeline instead of walking the entire AST; sorts only the tiny subset of
    ///   functions with removable writes into exact AST pre-order.
    /// - On Run 1 (`scope_change_cutoff` is `None`), performs a single-pass bottom-up leaf scan +
    ///   immediate analysis, parallelized across split statement/IIFE units when user-code volume
    ///   justifies worker threads (leaving small jobs strictly serial).
    fn collect_and_analyze_fast(
        &self,
        compiler: &mut AbstractCompiler,
        js_root: NodeId,
        extern_props: &IndexSet<JsString>,
    ) -> Vec<NodeId> {
        let cutoff = compiler.scope_change_cutoff();
        let timeline_changed = compiler
            .get_change_tracker()
            .get_changed_scope_nodes_for_pass(DPAE_TIMELINE);

        let ast = &compiler.ast;
        let accessors = compiler.get_accessor_summary().unwrap().get_accessors();

        if let (Some(cutoff), Some(changed_scopes)) = (cutoff, timeline_changed) {
            let mut bodies: Vec<NodeId> = Vec::new();
            for n in changed_scopes {
                if n.is_function(ast) && n.get_change_time(ast) > cutoff {
                    let body = NodeUtil::get_function_body(ast, n);
                    if body.has_children(ast) && is_descendant_of(ast, n, js_root) {
                        bodies.push(body);
                    }
                }
            }
            if bodies.is_empty() {
                return Vec::new();
            }
            let body_chars: usize = bodies
                .iter()
                .map(|&b| b.get_length(ast).max(0) as usize)
                .sum();
            let threads = if *crate::parallel_parse::PARALLEL_ANALYSIS != ParallelAnalysisMode::Off
            {
                crate::parallel_parse::parallel_thread_count_for_long_pass(
                    bodies.len(),
                    64,
                    body_chars,
                )
            } else {
                1
            };
            let mut body_writes: Vec<(NodeId, Vec<NodeId>)> = Vec::new();
            if threads < 2 {
                let mut traversal = FindCandidateAssignmentTraversal::new(extern_props, accessors);
                for body in bodies {
                    if let Some(writes) = analyze_function_body_fast(ast, body, &mut traversal) {
                        body_writes.push((body, writes));
                    }
                }
            } else {
                let batches = crate::parallel_parse::run_scoped_indexed(
                    "closure-dpae",
                    threads,
                    &bodies,
                    |_idx, &body| {
                        let mut traversal =
                            FindCandidateAssignmentTraversal::new(extern_props, accessors);
                        analyze_function_body_fast(ast, body, &mut traversal)
                            .map(|writes| (body, writes))
                    },
                );
                for batch in batches {
                    for (_, pair) in batch {
                        body_writes.push(pair);
                    }
                }
            }
            if body_writes.len() > 1 {
                body_writes.sort_by(|(a, _), (b, _)| cmp_ast_preorder(ast, js_root, *a, *b));
            }
            let mut all_writes = Vec::new();
            for (_, writes) in body_writes {
                all_writes.extend(writes);
            }
            return all_writes;
        }

        let root_chars = crate::parallel_parse::root_source_chars(ast, js_root);
        let can_parallel = *crate::parallel_parse::PARALLEL_ANALYSIS != ParallelAnalysisMode::Off
            && crate::parallel_parse::parallel_thread_count_for_long_pass(
                usize::MAX,
                2,
                root_chars,
            ) > 1;
        if can_parallel {
            let raw_units = crate::parallel_parse::statement_units(ast, js_root);
            let mut units = Vec::with_capacity(raw_units.len());
            for stmt in raw_units {
                push_split_units(ast, stmt, 0, &mut units);
            }
            let threads = crate::parallel_parse::parallel_thread_count_for_long_pass(
                units.len(),
                2,
                root_chars,
            );
            if threads > 1 {
                let max_items = units.len().div_ceil((threads * 8).max(1)).clamp(1, 256);
                let max_chars = (root_chars / (threads * 8).max(1)).clamp(64_000, 250_000);
                let runs = lpt_char_runs(units.len(), max_items, max_chars, |i| {
                    units[i].get_length(ast).max(0) as usize
                });
                let mut run_outs: Vec<Option<Vec<NodeId>>> =
                    (0..runs.len()).map(|_| None).collect();
                for batch in crate::parallel_parse::run_scoped_indexed(
                    "closure-dpae",
                    threads,
                    &runs,
                    |_, &(run_idx, start, end)| {
                        let mut traversal =
                            FindCandidateAssignmentTraversal::new(extern_props, accessors);
                        let mut out = Vec::new();
                        for &unit in &units[start..end] {
                            walk_and_analyze_leaf_bodies(
                                ast,
                                cutoff,
                                unit,
                                &mut traversal,
                                &mut out,
                            );
                        }
                        Some((run_idx, out))
                    },
                ) {
                    for (_, (run_idx, out)) in batch {
                        run_outs[run_idx] = Some(out);
                    }
                }
                let mut all_writes = Vec::new();
                for out in run_outs.into_iter().flatten() {
                    all_writes.extend(out);
                }
                return all_writes;
            }
        }

        let mut traversal = FindCandidateAssignmentTraversal::new(extern_props, accessors);
        let mut all_writes = Vec::new();
        walk_and_analyze_leaf_bodies(ast, cutoff, js_root, &mut traversal, &mut all_writes);
        all_writes
    }

    /// Reference path (`CLOSURE_RS_DPAE_FAST=off` and `=verify` oracle): pre-order tree walk +
    /// per-body prescan and legacy `LegacyCandidateTraversal`.
    fn collect_and_analyze_legacy(
        &self,
        compiler: &AbstractCompiler,
        js_root: NodeId,
        extern_props: &IndexSet<JsString>,
    ) -> Vec<NodeId> {
        let mut candidates = Vec::new();
        collect_changed_function_bodies(compiler, js_root, &mut candidates);
        if candidates.is_empty() {
            return Vec::new();
        }
        let ast = &compiler.ast;
        let accessors = compiler.get_accessor_summary().unwrap().get_accessors();
        let mut all_writes = Vec::new();
        for body in candidates {
            if let Some(writes) = analyze_function_body_legacy(ast, body, extern_props, accessors) {
                all_writes.extend(writes);
            }
        }
        all_writes
    }
}

/// Rust-only: returns whether `node` lies strictly below (or at) `ancestor` in `ast`.
fn is_descendant_of(ast: &Ast, mut node: NodeId, ancestor: NodeId) -> bool {
    loop {
        if node == ancestor {
            return true;
        }
        let Some(parent) = node.get_parent(ast) else {
            return false;
        };
        node = parent;
    }
}

/// Rust-only: compares two nodes under `root` by exact AST pre-order.
fn cmp_ast_preorder(ast: &Ast, root: NodeId, a: NodeId, b: NodeId) -> std::cmp::Ordering {
    if a == b {
        return std::cmp::Ordering::Equal;
    }
    let mut path_a = Vec::with_capacity(16);
    let mut cur = a;
    while cur != root {
        path_a.push(cur);
        cur = cur.get_parent(ast).expect("node under root");
    }
    let mut path_b = Vec::with_capacity(16);
    cur = b;
    while cur != root {
        path_b.push(cur);
        cur = cur.get_parent(ast).expect("node under root");
    }
    path_a.reverse();
    path_b.reverse();
    let common = path_a.len().min(path_b.len());
    for i in 0..common {
        if path_a[i] != path_b[i] {
            let mut next_a = path_a[i].get_next(ast);
            let mut next_b = path_b[i].get_next(ast);
            loop {
                match (next_a, next_b) {
                    (Some(na), _) if na == path_b[i] => return std::cmp::Ordering::Less,
                    (_, Some(nb)) if nb == path_a[i] => return std::cmp::Ordering::Greater,
                    (None, _) => return std::cmp::Ordering::Greater,
                    (_, None) => return std::cmp::Ordering::Less,
                    (Some(na), Some(nb)) => {
                        next_a = na.get_next(ast);
                        next_b = nb.get_next(ast);
                    }
                }
            }
        }
    }
    path_a.len().cmp(&path_b.len())
}

/// Rust-only (performance divergence): returns whether `block` contains any nested `FUNCTION` or
/// non-static class field initializer (so the enclosing IIFE is guaranteed not to be an eligible
/// DPAE leaf function).
fn block_has_nested_fn_or_field(ast: &Ast, block: NodeId) -> bool {
    let mut stack = Vec::new();
    let mut child = block.get_first_child(ast);
    while let Some(c) = child {
        if NodeUtil::is_function_or_non_static_class_field_initializer(ast, c) {
            return true;
        }
        stack.push(c);
        child = c.get_next(ast);
    }
    while let Some(n) = stack.pop() {
        let mut c = n.get_first_child(ast);
        while let Some(cur) = c {
            if NodeUtil::is_function_or_non_static_class_field_initializer(ast, cur) {
                return true;
            }
            stack.push(cur);
            c = cur.get_next(ast);
        }
    }
    false
}

/// Rust-only (performance divergence): splits giant top-level IIFE statements (whose body
/// contains nested functions/fields so the IIFE itself cannot be an eligible leaf) into
/// per-statement units in exact AST order for parallel Run 1 scanning.
fn push_split_units(ast: &Ast, stmt: NodeId, depth: u8, out: &mut Vec<NodeId>) {
    if depth < IIFE_SPLIT_MAX_DEPTH
        && (stmt.get_length(ast).max(0) as usize) >= IIFE_SPLIT_MIN_CHARS
        && let Some((call, assign_lhs)) = unwrap_iife_call(ast, stmt)
        && let Some(callee) = call.get_first_child(ast)
    {
        let callee_fn = callee_iife_function(ast, callee).and_then(|f| {
            let body = splittable_iife_body(ast, f)?;
            block_has_nested_fn_or_field(ast, body).then_some((f, body))
        });
        let mut any_splittable_arg = false;
        if callee_fn.is_none() {
            let mut arg = callee.get_next(ast);
            while let Some(a) = arg {
                if a.is_function(ast)
                    && let Some(body) = splittable_iife_body(ast, a)
                    && block_has_nested_fn_or_field(ast, body)
                {
                    any_splittable_arg = true;
                    break;
                }
                arg = a.get_next(ast);
            }
        }
        if callee_fn.is_some() || any_splittable_arg {
            if let Some(lhs) = assign_lhs
                && !(lhs.is_name(ast) && !lhs.has_children(ast))
            {
                out.push(lhs);
            }
            if let Some((f, body)) = callee_fn {
                if let Some(params) = f.get_second_child(ast)
                    && params.has_children(ast)
                {
                    out.push(params);
                }
                let mut s = body.get_first_child(ast);
                while let Some(cur) = s {
                    push_split_units(ast, cur, depth + 1, out);
                    s = cur.get_next(ast);
                }
            } else {
                out.push(callee);
            }
            let mut arg = callee.get_next(ast);
            while let Some(a) = arg {
                if a.is_function(ast)
                    && let Some(body) = splittable_iife_body(ast, a)
                    && block_has_nested_fn_or_field(ast, body)
                {
                    if let Some(params) = a.get_second_child(ast)
                        && params.has_children(ast)
                    {
                        out.push(params);
                    }
                    let mut s = body.get_first_child(ast);
                    while let Some(cur) = s {
                        push_split_units(ast, cur, depth + 1, out);
                        s = cur.get_next(ast);
                    }
                } else {
                    out.push(a);
                }
                arg = a.get_next(ast);
            }
            return;
        }
    }
    out.push(stmt);
}

/// Rust-only (performance divergence): single-pass bottom-up discovery + immediate analysis of
/// eligible leaf function bodies (no inner functions / non-static class field initializers, and at
/// least two `GETPROP` assignment targets). Because eligible functions are strictly disjoint
/// leaves, left-to-right post-order emits them in exact AST pre-order.
fn walk_and_analyze_leaf_bodies(
    ast: &Ast,
    cutoff: Option<i32>,
    n: NodeId,
    traversal: &mut FindCandidateAssignmentTraversal<'_>,
    out: &mut Vec<NodeId>,
) -> (bool, u32) {
    // The other nodes of the tree are passed over reading nothing but their links.
    static SCANNED: TokenSet = TokenSet::of(&[
        Token::FUNCTION,
        Token::MEMBER_FIELD_DEF,
        Token::COMPUTED_FIELD_DEF,
        Token::ASSIGN,
        Token::ASSIGN_BITOR,
        Token::ASSIGN_BITXOR,
        Token::ASSIGN_BITAND,
        Token::ASSIGN_LSH,
        Token::ASSIGN_RSH,
        Token::ASSIGN_URSH,
        Token::ASSIGN_ADD,
        Token::ASSIGN_SUB,
        Token::ASSIGN_MUL,
        Token::ASSIGN_EXPONENT,
        Token::ASSIGN_DIV,
        Token::ASSIGN_MOD,
        Token::ASSIGN_OR,
        Token::ASSIGN_AND,
        Token::ASSIGN_COALESCE,
    ]);
    let mut has_inner = false;
    let mut assigns = 0u32;
    n.skim_subtree(ast, &SCANNED, |n, token| {
        match token {
            Token::FUNCTION => {
                has_inner = true;
                analyze_leaf_function(ast, cutoff, n, traversal, out);
                return false;
            }
            Token::MEMBER_FIELD_DEF | Token::COMPUTED_FIELD_DEF => {
                has_inner |= NodeUtil::non_static_class_field_initializer(ast, n).is_some();
            }
            _ => {
                if n.get_first_child(ast)
                    .is_some_and(|lhs| lhs.is_get_prop(ast))
                {
                    assigns = assigns.saturating_add(1);
                }
            }
        }
        true
    });
    (has_inner, assigns)
}

/// The part of `walk_and_analyze_leaf_bodies` for a function.
fn analyze_leaf_function(
    ast: &Ast,
    cutoff: Option<i32>,
    n: NodeId,
    traversal: &mut FindCandidateAssignmentTraversal<'_>,
    out: &mut Vec<NodeId>,
) {
    let fn_name = n.get_first_child(ast).unwrap();
    let params = fn_name.get_next(ast).unwrap();
    let body = params.get_next(ast).unwrap();
    let start = out.len();
    if params.has_children(ast) {
        walk_and_analyze_leaf_bodies(ast, cutoff, params, traversal, out);
    }
    let after_params = out.len();
    let (body_has_inner, body_assigns) =
        walk_and_analyze_leaf_bodies(ast, cutoff, body, traversal, out);
    if !body_has_inner
        && body_assigns >= 2
        && body.has_children(ast)
        && cutoff.is_none_or(|c| n.get_change_time(ast) > c)
    {
        analyze_prescanned_body_into(ast, body, traversal, out);
        // Java enters the function before the functions in its parameters.
        out[start..].rotate_left(after_params - start);
    }
}

/// Rust-only (performance divergence): mirrors `AbstractChangedScopeCallback` pre-order collection
/// for changed `FUNCTION` nodes with non-empty bodies.
fn collect_changed_function_bodies(compiler: &AbstractCompiler, n: NodeId, out: &mut Vec<NodeId>) {
    let ast = &compiler.ast;
    if ChangeTracker::is_change_scope_root(ast, n)
        && compiler.has_scope_changed(n)
        && n.is_function(ast)
    {
        let body = NodeUtil::get_function_body(ast, n);
        if body.has_children(ast) {
            out.push(body);
        }
    }
    let mut child = n.get_first_child(ast);
    while let Some(c) = child {
        collect_changed_function_bodies(compiler, c, out);
        child = c.get_next(ast);
    }
}

/// Rust-only (performance divergence): single-pass check that `body` contains neither an inner
/// function nor a non-static class field initializer, and counts `GETPROP` assignment LHS nodes so
/// bodies with fewer than two property writes skip full analysis.
fn prescan_body(ast: &Ast, n: NodeId, getprop_assigns: &mut u32) -> bool {
    if NodeUtil::is_function_or_non_static_class_field_initializer(ast, n) {
        return false;
    }
    if NodeUtil::is_assignment_op(ast, n)
        && n.get_first_child(ast)
            .is_some_and(|lhs| lhs.is_get_prop(ast))
    {
        *getprop_assigns = getprop_assigns.saturating_add(1);
    }
    let mut child = n.get_first_child(ast);
    while let Some(c) = child {
        if !prescan_body(ast, c, getprop_assigns) {
            return false;
        }
        child = c.get_next(ast);
    }
    true
}

// port: DeadPropertyAssignmentElimination.FunctionVisitor#enterChangedScopeRoot
fn analyze_function_body_fast(
    ast: &Ast,
    body: NodeId,
    traversal: &mut FindCandidateAssignmentTraversal<'_>,
) -> Option<Vec<NodeId>> {
    let mut getprop_assigns = 0u32;
    if !prescan_body(ast, body, &mut getprop_assigns) || getprop_assigns < 2 {
        return None;
    }
    let mut removable = Vec::new();
    analyze_prescanned_body_into(ast, body, traversal, &mut removable);
    (!removable.is_empty()).then_some(removable)
}

fn analyze_prescanned_body_into(
    ast: &Ast,
    body: NodeId,
    traversal: &mut FindCandidateAssignmentTraversal<'_>,
    removable: &mut Vec<NodeId>,
) {
    traversal.reset();
    traversal.walk(ast, body, body.get_parent(ast));

    // Any candidate property assignment can have a write removed if that write is never read
    // and it's written to at least one more time.
    // `traversal.properties` is populated in exact `property_map` insertion order.
    for property in &traversal.properties {
        if property.writes.len() <= 1 {
            continue;
        }
        for pair in property.writes.windows(2) {
            if pair[0].is_safe_to_remove(ast, &pair[1]) {
                removable.push(pair[0].assigned_at);
            }
        }
    }
}

// Rust-only: Properties reference each other (children), so they live in an arena owned by the
// traversal and are addressed by index; Java's identity sets of Property become index sets.
type PropertyIndex = usize;

enum PropertyChildren {
    Small(Vec<PropertyIndex>),
    Large(Vec<PropertyIndex>, LookupSet<PropertyIndex>),
}

impl PropertyChildren {
    #[inline]
    fn new() -> Self {
        Self::Small(Vec::new())
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.as_slice().is_empty()
    }

    #[inline]
    fn as_slice(&self) -> &[PropertyIndex] {
        match self {
            Self::Small(v) | Self::Large(v, _) => v,
        }
    }

    #[inline]
    fn insert(&mut self, child: PropertyIndex) {
        match self {
            Self::Small(v) => {
                if v.contains(&child) {
                    return;
                }
                v.push(child);
                if v.len() > 16 {
                    let mut set = LookupSet::with_capacity(v.len() * 2);
                    for &c in v.iter() {
                        set.insert(c);
                    }
                    let taken = std::mem::take(v);
                    *self = Self::Large(taken, set);
                }
            }
            Self::Large(v, set) => {
                if set.insert(child) {
                    v.push(child);
                }
            }
        }
    }
}

struct Property {
    // This pass doesn't use a control-flow graph; this field contains a rough approximation
    // of the control flow. For writes in the same block, they appear in this list in
    // program-execution order.
    // All writes in a list are to the same property name, but the full qualified names may
    // differ, eg, a.b.c and e.d.c can be in the list. Consecutive writes to the same qname
    // may mean that the first write can be removed (see isSafeToRemove).
    writes: Vec<PropertyWrite>,
    children: PropertyChildren,
    seen_gen: u32,
}

impl Property {
    // port: DeadPropertyAssignmentElimination.Property#Property
    fn new() -> Self {
        Self {
            writes: Vec::new(),
            children: PropertyChildren::new(),
            seen_gen: 0,
        }
    }

    // port: DeadPropertyAssignmentElimination.Property#markLastWriteRead
    #[inline]
    fn mark_last_write_read(&mut self) {
        if let Some(last) = self.writes.last_mut() {
            last.mark_read();
        }
    }

    // port: DeadPropertyAssignmentElimination.Property#addWrite
    #[inline]
    fn add_write(&mut self, ast: &Ast, lhs: NodeId) {
        check_argument!(lhs.is_qualified_name(ast));
        self.writes.push(PropertyWrite::new(lhs));
    }
}

struct PropertyWrite {
    assigned_at: NodeId,
    is_read: bool,
}

impl PropertyWrite {
    // port: DeadPropertyAssignmentElimination.PropertyWrite#PropertyWrite
    // Rust-only (performance divergence): defers `get_qualified_name` string materialization until
    // an unread write actually has a subsequent write to the same property name.
    #[inline]
    fn new(assigned_at: NodeId) -> Self {
        Self {
            assigned_at,
            is_read: false,
        }
    }

    // port: DeadPropertyAssignmentElimination.PropertyWrite#isSafeToRemove
    #[inline]
    fn is_safe_to_remove(&self, ast: &Ast, next_write: &PropertyWrite) -> bool {
        !self.is_read
            && self.assigned_at.get_qualified_name(ast)
                == next_write.assigned_at.get_qualified_name(ast)
    }

    // port: DeadPropertyAssignmentElimination.PropertyWrite#markRead
    #[inline]
    fn mark_read(&mut self) {
        self.is_read = true;
    }
}

/// A NodeTraversal that operates within a function block and collects candidate properties
/// assignments.
struct FindCandidateAssignmentTraversal<'a> {
    /// A map of property names to their nodes.
    ///
    /// Note: the references `a.b` and `c.b` will assume that it's the same b, because a and c may
    /// be aliased, and we don't track aliasing.
    property_map: LookupMap<JsString, PropertyIndex>,
    properties: Vec<Property>,
    /// Rust-only (performance divergence): properties whose latest write may still be unread,
    /// allowing `mark_all_props_read` to run in O(unread writes) instead of O(all properties).
    unread_writes: Vec<PropertyIndex>,
    /// Reusable scratch worklist and generation counter for zero-allocation `mark_children_read`.
    worklist: Vec<PropertyIndex>,
    visit_gen: u32,

    /// Sets of property names that are potentially unsafe to remove duplicate writes to
    /// (union of extern properties and getter/setter accessors).
    extern_props: &'a IndexSet<JsString>,
    accessors: &'a IndexMap<JsString, PropertyAccessKind>,
}

impl<'a> FindCandidateAssignmentTraversal<'a> {
    // port: DeadPropertyAssignmentElimination.FindCandidateAssignmentTraversal#FindCandidateAssignmentTraversal
    fn new(
        extern_props: &'a IndexSet<JsString>,
        accessors: &'a IndexMap<JsString, PropertyAccessKind>,
    ) -> Self {
        Self {
            property_map: LookupMap::default(),
            properties: Vec::new(),
            unread_writes: Vec::new(),
            worklist: Vec::new(),
            visit_gen: 0,
            extern_props,
            accessors,
        }
    }

    fn reset(&mut self) {
        self.property_map.clear();
        self.properties.clear();
        self.unread_writes.clear();
        self.worklist.clear();
        self.visit_gen = 0;
    }

    #[inline]
    fn is_skiplisted(&self, name: &JsString) -> bool {
        self.extern_props.contains(name) || self.accessors.contains_key(name)
    }

    /// Marks all children of `this` as read using reusable scratch state (zero heap allocations).
    // port: DeadPropertyAssignmentElimination.Property#markChildrenRead
    fn mark_children_read(&mut self, this: PropertyIndex) {
        if self.properties[this].children.is_empty() {
            return;
        }
        self.visit_gen = self.visit_gen.wrapping_add(1);
        if self.visit_gen == 0 {
            for prop in &mut self.properties {
                prop.seen_gen = 0;
            }
            self.visit_gen = 1;
        }
        let gen_id = self.visit_gen;
        self.properties[this].seen_gen = gen_id;
        self.worklist.clear();
        // `this` too if it is a child of its own (`x.p.p`): Java queues the children before it
        // adds the property itself to the set of those not to be queued again.
        self.worklist
            .extend_from_slice(self.properties[this].children.as_slice());
        for &child in &self.worklist {
            self.properties[child].seen_gen = gen_id;
        }
        while let Some(child_property) = self.worklist.pop() {
            self.properties[child_property].mark_last_write_read();
            if self.properties[child_property].children.is_empty() {
                continue;
            }
            let mut idx = self.worklist.len();
            for &grandchild in self.properties[child_property].children.as_slice() {
                if self.properties[grandchild].seen_gen != gen_id {
                    self.worklist.push(grandchild);
                }
            }
            while idx < self.worklist.len() {
                let g = self.worklist[idx];
                self.properties[g].seen_gen = gen_id;
                idx += 1;
            }
        }
    }

    #[inline]
    fn intern_property_ref(&mut self, name: &JsString) -> PropertyIndex {
        if let Some(&property) = self.property_map.get(name) {
            return property;
        }
        let property = self.properties.len();
        self.properties.push(Property::new());
        self.property_map.insert(name.clone(), property);
        property
    }

    /// Gets a `Property` given the node that references it; the `Property` is created if it does
    /// not already exist.
    ///
    /// Returns a `Property`, or null if the provided node is not a qualified name.
    // port: DeadPropertyAssignmentElimination.FindCandidateAssignmentTraversal#getOrCreateProperty
    fn get_or_create_property(&mut self, ast: &Ast, prop_node: NodeId) -> Option<PropertyIndex> {
        if !prop_node.is_qualified_name(ast) {
            return None;
        }
        Some(self.get_or_create_verified_qname(ast, prop_node))
    }

    fn get_or_create_verified_qname(&mut self, ast: &Ast, prop_node: NodeId) -> PropertyIndex {
        let name_ref = match prop_node.get_token(ast) {
            Token::GETPROP | Token::NAME => prop_node.get_string_ref(ast),
            Token::THIS => &THIS_STR,
            Token::SUPER => &SUPER_STR,
            _ => unreachable!("verified qualified name"),
        };
        let property = self.intern_property_ref(name_ref);

        /* Using the GETPROP chain, build out the tree of children properties.

           For example, from a.b.c and a.c we can build:
                   a
                  / \
                 b   c
                /
               c

          Note: c is the same Property in this tree.
        */
        if prop_node.is_get_prop(ast) {
            let parent_property =
                self.get_or_create_verified_qname(ast, prop_node.get_first_child(ast).unwrap());
            self.properties[parent_property].children.insert(property);
        }

        property
    }

    // port: DeadPropertyAssignmentElimination.FindCandidateAssignmentTraversal#visitBlock
    fn visit_block(&mut self, ast: &Ast, block_node: NodeId) {
        check_argument!(block_node.is_block(ast));

        // We don't do flow analysis yet so we're going to assume everything written up to this
        // block is read.
        if block_node.has_children(ast) {
            self.mark_all_props_read();
        }
    }

    // port: DeadPropertyAssignmentElimination.FindCandidateAssignmentTraversal#visitAssignmentLhs
    fn visit_assignment_lhs(&mut self, ast: &Ast, lhs: NodeId) {
        let Some(property) = self.get_or_create_property(ast, lhs) else {
            return;
        };

        if !lhs.is_get_prop(ast) {
            self.properties[property].mark_last_write_read();
            self.mark_children_read(property);
            return;
        }

        // Reassignment of a qualified name prefix might change what child properties are
        // referenced later on, so consider children properties as read.
        // Ex. a.b.c = 10; a.b = other; a.b.c = 20;
        self.mark_children_read(property);
        self.properties[property].add_write(ast, lhs);
        self.unread_writes.push(property);

        // Now we need to go up the prop chain and mark those as read.
        // Every ancestor in the verified GETPROP chain already exists in `property_map`.
        let mut child = lhs.get_first_child(ast);
        while let Some(c) = child {
            let name_ref = match c.get_token(ast) {
                Token::GETPROP | Token::NAME => c.get_string_ref(ast),
                Token::THIS => &THIS_STR,
                Token::SUPER => &SUPER_STR,
                _ => break,
            };
            let Some(&child_property) = self.property_map.get(name_ref) else {
                break;
            };
            self.properties[child_property].mark_last_write_read();
            child = c.get_first_child(ast);
        }
    }

    // port: DeadPropertyAssignmentElimination.FindCandidateAssignmentTraversal#visitNode
    fn visit_node(&mut self, ast: &Ast, n: NodeId, parent: Option<NodeId>) -> bool {
        if EvaluationOrder::is_conditional_child(ast, n) {
            // We don't know whether this subtree executes, so conservatively assume that it reads
            // all properties and skip it so that none of its writes are recorded.
            self.mark_all_props_read();
            return false;
        }
        match n.get_token(ast) {
            Token::GETPROP => {
                // Handle potential getters/setters.
                if self.is_skiplisted(n.get_string_ref(ast)) {
                    // We treat getters/setters as if they were a call, thus we mark all
                    // properties as read.
                    self.mark_all_props_read();
                    return true;
                }

                let parent = parent.unwrap();
                if NodeUtil::is_assignment_op(ast, parent) && parent.get_first_child(ast) == Some(n)
                {
                    // This is a write to the property, so skip the read handling below.
                    // We'll handle this write in the visit() method
                    // We need to continue traversing, because there could be a function call
                    // child.
                    if !parent.is_assign(ast) {
                        // A compound assignment like `a.b += rhs` reads `a.b` before evaluating
                        // `rhs`.
                        if let Some(property) = self.get_or_create_property(ast, n) {
                            self.properties[property].mark_last_write_read();
                        }
                    }
                    return true;
                }
                let property = self.get_or_create_property(ast, n);
                if let Some(property) = property {
                    // Mark all children properties as read.
                    self.properties[property].mark_last_write_read();

                    // Only mark children properties as read if we're at the end of the referenced
                    // property chain.
                    // Ex. A read of "a.b.c" should mark a, a.b, a.b.c, and a.b.c.* as read, but
                    // not a.d
                    if !parent.is_get_prop(ast) {
                        self.mark_children_read(property);
                    }
                }
                true
            }
            Token::THIS | Token::NAME => {
                let name_prop = check_not_null!(self.get_or_create_property(ast, n));
                self.properties[name_prop].mark_last_write_read();
                if !parent.unwrap().is_get_prop(ast) {
                    self.mark_children_read(name_prop);
                }
                true
            }
            Token::THROW
            | Token::FOR
            | Token::FOR_IN
            | Token::FOR_OF
            | Token::FOR_AWAIT_OF
            | Token::ITER_SPREAD
            | Token::ARRAY_PATTERN
            | Token::SWITCH => {
                // Loops and switch statements may execute out of order, and implicit iteration
                // operations (for-of, for-await-of, spread, array destructuring) invoke arbitrary
                // JS iterator methods which can read properties.
                self.mark_all_props_read();
                false
            }
            Token::OPTCHAIN_GETPROP | Token::OPTCHAIN_GETELEM | Token::OPTCHAIN_CALL => {
                // The property reads in an optional chain aren't tracked, so assume that it reads
                // all properties. Its non-receiver children are also conditionally executed.
                self.mark_all_props_read();
                false
            }
            Token::OBJECT_PATTERN => {
                // TODO(b/586571469): Marking reads only in pre-order misses writes inside earlier
                // computed keys/targets that are read by later keys in the same pattern, e.g.
                // `({[(o.p = 2, 'p')]: y} = q); o.p = 4; return y;`.
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    if c.is_string_key(ast) {
                        let property = self.property_map.get(c.get_string_ref(ast)).copied();
                        if let Some(property) = property {
                            self.properties[property].mark_last_write_read();
                            self.mark_children_read(property);
                        }
                    } else {
                        self.mark_all_props_read();
                        break;
                    }
                    child = c.get_next(ast);
                }
                true
            }
            Token::BLOCK => {
                self.visit_block(ast, n);
                true
            }
            _ => true,
        }
    }

    // port: DeadPropertyAssignmentElimination.FindCandidateAssignmentTraversal#markAllPropsRead
    fn mark_all_props_read(&mut self) {
        for property in self.unread_writes.drain(..) {
            self.properties[property].mark_last_write_read();
        }
    }

    // port: DeadPropertyAssignmentElimination.FindCandidateAssignmentTraversal#shouldTraverse
    // port: DeadPropertyAssignmentElimination.FindCandidateAssignmentTraversal#visit
    fn walk(&mut self, ast: &Ast, n: NodeId, parent: Option<NodeId>) {
        if !self.visit_node(ast, n, parent) {
            return;
        }
        // Writes must be recorded in evaluation order, e.g. the RHS of a destructuring assignment
        // is evaluated before the pattern (mirrors
        // `setObeyDestructuringAndDefaultValueExecutionOrder(true)`).
        let mut child = EvaluationOrder::get_first_evaluated_child(ast, n);
        while let Some(c) = child {
            self.walk(ast, c, Some(n));
            child = EvaluationOrder::get_next_evaluated_sibling(ast, c);
        }
        // Visit the LHS of an assignment in post-order
        if NodeUtil::is_assignment_op(ast, n) {
            self.visit_assignment_lhs(ast, n.get_first_child(ast).unwrap());
        }

        // Assume that all properties may be read when control flow leaves the function
        if NodeUtil::is_invocation(ast, n) || n.is_yield(ast) || n.is_await(ast) {
            self.mark_all_props_read();
        }

        // Mark all properties as read when leaving a block since we haven't proven that the block
        // will execute.
        if n.is_block(ast) {
            self.visit_block(ast, n);
        }
    }
}

/// Reference oracle for `CLOSURE_RS_DPAE_FAST=off` and `=verify`.
fn analyze_function_body_legacy(
    ast: &Ast,
    body: NodeId,
    extern_props: &IndexSet<JsString>,
    accessors: &IndexMap<JsString, PropertyAccessKind>,
) -> Option<Vec<NodeId>> {
    struct LegacyPropertyWrite {
        assigned_at: NodeId,
        is_read: bool,
        qualified_name: Option<JsString>,
    }
    struct LegacyProperty {
        writes: VecDeque<LegacyPropertyWrite>,
        children: IndexSet<PropertyIndex>,
    }
    impl LegacyProperty {
        fn mark_last_write_read(&mut self) {
            if let Some(last) = self.writes.back_mut() {
                last.is_read = true;
            }
        }
        fn mark_children_read(properties: &mut [LegacyProperty], this: PropertyIndex) {
            let mut properties_set: IndexSet<PropertyIndex> = properties[this].children.clone();
            let mut property_queue: VecDeque<PropertyIndex> =
                properties_set.iter().copied().collect();
            properties_set.insert(this);
            while let Some(child_property) = property_queue.pop_front() {
                properties[child_property].mark_last_write_read();
                for &grandchild_property in &properties[child_property].children {
                    if properties_set.insert(grandchild_property) {
                        property_queue.push_back(grandchild_property);
                    }
                }
            }
        }
    }
    struct LegacyTraversal<'a> {
        property_map: IndexMap<JsString, PropertyIndex>,
        properties: Vec<LegacyProperty>,
        extern_props: &'a IndexSet<JsString>,
        accessors: &'a IndexMap<JsString, PropertyAccessKind>,
    }
    impl<'a> LegacyTraversal<'a> {
        fn is_skiplisted(&self, name: &JsString) -> bool {
            self.extern_props.contains(name) || self.accessors.contains_key(name)
        }
        fn get_or_create_property(
            &mut self,
            ast: &Ast,
            prop_node: NodeId,
        ) -> Option<PropertyIndex> {
            if !prop_node.is_qualified_name(ast) {
                return None;
            }
            let prop_name = if prop_node.is_get_prop(ast) {
                prop_node.get_string(ast)
            } else {
                prop_node.get_qualified_name(ast).unwrap()
            };
            let property = match self.property_map.get(&prop_name) {
                Some(&property) => property,
                None => {
                    let property = self.properties.len();
                    self.properties.push(LegacyProperty {
                        writes: VecDeque::new(),
                        children: IndexSet::default(),
                    });
                    self.property_map.insert(prop_name, property);
                    property
                }
            };
            if prop_node.is_get_prop(ast)
                && let Some(parent_property) =
                    self.get_or_create_property(ast, prop_node.get_first_child(ast).unwrap())
            {
                self.properties[parent_property].children.insert(property);
            }
            Some(property)
        }
        fn mark_all_props_read(&mut self) {
            for &property in self.property_map.values() {
                self.properties[property].mark_last_write_read();
            }
        }
        fn visit_block(&mut self, ast: &Ast, block_node: NodeId) {
            check_argument!(block_node.is_block(ast));
            if block_node.has_children(ast) {
                self.mark_all_props_read();
            }
        }
        fn visit_assignment_lhs(&mut self, ast: &Ast, lhs: NodeId) {
            let Some(property) = self.get_or_create_property(ast, lhs) else {
                return;
            };
            if !lhs.is_get_prop(ast) {
                self.properties[property].mark_last_write_read();
                LegacyProperty::mark_children_read(&mut self.properties, property);
                return;
            }
            LegacyProperty::mark_children_read(&mut self.properties, property);
            check_argument!(lhs.is_qualified_name(ast));
            self.properties[property]
                .writes
                .push_back(LegacyPropertyWrite {
                    assigned_at: lhs,
                    is_read: false,
                    qualified_name: lhs.get_qualified_name(ast),
                });
            let mut child = lhs.get_first_child(ast);
            while let Some(c) = child {
                let Some(child_property) = self.get_or_create_property(ast, c) else {
                    break;
                };
                self.properties[child_property].mark_last_write_read();
                child = c.get_first_child(ast);
            }
        }
        fn visit_node(&mut self, ast: &Ast, n: NodeId, parent: Option<NodeId>) -> bool {
            if EvaluationOrder::is_conditional_child(ast, n) {
                self.mark_all_props_read();
                return false;
            }
            match n.get_token(ast) {
                Token::GETPROP => {
                    if self.is_skiplisted(n.get_string_ref(ast)) {
                        self.mark_all_props_read();
                        return true;
                    }
                    let parent = parent.unwrap();
                    if NodeUtil::is_assignment_op(ast, parent)
                        && parent.get_first_child(ast) == Some(n)
                    {
                        if !parent.is_assign(ast)
                            && let Some(property) = self.get_or_create_property(ast, n)
                        {
                            self.properties[property].mark_last_write_read();
                        }
                        return true;
                    }
                    if let Some(property) = self.get_or_create_property(ast, n) {
                        self.properties[property].mark_last_write_read();
                        if !parent.is_get_prop(ast) {
                            LegacyProperty::mark_children_read(&mut self.properties, property);
                        }
                    }
                    true
                }
                Token::THIS | Token::NAME => {
                    let name_prop = check_not_null!(self.get_or_create_property(ast, n));
                    self.properties[name_prop].mark_last_write_read();
                    if !parent.unwrap().is_get_prop(ast) {
                        LegacyProperty::mark_children_read(&mut self.properties, name_prop);
                    }
                    true
                }
                Token::THROW
                | Token::FOR
                | Token::FOR_IN
                | Token::FOR_OF
                | Token::FOR_AWAIT_OF
                | Token::ITER_SPREAD
                | Token::ARRAY_PATTERN
                | Token::SWITCH => {
                    self.mark_all_props_read();
                    false
                }
                Token::OPTCHAIN_GETPROP | Token::OPTCHAIN_GETELEM | Token::OPTCHAIN_CALL => {
                    self.mark_all_props_read();
                    false
                }
                Token::OBJECT_PATTERN => {
                    let mut child = n.get_first_child(ast);
                    while let Some(c) = child {
                        if c.is_string_key(ast) {
                            let property = self.property_map.get(c.get_string_ref(ast)).copied();
                            if let Some(property) = property {
                                self.properties[property].mark_last_write_read();
                                LegacyProperty::mark_children_read(&mut self.properties, property);
                            }
                        } else {
                            self.mark_all_props_read();
                            break;
                        }
                        child = c.get_next(ast);
                    }
                    true
                }
                Token::BLOCK => {
                    self.visit_block(ast, n);
                    true
                }
                _ => true,
            }
        }
        fn walk(&mut self, ast: &Ast, n: NodeId, parent: Option<NodeId>) {
            if !self.visit_node(ast, n, parent) {
                return;
            }
            let mut child = EvaluationOrder::get_first_evaluated_child(ast, n);
            while let Some(c) = child {
                self.walk(ast, c, Some(n));
                child = EvaluationOrder::get_next_evaluated_sibling(ast, c);
            }
            if NodeUtil::is_assignment_op(ast, n) {
                self.visit_assignment_lhs(ast, n.get_first_child(ast).unwrap());
            }
            if NodeUtil::is_invocation(ast, n) || n.is_yield(ast) || n.is_await(ast) {
                self.mark_all_props_read();
            }
            if n.is_block(ast) {
                self.visit_block(ast, n);
            }
        }
    }

    let mut getprop_assigns = 0u32;
    if !prescan_body(ast, body, &mut getprop_assigns) || getprop_assigns < 2 {
        return None;
    }
    let mut traversal = LegacyTraversal {
        property_map: IndexMap::default(),
        properties: Vec::new(),
        extern_props,
        accessors,
    };
    traversal.walk(ast, body, body.get_parent(ast));
    let mut removable = Vec::new();
    for &property in traversal.property_map.values() {
        let property = &traversal.properties[property];
        if property.writes.len() <= 1 {
            continue;
        }
        let mut iter = property.writes.iter().peekable();
        while let Some(property_write) = iter.next() {
            if let Some(&next) = iter.peek()
                && !property_write.is_read
                && property_write.qualified_name == next.qualified_name
            {
                removable.push(property_write.assigned_at);
            }
        }
    }
    (!removable.is_empty()).then_some(removable)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Compiler, compiler_options::CompilerOptions};

    /// The functions of which the reference path removes writes, in document order.
    fn reference_writes(ast: &Ast, n: NodeId, out: &mut Vec<NodeId>) {
        if n.is_function(ast) {
            let body = NodeUtil::get_function_body(ast, n);
            let writes =
                analyze_function_body_legacy(ast, body, &IndexSet::default(), &IndexMap::default());
            out.extend(writes.unwrap_or_default());
        }
        for child in n.children(ast) {
            reference_writes(ast, child, out);
        }
    }

    #[test]
    fn leaf_functions_are_those_of_the_reference_path() {
        let mut removed = 0;
        for source in [
            "function f(a) { a.b = 1; a.b = 2; }",
            "function f(a) { a.b += 1; a.b = 2; } function g(a) { a.b = 1; }",
            "function f(a) { a.b = 1; a.b = 2; function g() { a.c = 1; a.c = 2; } }",
            "function f(a, g = (a) => { a.b = 1; a.b = 2; }) { a.c = 1; a.c = 2; }",
            "function f(a) { a.b = 1; a.b = 2; class C { x = 1; } }",
            "function f(a) { a.b = 1; a.b = 2; class C { x; } }",
            "function f(a) { a.b = 1; a.b = 2; class C { static x = 1; } }",
            "function f(a) { a.b = 1; a.b = 2; class C { ['x'] = 1; } }",
            "function f(a) { a.b = 1; a.b = 2; class C { ['x']; } }",
            "function f(a) { a.b = 1; a.b = 2; class C { static ['x'] = 1; } }",
            "class C { x = (a) => { a.b = 1; a.b = 2; }; y() { this.z = 1; this.z = 2; } }",
        ] {
            let mut compiler = Compiler::new();
            compiler.init_options(CompilerOptions::new());
            let script = compiler.parse_test_code(source);
            let mut expected = Vec::new();
            reference_writes(&compiler, script, &mut expected);
            removed += expected.len();

            let (extern_props, accessors) = (IndexSet::default(), IndexMap::default());
            let mut traversal = FindCandidateAssignmentTraversal::new(&extern_props, &accessors);
            let mut writes = Vec::new();
            walk_and_analyze_leaf_bodies(&compiler, None, script, &mut traversal, &mut writes);
            assert_eq!(writes, expected, "{source}");
        }
        assert!(removed > 5);
    }
}
