/*
 * Copyright 2017 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/LiveVariablesAnalysis.java.

use crate::graph::{
    adjacency_graph::AdjacencyGraph,
    di_graph::{DiGraph, DiGraphNode},
    graph::Graph,
    graph::GraphEdge,
    graph_node::GraphNode,
};
use crate::{
    AbstractCompiler, AllVarsDeclaredInFunction,
    control_flow_graph::{Branch, ControlFlowGraph},
    data_flow_analysis::{
        DataFlowAnalysis, DataFlowAnalysisState, FlowJoiner, LatticeEquals, MAX_STEPS_PER_NODE,
        UniqueQueue, compute_escaped,
    },
    evaluation_order::EvaluationOrder,
    node_util::NodeUtil,
    scope::ScopeId,
    scope_creator::ScopeCreator,
    var::VarId,
};
use closure_rhino::fast_hash::{IndexMap, IndexSet, LookupMap};
use closure_rhino::{
    check_state,
    java_util::bit_set::BitSet,
    js_string::JsString,
    node::{Ast, NodeId},
    token::Token,
};
use std::fmt;
use std::sync::LazyLock;

#[derive(Clone, Copy, PartialEq, Eq)]
enum FastLivenessMode {
    Off,
    On,
    Verify,
}

/// `CLOSURE_RS_FAST_LIVENESS=off` disables the `u128` bitmask + per-CFG-node `(gen, kill)` cache
/// fast path in `BorrowedLiveness`; `=verify` runs both `u128` and legacy `BitSet` analyses and
/// asserts exact per-node `in`, `out`, and `ordered_escaped_bits` parity.
static FAST_LIVENESS_MODE: LazyLock<FastLivenessMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_FAST_LIVENESS").as_deref() {
            Ok("off") => FastLivenessMode::Off,
            Ok("verify") => FastLivenessMode::Verify,
            _ => FastLivenessMode::On,
        },
    );
pub const MAX_VARIABLES_TO_ANALYZE: i32 = 100;
#[derive(Clone, Debug)]
pub struct LiveVariableLattice {
    pub live_set: BitSet,
}
impl LiveVariableLattice {
    // port: LiveVariablesAnalysis.LiveVariableLattice#LiveVariableLattice(int)
    pub fn new(num_vars: i32) -> Self {
        Self {
            live_set: BitSet::new(num_vars),
        }
    }
    // port: LiveVariablesAnalysis.LiveVariableLattice#LiveVariableLattice(LiveVariableLattice)
    pub fn copy(other: &Self) -> Self {
        other.clone()
    }
    // port: LiveVariablesAnalysis.LiveVariableLattice#isLive
    pub fn is_live(&self, index: i32) -> bool {
        self.live_set.get(index)
    }
    // port: LiveVariablesAnalysis.LiveVariableLattice#nextSetBit
    pub fn next_set_bit(&self, from_index: i32) -> i32 {
        self.live_set.next_set_bit(from_index)
    }
    // port: LiveVariablesAnalysis.LiveVariableLattice#hashCode
    pub fn hash_code(&self) -> i32 {
        self.live_set.hash_code()
    }
}
impl PartialEq for LiveVariableLattice {
    // port: LiveVariablesAnalysis.LiveVariableLattice#equals
    fn eq(&self, other: &Self) -> bool {
        self.live_set == other.live_set
    }
}
impl Eq for LiveVariableLattice {}
impl std::hash::Hash for LiveVariableLattice {
    fn hash<H: std::hash::Hasher>(&self, h: &mut H) {
        self.hash_code().hash(h);
    }
}
impl LatticeEquals for LiveVariableLattice {
    // Rust-only (LatticeEquals): LiveVariablesAnalysis.LiveVariableLattice#equals, as DataFlowAnalysis#flow calls it
    fn lattice_equals(&self, _compiler: &mut AbstractCompiler, other: &Self) -> bool {
        self == other
    }
}
impl fmt::Display for LiveVariableLattice {
    // port: LiveVariablesAnalysis.LiveVariableLattice#toString
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.live_set.fmt(f)
    }
}
pub struct LiveVariableJoinOp {
    result: LiveVariableLattice,
}
impl FlowJoiner<LiveVariableLattice> for LiveVariableJoinOp {
    // port: LiveVariablesAnalysis.LiveVariableJoinOp#joinFlow
    fn join_flow(&mut self, _compiler: &mut AbstractCompiler, x: LiveVariableLattice) {
        self.result.live_set.or(&x.live_set);
    }
    // port: LiveVariablesAnalysis.LiveVariableJoinOp#finish
    fn finish(self: Box<Self>) -> LiveVariableLattice {
        self.result
    }
}
/// Rust-only (performance divergence): scope/variable metadata extracted on the main thread so
/// `ControlFlowAnalysis` + `LiveVariablesAnalysis::analyze_readonly` can run concurrently on
/// worker threads with only `&Ast`.
pub(crate) struct PreparedLiveness {
    escaped: IndexSet<VarId>,
    scope_variables: IndexMap<JsString, i32>,
    ordered_vars: Vec<VarId>,
    all_vars_in_fn: IndexMap<JsString, VarId>,
    local_var_indices: LookupMap<JsString, i32>,
    name_bits: u64,
    escaped_bits: BitSet,
    ordered_escaped_bits: BitSet,
    param_vars: Vec<(VarId, Option<i32>, Option<i32>)>,
}

enum BorrowedLivenessInner {
    FastU128 {
        cfg: ControlFlowGraph<NodeId>,
        in_bits: Vec<u128>,
        out_bits: Vec<u128>,
        ordered_escaped_mask: u128,
    },
    Legacy {
        state: DataFlowAnalysisState<NodeId>,
        ordered_escaped_bits: BitSet,
    },
}

/// Rust-only (performance divergence): worker-local liveness result borrowing metadata from
/// `PreparedLiveness` or `FunctionVars` so all CFG and lattice allocations stay and drop on the
/// same worker thread (zero cross-thread frees).
pub(crate) struct BorrowedLiveness {
    inner: BorrowedLivenessInner,
}

impl BorrowedLiveness {
    pub(crate) fn cfg(&self) -> &ControlFlowGraph<NodeId> {
        match &self.inner {
            BorrowedLivenessInner::FastU128 { cfg, .. } => cfg,
            BorrowedLivenessInner::Legacy { state, .. } => &state.cfg,
        }
    }

    #[inline]
    pub(crate) fn in_bits_u128(&self, node: DiGraphNode) -> u128 {
        match &self.inner {
            BorrowedLivenessInner::FastU128 { in_bits, .. } => in_bits[node.0],
            BorrowedLivenessInner::Legacy { state, .. } => bitset_to_u128(
                &state
                    .node_flow::<LiveVariableLattice>(node)
                    .get_in()
                    .live_set,
            ),
        }
    }

    #[inline]
    pub(crate) fn out_bits_u128(&self, node: DiGraphNode) -> u128 {
        match &self.inner {
            BorrowedLivenessInner::FastU128 { out_bits, .. } => out_bits[node.0],
            BorrowedLivenessInner::Legacy { state, .. } => bitset_to_u128(
                &state
                    .node_flow::<LiveVariableLattice>(node)
                    .get_out()
                    .live_set,
            ),
        }
    }

    #[inline]
    pub(crate) fn is_live_in(&self, node: DiGraphNode, index: i32) -> bool {
        match &self.inner {
            BorrowedLivenessInner::FastU128 { in_bits, .. } => {
                index >= 0 && (in_bits[node.0] & (1u128 << index)) != 0
            }
            BorrowedLivenessInner::Legacy { state, .. } => state
                .node_flow::<LiveVariableLattice>(node)
                .get_in()
                .is_live(index),
        }
    }

    #[inline]
    pub(crate) fn is_live_out(&self, node: DiGraphNode, index: i32) -> bool {
        match &self.inner {
            BorrowedLivenessInner::FastU128 { out_bits, .. } => {
                index >= 0 && (out_bits[node.0] & (1u128 << index)) != 0
            }
            BorrowedLivenessInner::Legacy { state, .. } => state
                .node_flow::<LiveVariableLattice>(node)
                .get_out()
                .is_live(index),
        }
    }

    #[inline]
    pub(crate) fn is_ordered_escaped(&self, index: i32) -> bool {
        match &self.inner {
            BorrowedLivenessInner::FastU128 {
                ordered_escaped_mask,
                ..
            } => index >= 0 && (*ordered_escaped_mask & (1u128 << index)) != 0,
            BorrowedLivenessInner::Legacy {
                ordered_escaped_bits,
                ..
            } => ordered_escaped_bits.get(index),
        }
    }

    #[inline]
    pub(crate) fn ordered_escaped_mask_u128(&self) -> u128 {
        match &self.inner {
            BorrowedLivenessInner::FastU128 {
                ordered_escaped_mask,
                ..
            } => *ordered_escaped_mask,
            BorrowedLivenessInner::Legacy {
                ordered_escaped_bits,
                ..
            } => bitset_to_u128(ordered_escaped_bits),
        }
    }
}

#[inline]
fn bitset_to_u128(bits: &BitSet) -> u128 {
    let mut mask = 0u128;
    let mut i = bits.next_set_bit(0);
    while (0..128).contains(&i) {
        mask |= 1u128 << i;
        i = bits.next_set_bit(i + 1);
    }
    mask
}

/// Rust-only (performance divergence): runs backward liveness in a flat `Vec<u128>` lattice with
/// per-CFG-node `(gen, kill)` caching (invalidated only if `NAME("arguments")` dynamically escapes
/// parameters) and parent-token conditional-child dispatch.
#[allow(clippy::too_many_arguments)]
fn run_liveness_u128(
    ast: &Ast,
    cfg: ControlFlowGraph<NodeId>,
    name_bits: u64,
    lookup_local: &impl Fn(&JsString) -> Option<u32>,
    mut escaped_mask: u128,
    mut ordered_escaped_mask: u128,
    param_escaped_mask: u128,
    param_ordered_escaped_mask: u128,
) -> (ControlFlowGraph<NodeId>, Vec<u128>, Vec<u128>, u128) {
    let node_count = cfg.get_node_count();
    let implicit_return = cfg.get_implicit_return();
    let mut in_bits = vec![0u128; node_count];
    let mut out_bits = vec![0u128; node_count];
    let mut step_counts = vec![0i32; node_count];
    // Per-CFG-node `(gen, kill, version)` cache (`ver == 0` = uncomputed).
    let mut gk_cache = vec![(0u128, 0u128, 0u8); node_count];
    let mut escaped_version = 1u8;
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
        let edges = cfg.node_out_edges(cur_node);
        let mut out_val = 0u128;
        let mut has_ex = false;
        for &edge in edges {
            if *cfg.edge_value(edge) == Branch::ON_EX {
                has_ex = true;
            }
            let dest = cfg.edge_node_b(edge);
            if dest != implicit_return {
                out_val |= in_bits[dest.0];
            }
        }
        if !edges.is_empty() {
            out_bits[cur_node.0] = out_val;
        } else {
            out_val = out_bits[cur_node.0];
        }

        let (gen_bits, kill_bits) = {
            let cached = gk_cache[cur_node.0];
            if cached.2 == escaped_version {
                (cached.0, cached.1)
            } else {
                let mut g = 0u128;
                let mut k = 0u128;
                let mut escaped_changed = false;
                let mut _has_write = false;
                let value = cur_node.get_value(&cfg).unwrap();
                compute_gen_kill_u128(
                    ast,
                    value,
                    &mut g,
                    &mut k,
                    false,
                    has_ex,
                    name_bits,
                    lookup_local,
                    &mut escaped_mask,
                    &mut ordered_escaped_mask,
                    param_escaped_mask,
                    param_ordered_escaped_mask,
                    &mut escaped_changed,
                    &mut _has_write,
                );
                if escaped_changed {
                    escaped_version = escaped_version.wrapping_add(1).max(1);
                    gk_cache[cur_node.0] = (0, 0, 0);
                } else {
                    gk_cache[cur_node.0] = (g, k, escaped_version);
                }
                (g, k)
            }
        };

        let new_in = (out_val & !kill_bits) | gen_bits;
        if new_in != in_bits[cur_node.0] {
            in_bits[cur_node.0] = new_in;
            for &edge in cfg.node_in_edges(cur_node) {
                let prev = cfg.edge_node_a(edge);
                if prev != implicit_return {
                    work_queue.add(prev);
                }
            }
        }
    }
    (cfg, in_bits, out_bits, ordered_escaped_mask)
}

/// The variables of a function as bits by their index in `FunctionVars::ordered`.
struct FunctionMasks {
    /// A bit for the hash of each name.
    name_bits: u64,
    /// `escaped` by name, and all escaped variables.
    escaped_mask: u128,
    ordered_escaped_mask: u128,
    /// The parameters, which a use of `arguments` lets escape.
    param_escaped_mask: u128,
    param_ordered_escaped_mask: u128,
}

impl FunctionMasks {
    fn new(
        ast: &Ast,
        function: NodeId,
        vars: &crate::function_vars::FunctionVars,
        escaped: &[usize],
        escape_params_immediately: bool,
    ) -> Option<Self> {
        let params = NodeUtil::get_function_parameters(ast, function);
        let mut param_escaped_mask = 0u128;
        let mut param_ordered_escaped_mask = 0u128;
        let mut child = params.get_first_child(ast);
        while let Some(param) = child {
            child = param.get_next(ast);
            if param.is_name(ast) {
                let name = param.get_string_ref(ast);
                let index = vars
                    .ordered
                    .iter()
                    .position(|var| var.scope == 0 && var.name == *name)?;
                param_ordered_escaped_mask |= 1u128 << index;
                if vars.all.get(name).copied() == Some(index) {
                    param_escaped_mask |= 1u128 << index;
                }
            }
        }
        let mut ordered_escaped_mask = 0u128;
        for &e in escaped {
            ordered_escaped_mask |= 1u128 << e;
        }
        let mut name_bits = 0u64;
        let mut escaped_mask = 0u128;
        for (name, &idx) in &vars.all {
            name_bits |= 1u64 << (name.hash_bits_u32() & 63);
            if (ordered_escaped_mask & (1u128 << idx)) != 0 {
                escaped_mask |= 1u128 << idx;
            }
        }
        if escape_params_immediately {
            escaped_mask |= param_escaped_mask;
            ordered_escaped_mask |= param_ordered_escaped_mask;
        }
        Some(Self {
            name_bits,
            escaped_mask,
            ordered_escaped_mask,
            param_escaped_mask,
            param_ordered_escaped_mask,
        })
    }
}

/// Rust-only (performance divergence): fast local-variable lookup table for small functions
/// (`<= 16` interned variable names), replacing `IndexMap<JsString, usize>` hash probes with an
/// inline L1-resident scan over 32-bit pool IDs.
enum FastLocalLookup<'a> {
    Small {
        entries: [(u32, u8); 16],
        len: u8,
        fallback: &'a IndexMap<JsString, usize>,
    },
    Map(&'a IndexMap<JsString, usize>),
}

impl<'a> FastLocalLookup<'a> {
    fn new(all: &'a IndexMap<JsString, usize>) -> Self {
        if all.len() <= 16 {
            let mut entries = [(0u32, 0u8); 16];
            let mut ok = true;
            for (slot, (name, &idx)) in all.iter().enumerate() {
                if let Some(pid) = name.interned_pool_id()
                    && idx <= u8::MAX as usize
                {
                    entries[slot] = (pid, idx as u8);
                } else {
                    ok = false;
                    break;
                }
            }
            if ok {
                return Self::Small {
                    entries,
                    len: all.len() as u8,
                    fallback: all,
                };
            }
        }
        Self::Map(all)
    }

    #[inline]
    fn get(&self, name: &JsString) -> Option<u32> {
        match self {
            Self::Small {
                entries,
                len,
                fallback,
            } => {
                if let Some(pid) = name.interned_pool_id() {
                    for &(k, idx) in &entries[..usize::from(*len)] {
                        if k == pid {
                            return Some(u32::from(idx));
                        }
                    }
                    None
                } else {
                    fallback.get(name).map(|&idx| idx as u32)
                }
            }
            Self::Map(all) => all.get(name).map(|&idx| idx as u32),
        }
    }
}

/// Rust-only (performance divergence): `gen` and `kill` of single graph nodes for an analysis
/// without the graph (`structured_liveness`).
pub(crate) struct NodeGenKill<'a> {
    lookup: FastLocalLookup<'a>,
    masks: FunctionMasks,
}

impl<'a> NodeGenKill<'a> {
    /// None unless `run_for_function_vars` has a bit for every variable.
    pub(crate) fn new(
        ast: &Ast,
        function: NodeId,
        vars: &'a crate::function_vars::FunctionVars,
        escaped: &[usize],
        escape_params_immediately: bool,
    ) -> Option<Self> {
        if vars.ordered.len() > 128 || *FAST_LIVENESS_MODE != FastLivenessMode::On {
            return None;
        }
        let masks = FunctionMasks::new(ast, function, vars, escaped, escape_params_immediately)?;
        let lookup = FastLocalLookup::new(&vars.all);
        Some(Self { lookup, masks })
    }

    pub(crate) fn ordered_escaped_mask(&self) -> u128 {
        self.masks.ordered_escaped_mask
    }

    /// `gen` and `kill` of the graph node `root`, which has no edge to an exception handler; None
    /// when it lets the parameters escape, which changes the sets of the other nodes.
    #[cfg(test)]
    pub(crate) fn of(&self, ast: &Ast, root: NodeId) -> Option<(u128, u128)> {
        self.of_with_has_write(ast, root).map(|(g, k, _)| (g, k))
    }

    /// Like `of`, also reporting whether `root` may write any variable in `LiveRangeChecker`
    /// (allowing `CoalesceVariableNames` to skip `LiveRangeChecker` on pure-read statements).
    pub(crate) fn of_with_has_write(&self, ast: &Ast, root: NodeId) -> Option<(u128, u128, bool)> {
        let (mut r#gen, mut kill) = (0, 0);
        let mut has_write = matches!(
            root.get_token(ast),
            Token::FUNCTION | Token::FOR_IN | Token::FOR_OF | Token::FOR_AWAIT_OF
        );
        let mut escaped_mask = self.masks.escaped_mask;
        let mut ordered_escaped_mask = self.masks.ordered_escaped_mask;
        compute_gen_kill_u128(
            ast,
            root,
            &mut r#gen,
            &mut kill,
            /* track_writes= */ true,
            /* conditional= */ false,
            self.masks.name_bits,
            &|name| self.lookup.get(name),
            &mut escaped_mask,
            &mut ordered_escaped_mask,
            self.masks.param_escaped_mask,
            self.masks.param_ordered_escaped_mask,
            &mut false,
            &mut has_write,
        );
        (ordered_escaped_mask == self.masks.ordered_escaped_mask
            && escaped_mask == self.masks.escaped_mask)
            .then_some((r#gen, kill, has_write))
    }
}

