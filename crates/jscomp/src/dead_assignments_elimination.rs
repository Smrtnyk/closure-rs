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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 9e36fe5:
//   src/com/google/javascript/jscomp/DeadAssignmentsElimination.java,
//   src/com/google/javascript/jscomp/NodeTraversal.java.

//! Port of `DeadAssignmentsElimination.java`.
//!
//! Removes local variable assignments that are useless based on information from
//! `LiveVariablesAnalysis`. If there is an assignment to variable `x` and `x` is dead after this
//! assignment, we know that the current content of `x` will not be read and this assignment is
//! useless.
use crate::function_vars::{
    CollectedVars, FunctionVars, IIFE_SPLIT_MAX_DEPTH, IIFE_SPLIT_MIN_CHARS, callee_iife_function,
    lpt_char_runs, lpt_indices, should_split_cached_iife, splittable_iife_body, unwrap_iife_call,
};
use crate::{
    AbstractCompiler,
    compiler_pass::CompilerPass,
    control_flow_analysis::ControlFlowAnalysis,
    control_flow_graph::ControlFlowGraph,
    data_flow_analysis::{DataFlowAnalysis, LinearFlowState},
    evaluation_order::EvaluationOrder,
    graph::{adjacency_graph::AdjacencyGraph, di_graph::DiGraphNode, graph_node::GraphNode},
    live_variables_analysis::{
        LiveVariableLattice, LiveVariablesAnalysis, MAX_VARIABLES_TO_ANALYZE, PreparedLiveness,
    },
    node_traversal::{Callback, NodeTraversal, ScopedCallback},
    node_util::NodeUtil,
    parallel_parse::ParallelAnalysisMode,
    structured_liveness::may_have_dead_assignment,
    syntactic_scope_creator::{SyntacticScopeCreator, ensure_ancestor_scope},
    var::VarId,
};
use closure_rhino::fast_hash::{IndexMap, IndexSet};
use closure_rhino::{
    check_argument, check_not_null, check_state,
    ir::IR,
    js_string::JsString,
    node::{Ast, NodeId},
    token::Token,
};
use std::collections::VecDeque;
use std::sync::LazyLock;

#[derive(Clone, Copy, PartialEq, Eq)]
enum DaeParallelMode {
    Off,
    On,
    Verify,
}

/// `CLOSURE_RS_DAE_PARALLEL=off` disables single-pass `&Ast` dead-assignment target computation
/// and direct edit application; `=verify` compares the worker plan against serial scope-based
/// `LiveVariablesAnalysis` on every candidate function.
static DAE_PARALLEL_MODE: LazyLock<DaeParallelMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_DAE_PARALLEL").as_deref() {
            Ok("off") => DaeParallelMode::Off,
            Ok("verify") => DaeParallelMode::Verify,
            _ => DaeParallelMode::On,
        },
    );

/// `CLOSURE_RS_DAE_STRUCTURED=off` does not use `may_have_dead_assignment`.
static USE_STRUCTURED_LIVENESS: LazyLock<bool> =
    LazyLock::new(|| std::env::var("CLOSURE_RS_DAE_STRUCTURED").as_deref() != Ok("off"));

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeadRemovalKind {
    IdentityAssign,
    SimpleAssign,
    CompoundAssign,
    IncDecExprResult,
    IncDecComma,
    IncDecVanillaFor,
    DeclInit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DeadRemoval {
    node: NodeId,
    kind: DeadRemovalKind,
}

/// Rust-only (performance divergence): exact single-pass worker plan computed from `&Ast`
/// without allocating compiler scopes.
enum DaePlan {
    TooManyVars,
    Clean,
    Apply(Vec<DeadRemoval>),
    NeedsSerial,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UnitCacheMode {
    Off,
    On,
    Verify,
}

/// `CLOSURE_RS_DAE_UNIT_CACHE=off` walks the whole program for candidates in every run
/// (`DaeUnitRecord`); `=verify` walks every unit and compares with the kept record.
static UNIT_CACHE_MODE: LazyLock<UnitCacheMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_DAE_UNIT_CACHE").as_deref() {
            Ok("off") => UnitCacheMode::Off,
            Ok("verify") => UnitCacheMode::Verify,
            _ => UnitCacheMode::On,
        },
    );

/// Rust-only (performance divergence): the leaf functions with a removable assignment in a
/// top-level unit, with their bodies, in walk order (`collect_leaf_candidates` without the change
/// cutoff, which is applied when they are read). A function of the subtree alone.
pub(crate) type DaeUnitRecord = Box<[(NodeId, NodeId)]>;

struct BailoutInformation {
    contains_function: bool,
    contains_removable_assign: bool,
}

pub struct DeadAssignmentsElimination {
    liveness: Option<LiveVariablesAnalysis>,
    function_stack: VecDeque<BailoutInformation>,
    // Rust-only: the cfg-root stack of the NodeTraversal.AbstractCfgCallback superclass
    // (`cfgs`). Java caches the computed graph in that stack; this pass asks for the graph once
    // per function block scope and hands it to LiveVariablesAnalysis, which owns it in Rust.
    cfgs: VecDeque<NodeId>,
}

impl Default for DeadAssignmentsElimination {
    fn default() -> Self {
        Self::new()
    }
}

impl DeadAssignmentsElimination {
    // port: DeadAssignmentsElimination#DeadAssignmentsElimination
    pub fn new() -> Self {
        Self {
            liveness: None,
            function_stack: VecDeque::new(),
            cfgs: VecDeque::new(),
        }
    }

    // port: NodeTraversal.AbstractCfgCallback#getControlFlowGraph
    fn get_control_flow_graph(
        &mut self,
        compiler: &mut AbstractCompiler,
    ) -> ControlFlowGraph<NodeId> {
        let cfg_root = self.cfgs.front().copied();
        check_state!(cfg_root.is_some());
        ControlFlowAnalysis::builder()
            .set_compiler(compiler)
            .set_cfg_root(cfg_root.unwrap())
            .set_include_edge_annotations(true)
            .compute_cfg(compiler)
    }

    // port: DeadAssignmentsElimination#enterScopeWithCfg
    fn enter_scope_with_cfg(&mut self, t: &mut NodeTraversal<'_>) {
        if t.in_function_block_scope() {
            self.function_stack.push_front(BailoutInformation {
                contains_function: false,
                contains_removable_assign: false,
            });
        }
    }

    // port: DeadAssignmentsElimination#exitScopeWithCfg
    fn exit_scope_with_cfg(&mut self, t: &mut NodeTraversal<'_>) {
        if t.in_function_block_scope() {
            self.eliminate_dead_assignments(t);
            self.function_stack.pop_front();
        }
    }

    // port: DeadAssignmentsElimination#eliminateDeadAssignments
    fn eliminate_dead_assignments(&mut self, t: &mut NodeTraversal<'_>) {
        check_argument!(t.in_function_block_scope());
        check_state!(!self.function_stack.is_empty());

        // Skip unchanged functions (note that the scope root is the function block, not the
        // function).
        let function = t.get_scope_root().unwrap().get_parent(t).unwrap();
        if !t.get_compiler().has_scope_changed(function) {
            return;
        }

        let current_function = self.function_stack.front().unwrap();
        // We are not going to do any dead assignment elimination in when there is
        // at least one inner function because in most browsers, when there is a
        // closure, ALL the variables are saved (escaped).
        if current_function.contains_function {
            return;
        }

        // We don't do any dead assignment elimination if there are no assigns
        // to eliminate. :)
        if !current_function.contains_removable_assign {
            return;
        }

        let block_scope = t.get_scope();
        let compiler = t.get_compiler();
        let function_scope = block_scope.get_parent(compiler).unwrap();
        if MAX_VARIABLES_TO_ANALYZE
            < block_scope.get_var_count(compiler) + function_scope.get_var_count(compiler)
        {
            return;
        }

        // Computes liveness information first.
        let cfg = self.get_control_flow_graph(t.get_compiler());
        let compiler = t.get_compiler();
        let mut scope_creator = SyntacticScopeCreator::new();
        let all_vars_declared_in_function = NodeUtil::get_all_vars_declared_in_function(
            compiler,
            &mut scope_creator,
            function_scope,
        );
        let mut liveness = LiveVariablesAnalysis::new(
            compiler,
            cfg,
            function_scope,
            Some(block_scope),
            &mut scope_creator,
            all_vars_declared_in_function,
        );
        liveness.analyze_indexed(compiler);
        self.liveness = Some(liveness);
        self.try_remove_dead_assignments(t.get_compiler(), None);
    }

