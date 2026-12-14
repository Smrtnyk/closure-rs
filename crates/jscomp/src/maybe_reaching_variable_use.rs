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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit ab8910a:
//   src/com/google/javascript/jscomp/MaybeReachingVariableUse.java.

use crate::graph::{
    adjacency_graph::AdjacencyGraph,
    di_graph::{DiGraph, DiGraphNode},
    graph::{Graph, GraphEdge},
    graph_node::GraphNode,
};
use crate::{
    AbstractCompiler,
    control_flow_graph::{Branch, ControlFlowGraph},
    data_flow_analysis::{
        DataFlowAnalysis, DataFlowAnalysisState, FlowJoiner, LatticeEquals, MAX_STEPS_PER_NODE,
        UniqueQueue,
    },
    must_be_reaching_variable_def::PreparedMustDef,
    node_util::NodeUtil,
    var::VarId,
};
use closure_rhino::fast_hash::{IndexMap, IndexSet};
use closure_rhino::{
    check_not_null, check_state,
    hamt_pmap::HamtPMap,
    js_string::JsString,
    node::{Ast, NodeId},
    token::Token,
};
use std::sync::LazyLock;

#[derive(Clone, Copy, PartialEq, Eq)]
enum DenseMaybeUseMode {
    Off,
    On,
    Verify,
}

/// `CLOSURE_RS_DENSE_MAYBE_USE=off` disables the exact dense `{Empty, One(cfg_node), Many}`
/// lattice in `BorrowedReachingUses`; `=verify` runs both dense and legacy `HamtPMap` lattices
/// and asserts exact `has_single_use` parity on every CFG node and variable.
static DENSE_MAYBE_USE_MODE: LazyLock<DenseMaybeUseMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_DENSE_MAYBE_USE").as_deref() {
            Ok("off") => DenseMaybeUseMode::Off,
            Ok("verify") => DenseMaybeUseMode::Verify,
            _ => DenseMaybeUseMode::On,
        },
    );

pub(crate) fn dense_maybe_use_needs_legacy() -> bool {
    *DENSE_MAYBE_USE_MODE != DenseMaybeUseMode::On
}

/// Exact homomorphic abstraction of `Powerset(CfgNode)` for `has_single_use`:
/// `USE_EMPTY` = empty set, `0..USE_MANY` = singleton `{DiGraphNode(id)}`, `USE_MANY` = `|S| >= 2`.
const USE_EMPTY: u32 = u32::MAX;
const USE_MANY: u32 = u32::MAX - 1;

#[inline]
fn join_use_slot(dst: &mut u32, src: u32) {
    let d = *dst;
    if src == USE_EMPTY || d == USE_MANY || d == src {
        return;
    }
    *dst = if d == USE_EMPTY { src } else { USE_MANY };
}
/// A variable with one reaching read needs only its CFG node. A second distinct
/// node promotes it to the same persistent set used for larger unions.
#[derive(Clone, PartialEq)]
enum UseSites {
    One(NodeId),
    Several(HamtPMap<NodeId, NodeId>),
}

impl UseSites {
    fn with_node(&self, node: NodeId) -> Self {
        match self {
            Self::One(first) if *first == node => Self::One(node),
            Self::One(first) => {
                Self::Several(HamtPMap::empty().plus(*first, *first).plus(node, node))
            }
            Self::Several(sites) => Self::Several(sites.plus(node, node)),
        }
    }

    fn union(&self, other: &Self) -> Self {
        match (self, other) {
            (Self::One(node), sites) | (sites, Self::One(node)) => sites.with_node(*node),
            (Self::Several(a), Self::Several(b)) => {
                Self::Several(a.union_with(b, |node, _, _| *node))
            }
        }
    }

    fn equivalent(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Several(a), Self::Several(b)) => a.equivalent(b, PartialEq::eq),
            _ => self == other,
        }
    }
}

#[derive(Clone)]
pub struct ReachingUses {
    may_use_pmap: HamtPMap<VarId, UseSites>,
}
impl Default for ReachingUses {
    fn default() -> Self {
        Self::new()
    }
}
impl ReachingUses {
    // port: MaybeReachingVariableUse.ReachingUses#ReachingUses()
    pub fn new() -> Self {
        Self {
            may_use_pmap: HamtPMap::empty(),
        }
    }
    // port: MaybeReachingVariableUse.ReachingUses#ReachingUses(ReachingUses)
    pub fn copy(other: &Self) -> Self {
        Self {
            may_use_pmap: other.may_use_pmap.clone(),
        }
    }
    // port: MaybeReachingVariableUse.ReachingUses#get
    pub fn get(&self, v: VarId) -> Vec<NodeId> {
        match self.may_use_pmap.get(&v) {
            None => Vec::new(),
            Some(UseSites::One(node)) => vec![*node],
            Some(UseSites::Several(sites)) => sites.keys().copied().collect(),
        }
    }
    // port: MaybeReachingVariableUse.ReachingUses#removeAll
    pub fn remove_all(&mut self, v: VarId) {
        self.may_use_pmap = self.may_use_pmap.minus(&v);
    }
    // port: MaybeReachingVariableUse.ReachingUses#put
    pub fn put(&mut self, v: VarId, n: NodeId) {
        let sites = match self.may_use_pmap.get(&v) {
            Some(old) => {
                let sites = old.with_node(n);
                if &sites == old {
                    return;
                }
                sites
            }
            None => UseSites::One(n),
        };
        self.may_use_pmap = self.may_use_pmap.plus(v, sites);
    }
    // port: MaybeReachingVariableUse.ReachingUses#join
    pub fn join(&mut self, other: &Self) {
        self.may_use_pmap = self
            .may_use_pmap
            .union_with(&other.may_use_pmap, |_, left, right| left.union(right));
    }
    // port: MaybeReachingVariableUse.ReachingUses#hashCode
    pub fn hash_code(&self) -> i32 {
        panic!("the hashcode of this object is not stable")
    }
}
impl PartialEq for ReachingUses {
    // port: MaybeReachingVariableUse.ReachingUses#equals
    fn eq(&self, other: &Self) -> bool {
        other
            .may_use_pmap
            .equivalent(&self.may_use_pmap, UseSites::equivalent)
    }
}
impl LatticeEquals for ReachingUses {
    // Rust-only (LatticeEquals): MaybeReachingVariableUse.ReachingUses#equals, as DataFlowAnalysis#flow calls it
    fn lattice_equals(&self, _compiler: &mut AbstractCompiler, other: &Self) -> bool {
        self == other
    }
}
pub struct ReachingUsesJoinOp {
    result: ReachingUses,
}
impl FlowJoiner<ReachingUses> for ReachingUsesJoinOp {
    // port: MaybeReachingVariableUse.ReachingUsesJoinOp#joinFlow
    fn join_flow(&mut self, _compiler: &mut AbstractCompiler, uses: ReachingUses) {
        self.result.join(&uses);
    }
    // port: MaybeReachingVariableUse.ReachingUsesJoinOp#finish
    fn finish(self: Box<Self>) -> ReachingUses {
        self.result
    }
}
/// Rust-only (performance divergence): worker-local reaching-use analysis borrowing variable
/// metadata from `PreparedMustDef` so CFG and flat dense state drop on the same worker thread
/// with zero `HamtPMap` allocations.
enum BorrowedReachingUsesInner {
    Dense {
        cfg: ControlFlowGraph<NodeId>,
        /// Flat `node_count * num_vars` table of `OUT` slots (`USE_EMPTY`, `USE_MANY`, or `cfg_idx`).
        out_slots: Vec<u32>,
    },
    Legacy {
        state: DataFlowAnalysisState<NodeId>,
    },
}