#[inline]
fn add_to_mask_if_local(
    ast: &Ast,
    node: NodeId,
    mask: &mut u128,
    name_bits: u64,
    lookup_local: &impl Fn(&JsString) -> Option<u32>,
    escaped_mask: u128,
) {
    check_state!(node.is_name(ast), "%s", node.to_string(ast));
    let name = node.get_string_ref(ast);
    let bit64 = 1u64 << (name.hash_bits_u32() & 63);
    if (name_bits & bit64) == 0 {
        return;
    }
    let Some(idx) = lookup_local(name) else {
        return;
    };
    let bit = 1u128 << idx;
    if (escaped_mask & bit) == 0 {
        *mask |= bit;
    }
}

#[allow(clippy::too_many_arguments)]
fn compute_gen_kill_u128(
    ast: &Ast,
    mut n: NodeId,
    r#gen: &mut u128,
    kill: &mut u128,
    track_writes: bool,
    conditional: bool,
    name_bits: u64,
    lookup_local: &impl Fn(&JsString) -> Option<u32>,
    escaped_mask: &mut u128,
    ordered_escaped_mask: &mut u128,
    param_escaped_mask: u128,
    param_ordered_escaped_mask: u128,
    escaped_changed: &mut bool,
    has_write: &mut bool,
) {
    'descend: loop {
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
            | Token::DEBUGGER
            | Token::SCRIPT
            | Token::ROOT
            | Token::BLOCK => return,
            Token::FUNCTION => {
                if track_writes {
                    *has_write = true;
                }
                return;
            }
            Token::GETPROP => {
                let Some(receiver) = n.get_first_child(ast) else {
                    return;
                };
                n = receiver;
                continue 'descend;
            }
            Token::WHILE | Token::DO | Token::IF | Token::FOR => {
                n = NodeUtil::get_condition_expression(ast, n).unwrap();
                continue 'descend;
            }
            Token::FOR_OF | Token::FOR_AWAIT_OF | Token::FOR_IN => {
                let mut lhs = n.get_first_child(ast).unwrap();
                if NodeUtil::is_name_declaration(ast, Some(lhs)) {
                    lhs = lhs.get_last_child(ast).unwrap();
                }
                n = lhs;
                continue 'descend;
            }
            Token::LET | Token::CONST | Token::VAR => {
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    child = c.get_next(ast);
                    if c.is_name(ast) {
                        if let Some(init) = c.get_first_child(ast) {
                            compute_gen_kill_u128(
                                ast,
                                init,
                                r#gen,
                                kill,
                                track_writes,
                                conditional,
                                name_bits,
                                lookup_local,
                                escaped_mask,
                                ordered_escaped_mask,
                                param_escaped_mask,
                                param_ordered_escaped_mask,
                                escaped_changed,
                                has_write,
                            );
                            if track_writes {
                                *has_write = true;
                            }
                            if !conditional {
                                add_to_mask_if_local(
                                    ast,
                                    c,
                                    kill,
                                    name_bits,
                                    lookup_local,
                                    *escaped_mask,
                                );
                            }
                        }
                    } else {
                        check_state!(c.is_destructuring_lhs(ast), "%s", c.to_string(ast));
                        if track_writes {
                            *has_write = true;
                        }
                        if !conditional {
                            let esc = *escaped_mask;
                            NodeUtil::visit_lhs_nodes_in_node_readonly(ast, c, &mut |lhs| {
                                add_to_mask_if_local(ast, lhs, kill, name_bits, lookup_local, esc);
                            });
                        }
                        compute_gen_kill_u128(
                            ast,
                            c.get_first_child(ast).unwrap(),
                            r#gen,
                            kill,
                            track_writes,
                            conditional,
                            name_bits,
                            lookup_local,
                            escaped_mask,
                            ordered_escaped_mask,
                            param_escaped_mask,
                            param_ordered_escaped_mask,
                            escaped_changed,
                            has_write,
                        );
                        compute_gen_kill_u128(
                            ast,
                            c.get_second_child(ast).unwrap(),
                            r#gen,
                            kill,
                            track_writes,
                            conditional,
                            name_bits,
                            lookup_local,
                            escaped_mask,
                            ordered_escaped_mask,
                            param_escaped_mask,
                            param_ordered_escaped_mask,
                            escaped_changed,
                            has_write,
                        );
                    }
                }
                return;
            }
            Token::NAME => {
                let name = n.get_string_ref(ast);
                if name.length() == 9 && *name == "arguments" {
                    let before = *escaped_mask;
                    *escaped_mask |= param_escaped_mask;
                    *ordered_escaped_mask |= param_ordered_escaped_mask;
                    if *escaped_mask != before {
                        *escaped_changed = true;
                    }
                } else if NodeUtil::is_lhs_by_destructuring(ast, n) {
                    if track_writes {
                        *has_write = true;
                    }
                } else {
                    add_to_mask_if_local(ast, n, r#gen, name_bits, lookup_local, *escaped_mask);
                }
                return;
            }
            Token::AND
            | Token::OR
            | Token::COALESCE
            | Token::HOOK
            | Token::OPTCHAIN_GETPROP
            | Token::OPTCHAIN_GETELEM
            | Token::OPTCHAIN_CALL
            | Token::DEFAULT_VALUE => {
                if let Some(first) = n.get_first_child(ast) {
                    compute_gen_kill_u128(
                        ast,
                        first,
                        r#gen,
                        kill,
                        track_writes,
                        conditional,
                        name_bits,
                        lookup_local,
                        escaped_mask,
                        ordered_escaped_mask,
                        param_escaped_mask,
                        param_ordered_escaped_mask,
                        escaped_changed,
                        has_write,
                    );
                    let mut child = first.get_next(ast);
                    while let Some(c) = child {
                        child = c.get_next(ast);
                        compute_gen_kill_u128(
                            ast,
                            c,
                            r#gen,
                            kill,
                            track_writes,
                            true,
                            name_bits,
                            lookup_local,
                            escaped_mask,
                            ordered_escaped_mask,
                            param_escaped_mask,
                            param_ordered_escaped_mask,
                            escaped_changed,
                            has_write,
                        );
                    }
                }
                return;
            }
            _ => {
                if NodeUtil::is_assignment_op(ast, n)
                    && n.get_first_child(ast).unwrap().is_name(ast)
                {
                    let lhs = n.get_first_child(ast).unwrap();
                    if track_writes {
                        *has_write = true;
                    }
                    if !conditional {
                        add_to_mask_if_local(
                            ast,
                            lhs,
                            kill,
                            name_bits,
                            lookup_local,
                            *escaped_mask,
                        );
                    }
                    if token != Token::ASSIGN {
                        add_to_mask_if_local(
                            ast,
                            lhs,
                            r#gen,
                            name_bits,
                            lookup_local,
                            *escaped_mask,
                        );
                    }
                    let rhs_cond = conditional
                        || matches!(
                            token,
                            Token::ASSIGN_AND | Token::ASSIGN_OR | Token::ASSIGN_COALESCE
                        );
                    compute_gen_kill_u128(
                        ast,
                        lhs.get_next(ast).unwrap(),
                        r#gen,
                        kill,
                        track_writes,
                        rhs_cond,
                        name_bits,
                        lookup_local,
                        escaped_mask,
                        ordered_escaped_mask,
                        param_escaped_mask,
                        param_ordered_escaped_mask,
                        escaped_changed,
                        has_write,
                    );
                    return;
                } else if token == Token::ASSIGN
                    && n.get_first_child(ast)
                        .unwrap()
                        .is_destructuring_pattern(ast)
                {
                    if track_writes {
                        *has_write = true;
                    }
                    if !conditional {
                        let esc = *escaped_mask;
                        NodeUtil::visit_lhs_nodes_in_node_readonly(ast, n, &mut |child| {
                            if child.is_name(ast) {
                                add_to_mask_if_local(
                                    ast,
                                    child,
                                    kill,
                                    name_bits,
                                    lookup_local,
                                    esc,
                                );
                            }
                        });
                    }
                    compute_gen_kill_u128(
                        ast,
                        n.get_first_child(ast).unwrap(),
                        r#gen,
                        kill,
                        track_writes,
                        conditional,
                        name_bits,
                        lookup_local,
                        escaped_mask,
                        ordered_escaped_mask,
                        param_escaped_mask,
                        param_ordered_escaped_mask,
                        escaped_changed,
                        has_write,
                    );
                    compute_gen_kill_u128(
                        ast,
                        n.get_second_child(ast).unwrap(),
                        r#gen,
                        kill,
                        track_writes,
                        conditional,
                        name_bits,
                        lookup_local,
                        escaped_mask,
                        ordered_escaped_mask,
                        param_escaped_mask,
                        param_ordered_escaped_mask,
                        escaped_changed,
                        has_write,
                    );
                    return;
                } else if matches!(
                    token,
                    Token::ASSIGN_AND | Token::ASSIGN_OR | Token::ASSIGN_COALESCE
                ) {
                    if let Some(first) = n.get_first_child(ast) {
                        compute_gen_kill_u128(
                            ast,
                            first,
                            r#gen,
                            kill,
                            track_writes,
                            conditional,
                            name_bits,
                            lookup_local,
                            escaped_mask,
                            ordered_escaped_mask,
                            param_escaped_mask,
                            param_ordered_escaped_mask,
                            escaped_changed,
                            has_write,
                        );
                        let mut child = first.get_next(ast);
                        while let Some(c) = child {
                            child = c.get_next(ast);
                            compute_gen_kill_u128(
                                ast,
                                c,
                                r#gen,
                                kill,
                                track_writes,
                                true,
                                name_bits,
                                lookup_local,
                                escaped_mask,
                                ordered_escaped_mask,
                                param_escaped_mask,
                                param_ordered_escaped_mask,
                                escaped_changed,
                                has_write,
                            );
                        }
                    }
                    return;
                } else {
                    let mut child = n.get_first_child(ast);
                    while let Some(c) = child {
                        child = c.get_next(ast);
                        if child.is_none() {
                            n = c;
                            continue 'descend;
                        }
                        compute_gen_kill_u128(
                            ast,
                            c,
                            r#gen,
                            kill,
                            track_writes,
                            conditional,
                            name_bits,
                            lookup_local,
                            escaped_mask,
                            ordered_escaped_mask,
                            param_escaped_mask,
                            param_ordered_escaped_mask,
                            escaped_changed,
                            has_write,
                        );
                    }
                    return;
                }
            }
        }
    }
}