    // Matches all assignment operators and increment/decrement operators.
    // Does *not* match VAR initialization, since RemoveUnusedVariables
    // will already remove variables that are initialized but unused.
    // port: DeadAssignmentsElimination#isRemovableAssign
    pub fn is_removable_assign(&self, compiler: &AbstractCompiler, n: NodeId) -> bool {
        Self::is_removable_assign_ast(&compiler.ast, n)
    }

    #[inline]
    fn is_removable_assign_ast(ast: &closure_rhino::node::Ast, n: NodeId) -> bool {
        (NodeUtil::is_assignment_op(ast, n) && n.get_first_child(ast).unwrap().is_name(ast))
            || n.is_inc(ast)
            || n.is_dec(ast)
    }

    /// Rust-only (performance divergence): collects eligible leaf functions in exact
    /// `NodeTraversal` post-order (`exitScopeWithCfg`) without creating scopes for unchanged or
    /// non-leaf functions. `change_cutoff` is `AbstractCompiler::scope_change_cutoff`.
    fn collect_leaf_candidates(
        ast: &closure_rhino::node::Ast,
        change_cutoff: Option<i32>,
        n: NodeId,
        out: &mut Vec<(NodeId, NodeId)>,
    ) -> (bool, bool) {
        fn walk(
            ast: &closure_rhino::node::Ast,
            change_cutoff: Option<i32>,
            n: NodeId,
            need_assign: bool,
            out: &mut Vec<(NodeId, NodeId)>,
        ) -> (bool, bool) {
            let tokens = n.subtree_tokens(ast);
            if !tokens.may_have_function_or_class()
                && (!need_assign || !tokens.may_have_assignment())
            {
                return (false, false);
            }
            match n.get_token(ast) {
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
                | Token::DEBUGGER => return (false, false),
                Token::NAME => {
                    let Some(first) = n.get_first_child(ast) else {
                        return (false, false);
                    };
                    let mut has_fn = false;
                    let mut has_assign = false;
                    let mut c = Some(first);
                    while let Some(cur) = c {
                        let next = cur.get_next(ast);
                        let (cf, ca) = walk(
                            ast,
                            change_cutoff,
                            cur,
                            need_assign && !has_fn && !has_assign,
                            out,
                        );
                        has_fn |= cf;
                        has_assign |= ca;
                        c = next;
                    }
                    return (has_fn, has_assign);
                }
                Token::GETPROP | Token::OPTCHAIN_GETPROP => {
                    return match n.get_first_child(ast) {
                        Some(c) => walk(ast, change_cutoff, c, need_assign, out),
                        None => (false, false),
                    };
                }
                Token::FUNCTION => {
                    let fn_name = n.get_first_child(ast).unwrap();
                    let params = fn_name.get_next(ast).unwrap();
                    let body = params.get_next(ast).unwrap();
                    // Default parameter expressions can contain nested leaf functions; they are visited
                    // before `body` enters its function-block scope.
                    walk(ast, change_cutoff, params, false, out);
                    let is_block = body.is_block(ast);
                    let (body_has_fn, body_has_assign) =
                        walk(ast, change_cutoff, body, is_block, out);
                    if is_block
                        && !body_has_fn
                        && body_has_assign
                        && change_cutoff.is_none_or(|cutoff| n.get_change_time(ast) > cutoff)
                    {
                        out.push((n, body));
                    }
                    return (true, false);
                }
                _ => {}
            }
            let mut has_fn = false;
            let mut has_assign =
                need_assign && DeadAssignmentsElimination::is_removable_assign_ast(ast, n);
            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                let next = c.get_next(ast);
                let (cf, ca) = walk(
                    ast,
                    change_cutoff,
                    c,
                    need_assign && !has_fn && !has_assign,
                    out,
                );
                has_fn |= cf;
                has_assign |= ca;
                child = next;
            }
            (has_fn, has_assign)
        }
        walk(ast, change_cutoff, n, false, out)
    }

    /// Rust-only (performance divergence): `collect_leaf_candidates` without the change cutoff,
    /// also listing every function it reaches (for `UnitStamps`).
    fn collect_unit_leaves(
        ast: &closure_rhino::node::Ast,
        n: NodeId,
        out: &mut Vec<(NodeId, NodeId)>,
        functions: &mut Vec<NodeId>,
    ) -> (bool, bool) {
        fn walk(
            ast: &closure_rhino::node::Ast,
            n: NodeId,
            need_assign: bool,
            out: &mut Vec<(NodeId, NodeId)>,
            functions: &mut Vec<NodeId>,
        ) -> (bool, bool) {
            let tokens = n.subtree_tokens(ast);
            if !tokens.may_have_function_or_class()
                && (!need_assign || !tokens.may_have_assignment())
            {
                return (false, false);
            }
            match n.get_token(ast) {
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
                | Token::DEBUGGER => return (false, false),
                Token::NAME => {
                    let Some(first) = n.get_first_child(ast) else {
                        return (false, false);
                    };
                    let mut has_fn = false;
                    let mut has_assign = false;
                    let mut c = Some(first);
                    while let Some(cur) = c {
                        let next = cur.get_next(ast);
                        let (cf, ca) = walk(
                            ast,
                            cur,
                            need_assign && !has_fn && !has_assign,
                            out,
                            functions,
                        );
                        has_fn |= cf;
                        has_assign |= ca;
                        c = next;
                    }
                    return (has_fn, has_assign);
                }
                Token::GETPROP | Token::OPTCHAIN_GETPROP => {
                    return match n.get_first_child(ast) {
                        Some(c) => walk(ast, c, need_assign, out, functions),
                        None => (false, false),
                    };
                }
                Token::FUNCTION => {
                    functions.push(n);
                    let fn_name = n.get_first_child(ast).unwrap();
                    let params = fn_name.get_next(ast).unwrap();
                    let body = params.get_next(ast).unwrap();
                    walk(ast, params, false, out, functions);
                    let is_block = body.is_block(ast);
                    let (body_has_fn, body_has_assign) = walk(ast, body, is_block, out, functions);
                    if is_block && !body_has_fn && body_has_assign {
                        out.push((n, body));
                    }
                    return (true, false);
                }
                _ => {}
            }
            let mut has_fn = false;
            let mut has_assign =
                need_assign && DeadAssignmentsElimination::is_removable_assign_ast(ast, n);
            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                let next = c.get_next(ast);
                let (cf, ca) = walk(
                    ast,
                    c,
                    need_assign && !has_fn && !has_assign,
                    out,
                    functions,
                );
                has_fn |= cf;
                has_assign |= ca;
                child = next;
            }
            (has_fn, has_assign)
        }
        walk(ast, n, false, out, functions)
    }

    /// Rust-only (performance divergence): returns whether `block` contains any nested `FUNCTION`
    /// node (so the enclosing IIFE is guaranteed not to be a leaf function in DAE).
    fn block_has_nested_function(ast: &Ast, block: NodeId) -> bool {
        if !block.subtree_tokens(ast).may_have_function_or_class() {
            return false;
        }
        let mut stack = Vec::new();
        let mut child = block.get_first_child(ast);
        while let Some(c) = child {
            if c.is_function(ast) {
                return true;
            }
            stack.push(c);
            child = c.get_next(ast);
        }
        while let Some(n) = stack.pop() {
            let mut c = n.get_first_child(ast);
            while let Some(cur) = c {
                if cur.is_function(ast) {
                    return true;
                }
                stack.push(cur);
                c = cur.get_next(ast);
            }
        }
        false
    }

    /// Rust-only (performance divergence): splits giant top-level IIFE statements (whose body
    /// contains nested functions, so the IIFE itself is not a DAE leaf) into per-statement
    /// `UnitCache` units in exact `NodeTraversal` order.
    fn push_split_units(ast: &Ast, stmt: NodeId, depth: u8, out: &mut Vec<NodeId>) {
        if depth < IIFE_SPLIT_MAX_DEPTH
            && (stmt.get_length(ast).max(0) as usize) >= IIFE_SPLIT_MIN_CHARS
            && let Some((call, assign_lhs)) = unwrap_iife_call(ast, stmt)
            && let Some(callee) = call.get_first_child(ast)
        {
            let callee_fn = callee_iife_function(ast, callee).and_then(|f| {
                let body = splittable_iife_body(ast, f)?;
                Self::block_has_nested_function(ast, body).then_some((f, body))
            });
            let mut any_splittable_arg = false;
            if callee_fn.is_none() {
                let mut arg = callee.get_next(ast);
                while let Some(a) = arg {
                    if a.is_function(ast)
                        && let Some(body) = splittable_iife_body(ast, a)
                        && Self::block_has_nested_function(ast, body)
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
                        Self::push_split_units(ast, cur, depth + 1, out);
                        s = cur.get_next(ast);
                    }
                } else {
                    out.push(callee);
                }
                let mut arg = callee.get_next(ast);
                while let Some(a) = arg {
                    if a.is_function(ast)
                        && let Some(body) = splittable_iife_body(ast, a)
                        && Self::block_has_nested_function(ast, body)
                    {
                        if let Some(params) = a.get_second_child(ast)
                            && params.has_children(ast)
                        {
                            out.push(params);
                        }
                        let mut s = body.get_first_child(ast);
                        while let Some(cur) = s {
                            Self::push_split_units(ast, cur, depth + 1, out);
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

    /// Rust-only (performance divergence): `collect_candidates` with the leaf functions of the
    /// units unchanged since the last run taken from their records (`DaeUnitRecord`); the others
    /// are walked (on worker threads when user-code volume justifies it). Giant top-level IIFEs
    /// are split into per-statement units so edits in one statement do not invalidate the whole IIFE.
    fn collect_candidates_with_unit_cache(
        compiler: &mut AbstractCompiler,
        root: NodeId,
    ) -> Vec<(NodeId, NodeId)> {
        use crate::unit_cache::UnitStamps;
        let change_cutoff = compiler.scope_change_cutoff();
        // Rust-only (performance divergence): when the compilation has many scripts (e.g.
        // multi-file projects with 32+ scripts), cache non-dominant scripts as whole-script units
        // instead of exploding them into tens of thousands of individual statement entries in
        // `UnitCache`. Dominant scripts (or single-script bundles) still split into statements /
        // IIFE sub-units for fine-grained invalidation and parallelism.
        let mut units = Vec::new();
        if root.is_root(&compiler.ast) {
            let mut scripts = Vec::new();
            let mut total_chars = 0usize;
            let mut child = root.get_first_child(&compiler.ast);
            while let Some(c) = child {
                let ch = c.get_length(&compiler.ast).max(0) as usize;
                total_chars = total_chars.saturating_add(ch);
                scripts.push((c, ch));
                child = c.get_next(&compiler.ast);
            }
            let many_scripts = scripts.len() >= 32;
            for (c, ch) in scripts {
                if c.is_script(&compiler.ast) {
                    if many_scripts && ch.saturating_mul(8) < total_chars {
                        if c.get_first_child(&compiler.ast).is_some() {
                            units.push(c);
                        }
                    } else {
                        let stmts = crate::parallel_parse::statement_units(&compiler.ast, c);
                        let raw_len = stmts.len();
                        for stmt in stmts {
                            let stmt_chars = stmt.get_length(&compiler.ast).max(0) as usize;
                            if should_split_cached_iife(stmt_chars, raw_len, total_chars) {
                                Self::push_split_units(&compiler.ast, stmt, 0, &mut units);
                            } else {
                                units.push(stmt);
                            }
                        }
                    }
                } else {
                    units.push(c);
                }
            }
        } else {
            let raw_units = crate::parallel_parse::statement_units(&compiler.ast, root);
            let raw_units_len = raw_units.len();
            let total_chars: usize = raw_units
                .iter()
                .map(|&stmt| stmt.get_length(&compiler.ast).max(0) as usize)
                .sum();
            units.reserve(raw_units_len);
            for stmt in raw_units {
                let stmt_chars = stmt.get_length(&compiler.ast).max(0) as usize;
                if should_split_cached_iife(stmt_chars, raw_units_len, total_chars) {
                    Self::push_split_units(&compiler.ast, stmt, 0, &mut units);
                } else {
                    units.push(stmt);
                }
            }
        }
        UnitStamps::refresh(compiler, root);
        let mut cache = std::mem::take(&mut compiler.dae_unit_cache);
        let verify = *UNIT_CACHE_MODE == UnitCacheMode::Verify;
        let kept: Vec<Option<(UnitStamps, DaeUnitRecord)>> = units
            .iter()
            .map(|&unit| {
                let current = cache.get(compiler, unit).is_some();
                cache.take(unit).filter(|_| current)
            })
            .collect();
        let stale: Vec<NodeId> = units
            .iter()
            .zip(&kept)
            .filter(|(_, kept)| verify || kept.is_none())
            .map(|(&unit, _)| unit)
            .collect();
        let walk = |ast: &Ast, unit: NodeId| {
            let mut leaves = Vec::new();
            let mut functions = Vec::new();
            Self::collect_unit_leaves(ast, unit, &mut leaves, &mut functions);
            (leaves.into_boxed_slice(), functions)
        };
        let stale_chars: usize = stale
            .iter()
            .map(|&u| u.get_length(&compiler.ast).max(0) as usize)
            .sum();
        let threads = if *crate::parallel_parse::PARALLEL_ANALYSIS != ParallelAnalysisMode::Off {
            crate::parallel_parse::parallel_thread_count_for_chars(
                stale.len(),
                2,
                stale_chars,
                500_000,
                8,
            )
        } else {
            1
        };
        let mut walked: Vec<(DaeUnitRecord, Vec<NodeId>)> = Vec::with_capacity(stale.len());
        if threads < 2 {
            let ast = &compiler.ast;
            for &unit in &stale {
                walked.push(walk(ast, unit));
            }
        } else {
            let ast = &compiler.ast;
            let max_items = stale.len().div_ceil((threads * 8).max(1)).clamp(1, 256);
            let max_chars = (stale_chars / (threads * 8).max(1)).clamp(64_000, 250_000);
            let runs = lpt_char_runs(stale.len(), max_items, max_chars, |i| {
                stale[i].get_length(ast).max(0) as usize
            });
            type WalkedRun = Vec<(DaeUnitRecord, Vec<NodeId>)>;
            let mut run_outs: Vec<Option<WalkedRun>> = (0..runs.len()).map(|_| None).collect();
            for batch in crate::parallel_parse::run_scoped_indexed(
                "closure-dae",
                threads,
                &runs,
                |_, &(run_idx, start, end)| {
                    let mut out = Vec::with_capacity(end - start);
                    for &unit in &stale[start..end] {
                        out.push(walk(ast, unit));
                    }
                    Some((run_idx, out))
                },
            ) {
                for (_, (run_idx, out)) in batch {
                    run_outs[run_idx] = Some(out);
                }
            }
            for out in run_outs {
                walked.extend(out.unwrap());
            }
        }
        let mut walked = walked.into_iter();
        let mut records = Vec::with_capacity(units.len());
        for (&unit, kept) in units.iter().zip(kept) {
            let entry = match kept {
                Some(kept) if !verify => kept,
                kept => {
                    let (leaves, functions) = walked.next().unwrap();
                    if let Some((_, kept)) = &kept {
                        assert!(
                            *kept == leaves,
                            "CLOSURE_RS_DAE_UNIT_CACHE=verify: the kept leaf functions of {} differ \
                             from a new walk\nkept {:?}\nnew  {:?}",
                            unit.to_string(&compiler.ast),
                            kept,
                            leaves
                        );
                    }
                    (UnitStamps::of(compiler, unit, &functions), leaves)
                }
            };
            records.push((unit, entry.0, entry.1));
        }
        let ast = &compiler.ast;
        let candidates: Vec<(NodeId, NodeId)> = records
            .iter()
            .flat_map(|(_, _, leaves)| leaves.iter().copied())
            .filter(|&(n, _)| change_cutoff.is_none_or(|cutoff| n.get_change_time(ast) > cutoff))
            .collect();
        if verify {
            let mut fresh = Vec::new();
            Self::collect_leaf_candidates(ast, change_cutoff, root, &mut fresh);
            assert!(
                candidates == fresh,
                "CLOSURE_RS_DAE_UNIT_CACHE=verify: split unit candidates differ from unsplit walk"
            );
        }
        cache.replace(records);
        compiler.dae_unit_cache = cache;
        candidates
    }

    /// Rust-only (performance divergence): `collect_leaf_candidates` of `root`, on worker threads
    /// for a large tree (gated by user-code size, with giant IIFEs split).
    fn collect_candidates(compiler: &AbstractCompiler, root: NodeId) -> Vec<(NodeId, NodeId)> {
        let ast = &compiler.ast;
        let change_cutoff = compiler.scope_change_cutoff();
        let root_chars = crate::parallel_parse::root_source_chars(ast, root);
        if *crate::parallel_parse::PARALLEL_ANALYSIS != ParallelAnalysisMode::Off
            && crate::parallel_parse::parallel_thread_count_for_chars(
                usize::MAX,
                2,
                root_chars,
                500_000,
                8,
            ) > 1
        {
            let raw_units = crate::parallel_parse::statement_units(ast, root);
            let mut units = Vec::with_capacity(raw_units.len());
            for stmt in raw_units {
                Self::push_split_units(ast, stmt, 0, &mut units);
            }
            let threads = crate::parallel_parse::parallel_thread_count_for_chars(
                units.len(),
                2,
                root_chars,
                500_000,
                8,
            );
            if threads > 1
                && let Some(candidates) = crate::parallel_parse::collect_in_unit_order(
                    "closure-dae",
                    threads,
                    &units,
                    |unit, out| {
                        Self::collect_leaf_candidates(ast, change_cutoff, unit, out);
                    },
                )
            {
                return candidates;
            }
        }
        let mut candidates = Vec::new();
        Self::collect_leaf_candidates(ast, change_cutoff, root, &mut candidates);
        candidates
    }

    /// Rust-only (performance divergence): computes exact dead-assignment edits for leaf function
    /// `fn_node` from `&Ast` alone (safe on worker threads, dropping CFG and liveness locally).
    /// Falls back to `DaePlan::NeedsSerial` when `FunctionVars::collect` declines or when a single
    /// CFG node has nested or multiple dead assignments whose removals could interact.
    fn analyze_function_readonly(
        ast: &Ast,
        convention: &dyn crate::coding_convention::CodingConvention,
        can_continue_after_errors: bool,
        fn_node: NodeId,
    ) -> DaePlan {
        // Rust-only (performance divergence): Java analyzes every such function. Most have simple
        // control flow and no dead assignment, which takes no graph and no scopes to find out.
        // `CLOSURE_RS_DAE_PARALLEL=verify` checks that nothing is removed from these.
        if *USE_STRUCTURED_LIVENESS && !may_have_dead_assignment(ast, fn_node) {
            return DaePlan::Clean;
        }
        let vars = match FunctionVars::collect_for_dae(ast, fn_node) {
            Some(CollectedVars::Vars(vars)) => vars,
            Some(CollectedVars::TooManyVars) => return DaePlan::TooManyVars,
            Some(CollectedVars::NoMerge) | None => return DaePlan::NeedsSerial,
        };
        let escaped = vars.escaped(convention);
        let cfg = ControlFlowAnalysis::compute_cfg_readonly(
            ast,
            can_continue_after_errors,
            fn_node,
            false,
            true,
        );
        let Some(borrowed) =
            PreparedLiveness::run_for_function_vars(ast, fn_node, &vars, &escaped, cfg, false)
        else {
            return DaePlan::NeedsSerial;
        };
        Self::collect_exact_dead_removals(ast, &vars, &borrowed)
    }

    fn apply_dead_removal(compiler: &mut AbstractCompiler, removal: DeadRemoval) {
        let n = removal.node;
        match removal.kind {
            DeadRemovalKind::IdentityAssign => {
                let r = n.get_last_child(compiler).unwrap();
                r.detach(compiler);
                n.replace_with(compiler, r);
                compiler.report_change_to_enclosing_scope(r);
            }
            DeadRemovalKind::SimpleAssign => {
                let parent = n.get_parent(compiler).unwrap();
                let rhs = n.get_last_child(compiler).unwrap();
                rhs.detach(compiler);
                n.replace_with(compiler, rhs);
                compiler.report_change_to_enclosing_scope(parent);
            }
            DeadRemovalKind::CompoundAssign => {
                let parent = n.get_parent(compiler).unwrap();
                let lhs = n.get_first_child(compiler).unwrap();
                let rhs = n.get_last_child(compiler).unwrap();
                rhs.detach(compiler);
                lhs.detach(compiler);
                let op_token = NodeUtil::get_op_from_assignment_op(compiler, n);
                let op = compiler.new_node_with_children2(op_token, lhs, rhs);
                n.replace_with(compiler, op);
                compiler.report_change_to_enclosing_scope(parent);
            }
            DeadRemovalKind::IncDecExprResult => {
                let parent = n.get_parent(compiler).unwrap();
                let number = IR::number(compiler, 0.0).srcref(compiler, n);
                let void_node = IR::void_node(compiler, number);
                n.replace_with(compiler, void_node);
                compiler.report_change_to_enclosing_scope(parent);
            }
            DeadRemovalKind::IncDecComma => {
                let parent = n.get_parent(compiler).unwrap();
                n.detach(compiler);
                compiler.report_change_to_enclosing_scope(parent);
            }
            DeadRemovalKind::IncDecVanillaFor => {
                let parent = n.get_parent(compiler).unwrap();
                let empty = IR::empty(compiler);
                n.replace_with(compiler, empty);
                compiler.report_change_to_enclosing_scope(parent);
            }
            DeadRemovalKind::DeclInit => {
                let parent = n.get_parent(compiler).unwrap();
                let rhs = n.get_first_child(compiler).unwrap();
                rhs.detach(compiler);
                IR::expr_result(compiler, rhs).insert_after(compiler, parent);
                rhs.get_parent(compiler).unwrap().srcref(compiler, rhs);
                compiler.report_change_to_enclosing_scope(parent);
            }
        }
    }

    /// Try to remove useless assignments from a control flow graph that has been annotated with
    /// liveness information.
    // port: DeadAssignmentsElimination#tryRemoveDeadAssignments
    fn try_remove_dead_assignments(
        &self,
        compiler: &mut AbstractCompiler,
        mut recorded: Option<&mut Vec<DeadRemoval>>,
    ) {
        let liveness = self.liveness.as_ref().unwrap();
        let cfg = liveness.get_cfg();
        let all_vars_in_fn = liveness.get_all_variables();
        for cfg_node in cfg.get_nodes() {
            let Some(n) = *cfg_node.get_value(cfg) else {
                continue;
            };
            let state = liveness.flow_state(cfg_node);
            match n.get_token(compiler) {
                Token::IF | Token::WHILE | Token::DO => {
                    let cond = NodeUtil::get_condition_expression(compiler, n).unwrap();
                    self.try_remove_assignment(
                        compiler,
                        cond,
                        state,
                        all_vars_in_fn,
                        recorded.as_deref_mut(),
                    );
                    continue;
                }
                Token::FOR | Token::FOR_IN | Token::FOR_OF | Token::FOR_AWAIT_OF => {
                    if n.is_vanilla_for(compiler) {
                        let cond = NodeUtil::get_condition_expression(compiler, n).unwrap();
                        self.try_remove_assignment(
                            compiler,
                            cond,
                            state,
                            all_vars_in_fn,
                            recorded.as_deref_mut(),
                        );
                    }
                    continue;
                }
                Token::SWITCH | Token::CASE | Token::RETURN => {
                    if n.has_children(compiler) {
                        let first = n.get_first_child(compiler).unwrap();
                        self.try_remove_assignment(
                            compiler,
                            first,
                            state,
                            all_vars_in_fn,
                            recorded.as_deref_mut(),
                        );
                    }
                    continue;
                    // TODO(user): case VAR: Remove var a=1;a=2;.....
                }
                _ => {}
            }

            self.try_remove_assignment(compiler, n, state, all_vars_in_fn, recorded.as_deref_mut());
        }
    }

    // port: DeadAssignmentsElimination#tryRemoveAssignment(NodeTraversal, Node, LinearFlowState, Map)
    fn try_remove_assignment(
        &self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        state: &LinearFlowState<LiveVariableLattice>,
        all_vars_in_fn: &IndexMap<JsString, VarId>,
        recorded: Option<&mut Vec<DeadRemoval>>,
    ) {
        self.try_remove_assignment_with_expr_root(compiler, n, n, state, all_vars_in_fn, recorded);
    }

    /// Determines if any local variables are dead after the instruction `n` and are assigned
    /// within the subtree of `n`. Removes those assignments if there are any.
    // port: DeadAssignmentsElimination#tryRemoveAssignment(NodeTraversal, Node, Node, LinearFlowState, Map)
    #[allow(clippy::too_many_arguments)]
    fn try_remove_assignment_with_expr_root(
        &self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        expr_root: NodeId,
        state: &LinearFlowState<LiveVariableLattice>,
        all_vars_in_fn: &IndexMap<JsString, VarId>,
        mut recorded: Option<&mut Vec<DeadRemoval>>,
    ) {
        let parent = n.get_parent(compiler).unwrap();
        let is_declaration_node = NodeUtil::is_name_declaration(compiler, Some(parent));

        if NodeUtil::is_assignment_op(compiler, n)
            || n.is_inc(compiler)
            || n.is_dec(compiler)
            || is_declaration_node
        {
            if parent.is_const(compiler) {
                // Removing the RHS of a const produces as invalid AST.
                return;
            }

            let lhs = if is_declaration_node {
                n
            } else {
                n.get_first_child(compiler).unwrap()
            };
            let mut rhs = NodeUtil::get_r_value_of_l_value(compiler, lhs);

            // Recurse first. Example: dead_x = dead_y = 1; We try to clean up dead_y
            // first.
            if let Some(r) = rhs {
                self.try_remove_assignment_with_expr_root(
                    compiler,
                    r,
                    expr_root,
                    state,
                    all_vars_in_fn,
                    recorded.as_deref_mut(),
                );
                rhs = NodeUtil::get_r_value_of_l_value(compiler, lhs);
            }

            // Multiple declarations should be processed from right-to-left to ensure side-effects
            // are run in the correct order.
            if is_declaration_node && lhs.get_next(compiler).is_some() {
                let next = lhs.get_next(compiler).unwrap();
                self.try_remove_assignment_with_expr_root(
                    compiler,
                    next,
                    expr_root,
                    state,
                    all_vars_in_fn,
                    recorded.as_deref_mut(),
                );
            }

            // Ignore declarations that don't initialize a value. Dead code removal will kill those
            // nodes. Also ignore the var declaration if it's in a for-loop instantiation since
            // there's not a safe place to move the side-effects.
            if is_declaration_node
                && (rhs.is_none()
                    || NodeUtil::is_any_for(compiler, parent.get_parent(compiler).unwrap()))
            {
                return;
            }

            if !lhs.is_name(compiler) {
                return; // Not a local variable assignment.
            }
            let name = lhs.get_string_ref(compiler);
            let Some(&var) = all_vars_in_fn.get(name) else {
                return;
            };

            let liveness = self.liveness.as_ref().unwrap();
            let index = liveness.get_var_index(name);
            if liveness.ordered_escaped_bits().get(index) {
                return; // Local variable that might be escaped due to closures.
            }

            // If we have an identity assignment such as a=a, always remove it
            // regardless of what the liveness results because it
            // does not change the result afterward.
            if let Some(r) = rhs
                && r.is_name(compiler)
                && r.get_string_ref(compiler) == &var.get_name(compiler)
                && n.is_assign(compiler)
            {
                if let Some(log) = recorded.as_deref_mut() {
                    log.push(DeadRemoval {
                        node: n,
                        kind: DeadRemovalKind::IdentityAssign,
                    });
                }
                r.detach(compiler);
                n.replace_with(compiler, r);
                compiler.report_change_to_enclosing_scope(r);
                return;
            }

            if state.get_out().is_live(index) {
                return; // Variable not dead.
            }

            let var_name = var.get_name(compiler);
            if state.get_in().is_live(index)
                && Self::is_variable_still_live_within_expression_ast(
                    &compiler.ast,
                    n,
                    expr_root,
                    &var_name,
                )
            {
                // The variable is killed here but it is also live before it.
                // This is possible if we have say:
                //    if (X = a && a = C) {..} ; .......; a = S;
                // In this case we are safe to remove "a = C" because it is dead.
                // However if we have:
                //    if (a = C && X = a) {..} ; .......; a = S;
                // removing "a = C" is NOT correct, although the live set at the node
                // is exactly the same.
                // TODO(user): We need more fine grain CFA or we need to keep track
                // of GEN sets when we recurse here.
                return;
            }

            let kind = if n.is_assign(compiler) {
                let rhs = rhs.unwrap();
                rhs.detach(compiler);
                n.replace_with(compiler, rhs);
                DeadRemovalKind::SimpleAssign
            } else if NodeUtil::is_assignment_op(compiler, n) {
                let rhs = rhs.unwrap();
                rhs.detach(compiler);
                lhs.detach(compiler);
                let op_token = NodeUtil::get_op_from_assignment_op(compiler, n);
                let op = compiler.new_node_with_children2(op_token, lhs, rhs);
                n.replace_with(compiler, op);
                DeadRemovalKind::CompoundAssign
            } else if n.is_inc(compiler) || n.is_dec(compiler) {
                if parent.is_expr_result(compiler) {
                    let number = IR::number(compiler, 0.0).srcref(compiler, n);
                    let void_node = IR::void_node(compiler, number);
                    n.replace_with(compiler, void_node);
                    DeadRemovalKind::IncDecExprResult
                } else if n.is_comma(compiler) && Some(n) != parent.get_last_child(compiler) {
                    n.detach(compiler);
                    DeadRemovalKind::IncDecComma
                } else if parent.is_vanilla_for(compiler)
                    && NodeUtil::get_condition_expression(compiler, parent) != Some(n)
                {
                    let empty = IR::empty(compiler);
                    n.replace_with(compiler, empty);
                    DeadRemovalKind::IncDecVanillaFor
                } else {
                    // Cannot replace x = a++ with x = a because that's not valid
                    // when a is not a number.
                    return;
                }
            } else if is_declaration_node {
                let rhs = rhs.unwrap();
                rhs.detach(compiler);
                IR::expr_result(compiler, rhs).insert_after(compiler, parent);
                rhs.get_parent(compiler).unwrap().srcref(compiler, rhs);
                DeadRemovalKind::DeclInit
            } else {
                // Not reachable.
                panic!("Unknown statement");
            };

            if let Some(log) = recorded.as_deref_mut() {
                log.push(DeadRemoval { node: n, kind });
            }
            compiler.report_change_to_enclosing_scope(parent);
        } else {
            let mut c = n.get_first_child(compiler);
            while let Some(cur) = c {
                let next = cur.get_next(compiler);
                if !ControlFlowGraph::is_entering_new_cfg_node(compiler, cur) {
                    self.try_remove_assignment_with_expr_root(
                        compiler,
                        cur,
                        expr_root,
                        state,
                        all_vars_in_fn,
                        recorded.as_deref_mut(),
                    );
                }
                c = next;
            }
        }
    }

    /// Given a variable, node n in the tree and a sub-tree denoted by exprRoot as the root, this
    /// function returns true if there exists a read of that variable before a write to that
    /// variable that is evaluated after n.
    ///
    /// For example, suppose the node is x = 1:
    ///
    /// ```text
    /// y = 1, x = 1; // false, there is no reads at all.
    /// y = 1, x = 1, print(x) // true, there is a read after n.
    /// y = 1, x = 1, x = 2, print(x) // false, there is a read after n but it is after a write.
    /// [y = x] = (x = 1, obj) // true, the pattern is evaluated after the right-hand side.
    /// ```
    // port: DeadAssignmentsElimination#isVariableStillLiveWithinExpression
    fn is_variable_still_live_within_expression_ast(
        ast: &Ast,
        mut n: NodeId,
        expr_root: NodeId,
        variable: &JsString,
    ) -> bool {
        while n != expr_root {
            let parent = n.get_parent(ast).unwrap();
            let state = if parent.is_hook(ast) {
                // If the current node is the condition, check each following branch. Otherwise it
                // is a conditional branch and the other branch can be ignored.
                if Some(n) == parent.get_first_child(ast) {
                    Self::check_hook_branch_read_before_kill_ast(
                        ast,
                        n.get_next(ast).unwrap(),
                        parent.get_last_child(ast).unwrap(),
                        variable,
                    )
                } else {
                    VariableLiveness::MAYBE_LIVE
                }
            } else {
                Self::is_variable_read_before_kill_in_siblings_ast(
                    ast,
                    EvaluationOrder::get_next_evaluated_sibling(ast, n),
                    variable,
                )
            };

            // If we see a READ or KILL there is no need to continue.
            if state == VariableLiveness::READ {
                return true;
            } else if state == VariableLiveness::KILL {
                return false;
            }
            n = parent;
        }
        false
    }

    /// Give an expression and a variable. It returns READ, if the first reference of that
    /// variable is a read. It returns KILL, if the first reference of that variable is an
    /// assignment. It returns MAY_LIVE otherwise.
    // port: DeadAssignmentsElimination#isVariableReadBeforeKill
    fn is_variable_read_before_kill_ast(
        ast: &Ast,
        n: NodeId,
        variable: &JsString,
    ) -> VariableLiveness {
        if ControlFlowGraph::is_entering_new_cfg_node(ast, n) {
            // Not a FUNCTION
            return VariableLiveness::MAYBE_LIVE;
        }

        if n.is_name(ast) && variable == n.get_string_ref(ast) {
            let parent = n.get_parent(ast).unwrap();
            if NodeUtil::is_name_decl_or_simple_assign_lhs(ast, n, parent) {
                check_state!(parent.is_assign(ast), "%s", parent.to_string(ast));
                // The expression to which the assignment is made is evaluated before
                // the RHS is evaluated (normal left to right evaluation) but the KILL
                // occurs after the RHS is evaluated.
                let rhs = n.get_next(ast).unwrap();
                let state = Self::is_variable_read_before_kill_ast(ast, rhs, variable);
                if state == VariableLiveness::READ {
                    return state;
                }
                return VariableLiveness::KILL;
            } else {
                return VariableLiveness::READ;
            }
        }

        if n.is_hook(ast) {
            let first = Self::is_variable_read_before_kill_ast(
                ast,
                n.get_first_child(ast).unwrap(),
                variable,
            );
            if first != VariableLiveness::MAYBE_LIVE {
                return first;
            }
            return Self::check_hook_branch_read_before_kill_ast(
                ast,
                n.get_second_child(ast).unwrap(),
                n.get_last_child(ast).unwrap(),
                variable,
            );
        }

        Self::is_variable_read_before_kill_in_siblings_ast(
            ast,
            EvaluationOrder::get_first_evaluated_child(ast, n),
            variable,
        )
    }

    /// Returns the liveness of the variable before evaluating `first` and all of the siblings
    /// evaluated after it, in evaluation order.
    ///
    /// A KILL in a conditionally evaluated child (see `EvaluationOrder::is_conditional_child`)
    /// might not happen, so it does not end the search. A later READ in an unconditionally
    /// evaluated sibling still makes the variable live, e.g. a computed key in
    /// `[{[x]: y} = (x = 1)] = arr`, which is evaluated even when the default value is not.
    ///
    /// The parent must not be a HOOK, whose arms are not both evaluated. For every other parent,
    /// the conditional children are all evaluated or all skipped together (e.g. the arguments of
    /// `f?.(x = 1, x)`), so a READ in a conditional child evaluated after a conditional KILL
    /// always follows the KILL and is ignored.
    // port: DeadAssignmentsElimination#isVariableReadBeforeKillInSiblings
    fn is_variable_read_before_kill_in_siblings_ast(
        ast: &Ast,
        first: Option<NodeId>,
        variable: &JsString,
    ) -> VariableLiveness {
        let mut killed_conditionally = false;
        let mut child = first;
        while let Some(cur) = child {
            let is_conditional = EvaluationOrder::is_conditional_child(ast, cur);
            if killed_conditionally && is_conditional {
                child = EvaluationOrder::get_next_evaluated_sibling(ast, cur);
                continue;
            }
            let state = Self::is_variable_read_before_kill_ast(ast, cur, variable);
            if state == VariableLiveness::READ {
                return state;
            } else if state == VariableLiveness::KILL {
                if !is_conditional {
                    return state;
                }
                killed_conditionally = true;
            }
            child = EvaluationOrder::get_next_evaluated_sibling(ast, cur);
        }
        VariableLiveness::MAYBE_LIVE
    }

    // port: DeadAssignmentsElimination#checkHookBranchReadBeforeKill
    fn check_hook_branch_read_before_kill_ast(
        ast: &Ast,
        true_case: NodeId,
        false_case: NodeId,
        variable: &JsString,
    ) -> VariableLiveness {
        let v1 = Self::is_variable_read_before_kill_ast(ast, true_case, variable);
        let v2 = Self::is_variable_read_before_kill_ast(ast, false_case, variable);
        // With a hook it is unknown which branch will run, so
        // we must be conservative.  A read by either is a READ, and
        // a KILL is only considered if both KILL.
        if v1 == VariableLiveness::READ || v2 == VariableLiveness::READ {
            VariableLiveness::READ
        } else if v1 == VariableLiveness::KILL && v2 == VariableLiveness::KILL {
            VariableLiveness::KILL
        } else {
            VariableLiveness::MAYBE_LIVE
        }
    }

    /// Rust-only (performance divergence): exact read-only dead-assignment target collector run on
    /// worker threads before dropping `BorrowedLiveness` on the same worker thread.
    fn collect_exact_dead_removals(
        ast: &Ast,
        vars: &FunctionVars,
        liveness: &crate::live_variables_analysis::BorrowedLiveness,
    ) -> DaePlan {
        let mut name_bits = 0u64;
        for name in vars.all.keys() {
            name_bits |= 1u64 << (name.hash_bits_u32() & 63);
        }

        #[allow(clippy::too_many_arguments)]
        fn collect_in_expr(
            ast: &Ast,
            n: NodeId,
            parent: NodeId,
            expr_root: NodeId,
            cfg_node: DiGraphNode,
            vars: &FunctionVars,
            name_bits: u64,
            liveness: &crate::live_variables_analysis::BorrowedLiveness,
            inside_assign_or_decl: bool,
            cfg_node_targets: &mut usize,
            out: &mut Vec<DeadRemoval>,
        ) -> Result<(), ()> {
            let token = n.get_token(ast);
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
                    if let Some(c) = n.get_first_child(ast) {
                        return collect_in_expr(
                            ast,
                            c,
                            n,
                            expr_root,
                            cfg_node,
                            vars,
                            name_bits,
                            liveness,
                            inside_assign_or_decl,
                            cfg_node_targets,
                            out,
                        );
                    }
                    return Ok(());
                }
                _ => {}
            }
            let is_decl = NodeUtil::is_name_declaration(ast, Some(parent));
            if NodeUtil::is_assignment_op(ast, n)
                || matches!(token, Token::INC | Token::DEC)
                || is_decl
            {
                if parent.is_const(ast) {
                    return Ok(());
                }
                let lhs = if is_decl {
                    n
                } else {
                    n.get_first_child(ast).unwrap()
                };
                let rhs = NodeUtil::get_r_value_of_l_value(ast, lhs);
                if let Some(r) = rhs {
                    let r_parent = if is_decl { lhs } else { n };
                    collect_in_expr(
                        ast,
                        r,
                        r_parent,
                        expr_root,
                        cfg_node,
                        vars,
                        name_bits,
                        liveness,
                        true,
                        cfg_node_targets,
                        out,
                    )?;
                }
                if is_decl && let Some(next) = lhs.get_next(ast) {
                    collect_in_expr(
                        ast,
                        next,
                        parent,
                        expr_root,
                        cfg_node,
                        vars,
                        name_bits,
                        liveness,
                        true,
                        cfg_node_targets,
                        out,
                    )?;
                }
                if is_decl
                    && (rhs.is_none() || NodeUtil::is_any_for(ast, parent.get_parent(ast).unwrap()))
                {
                    return Ok(());
                }
                if !lhs.is_name(ast) {
                    return Ok(());
                }
                let name = lhs.get_string_ref(ast);
                if (name_bits & (1u64 << (name.hash_bits_u32() & 63))) == 0 {
                    return Ok(());
                }
                let Some(&idx) = vars.all.get(name) else {
                    return Ok(());
                };
                let index = idx as i32;
                if liveness.is_ordered_escaped(index) {
                    return Ok(());
                }
                let kind = if let Some(r) = rhs
                    && r.is_name(ast)
                    && r.get_string_ref(ast) == name
                    && n.is_assign(ast)
                {
                    Some(DeadRemovalKind::IdentityAssign)
                } else if liveness.is_live_out(cfg_node, index)
                    || (liveness.is_live_in(cfg_node, index)
                        && DeadAssignmentsElimination::is_variable_still_live_within_expression_ast(
                            ast, n, expr_root, name,
                        ))
                {
                    None
                } else if n.is_assign(ast) {
                    Some(DeadRemovalKind::SimpleAssign)
                } else if NodeUtil::is_assignment_op(ast, n) {
                    Some(DeadRemovalKind::CompoundAssign)
                } else if n.is_inc(ast) || n.is_dec(ast) {
                    if parent.is_expr_result(ast) {
                        Some(DeadRemovalKind::IncDecExprResult)
                    } else if n.is_comma(ast) && Some(n) != parent.get_last_child(ast) {
                        Some(DeadRemovalKind::IncDecComma)
                    } else if parent.is_vanilla_for(ast)
                        && NodeUtil::get_condition_expression(ast, parent) != Some(n)
                    {
                        Some(DeadRemovalKind::IncDecVanillaFor)
                    } else {
                        None
                    }
                } else if is_decl {
                    Some(DeadRemovalKind::DeclInit)
                } else {
                    None
                };
                if let Some(kind) = kind {
                    if inside_assign_or_decl || *cfg_node_targets > 0 {
                        return Err(());
                    }
                    *cfg_node_targets += 1;
                    out.push(DeadRemoval { node: n, kind });
                }
                return Ok(());
            }
            let mut err = false;
            ControlFlowGraph::any_same_cfg_child(ast, n, |cur| {
                if collect_in_expr(
                    ast,
                    cur,
                    n,
                    expr_root,
                    cfg_node,
                    vars,
                    name_bits,
                    liveness,
                    inside_assign_or_decl,
                    cfg_node_targets,
                    out,
                )
                .is_err()
                {
                    err = true;
                    true
                } else {
                    false
                }
            });
            if err { Err(()) } else { Ok(()) }
        }

        let cfg = liveness.cfg();
        let mut removals = Vec::new();
        for id in 0..cfg.get_node_count() {
            let cfg_node = DiGraphNode(id);
            let Some(n) = *cfg_node.get_value(cfg) else {
                continue;
            };
            let target = match n.get_token(ast) {
                Token::IF | Token::WHILE | Token::DO => {
                    NodeUtil::get_condition_expression(ast, n).unwrap()
                }
                Token::FOR | Token::FOR_IN | Token::FOR_OF | Token::FOR_AWAIT_OF => {
                    if n.is_vanilla_for(ast) {
                        NodeUtil::get_condition_expression(ast, n).unwrap()
                    } else {
                        continue;
                    }
                }
                Token::SWITCH | Token::CASE | Token::RETURN => {
                    if let Some(first) = n.get_first_child(ast) {
                        first
                    } else {
                        continue;
                    }
                }
                _ => n,
            };
            let Some(target_parent) = target.get_parent(ast) else {
                continue;
            };
            let mut cfg_node_targets = 0usize;
            if collect_in_expr(
                ast,
                target,
                target_parent,
                target,
                cfg_node,
                vars,
                name_bits,
                liveness,
                false,
                &mut cfg_node_targets,
                &mut removals,
            )
            .is_err()
            {
                return DaePlan::NeedsSerial;
            }
        }
        if removals.is_empty() {
            DaePlan::Clean
        } else {
            DaePlan::Apply(removals)
        }
    }
}

impl CompilerPass for DeadAssignmentsElimination {
    // port: DeadAssignmentsElimination#process
    fn process(&mut self, compiler: &mut AbstractCompiler, _externs: NodeId, root: NodeId) {
        // checkNotNull(externs) and checkNotNull(root): a NodeId is never null.
        check_state!(compiler.get_life_cycle_stage().is_normalized());
        // Rust-only (performance divergence): collect eligible leaf functions directly without
        // creating scopes for unchanged or non-leaf functions. Compute exact dead-assignment
        // removal plans on `&Ast` workers (gated by user-code size), then apply edits serially in
        // exact post-order.
        let candidates = if *UNIT_CACHE_MODE == UnitCacheMode::Off {
            Self::collect_candidates(compiler, root)
        } else {
            Self::collect_candidates_with_unit_cache(compiler, root)
        };
        if candidates.is_empty() {
            return;
        }
        let can_continue_after_errors = compiler.get_options().can_continue_after_errors();
        let mut scope_creator = SyntacticScopeCreator::new();
        let mut scope_memo = IndexMap::default();
        let global_mode = *crate::parallel_parse::PARALLEL_ANALYSIS;
        let dae_mode = *DAE_PARALLEL_MODE;
        if global_mode == ParallelAnalysisMode::Off || dae_mode == DaeParallelMode::Off {
            for (fn_node, body) in candidates {
                let fn_scope = ensure_ancestor_scope(
                    compiler,
                    &mut scope_creator,
                    &mut scope_memo,
                    root,
                    fn_node,
                );
                let block_scope = scope_creator.create_scope(compiler, body, Some(fn_scope));
                if MAX_VARIABLES_TO_ANALYZE
                    < block_scope.get_var_count(compiler) + fn_scope.get_var_count(compiler)
                {
                    continue;
                }
                let all_vars = NodeUtil::get_all_vars_declared_in_function(
                    compiler,
                    &mut scope_creator,
                    fn_scope,
                );
                let prepared = PreparedLiveness::new(
                    compiler,
                    fn_scope,
                    Some(block_scope),
                    &mut scope_creator,
                    all_vars,
                );
                let cfg = ControlFlowAnalysis::compute_cfg_readonly(
                    &compiler.ast,
                    can_continue_after_errors,
                    fn_node,
                    false,
                    true,
                );
                let mut liveness = prepared.into_analysis(cfg);
                liveness.analyze_readonly(&compiler.ast);
                self.liveness = Some(liveness);
                self.try_remove_dead_assignments(compiler, None);
                self.liveness = None;
            }
            return;
        }
        let verify_dae = dae_mode == DaeParallelMode::Verify;
        let verify_global = global_mode == ParallelAnalysisMode::Verify;
        let verify = verify_dae || verify_global;

        let work_chars: usize = candidates
            .iter()
            .map(|&(fn_node, _)| fn_node.get_length(&compiler.ast).max(0) as usize)
            .sum();
        let threads = crate::parallel_parse::parallel_thread_count_for_chars(
            candidates.len(),
            64,
            work_chars,
            250_000,
            8,
        );
        let mut plans: Vec<DaePlan> = (0..candidates.len())
            .map(|_| DaePlan::NeedsSerial)
            .collect();
        {
            let ast = &compiler.ast;
            let convention = compiler.get_coding_convention();
            if threads < 2 {
                for (idx, &(fn_node, _)) in candidates.iter().enumerate() {
                    plans[idx] = crate::parallel_parse::catch_unwind_quietly(|| {
                        Self::analyze_function_readonly(
                            ast,
                            convention,
                            can_continue_after_errors,
                            fn_node,
                        )
                    })
                    .unwrap_or(DaePlan::NeedsSerial);
                }
            } else {
                let order = lpt_indices(candidates.len(), |i| {
                    candidates[i].0.get_length(ast).max(0) as usize
                });
                for batch in crate::parallel_parse::run_scoped_indexed(
                    "closure-dae",
                    threads,
                    &order,
                    |_, &cand_idx| {
                        let (fn_node, _) = candidates[cand_idx];
                        let plan = crate::parallel_parse::catch_unwind_quietly(|| {
                            Self::analyze_function_readonly(
                                ast,
                                convention,
                                can_continue_after_errors,
                                fn_node,
                            )
                        })
                        .unwrap_or(DaePlan::NeedsSerial);
                        Some((cand_idx, plan))
                    },
                ) {
                    for (_, (cand_idx, plan)) in batch {
                        plans[cand_idx] = plan;
                    }
                }
            }
        }

        if verify {
            for ((fn_node, body), plan) in candidates.into_iter().zip(plans) {
                let fn_scope = ensure_ancestor_scope(
                    compiler,
                    &mut scope_creator,
                    &mut scope_memo,
                    root,
                    fn_node,
                );
                let block_scope = scope_creator.create_scope(compiler, body, Some(fn_scope));
                if verify_global && !matches!(plan, DaePlan::NeedsSerial | DaePlan::TooManyVars) {
                    let all_vars = NodeUtil::get_all_vars_declared_in_function(
                        compiler,
                        &mut scope_creator,
                        fn_scope,
                    );
                    let mut escaped = IndexSet::default();
                    crate::data_flow_analysis::compute_escaped(
                        compiler,
                        fn_scope,
                        &mut escaped,
                        &mut scope_creator,
                        all_vars.get_all_variables(),
                    );
                    FunctionVars::collect(&compiler.ast, fn_node)
                        .unwrap()
                        .verify(
                            compiler,
                            &all_vars,
                            Some((
                                fn_scope.get_var_count(compiler),
                                block_scope.get_var_count(compiler),
                            )),
                            &escaped,
                        );
                }
                let too_many = MAX_VARIABLES_TO_ANALYZE
                    < block_scope.get_var_count(compiler) + fn_scope.get_var_count(compiler);
                if too_many {
                    check_state!(
                        !matches!(plan, DaePlan::Apply(_)),
                        "CLOSURE_RS_DAE_PARALLEL=verify: expected TooManyVars for %s",
                        fn_node.to_string(&compiler.ast)
                    );
                    continue;
                }
                check_state!(
                    !matches!(plan, DaePlan::TooManyVars),
                    "CLOSURE_RS_DAE_PARALLEL=verify: unexpected TooManyVars for %s",
                    fn_node.to_string(&compiler.ast)
                );
                let all_vars = NodeUtil::get_all_vars_declared_in_function(
                    compiler,
                    &mut scope_creator,
                    fn_scope,
                );
                let prepared = PreparedLiveness::new(
                    compiler,
                    fn_scope,
                    Some(block_scope),
                    &mut scope_creator,
                    all_vars,
                );
                let cfg = ControlFlowAnalysis::compute_cfg_readonly(
                    &compiler.ast,
                    can_continue_after_errors,
                    fn_node,
                    false,
                    true,
                );
                let mut liveness = prepared.into_analysis(cfg);
                liveness.analyze_readonly(&compiler.ast);
                self.liveness = Some(liveness);
                let mut recorded = Vec::new();
                self.try_remove_dead_assignments(compiler, Some(&mut recorded));
                self.liveness = None;
                match plan {
                    DaePlan::Clean => {
                        check_state!(
                            recorded.is_empty(),
                            "CLOSURE_RS_DAE_PARALLEL=verify: worker marked %s Clean but serial removed %s assignments",
                            fn_node.to_string(&compiler.ast),
                            recorded.len()
                        );
                    }
                    DaePlan::Apply(planned) => {
                        check_state!(
                            recorded == planned,
                            "CLOSURE_RS_DAE_PARALLEL=verify: worker plan differed from serial removals for %s",
                            fn_node.to_string(&compiler.ast)
                        );
                    }
                    DaePlan::TooManyVars | DaePlan::NeedsSerial => {}
                }
            }
            return;
        }

        for ((fn_node, body), plan) in candidates.into_iter().zip(plans) {
            match plan {
                DaePlan::TooManyVars | DaePlan::Clean => {}
                DaePlan::Apply(removals) => {
                    for removal in removals {
                        Self::apply_dead_removal(compiler, removal);
                    }
                }
                DaePlan::NeedsSerial => {
                    let fn_scope = ensure_ancestor_scope(
                        compiler,
                        &mut scope_creator,
                        &mut scope_memo,
                        root,
                        fn_node,
                    );
                    let block_scope = scope_creator.create_scope(compiler, body, Some(fn_scope));
                    if MAX_VARIABLES_TO_ANALYZE
                        < block_scope.get_var_count(compiler) + fn_scope.get_var_count(compiler)
                    {
                        continue;
                    }
                    let all_vars = NodeUtil::get_all_vars_declared_in_function(
                        compiler,
                        &mut scope_creator,
                        fn_scope,
                    );
                    let prepared = PreparedLiveness::new(
                        compiler,
                        fn_scope,
                        Some(block_scope),
                        &mut scope_creator,
                        all_vars,
                    );
                    let cfg = ControlFlowAnalysis::compute_cfg_readonly(
                        &compiler.ast,
                        can_continue_after_errors,
                        fn_node,
                        false,
                        true,
                    );
                    let mut liveness = prepared.into_analysis(cfg);
                    liveness.analyze_readonly(&compiler.ast);
                    self.liveness = Some(liveness);
                    self.try_remove_dead_assignments(compiler, None);
                    self.liveness = None;
                }
            }
        }
    }
}

impl Callback for DeadAssignmentsElimination {
    // port: NodeTraversal.AbstractCfgCallback#shouldTraverse
    fn should_traverse(
        &mut self,
        _t: &mut NodeTraversal<'_>,
        _n: NodeId,
        _parent: Option<NodeId>,
    ) -> bool {
        true
    }

    // port: DeadAssignmentsElimination#visit
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, _parent: Option<NodeId>) {
        if self.function_stack.is_empty() {
            return;
        }
        if n.is_function(t) {
            self.function_stack.front_mut().unwrap().contains_function = true;
        } else if self.is_removable_assign(t.get_compiler(), n) {
            self.function_stack
                .front_mut()
                .unwrap()
                .contains_removable_assign = true;
        }
    }

    fn as_scoped_callback(&mut self) -> Option<&mut dyn ScopedCallback> {
        Some(self)
    }
}

impl ScopedCallback for DeadAssignmentsElimination {
    // port: NodeTraversal.AbstractCfgCallback#enterScope
    fn enter_scope(&mut self, t: &mut NodeTraversal<'_>) {
        let current_scope_root = check_not_null!(t.get_scope_root());
        if NodeUtil::is_valid_cfg_root(t, current_scope_root) {
            self.cfgs.push_front(current_scope_root);
        }
        self.enter_scope_with_cfg(t);
    }

    // port: NodeTraversal.AbstractCfgCallback#exitScope
    fn exit_scope(&mut self, t: &mut NodeTraversal<'_>) {
        self.exit_scope_with_cfg(t);
        let current_scope_root = check_not_null!(t.get_scope_root());
        if NodeUtil::is_valid_cfg_root(t, current_scope_root) {
            check_not_null!(self.cfgs.pop_front());
        }
    }
}

// The current liveness of the variable
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(clippy::upper_case_acronyms)]
enum VariableLiveness {
    MAYBE_LIVE, // May be still live in the current expression tree.
    READ,       // Known there is a read left of it.
    KILL,       // Known there is a write before any read.
}