pub(crate) struct BorrowedReachingUses<'a> {
    inner: BorrowedReachingUsesInner,
    prepared: &'a PreparedMustDef<'a>,
}

impl<'a> BorrowedReachingUses<'a> {
    pub(crate) fn cfg(&self) -> &ControlFlowGraph<NodeId> {
        match &self.inner {
            BorrowedReachingUsesInner::Dense { cfg, .. } => cfg,
            BorrowedReachingUsesInner::Legacy { state } => &state.cfg,
        }
    }

    pub(crate) fn has_single_use_slot(&self, slot: usize, def_node: NodeId) -> bool {
        match &self.inner {
            BorrowedReachingUsesInner::Dense { cfg, out_slots } => {
                let Some(n) = cfg.get_node(&Some(def_node)) else {
                    return false;
                };
                out_slots[n.0 * self.prepared.num_vars() + slot] < USE_MANY
            }
            BorrowedReachingUsesInner::Legacy { state } => {
                let Some(n) = state.cfg.get_node(&Some(def_node)) else {
                    return false;
                };
                let (_, all_vars_in_fn) = self.prepared.legacy_parts();
                let name = self.prepared.slot_name(slot);
                matches!(
                    all_vars_in_fn.get(name).and_then(|var| state
                        .node_flow::<ReachingUses>(n)
                        .get_out()
                        .may_use_pmap
                        .get(var)),
                    Some(UseSites::One(_))
                )
            }
        }
    }
}

pub struct MaybeReachingVariableUse {
    state: DataFlowAnalysisState<NodeId>,
    escaped: IndexSet<VarId>,
    escaped_var_ids: Option<IndexSet<VarId>>,
    all_vars_in_fn: IndexMap<JsString, VarId>,
}
impl MaybeReachingVariableUse {
    // port: MaybeReachingVariableUse#MaybeReachingVariableUse
    pub fn new(
        cfg: ControlFlowGraph<NodeId>,
        escaped: IndexSet<VarId>,
        all_vars_in_fn: IndexMap<JsString, VarId>,
    ) -> Self {
        Self {
            state: DataFlowAnalysisState::new(cfg, false, false),
            escaped,
            escaped_var_ids: None,
            all_vars_in_fn,
        }
    }
    pub(crate) fn new_with_escaped_ids(
        cfg: ControlFlowGraph<NodeId>,
        escaped: IndexSet<VarId>,
        escaped_var_ids: IndexSet<VarId>,
        all_vars_in_fn: IndexMap<JsString, VarId>,
    ) -> Self {
        Self {
            state: DataFlowAnalysisState::new(cfg, false, false),
            escaped,
            escaped_var_ids: Some(escaped_var_ids),
            all_vars_in_fn,
        }
    }
    fn run_borrowed_legacy(
        ast: &Ast,
        cfg: ControlFlowGraph<NodeId>,
        escaped_var_ids: &IndexSet<VarId>,
        all_vars_in_fn: &IndexMap<JsString, VarId>,
    ) -> DataFlowAnalysisState<NodeId> {
        let mut state = DataFlowAnalysisState::new(cfg, false, false);
        state.run_indexed_readonly(
            ast,
            false,
            ReachingUses::new,
            ReachingUses::new,
            |acc, x| acc.join(x),
            |cfg, cfg_node, n, mut output| {
                let conditional = cfg
                    .node_out_edges(cfg_node)
                    .iter()
                    .any(|&edge| *edge.get_value(cfg) == Branch::ON_EX);
                Self::compute_may_use_ast(
                    ast,
                    n,
                    n,
                    &mut output,
                    conditional,
                    all_vars_in_fn,
                    escaped_var_ids,
                );
                output
            },
        );
        state
    }