impl PreparedLiveness {
    pub(crate) fn new(
        compiler: &mut AbstractCompiler,
        js_scope: ScopeId,
        js_scope_child: Option<ScopeId>,
        scope_creator: &mut dyn ScopeCreator,
        all_vars_declared_in_function: AllVarsDeclaredInFunction,
    ) -> Self {
        check_state!(
            js_scope.is_function_scope(compiler),
            "%s",
            js_scope.to_string(compiler)
        );
        let (all_vars_in_fn, ordered_vars) = all_vars_declared_in_function.into_parts();
        let mut escaped = IndexSet::<_>::default();
        compute_escaped(
            compiler,
            js_scope,
            &mut escaped,
            scope_creator,
            &all_vars_in_fn,
        );
        let mut scope_variables = IndexMap::<JsString, i32>::default();
        scope_variables.reserve(ordered_vars.len());
        let mut ordered_escaped_bits = BitSet::new(ordered_vars.len() as i32);
        let escaped_keys: Option<IndexSet<(JsString, NodeId)>> = if escaped.len() > 4 {
            let mut set = IndexSet::default();
            set.reserve(escaped.len());
            for &e in &escaped {
                set.insert((e.get_name(compiler), e.get_scope_root(compiler)));
            }
            Some(set)
        } else {
            None
        };
        let is_escaped = |v: VarId| -> bool {
            if escaped.is_empty() {
                return false;
            }
            if escaped.contains(&v) {
                return true;
            }
            if let Some(keys) = &escaped_keys {
                keys.contains(&(v.get_name(compiler), v.get_scope_root(compiler)))
            } else {
                escaped.iter().any(|e| e.equals(compiler, v))
            }
        };
        for (num, &v) in ordered_vars.iter().enumerate() {
            scope_variables.insert(v.get_name(compiler), num as i32);
            if is_escaped(v) {
                ordered_escaped_bits.set(num as i32);
            }
        }
        let mut local_var_indices = LookupMap::<JsString, i32>::with_capacity(all_vars_in_fn.len());
        let mut name_bits = 0u64;
        let mut escaped_bits = BitSet::new(ordered_vars.len() as i32);
        for (name, &var) in &all_vars_in_fn {
            let local_scope = var.get_scope(compiler);
            let local = if local_scope.is_function_block_scope(compiler) {
                LiveVariablesAnalysis::is_declared_in_function_block_or_parameter(
                    compiler,
                    local_scope,
                    name,
                )
            } else if local_scope == js_scope && js_scope_child.is_some() {
                LiveVariablesAnalysis::is_declared_in_function_block_or_parameter(
                    compiler,
                    js_scope_child.unwrap(),
                    name,
                )
            } else {
                local_scope.has_own_slot(compiler, name)
            };
            if local {
                let idx = scope_variables[&var.get_name(compiler)];
                name_bits |= 1u64 << (name.hash_bits_u32() & 63);
                local_var_indices.insert(name.clone(), idx);
                if is_escaped(var) {
                    escaped_bits.set(idx);
                }
            }
        }
        let params = NodeUtil::get_function_parameters(compiler, js_scope.get_root_node(compiler));
        let mut param_vars = Vec::new();
        let mut child = params.get_first_child(compiler);
        while let Some(param) = child {
            child = param.get_next(compiler);
            if param.is_name(compiler) {
                let param_var = js_scope.get_var_of_node(compiler, param).unwrap();
                let name = param.get_string_ref(compiler);
                let idx = local_var_indices
                    .get(name)
                    .copied()
                    .filter(|_| all_vars_in_fn[name].equals(compiler, param_var));
                let ord_idx = ordered_vars
                    .iter()
                    .position(|&v| v.equals(compiler, param_var))
                    .map(|p| p as i32);
                param_vars.push((param_var, idx, ord_idx));
            }
        }
        Self {
            escaped,
            scope_variables,
            ordered_vars,
            all_vars_in_fn,
            local_var_indices,
            name_bits,
            escaped_bits,
            ordered_escaped_bits,
            param_vars,
        }
    }

    /// Rust-only (performance divergence): `new` for a function that
    /// `crate::function_vars::FunctionVars::collect` handles, from the `Ast` alone, with the
    /// stand-in ids of `vars` (for `run_borrowed` on a worker thread). `escaped` is what
    /// `compute_escaped` finds (`FunctionVars::escaped`); `js_scope_child` whether `new` gets the
    /// function block scope as `js_scope_child`. `None` for a parameter `new` would resolve
    /// outside the function scope.
    pub(crate) fn from_function_vars(
        ast: &Ast,
        function: NodeId,
        vars: &crate::function_vars::FunctionVars,
        escaped: &[usize],
        js_scope_child: bool,
    ) -> Option<Self> {
        use crate::function_vars::FunctionVars;
        let all_vars_in_fn = vars.all_vars_in_fn();
        let ordered_vars = vars.ordered_ids();
        let escaped: IndexSet<VarId> = escaped.iter().map(|&i| FunctionVars::id(i)).collect();
        // Two variables of a function are equal (`AbstractVar#equals`: same name, same scope
        // root) only if they are the same variable, so `is_escaped` is a lookup by id.
        let mut scope_variables = IndexMap::<JsString, i32>::default();
        scope_variables.reserve(ordered_vars.len());
        let mut ordered_escaped_bits = BitSet::new(ordered_vars.len() as i32);
        for (num, var) in vars.ordered.iter().enumerate() {
            scope_variables.insert(var.name.clone(), num as i32);
            if escaped.contains(&FunctionVars::id(num)) {
                ordered_escaped_bits.set(num as i32);
            }
        }
        // `new` finds every variable of `getAllVariables` local: it is declared in its own scope,
        // which is the function block scope, the function scope (which is the parent of
        // `js_scope_child`), or another scope that has it as an own slot.
        let _ = js_scope_child;
        let mut local_var_indices = LookupMap::<JsString, i32>::with_capacity(all_vars_in_fn.len());
        let mut name_bits = 0u64;
        let mut escaped_bits = BitSet::new(ordered_vars.len() as i32);
        for (name, &var) in &all_vars_in_fn {
            let idx = scope_variables[name];
            name_bits |= 1u64 << (name.hash_bits_u32() & 63);
            local_var_indices.insert(name.clone(), idx);
            if escaped.contains(&var) {
                escaped_bits.set(idx);
            }
        }
        let params = NodeUtil::get_function_parameters(ast, function);
        let mut param_vars = Vec::new();
        let mut child = params.get_first_child(ast);
        while let Some(param) = child {
            child = param.get_next(ast);
            if param.is_name(ast) {
                // `jsScope.getVar(param)`: the function scope declares every parameter name
                // (`FunctionVars::collect` handles no `arguments`).
                let name = param.get_string_ref(ast);
                let index = vars
                    .ordered
                    .iter()
                    .position(|var| var.scope == 0 && var.name == *name)?;
                let param_var = FunctionVars::id(index);
                let idx = local_var_indices
                    .get(name)
                    .copied()
                    .filter(|_| all_vars_in_fn[name] == param_var);
                param_vars.push((param_var, idx, Some(index as i32)));
            }
        }
        Some(Self {
            escaped,
            scope_variables,
            ordered_vars,
            all_vars_in_fn,
            local_var_indices,
            name_bits,
            escaped_bits,
            ordered_escaped_bits,
            param_vars,
        })
    }