    fn run_borrowed_dense(
        ast: &Ast,
        cfg: ControlFlowGraph<NodeId>,
        prepared: &PreparedMustDef<'_>,
    ) -> (ControlFlowGraph<NodeId>, Vec<u32>) {
        let node_count = cfg.get_node_count();
        let num_vars = prepared.num_vars();
        let implicit_return = cfg.get_implicit_return();
        let total_slots = node_count * num_vars;
        let mut in_slots = vec![USE_EMPTY; total_slots];
        let mut out_slots = vec![USE_EMPTY; total_slots];
        let mut step_counts = vec![0i32; node_count];
        let mut tmp = vec![USE_EMPTY; num_vars];
        let mut work_queue = UniqueQueue::for_cfg(&cfg, false);
        work_queue.init_all_except(node_count, implicit_return);

        while !work_queue.is_empty() {
            let cur_node = work_queue.remove_first();
            let steps = step_counts[cur_node.0];
            step_counts[cur_node.0] = steps + 1;
            if steps > MAX_STEPS_PER_NODE {
                let value = cur_node.get_value(&cfg).unwrap();
                panic!(
                    "Dataflow analysis appears to diverge around: {}",
                    value.to_string(ast)
                );
            }
            let base = cur_node.0 * num_vars;
            let edges = cfg.node_out_edges(cur_node);
            let mut conditional = false;
            for &edge in edges {
                if *cfg.edge_value(edge) == Branch::ON_EX {
                    conditional = true;
                    break;
                }
            }
            match edges.len() {
                0 => {}
                1 => {
                    let dest = cfg.edge_node_b(edges[0]);
                    let dst = &mut out_slots[base..base + num_vars];
                    if dest == implicit_return {
                        dst.fill(USE_EMPTY);
                    } else {
                        let src_base = dest.0 * num_vars;
                        dst.copy_from_slice(&in_slots[src_base..src_base + num_vars]);
                    }
                }
                _ => {
                    let dst = &mut out_slots[base..base + num_vars];
                    let first_dest = cfg.edge_node_b(edges[0]);
                    if first_dest == implicit_return {
                        dst.fill(USE_EMPTY);
                    } else {
                        let src_base = first_dest.0 * num_vars;
                        dst.copy_from_slice(&in_slots[src_base..src_base + num_vars]);
                    }
                    for &edge in &edges[1..] {
                        let dest = cfg.edge_node_b(edge);
                        if dest != implicit_return {
                            let src_base = dest.0 * num_vars;
                            let src = &in_slots[src_base..src_base + num_vars];
                            for (d, &s) in dst.iter_mut().zip(src.iter()) {
                                join_use_slot(d, s);
                            }
                        }
                    }
                }
            }

            tmp.copy_from_slice(&out_slots[base..base + num_vars]);
            let value = cur_node.get_value(&cfg).unwrap();
            Self::compute_may_use_dense(
                ast,
                value,
                cur_node.0 as u32,
                &mut tmp,
                conditional,
                prepared,
            );
            let in_slice = &mut in_slots[base..base + num_vars];
            if in_slice != tmp.as_slice() {
                in_slice.copy_from_slice(&tmp);
                for &edge in cfg.node_in_edges(cur_node) {
                    let prev_node = cfg.edge_node_a(edge);
                    if prev_node != implicit_return {
                        work_queue.add(prev_node);
                    }
                }
            }
        }
        (cfg, out_slots)
    }