    /// Rust-only (performance divergence): runs liveness directly from `&FunctionVars` without
    /// constructing `PreparedLiveness`'s five auxiliary hash maps/sets when `vars.ordered.len() <= 128`
    /// and `CLOSURE_RS_FAST_LIVENESS=on`. Falls back to `from_function_vars` + `run_borrowed` for
    /// `> 128` variables or `off`/`verify` modes.
    pub(crate) fn run_for_function_vars(
        ast: &Ast,
        function: NodeId,
        vars: &crate::function_vars::FunctionVars,
        escaped: &[usize],
        cfg: ControlFlowGraph<NodeId>,
        escape_params_immediately: bool,
    ) -> Option<BorrowedLiveness> {
        let num_vars = vars.ordered.len();
        if num_vars <= 128 && *FAST_LIVENESS_MODE == FastLivenessMode::On {
            let FunctionMasks {
                name_bits,
                escaped_mask,
                ordered_escaped_mask,
                param_escaped_mask,
                param_ordered_escaped_mask,
            } = FunctionMasks::new(ast, function, vars, escaped, escape_params_immediately)?;
            let lookup = FastLocalLookup::new(&vars.all);
            let (cfg, in_bits, out_bits, final_ordered_escaped) = run_liveness_u128(
                ast,
                cfg,
                name_bits,
                &|name| lookup.get(name),
                escaped_mask,
                ordered_escaped_mask,
                param_escaped_mask,
                param_ordered_escaped_mask,
            );
            return Some(BorrowedLiveness {
                inner: BorrowedLivenessInner::FastU128 {
                    cfg,
                    in_bits,
                    out_bits,
                    ordered_escaped_mask: final_ordered_escaped,
                },
            });
        }
        let prepared = Self::from_function_vars(ast, function, vars, escaped, false)?;
        Some(prepared.run_borrowed(ast, cfg, escape_params_immediately))
    }

    pub(crate) fn ordered_vars(&self) -> &[VarId] {
        &self.ordered_vars
    }

    pub(crate) fn into_all_vars(self) -> IndexMap<JsString, VarId> {
        self.all_vars_in_fn
    }