    pub(crate) fn run_borrowed<'a>(
        ast: &Ast,
        cfg: ControlFlowGraph<NodeId>,
        prepared: &'a PreparedMustDef<'a>,
    ) -> BorrowedReachingUses<'a> {
        match *DENSE_MAYBE_USE_MODE {
            DenseMaybeUseMode::Off => {
                let (escaped_var_ids, all_vars_in_fn) = prepared.legacy_parts();
                BorrowedReachingUses {
                    inner: BorrowedReachingUsesInner::Legacy {
                        state: Self::run_borrowed_legacy(ast, cfg, escaped_var_ids, all_vars_in_fn),
                    },
                    prepared,
                }
            }
            DenseMaybeUseMode::On => {
                let (cfg, out_slots) = Self::run_borrowed_dense(ast, cfg, prepared);
                BorrowedReachingUses {
                    inner: BorrowedReachingUsesInner::Dense { cfg, out_slots },
                    prepared,
                }
            }
            DenseMaybeUseMode::Verify => {
                let (cfg, out_slots) = Self::run_borrowed_dense(ast, cfg, prepared);
                let (escaped_var_ids, all_vars_in_fn) = prepared.legacy_parts();
                let legacy_state =
                    Self::run_borrowed_legacy(ast, cfg, escaped_var_ids, all_vars_in_fn);
                let node_count = legacy_state.cfg.get_node_count();
                let num_vars = prepared.num_vars();
                for node_idx in 0..node_count {
                    let gn = DiGraphNode(node_idx);
                    let leg_out = &legacy_state
                        .node_flow::<ReachingUses>(gn)
                        .get_out()
                        .may_use_pmap;
                    for slot in 0..num_vars {
                        let name = prepared.slot_name(slot);
                        let var = all_vars_in_fn.get(name).unwrap();
                        let dense_one = out_slots[node_idx * num_vars + slot] < USE_MANY;
                        let legacy_one = matches!(leg_out.get(var), Some(UseSites::One(_)));
                        assert_eq!(
                            dense_one, legacy_one,
                            "CLOSURE_RS_DENSE_MAYBE_USE=verify: mismatch for {} at node {}",
                            name, node_idx
                        );
                    }
                }
                BorrowedReachingUses {
                    inner: BorrowedReachingUsesInner::Dense {
                        cfg: legacy_state.into_cfg(),
                        out_slots,
                    },
                    prepared,
                }
            }
        }
    }

    fn compute_may_use_dense(
        ast: &Ast,
        n: NodeId,
        cfg_idx: u32,
        output: &mut [u32],
        conditional: bool,
        prepared: &PreparedMustDef<'_>,
    ) {
        match n.get_token(ast) {
            Token::BLOCK | Token::ROOT | Token::FUNCTION => {}
            Token::NAME => {
                if NodeUtil::is_lhs_by_destructuring(ast, n) {
                    if !conditional
                        && let Some(slot) = prepared.lookup_non_escaped_slot(n.get_string_ref(ast))
                    {
                        output[slot] = USE_EMPTY;
                    }
                } else if let Some(slot) = prepared.lookup_non_escaped_slot(n.get_string_ref(ast)) {
                    join_use_slot(&mut output[slot], cfg_idx);
                }
            }
            Token::WHILE | Token::DO | Token::IF | Token::FOR => {
                let cond = NodeUtil::get_condition_expression(ast, n).unwrap();
                Self::compute_may_use_dense(ast, cond, cfg_idx, output, conditional, prepared);
            }
            Token::FOR_IN | Token::FOR_OF | Token::FOR_AWAIT_OF => {
                let mut lhs = n.get_first_child(ast).unwrap();
                let rhs = lhs.get_next(ast).unwrap();
                if NodeUtil::is_name_declaration(ast, Some(lhs)) {
                    lhs = lhs.get_last_child(ast).unwrap();
                    if lhs.is_destructuring_lhs(ast) {
                        lhs = lhs.get_first_child(ast).unwrap();
                    }
                }
                if lhs.is_destructuring_pattern(ast) {
                    Self::compute_may_use_dense(ast, lhs, cfg_idx, output, true, prepared);
                }
                Self::compute_may_use_dense(ast, rhs, cfg_idx, output, conditional, prepared);
            }
            Token::AND
            | Token::OR
            | Token::COALESCE
            | Token::OPTCHAIN_GETPROP
            | Token::OPTCHAIN_GETELEM => {
                Self::compute_may_use_dense(
                    ast,
                    n.get_last_child(ast).unwrap(),
                    cfg_idx,
                    output,
                    true,
                    prepared,
                );
                Self::compute_may_use_dense(
                    ast,
                    n.get_first_child(ast).unwrap(),
                    cfg_idx,
                    output,
                    conditional,
                    prepared,
                );
            }
            Token::OPTCHAIN_CALL => {
                let first = n.get_first_child(ast);
                let mut c = n.get_last_child(ast);
                while c != first {
                    let child = c.unwrap();
                    Self::compute_may_use_dense(ast, child, cfg_idx, output, true, prepared);
                    c = child.get_previous(ast);
                }
                Self::compute_may_use_dense(
                    ast,
                    first.unwrap(),
                    cfg_idx,
                    output,
                    conditional,
                    prepared,
                );
            }
            Token::HOOK => {
                Self::compute_may_use_dense(
                    ast,
                    n.get_last_child(ast).unwrap(),
                    cfg_idx,
                    output,
                    true,
                    prepared,
                );
                Self::compute_may_use_dense(
                    ast,
                    n.get_second_child(ast).unwrap(),
                    cfg_idx,
                    output,
                    true,
                    prepared,
                );
                Self::compute_may_use_dense(
                    ast,
                    n.get_first_child(ast).unwrap(),
                    cfg_idx,
                    output,
                    conditional,
                    prepared,
                );
            }
            Token::VAR | Token::LET | Token::CONST => {
                check_state!(
                    n.has_children(ast),
                    "AST should be normalized (%s)",
                    n.to_string(ast)
                );
                let var_name = n.get_first_child(ast).unwrap();
                if var_name.is_destructuring_lhs(ast) {
                    Self::compute_may_use_dense(
                        ast,
                        var_name.get_first_child(ast).unwrap(),
                        cfg_idx,
                        output,
                        conditional,
                        prepared,
                    );
                    Self::compute_may_use_dense(
                        ast,
                        var_name.get_second_child(ast).unwrap(),
                        cfg_idx,
                        output,
                        conditional,
                        prepared,
                    );
                } else if let Some(child) = var_name.get_first_child(ast) {
                    Self::compute_may_use_dense(ast, child, cfg_idx, output, conditional, prepared);
                    if !conditional
                        && let Some(slot) =
                            prepared.lookup_non_escaped_slot(var_name.get_string_ref(ast))
                    {
                        output[slot] = USE_EMPTY;
                    }
                }
            }
            Token::DEFAULT_VALUE => {
                let first = n.get_first_child(ast).unwrap();
                let second = n.get_second_child(ast).unwrap();
                if first.is_destructuring_pattern(ast) {
                    Self::compute_may_use_dense(ast, first, cfg_idx, output, conditional, prepared);
                    Self::compute_may_use_dense(ast, second, cfg_idx, output, true, prepared);
                } else if first.is_name(ast) {
                    if !conditional
                        && let Some(slot) =
                            prepared.lookup_non_escaped_slot(first.get_string_ref(ast))
                    {
                        output[slot] = USE_EMPTY;
                    }
                    Self::compute_may_use_dense(ast, second, cfg_idx, output, true, prepared);
                } else {
                    Self::compute_may_use_dense(ast, second, cfg_idx, output, true, prepared);
                    Self::compute_may_use_dense(ast, first, cfg_idx, output, conditional, prepared);
                }
            }
            _ => {
                if NodeUtil::is_assignment_op(ast, n)
                    && n.get_first_child(ast).unwrap().is_name(ast)
                {
                    check_state!(!NodeUtil::is_logical_assignment_op(ast, n));
                    let name = n.get_first_child(ast).unwrap();
                    if let Some(slot) = prepared.lookup_non_escaped_slot(name.get_string_ref(ast)) {
                        if !conditional {
                            output[slot] = USE_EMPTY;
                        }
                        if !n.is_assign(ast) {
                            join_use_slot(&mut output[slot], cfg_idx);
                        }
                    }
                    Self::compute_may_use_dense(
                        ast,
                        name.get_next(ast).unwrap(),
                        cfg_idx,
                        output,
                        conditional,
                        prepared,
                    );
                } else if n.is_assign(ast)
                    && n.get_first_child(ast)
                        .unwrap()
                        .is_destructuring_pattern(ast)
                {
                    Self::compute_may_use_dense(
                        ast,
                        n.get_first_child(ast).unwrap(),
                        cfg_idx,
                        output,
                        conditional,
                        prepared,
                    );
                    Self::compute_may_use_dense(
                        ast,
                        n.get_second_child(ast).unwrap(),
                        cfg_idx,
                        output,
                        conditional,
                        prepared,
                    );
                } else {
                    let mut c = n.get_last_child(ast);
                    while let Some(child) = c {
                        Self::compute_may_use_dense(
                            ast,
                            child,
                            cfg_idx,
                            output,
                            conditional,
                            prepared,
                        );
                        c = child.get_previous(ast);
                    }
                }
            }
        }
    }
    pub(crate) fn analyze_readonly(&mut self, ast: &Ast, escaped_var_ids: &IndexSet<VarId>) {
        let all_vars_in_fn = &self.all_vars_in_fn;
        self.state.run_indexed_readonly(
            ast,
            false,
            ReachingUses::new,
            ReachingUses::new,
            |acc, x| acc.join(x),
            |cfg, cfg_node, n, mut output| {
                let conditional = cfg
                    .node_out_edges(cfg_node)
                    .iter()
                    .any(|&edge| *edge.get_value(cfg) == Branch::ON_EX);
                Self::compute_may_use_ast(
                    ast,
                    n,
                    n,
                    &mut output,
                    conditional,
                    all_vars_in_fn,
                    escaped_var_ids,
                );
                output
            },
        );
    }
    pub fn into_cfg(self) -> ControlFlowGraph<NodeId> {
        self.state.into_cfg()
    }
    pub(crate) fn variable(&self, name: &JsString) -> Option<VarId> {
        self.all_vars_in_fn.get(name).copied()
    }
    // port: MaybeReachingVariableUse#hasExceptionHandler
    fn has_exception_handler(&self, cfg_node: NodeId) -> bool {
        let cfg = self.get_cfg();
        cfg.get_node(&Some(cfg_node)).is_some_and(|gn| {
            cfg.node_out_edges(gn)
                .iter()
                .any(|&edge| *edge.get_value(cfg) == Branch::ON_EX)
        })
    }
    // port: MaybeReachingVariableUse#computeMayUse
    fn compute_may_use_ast(
        ast: &Ast,
        n: NodeId,
        cfg_node: NodeId,
        output: &mut ReachingUses,
        conditional: bool,
        all_vars_in_fn: &IndexMap<JsString, VarId>,
        escaped_var_ids: &IndexSet<VarId>,
    ) {
        match n.get_token(ast) {
            Token::BLOCK | Token::ROOT | Token::FUNCTION => {}
            Token::NAME => {
                if NodeUtil::is_lhs_by_destructuring(ast, n) {
                    if !conditional
                        && let Some(&var) = all_vars_in_fn.get(n.get_string_ref(ast))
                        && !escaped_var_ids.contains(&var)
                    {
                        output.remove_all(var);
                    }
                } else if let Some(&var) = all_vars_in_fn.get(n.get_string_ref(ast))
                    && !escaped_var_ids.contains(&var)
                {
                    output.put(var, cfg_node);
                }
            }
            Token::WHILE | Token::DO | Token::IF | Token::FOR => {
                let cond = NodeUtil::get_condition_expression(ast, n).unwrap();
                Self::compute_may_use_ast(
                    ast,
                    cond,
                    cfg_node,
                    output,
                    conditional,
                    all_vars_in_fn,
                    escaped_var_ids,
                );
            }
            Token::FOR_IN | Token::FOR_OF | Token::FOR_AWAIT_OF => {
                let mut lhs = n.get_first_child(ast).unwrap();
                let rhs = lhs.get_next(ast).unwrap();
                if NodeUtil::is_name_declaration(ast, Some(lhs)) {
                    lhs = lhs.get_last_child(ast).unwrap();
                    if lhs.is_destructuring_lhs(ast) {
                        lhs = lhs.get_first_child(ast).unwrap();
                    }
                }
                if lhs.is_destructuring_pattern(ast) {
                    Self::compute_may_use_ast(
                        ast,
                        lhs,
                        cfg_node,
                        output,
                        true,
                        all_vars_in_fn,
                        escaped_var_ids,
                    );
                }
                Self::compute_may_use_ast(
                    ast,
                    rhs,
                    cfg_node,
                    output,
                    conditional,
                    all_vars_in_fn,
                    escaped_var_ids,
                );
            }
            Token::AND
            | Token::OR
            | Token::COALESCE
            | Token::OPTCHAIN_GETPROP
            | Token::OPTCHAIN_GETELEM => {
                Self::compute_may_use_ast(
                    ast,
                    n.get_last_child(ast).unwrap(),
                    cfg_node,
                    output,
                    true,
                    all_vars_in_fn,
                    escaped_var_ids,
                );
                Self::compute_may_use_ast(
                    ast,
                    n.get_first_child(ast).unwrap(),
                    cfg_node,
                    output,
                    conditional,
                    all_vars_in_fn,
                    escaped_var_ids,
                );
            }
            Token::OPTCHAIN_CALL => {
                let mut c = n.get_last_child(ast);
                while c != n.get_first_child(ast) {
                    let child = c.unwrap();
                    Self::compute_may_use_ast(
                        ast,
                        child,
                        cfg_node,
                        output,
                        true,
                        all_vars_in_fn,
                        escaped_var_ids,
                    );
                    c = child.get_previous(ast);
                }
                Self::compute_may_use_ast(
                    ast,
                    n.get_first_child(ast).unwrap(),
                    cfg_node,
                    output,
                    conditional,
                    all_vars_in_fn,
                    escaped_var_ids,
                );
            }
            Token::HOOK => {
                Self::compute_may_use_ast(
                    ast,
                    n.get_last_child(ast).unwrap(),
                    cfg_node,
                    output,
                    true,
                    all_vars_in_fn,
                    escaped_var_ids,
                );
                Self::compute_may_use_ast(
                    ast,
                    n.get_second_child(ast).unwrap(),
                    cfg_node,
                    output,
                    true,
                    all_vars_in_fn,
                    escaped_var_ids,
                );
                Self::compute_may_use_ast(
                    ast,
                    n.get_first_child(ast).unwrap(),
                    cfg_node,
                    output,
                    conditional,
                    all_vars_in_fn,
                    escaped_var_ids,
                );
            }
            Token::VAR | Token::LET | Token::CONST => {
                check_state!(
                    n.has_children(ast),
                    "AST should be normalized (%s)",
                    n.to_string(ast)
                );
                let var_name = n.get_first_child(ast).unwrap();
                if var_name.is_destructuring_lhs(ast) {
                    Self::compute_may_use_ast(
                        ast,
                        var_name.get_first_child(ast).unwrap(),
                        cfg_node,
                        output,
                        conditional,
                        all_vars_in_fn,
                        escaped_var_ids,
                    );
                    Self::compute_may_use_ast(
                        ast,
                        var_name.get_second_child(ast).unwrap(),
                        cfg_node,
                        output,
                        conditional,
                        all_vars_in_fn,
                        escaped_var_ids,
                    );
                } else if let Some(child) = var_name.get_first_child(ast) {
                    Self::compute_may_use_ast(
                        ast,
                        child,
                        cfg_node,
                        output,
                        conditional,
                        all_vars_in_fn,
                        escaped_var_ids,
                    );
                    if !conditional
                        && let Some(&var) = all_vars_in_fn.get(var_name.get_string_ref(ast))
                        && !escaped_var_ids.contains(&var)
                    {
                        output.remove_all(var);
                    }
                }
            }
            Token::DEFAULT_VALUE => {
                let first = n.get_first_child(ast).unwrap();
                let second = n.get_second_child(ast).unwrap();
                if first.is_destructuring_pattern(ast) {
                    Self::compute_may_use_ast(
                        ast,
                        first,
                        cfg_node,
                        output,
                        conditional,
                        all_vars_in_fn,
                        escaped_var_ids,
                    );
                    Self::compute_may_use_ast(
                        ast,
                        second,
                        cfg_node,
                        output,
                        true,
                        all_vars_in_fn,
                        escaped_var_ids,
                    );
                } else if first.is_name(ast) {
                    if !conditional
                        && let Some(&var) = all_vars_in_fn.get(first.get_string_ref(ast))
                        && !escaped_var_ids.contains(&var)
                    {
                        output.remove_all(var);
                    }
                    Self::compute_may_use_ast(
                        ast,
                        second,
                        cfg_node,
                        output,
                        true,
                        all_vars_in_fn,
                        escaped_var_ids,
                    );
                } else {
                    Self::compute_may_use_ast(
                        ast,
                        second,
                        cfg_node,
                        output,
                        true,
                        all_vars_in_fn,
                        escaped_var_ids,
                    );
                    Self::compute_may_use_ast(
                        ast,
                        first,
                        cfg_node,
                        output,
                        conditional,
                        all_vars_in_fn,
                        escaped_var_ids,
                    );
                }
            }
            _ => {
                if NodeUtil::is_assignment_op(ast, n)
                    && n.get_first_child(ast).unwrap().is_name(ast)
                {
                    check_state!(!NodeUtil::is_logical_assignment_op(ast, n));
                    let name = n.get_first_child(ast).unwrap();
                    if !conditional
                        && let Some(&var) = all_vars_in_fn.get(name.get_string_ref(ast))
                        && !escaped_var_ids.contains(&var)
                    {
                        output.remove_all(var);
                    }
                    if !n.is_assign(ast)
                        && let Some(&var) = all_vars_in_fn.get(name.get_string_ref(ast))
                        && !escaped_var_ids.contains(&var)
                    {
                        output.put(var, cfg_node);
                    }
                    Self::compute_may_use_ast(
                        ast,
                        name.get_next(ast).unwrap(),
                        cfg_node,
                        output,
                        conditional,
                        all_vars_in_fn,
                        escaped_var_ids,
                    );
                } else if n.is_assign(ast)
                    && n.get_first_child(ast)
                        .unwrap()
                        .is_destructuring_pattern(ast)
                {
                    Self::compute_may_use_ast(
                        ast,
                        n.get_first_child(ast).unwrap(),
                        cfg_node,
                        output,
                        conditional,
                        all_vars_in_fn,
                        escaped_var_ids,
                    );
                    Self::compute_may_use_ast(
                        ast,
                        n.get_second_child(ast).unwrap(),
                        cfg_node,
                        output,
                        conditional,
                        all_vars_in_fn,
                        escaped_var_ids,
                    );
                } else {
                    let mut c = n.get_last_child(ast);
                    while let Some(child) = c {
                        Self::compute_may_use_ast(
                            ast,
                            child,
                            cfg_node,
                            output,
                            conditional,
                            all_vars_in_fn,
                            escaped_var_ids,
                        );
                        c = child.get_previous(ast);
                    }
                }
            }
        }
    }
    // port: MaybeReachingVariableUse#computeMayUse
    fn compute_may_use(
        &self,
        compiler: &AbstractCompiler,
        n: NodeId,
        cfg_node: NodeId,
        output: &mut ReachingUses,
        conditional: bool,
    ) {
        match n.get_token(compiler) {
            Token::BLOCK | Token::ROOT | Token::FUNCTION => {}
            Token::NAME => {
                if NodeUtil::is_lhs_by_destructuring(compiler, n) {
                    if !conditional {
                        self.remove_from_use_if_local(compiler, n.get_string_ref(compiler), output);
                    }
                } else {
                    self.add_to_use_if_local(
                        compiler,
                        n.get_string_ref(compiler),
                        cfg_node,
                        output,
                    );
                }
            }
            Token::WHILE | Token::DO | Token::IF | Token::FOR => {
                let cond = NodeUtil::get_condition_expression(compiler, n).unwrap();
                self.compute_may_use(compiler, cond, cfg_node, output, conditional);
            }
            Token::FOR_IN | Token::FOR_OF | Token::FOR_AWAIT_OF => {
                let mut lhs = n.get_first_child(compiler).unwrap();
                let rhs = lhs.get_next(compiler).unwrap();
                if NodeUtil::is_name_declaration(compiler, Some(lhs)) {
                    lhs = lhs.get_last_child(compiler).unwrap();
                    if lhs.is_destructuring_lhs(compiler) {
                        lhs = lhs.get_first_child(compiler).unwrap();
                    }
                }
                if lhs.is_destructuring_pattern(compiler) {
                    self.compute_may_use(compiler, lhs, cfg_node, output, true);
                }
                self.compute_may_use(compiler, rhs, cfg_node, output, conditional);
            }
            Token::AND
            | Token::OR
            | Token::COALESCE
            | Token::OPTCHAIN_GETPROP
            | Token::OPTCHAIN_GETELEM => {
                self.compute_may_use(
                    compiler,
                    n.get_last_child(compiler).unwrap(),
                    cfg_node,
                    output,
                    true,
                );
                self.compute_may_use(
                    compiler,
                    n.get_first_child(compiler).unwrap(),
                    cfg_node,
                    output,
                    conditional,
                );
            }
            Token::OPTCHAIN_CALL => {
                let mut c = n.get_last_child(compiler);
                while c != n.get_first_child(compiler) {
                    let child = c.unwrap();
                    self.compute_may_use(compiler, child, cfg_node, output, true);
                    c = child.get_previous(compiler);
                }
                self.compute_may_use(
                    compiler,
                    n.get_first_child(compiler).unwrap(),
                    cfg_node,
                    output,
                    conditional,
                );
            }
            Token::HOOK => {
                self.compute_may_use(
                    compiler,
                    n.get_last_child(compiler).unwrap(),
                    cfg_node,
                    output,
                    true,
                );
                self.compute_may_use(
                    compiler,
                    n.get_second_child(compiler).unwrap(),
                    cfg_node,
                    output,
                    true,
                );
                self.compute_may_use(
                    compiler,
                    n.get_first_child(compiler).unwrap(),
                    cfg_node,
                    output,
                    conditional,
                );
            }
            Token::VAR | Token::LET | Token::CONST => {
                check_state!(
                    n.has_children(compiler),
                    "AST should be normalized (%s)",
                    n.to_string(compiler)
                );
                let var_name = n.get_first_child(compiler).unwrap();
                if var_name.is_destructuring_lhs(compiler) {
                    self.compute_may_use(
                        compiler,
                        var_name.get_first_child(compiler).unwrap(),
                        cfg_node,
                        output,
                        conditional,
                    );
                    self.compute_may_use(
                        compiler,
                        var_name.get_second_child(compiler).unwrap(),
                        cfg_node,
                        output,
                        conditional,
                    );
                } else if let Some(child) = var_name.get_first_child(compiler) {
                    self.compute_may_use(compiler, child, cfg_node, output, conditional);
                    if !conditional {
                        self.remove_from_use_if_local(
                            compiler,
                            var_name.get_string_ref(compiler),
                            output,
                        );
                    }
                }
            }
            Token::DEFAULT_VALUE => {
                let first = n.get_first_child(compiler).unwrap();
                let second = n.get_second_child(compiler).unwrap();
                if first.is_destructuring_pattern(compiler) {
                    self.compute_may_use(compiler, first, cfg_node, output, conditional);
                    self.compute_may_use(compiler, second, cfg_node, output, true);
                } else if first.is_name(compiler) {
                    if !conditional {
                        self.remove_from_use_if_local(
                            compiler,
                            first.get_string_ref(compiler),
                            output,
                        );
                    }
                    self.compute_may_use(compiler, second, cfg_node, output, true);
                } else {
                    self.compute_may_use(compiler, second, cfg_node, output, true);
                    self.compute_may_use(compiler, first, cfg_node, output, conditional);
                }
            }
            _ => {
                if NodeUtil::is_assignment_op(compiler, n)
                    && n.get_first_child(compiler).unwrap().is_name(compiler)
                {
                    check_state!(!NodeUtil::is_logical_assignment_op(compiler, n));
                    let name = n.get_first_child(compiler).unwrap();
                    if !conditional {
                        self.remove_from_use_if_local(
                            compiler,
                            name.get_string_ref(compiler),
                            output,
                        );
                    }
                    if !n.is_assign(compiler) {
                        self.add_to_use_if_local(
                            compiler,
                            name.get_string_ref(compiler),
                            cfg_node,
                            output,
                        );
                    }
                    self.compute_may_use(
                        compiler,
                        name.get_next(compiler).unwrap(),
                        cfg_node,
                        output,
                        conditional,
                    );
                } else if n.is_assign(compiler)
                    && n.get_first_child(compiler)
                        .unwrap()
                        .is_destructuring_pattern(compiler)
                {
                    self.compute_may_use(
                        compiler,
                        n.get_first_child(compiler).unwrap(),
                        cfg_node,
                        output,
                        conditional,
                    );
                    self.compute_may_use(
                        compiler,
                        n.get_second_child(compiler).unwrap(),
                        cfg_node,
                        output,
                        conditional,
                    );
                } else {
                    let mut c = n.get_last_child(compiler);
                    while let Some(child) = c {
                        self.compute_may_use(compiler, child, cfg_node, output, conditional);
                        c = child.get_previous(compiler);
                    }
                }
            }
        }
    }
    // port: MaybeReachingVariableUse#addToUseIfLocal
    fn add_to_use_if_local(
        &self,
        compiler: &AbstractCompiler,
        name: &JsString,
        node: NodeId,
        uses: &mut ReachingUses,
    ) {
        let Some(&var) = self.all_vars_in_fn.get(name) else {
            return;
        };
        // Java Set<Var>.contains uses inherited ScopedName equality across recreated scopes.
        if !self
            .escaped
            .iter()
            .any(|escaped| escaped.equals(compiler, var))
        {
            uses.put(var, node);
        }
    }
    // port: MaybeReachingVariableUse#removeFromUseIfLocal
    fn remove_from_use_if_local(
        &self,
        compiler: &AbstractCompiler,
        name: &JsString,
        uses: &mut ReachingUses,
    ) {
        let Some(&var) = self.all_vars_in_fn.get(name) else {
            return;
        };
        // Java Set<Var>.contains uses inherited ScopedName equality across recreated scopes.
        if !self
            .escaped
            .iter()
            .any(|escaped| escaped.equals(compiler, var))
        {
            uses.remove_all(var);
        }
    }
    // port: MaybeReachingVariableUse#getUses
    pub fn get_uses(&self, name: &JsString, def_node: NodeId) -> Vec<NodeId> {
        let n = check_not_null!(self.get_cfg().get_node(&Some(def_node)));
        let state = self.flow_state(n);
        self.all_vars_in_fn
            .get(name)
            .map(|&v| state.get_out().get(v))
            .unwrap_or_default()
    }

    /// `FlowSensitiveInlineVariables.Candidate#hasExactlyOne` on the reaching-use set.
    pub(crate) fn has_single_use(&self, name: &JsString, def_node: NodeId) -> bool {
        let n = check_not_null!(self.get_cfg().get_node(&Some(def_node)));
        matches!(
            self.all_vars_in_fn.get(name).and_then(|var| self
                .flow_state(n)
                .get_out()
                .may_use_pmap
                .get(var)),
            Some(UseSites::One(_))
        )
    }
}
impl DataFlowAnalysis<NodeId, ReachingUses> for MaybeReachingVariableUse {
    fn state(&self) -> &DataFlowAnalysisState<NodeId> {
        &self.state
    }
    fn state_mut(&mut self) -> &mut DataFlowAnalysisState<NodeId> {
        &mut self.state
    }
    fn analyze_indexed(&mut self, compiler: &mut AbstractCompiler) {
        if let Some(escaped_var_ids) = self.escaped_var_ids.take() {
            self.analyze_readonly(&compiler.ast, &escaped_var_ids);
            self.escaped_var_ids = Some(escaped_var_ids);
        } else {
            let mut escaped_var_ids = IndexSet::default();
            for &var in self.all_vars_in_fn.values() {
                if self.escaped.iter().any(|e| e.equals(compiler, var)) {
                    escaped_var_ids.insert(var);
                }
            }
            self.analyze_readonly(&compiler.ast, &escaped_var_ids);
            self.escaped_var_ids = Some(escaped_var_ids);
        }
    }
    // port: MaybeReachingVariableUse#isForward
    fn is_forward(&self) -> bool {
        false
    }
    // port: MaybeReachingVariableUse#createEntryLattice
    fn create_entry_lattice(&mut self, _compiler: &mut AbstractCompiler) -> ReachingUses {
        ReachingUses::new()
    }
    // port: MaybeReachingVariableUse#createInitialEstimateLattice
    fn create_initial_estimate_lattice(&self) -> ReachingUses {
        ReachingUses::new()
    }
    // port: MaybeReachingVariableUse#createFlowJoiner
    fn create_flow_joiner(&self) -> Box<dyn FlowJoiner<ReachingUses>> {
        Box::new(ReachingUsesJoinOp {
            result: ReachingUses::new(),
        })
    }
    // port: MaybeReachingVariableUse#flowThrough
    fn flow_through(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        input: ReachingUses,
    ) -> ReachingUses {
        // Java copies the shared input; here the input is owned (performance divergence).
        let mut output = input;
        let conditional = self.has_exception_handler(n);
        self.compute_may_use(compiler, n, n, &mut output, conditional);
        output
    }
    fn node_to_string(&self, compiler: &AbstractCompiler, node: NodeId) -> String {
        node.to_string(compiler)
    }
}