    fn run_borrowed_legacy(
        &self,
        ast: &Ast,
        cfg: ControlFlowGraph<NodeId>,
        escape_params_immediately: bool,
    ) -> (DataFlowAnalysisState<NodeId>, BitSet) {
        let num_vars = self.ordered_vars.len() as i32;
        let mut state = DataFlowAnalysisState::new(cfg, false, false);
        let mut escaped_bits = self.escaped_bits.clone();
        let mut ordered_escaped_bits = self.ordered_escaped_bits.clone();
        if escape_params_immediately {
            for &(_, idx, ord_idx) in &self.param_vars {
                if let Some(idx) = idx {
                    escaped_bits.set(idx);
                }
                if let Some(ord_idx) = ord_idx {
                    ordered_escaped_bits.set(ord_idx);
                }
            }
        }
        let local_var_indices = &self.local_var_indices;
        let param_vars = &self.param_vars;
        state.run_indexed_readonly(
            ast,
            false,
            || LiveVariableLattice::new(num_vars),
            || LiveVariableLattice::new(num_vars),
            |acc, x| acc.live_set.or(&x.live_set),
            |cfg, cfg_node, node, mut input| {
                let mut r#gen = BitSet::new(input.live_set.size());
                let mut kill = BitSet::new(input.live_set.size());
                let conditional = cfg
                    .node_out_edges(cfg_node)
                    .iter()
                    .any(|&edge| *edge.get_value(cfg) == Branch::ON_EX);
                LiveVariablesAnalysis::compute_gen_kill_ast_borrowed(
                    ast,
                    node,
                    &mut r#gen,
                    &mut kill,
                    conditional,
                    local_var_indices,
                    &mut escaped_bits,
                    &mut ordered_escaped_bits,
                    param_vars,
                );
                input.live_set.and_not(&kill);
                input.live_set.or(&r#gen);
                input
            },
        );
        (state, ordered_escaped_bits)
    }

    fn run_borrowed_fast_u128(
        &self,
        ast: &Ast,
        cfg: ControlFlowGraph<NodeId>,
        escape_params_immediately: bool,
    ) -> (ControlFlowGraph<NodeId>, Vec<u128>, Vec<u128>, u128) {
        let mut escaped_mask = bitset_to_u128(&self.escaped_bits);
        let mut ordered_escaped_mask = bitset_to_u128(&self.ordered_escaped_bits);
        let mut param_escaped_mask = 0u128;
        let mut param_ordered_escaped_mask = 0u128;
        for &(_, idx, ord_idx) in &self.param_vars {
            if let Some(idx) = idx {
                param_escaped_mask |= 1u128 << idx;
            }
            if let Some(ord_idx) = ord_idx {
                param_ordered_escaped_mask |= 1u128 << ord_idx;
            }
        }
        if escape_params_immediately {
            escaped_mask |= param_escaped_mask;
            ordered_escaped_mask |= param_ordered_escaped_mask;
        }
        run_liveness_u128(
            ast,
            cfg,
            self.name_bits,
            &|name| self.local_var_indices.get(name).map(|&idx| idx as u32),
            escaped_mask,
            ordered_escaped_mask,
            param_escaped_mask,
            param_ordered_escaped_mask,
        )
    }

    /// Runs backward liveness analysis borrowing this `PreparedLiveness` so worker threads perform
    /// zero cross-thread allocations or frees of variable maps.
    pub(crate) fn run_borrowed(
        &self,
        ast: &Ast,
        cfg: ControlFlowGraph<NodeId>,
        escape_params_immediately: bool,
    ) -> BorrowedLiveness {
        let mode = *FAST_LIVENESS_MODE;
        if self.ordered_vars.len() <= 128 && mode != FastLivenessMode::Off {
            let (cfg, in_bits, out_bits, ordered_escaped_mask) =
                self.run_borrowed_fast_u128(ast, cfg, escape_params_immediately);
            if mode == FastLivenessMode::Verify {
                let (legacy_state, legacy_escaped) =
                    self.run_borrowed_legacy(ast, cfg, escape_params_immediately);
                assert_eq!(
                    ordered_escaped_mask,
                    bitset_to_u128(&legacy_escaped),
                    "CLOSURE_RS_FAST_LIVENESS=verify: ordered_escaped_bits mismatch"
                );
                for node_idx in 0..legacy_state.cfg.get_node_count() {
                    let gn = DiGraphNode(node_idx);
                    let leg = legacy_state.node_flow::<LiveVariableLattice>(gn);
                    assert_eq!(
                        in_bits[node_idx],
                        bitset_to_u128(&leg.get_in().live_set),
                        "CLOSURE_RS_FAST_LIVENESS=verify: IN mismatch at node {}",
                        node_idx
                    );
                    assert_eq!(
                        out_bits[node_idx],
                        bitset_to_u128(&leg.get_out().live_set),
                        "CLOSURE_RS_FAST_LIVENESS=verify: OUT mismatch at node {}",
                        node_idx
                    );
                }
                return BorrowedLiveness {
                    inner: BorrowedLivenessInner::FastU128 {
                        cfg: legacy_state.into_cfg(),
                        in_bits,
                        out_bits,
                        ordered_escaped_mask,
                    },
                };
            }
            return BorrowedLiveness {
                inner: BorrowedLivenessInner::FastU128 {
                    cfg,
                    in_bits,
                    out_bits,
                    ordered_escaped_mask,
                },
            };
        }
        let (state, ordered_escaped_bits) =
            self.run_borrowed_legacy(ast, cfg, escape_params_immediately);
        BorrowedLiveness {
            inner: BorrowedLivenessInner::Legacy {
                state,
                ordered_escaped_bits,
            },
        }
    }

    pub(crate) fn into_analysis(self, cfg: ControlFlowGraph<NodeId>) -> LiveVariablesAnalysis {
        LiveVariablesAnalysis {
            state: DataFlowAnalysisState::new(cfg, false, false),
            escaped: self.escaped,
            scope_variables: self.scope_variables,
            ordered_vars: self.ordered_vars,
            all_vars_in_fn: self.all_vars_in_fn,
            local_var_indices: self.local_var_indices,
            escaped_bits: self.escaped_bits,
            ordered_escaped_bits: self.ordered_escaped_bits,
            param_vars: self.param_vars,
        }
    }
}

pub struct LiveVariablesAnalysis {
    state: DataFlowAnalysisState<NodeId>,
    escaped: IndexSet<VarId>,
    scope_variables: IndexMap<JsString, i32>,
    ordered_vars: Vec<VarId>,
    all_vars_in_fn: IndexMap<JsString, VarId>,
    /// Rust-only (performance divergence): precomputed local-variable indices, escaped bitsets,
    /// and parameter variable bindings so `compute_gen_kill`, `add_to_set_if_local`, and
    /// `mark_all_parameters_escaped` operate read-only on `&Ast` without scope lookups.
    local_var_indices: LookupMap<JsString, i32>,
    escaped_bits: BitSet,
    ordered_escaped_bits: BitSet,
    param_vars: Vec<(VarId, Option<i32>, Option<i32>)>,
}
impl LiveVariablesAnalysis {
    // port: LiveVariablesAnalysis#LiveVariablesAnalysis
    pub fn new(
        compiler: &mut AbstractCompiler,
        cfg: ControlFlowGraph<NodeId>,
        js_scope: ScopeId,
        js_scope_child: Option<ScopeId>,
        scope_creator: &mut dyn ScopeCreator,
        all_vars_declared_in_function: AllVarsDeclaredInFunction,
    ) -> Self {
        PreparedLiveness::new(
            compiler,
            js_scope,
            js_scope_child,
            scope_creator,
            all_vars_declared_in_function,
        )
        .into_analysis(cfg)
    }
    /// Rust-only (performance divergence): runs indexed backward liveness analysis read-only
    /// against `&Ast` without requiring `&mut AbstractCompiler`, safe on worker threads.
    pub(crate) fn analyze_readonly(&mut self, ast: &Ast) {
        let num_vars = self.ordered_vars.len() as i32;
        let state = &mut self.state;
        let local_var_indices = &self.local_var_indices;
        let escaped_bits = &mut self.escaped_bits;
        let ordered_escaped_bits = &mut self.ordered_escaped_bits;
        let escaped = &mut self.escaped;
        let param_vars = &self.param_vars;
        state.run_indexed_readonly(
            ast,
            false,
            || LiveVariableLattice::new(num_vars),
            || LiveVariableLattice::new(num_vars),
            |acc, x| acc.live_set.or(&x.live_set),
            |cfg, cfg_node, node, mut input| {
                let mut r#gen = BitSet::new(input.live_set.size());
                let mut kill = BitSet::new(input.live_set.size());
                let conditional = cfg
                    .node_out_edges(cfg_node)
                    .iter()
                    .any(|&edge| *edge.get_value(cfg) == Branch::ON_EX);
                Self::compute_gen_kill_ast(
                    ast,
                    node,
                    &mut r#gen,
                    &mut kill,
                    conditional,
                    local_var_indices,
                    escaped_bits,
                    ordered_escaped_bits,
                    escaped,
                    param_vars,
                );
                input.live_set.and_not(&kill);
                input.live_set.or(&r#gen);
                input
            },
        );
    }
    pub(crate) fn ordered_escaped_bits(&self) -> &BitSet {
        &self.ordered_escaped_bits
    }
    pub(crate) fn into_all_vars(self) -> IndexMap<JsString, VarId> {
        self.all_vars_in_fn
    }
    pub(crate) fn mark_all_parameters_escaped_readonly(&mut self) {
        Self::mark_params_escaped(
            &mut self.escaped,
            &mut self.escaped_bits,
            &mut self.ordered_escaped_bits,
            &self.param_vars,
        );
    }
    fn mark_params_escaped(
        escaped: &mut IndexSet<VarId>,
        escaped_bits: &mut BitSet,
        ordered_escaped_bits: &mut BitSet,
        param_vars: &[(VarId, Option<i32>, Option<i32>)],
    ) {
        for &(param_var, idx, ord_idx) in param_vars {
            escaped.insert(param_var);
            if let Some(idx) = idx {
                escaped_bits.set(idx);
            }
            if let Some(ord_idx) = ord_idx {
                ordered_escaped_bits.set(ord_idx);
            }
        }
    }
    // port: LiveVariablesAnalysis#getEscapedLocals
    pub fn get_escaped_locals(&self) -> &IndexSet<VarId> {
        &self.escaped
    }
    // port: LiveVariablesAnalysis#getAllVariables
    pub fn get_all_variables(&self) -> &IndexMap<JsString, VarId> {
        &self.all_vars_in_fn
    }
    // port: LiveVariablesAnalysis#getAllVariablesInOrder
    pub fn get_all_variables_in_order(&self) -> &[VarId] {
        &self.ordered_vars
    }
    // port: LiveVariablesAnalysis#getVarIndex
    pub fn get_var_index(&self, var: &JsString) -> i32 {
        self.scope_variables[var]
    }
    pub fn into_cfg(self) -> ControlFlowGraph<NodeId> {
        self.state.into_cfg()
    }
    // port: LiveVariablesAnalysis#computeGenKill
    #[allow(clippy::too_many_arguments)]
    fn compute_gen_kill_ast_borrowed(
        ast: &Ast,
        n: NodeId,
        r#gen: &mut BitSet,
        kill: &mut BitSet,
        conditional: bool,
        local_var_indices: &LookupMap<JsString, i32>,
        escaped_bits: &mut BitSet,
        ordered_escaped_bits: &mut BitSet,
        param_vars: &[(VarId, Option<i32>, Option<i32>)],
    ) {
        Self::compute_gen_kill_ast_inner(
            ast,
            n,
            r#gen,
            kill,
            conditional,
            local_var_indices,
            escaped_bits,
            ordered_escaped_bits,
            None,
            param_vars,
        );
    }

    // port: LiveVariablesAnalysis#computeGenKill
    #[allow(clippy::too_many_arguments)]
    fn compute_gen_kill_ast(
        ast: &Ast,
        n: NodeId,
        r#gen: &mut BitSet,
        kill: &mut BitSet,
        conditional: bool,
        local_var_indices: &LookupMap<JsString, i32>,
        escaped_bits: &mut BitSet,
        ordered_escaped_bits: &mut BitSet,
        escaped: &mut IndexSet<VarId>,
        param_vars: &[(VarId, Option<i32>, Option<i32>)],
    ) {
        Self::compute_gen_kill_ast_inner(
            ast,
            n,
            r#gen,
            kill,
            conditional,
            local_var_indices,
            escaped_bits,
            ordered_escaped_bits,
            Some(escaped),
            param_vars,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn compute_gen_kill_ast_inner(
        ast: &Ast,
        n: NodeId,
        r#gen: &mut BitSet,
        kill: &mut BitSet,
        conditional: bool,
        local_var_indices: &LookupMap<JsString, i32>,
        escaped_bits: &mut BitSet,
        ordered_escaped_bits: &mut BitSet,
        mut escaped: Option<&mut IndexSet<VarId>>,
        param_vars: &[(VarId, Option<i32>, Option<i32>)],
    ) {
        match n.get_token(ast) {
            Token::SCRIPT | Token::ROOT | Token::FUNCTION | Token::BLOCK => {}
            Token::WHILE | Token::DO | Token::IF | Token::FOR => Self::compute_gen_kill_ast_inner(
                ast,
                NodeUtil::get_condition_expression(ast, n).unwrap(),
                r#gen,
                kill,
                conditional,
                local_var_indices,
                escaped_bits,
                ordered_escaped_bits,
                escaped,
                param_vars,
            ),
            Token::FOR_OF | Token::FOR_AWAIT_OF | Token::FOR_IN => {
                let mut lhs = n.get_first_child(ast).unwrap();
                if NodeUtil::is_name_declaration(ast, Some(lhs)) {
                    lhs = lhs.get_last_child(ast).unwrap();
                }
                Self::compute_gen_kill_ast_inner(
                    ast,
                    lhs,
                    r#gen,
                    kill,
                    conditional,
                    local_var_indices,
                    escaped_bits,
                    ordered_escaped_bits,
                    escaped,
                    param_vars,
                );
            }
            Token::LET | Token::CONST | Token::VAR => {
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    child = c.get_next(ast);
                    if c.is_name(ast) {
                        if let Some(init) = c.get_first_child(ast) {
                            Self::compute_gen_kill_ast_inner(
                                ast,
                                init,
                                r#gen,
                                kill,
                                conditional,
                                local_var_indices,
                                escaped_bits,
                                ordered_escaped_bits,
                                escaped.as_deref_mut(),
                                param_vars,
                            );
                            if !conditional {
                                Self::add_to_set_if_local_ast(
                                    ast,
                                    c,
                                    kill,
                                    local_var_indices,
                                    escaped_bits,
                                );
                            }
                        }
                    } else {
                        check_state!(c.is_destructuring_lhs(ast), "%s", c.to_string(ast));
                        if !conditional {
                            NodeUtil::visit_lhs_nodes_in_node_readonly(ast, c, &mut |lhs| {
                                Self::add_to_set_if_local_ast(
                                    ast,
                                    lhs,
                                    kill,
                                    local_var_indices,
                                    escaped_bits,
                                )
                            });
                        }
                        Self::compute_gen_kill_ast_inner(
                            ast,
                            c.get_first_child(ast).unwrap(),
                            r#gen,
                            kill,
                            conditional,
                            local_var_indices,
                            escaped_bits,
                            ordered_escaped_bits,
                            escaped.as_deref_mut(),
                            param_vars,
                        );
                        Self::compute_gen_kill_ast_inner(
                            ast,
                            c.get_second_child(ast).unwrap(),
                            r#gen,
                            kill,
                            conditional,
                            local_var_indices,
                            escaped_bits,
                            ordered_escaped_bits,
                            escaped.as_deref_mut(),
                            param_vars,
                        );
                    }
                }
            }
            Token::NAME => {
                if n.get_string_ref(ast) == "arguments" {
                    for &(param_var, idx, ord_idx) in param_vars {
                        if let Some(esc) = escaped.as_deref_mut() {
                            esc.insert(param_var);
                        }
                        if let Some(idx) = idx {
                            escaped_bits.set(idx);
                        }
                        if let Some(ord_idx) = ord_idx {
                            ordered_escaped_bits.set(ord_idx);
                        }
                    }
                } else if !NodeUtil::is_lhs_by_destructuring(ast, n) {
                    Self::add_to_set_if_local_ast(ast, n, r#gen, local_var_indices, escaped_bits);
                }
            }
            _ => {
                if NodeUtil::is_assignment_op(ast, n)
                    && n.get_first_child(ast).unwrap().is_name(ast)
                {
                    let lhs = n.get_first_child(ast).unwrap();
                    if !conditional {
                        Self::add_to_set_if_local_ast(
                            ast,
                            lhs,
                            kill,
                            local_var_indices,
                            escaped_bits,
                        );
                    }
                    if !n.is_assign(ast) {
                        Self::add_to_set_if_local_ast(
                            ast,
                            lhs,
                            r#gen,
                            local_var_indices,
                            escaped_bits,
                        );
                    }
                    Self::compute_gen_kill_of_child_ast_inner(
                        ast,
                        lhs.get_next(ast).unwrap(),
                        r#gen,
                        kill,
                        conditional,
                        local_var_indices,
                        escaped_bits,
                        ordered_escaped_bits,
                        escaped,
                        param_vars,
                    );
                } else if n.is_assign(ast)
                    && n.get_first_child(ast)
                        .unwrap()
                        .is_destructuring_pattern(ast)
                {
                    if !conditional {
                        NodeUtil::visit_lhs_nodes_in_node_readonly(ast, n, &mut |child| {
                            if child.is_name(ast) {
                                Self::add_to_set_if_local_ast(
                                    ast,
                                    child,
                                    kill,
                                    local_var_indices,
                                    escaped_bits,
                                );
                            }
                        });
                    }
                    Self::compute_gen_kill_ast_inner(
                        ast,
                        n.get_first_child(ast).unwrap(),
                        r#gen,
                        kill,
                        conditional,
                        local_var_indices,
                        escaped_bits,
                        ordered_escaped_bits,
                        escaped.as_deref_mut(),
                        param_vars,
                    );
                    Self::compute_gen_kill_ast_inner(
                        ast,
                        n.get_second_child(ast).unwrap(),
                        r#gen,
                        kill,
                        conditional,
                        local_var_indices,
                        escaped_bits,
                        ordered_escaped_bits,
                        escaped,
                        param_vars,
                    );
                } else {
                    let mut child = n.get_first_child(ast);
                    while let Some(c) = child {
                        child = c.get_next(ast);
                        Self::compute_gen_kill_of_child_ast_inner(
                            ast,
                            c,
                            r#gen,
                            kill,
                            conditional,
                            local_var_indices,
                            escaped_bits,
                            ordered_escaped_bits,
                            escaped.as_deref_mut(),
                            param_vars,
                        );
                    }
                }
            }
        }
    }

    /// Computes the GEN and KILL set of `child`, treating it as conditionally executed if its
    /// parent may skip evaluating it, e.g. the right-hand side of `&&` or the default value in a
    /// destructuring pattern.
    // port: LiveVariablesAnalysis#computeGenKillOfChild
    #[allow(clippy::too_many_arguments)]
    fn compute_gen_kill_of_child_ast_inner(
        ast: &Ast,
        child: NodeId,
        r#gen: &mut BitSet,
        kill: &mut BitSet,
        conditional: bool,
        local_var_indices: &LookupMap<JsString, i32>,
        escaped_bits: &mut BitSet,
        ordered_escaped_bits: &mut BitSet,
        escaped: Option<&mut IndexSet<VarId>>,
        param_vars: &[(VarId, Option<i32>, Option<i32>)],
    ) {
        Self::compute_gen_kill_ast_inner(
            ast,
            child,
            r#gen,
            kill,
            conditional || EvaluationOrder::is_conditional_child(ast, child),
            local_var_indices,
            escaped_bits,
            ordered_escaped_bits,
            escaped,
            param_vars,
        );
    }
    // port: LiveVariablesAnalysis#addToSetIfLocal
    #[inline]
    fn add_to_set_if_local_ast(
        ast: &Ast,
        node: NodeId,
        set: &mut BitSet,
        local_var_indices: &LookupMap<JsString, i32>,
        escaped_bits: &BitSet,
    ) {
        check_state!(node.is_name(ast), "%s", node.to_string(ast));
        let name = node.get_string_ref(ast);
        let Some(&idx) = local_var_indices.get(name) else {
            return;
        };
        if !escaped_bits.get(idx) {
            set.set(idx);
        }
    }
    // port: LiveVariablesAnalysis#isDeclaredInFunctionBlockOrParameter
    fn is_declared_in_function_block_or_parameter(
        compiler: &AbstractCompiler,
        scope: ScopeId,
        name: &JsString,
    ) -> bool {
        check_state!(scope.is_function_block_scope(compiler));
        scope.has_own_slot(compiler, name)
            || scope
                .get_parent(compiler)
                .unwrap()
                .has_own_slot(compiler, name)
    }
    // port: LiveVariablesAnalysis#markAllParametersEscaped
    pub fn mark_all_parameters_escaped(&mut self, _compiler: &mut AbstractCompiler) {
        self.mark_all_parameters_escaped_readonly();
    }
}
impl DataFlowAnalysis<NodeId, LiveVariableLattice> for LiveVariablesAnalysis {
    fn state(&self) -> &DataFlowAnalysisState<NodeId> {
        &self.state
    }
    fn state_mut(&mut self) -> &mut DataFlowAnalysisState<NodeId> {
        &mut self.state
    }
    fn analyze_indexed(&mut self, compiler: &mut AbstractCompiler) {
        self.analyze_readonly(&compiler.ast);
    }
    // port: LiveVariablesAnalysis#isForward
    fn is_forward(&self) -> bool {
        false
    }
    // port: LiveVariablesAnalysis#createEntryLattice
    fn create_entry_lattice(&mut self, _compiler: &mut AbstractCompiler) -> LiveVariableLattice {
        LiveVariableLattice::new(self.ordered_vars.len() as i32)
    }
    // port: LiveVariablesAnalysis#createInitialEstimateLattice
    fn create_initial_estimate_lattice(&self) -> LiveVariableLattice {
        LiveVariableLattice::new(self.ordered_vars.len() as i32)
    }
    // port: LiveVariablesAnalysis#createFlowJoiner
    fn create_flow_joiner(&self) -> Box<dyn FlowJoiner<LiveVariableLattice>> {
        Box::new(LiveVariableJoinOp {
            result: LiveVariableLattice::new(self.ordered_vars.len() as i32),
        })
    }
    // port: LiveVariablesAnalysis#flowThrough
    fn flow_through(
        &mut self,
        compiler: &mut AbstractCompiler,
        node: NodeId,
        input: LiveVariableLattice,
    ) -> LiveVariableLattice {
        let mut r#gen = BitSet::new(input.live_set.size());
        let mut kill = BitSet::new(input.live_set.size());
        let cfg = self.get_cfg();
        let conditional = cfg.get_node(&Some(node)).is_some_and(|gn| {
            cfg.node_out_edges(gn)
                .iter()
                .any(|&edge| *edge.get_value(cfg) == Branch::ON_EX)
        });
        Self::compute_gen_kill_ast(
            &compiler.ast,
            node,
            &mut r#gen,
            &mut kill,
            conditional,
            &self.local_var_indices,
            &mut self.escaped_bits,
            &mut self.ordered_escaped_bits,
            &mut self.escaped,
            &self.param_vars,
        );
        // Java copies the shared input; here the input is owned (performance divergence).
        let mut result = input;
        result.live_set.and_not(&kill);
        result.live_set.or(&r#gen);
        result
    }
    fn node_to_string(&self, compiler: &AbstractCompiler, node: NodeId) -> String {
        node.to_string(compiler)
    }
}

impl crate::graph::annotation::Annotation for LiveVariableLattice {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
    fn to_string(&self) -> String {
        self.live_set.to_string()
    }
}