impl crate::graph::annotation::Annotation for ReachingUses {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
    // port: Object#toString (ReachingUses inherits Object's hashCode call)
    fn to_string(&self) -> String {
        format!(
            "com.google.javascript.jscomp.MaybeReachingVariableUse$ReachingUses@{:x}",
            self.hash_code() as u32
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use closure_rhino::node::Ast;
    use std::num::NonZeroU32;

    #[test]
    fn joins_count_distinct_cfg_nodes_and_preserve_set_iteration_order() {
        let mut ast = Ast::new();
        let [a, b, c] = std::array::from_fn(|_| ast.new_node(Token::EMPTY));
        let var = VarId(NonZeroU32::new(1).unwrap());
        let mut left = ReachingUses::new();
        left.put(var, a);
        let mut right = left.clone();
        right.put(var, a);
        left.join(&right);
        assert!(matches!(left.may_use_pmap.get(&var), Some(UseSites::One(n)) if *n == a));

        right.put(var, b);
        left.put(var, c);
        left.join(&right);
        let expected = HamtPMap::empty().plus(a, a).plus(c, c).plus(b, b);
        assert_eq!(left.get(var), expected.keys().copied().collect::<Vec<_>>());
        right.remove_all(var);
        right.put(var, c);
        right.join(&left);
        assert!(left == right);
        left.remove_all(var);
        assert!(left.get(var).is_empty());
        assert_eq!(right.get(var).len(), 3);
    }
}
