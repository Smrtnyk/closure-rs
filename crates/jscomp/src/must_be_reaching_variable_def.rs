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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit ab8910a:
//   src/com/google/javascript/jscomp/MustBeReachingVariableDef.java.

use crate::graph::adjacency_graph::AdjacencyGraph;
use crate::{
    AbstractCompiler,
    control_flow_graph::ControlFlowGraph,
    data_flow_analysis::{
        DataFlowAnalysis, DataFlowAnalysisState, FlowJoiner, LatticeEquals, MAX_STEPS_PER_NODE,
        UniqueQueue,
    },
    graph::{
        di_graph::{DiGraph, DiGraphNode},
        graph::Graph,
        graph_node::GraphNode,
    },
    node_util::NodeUtil,
    var::VarId,
};
use closure_rhino::fast_hash::{IndexMap, IndexSet, LookupMap};
use closure_rhino::{
    check_argument, check_state,
    java_lang::JavaHashCode,
    js_string::JsString,
    node::{Ast, NodeId},
    token::Token,
};
use std::sync::{Arc, LazyLock};

#[derive(Clone, Copy, PartialEq, Eq)]
enum DenseMustDefMode {
    Off,
    On,
    Verify,
}

/// `CLOSURE_RS_DENSE_MUST_DEF=off` disables the dense flat-array `MustBeReachingVariableDef`
/// lattice in `PreparedMustDef::run_borrowed`; `=verify` runs both dense and legacy lattices
/// and asserts exact per-node, per-variable parity on every function.
static DENSE_MUST_DEF_MODE: LazyLock<DenseMustDefMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_DENSE_MUST_DEF").as_deref() {
            Ok("off") => DenseMustDefMode::Off,
            Ok("verify") => DenseMustDefMode::Verify,
            _ => DenseMustDefMode::On,
        },
    );

/// Rust-only (performance divergence): compact bitset over local variable slots `0..num_vars`.
/// Inline `u128` handles up to 128 variables without any heap allocation; rare functions with
/// more variables spill to a boxed `u64` tail.
#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct DenseVarSet {
    lo: u128,
    hi: Option<Box<[u64]>>,
}

impl DenseVarSet {
    #[inline]
    pub(crate) fn insert(&mut self, slot: usize) {
        if slot < 128 {
            self.lo |= 1u128 << slot;
        } else {
            let word = (slot - 128) >> 6;
            let bit = 1u64 << ((slot - 128) & 63);
            let words = self
                .hi
                .get_or_insert_with(|| vec![0u64; word + 1].into_boxed_slice());
            if word >= words.len() {
                let mut v = words.to_vec();
                v.resize(word + 1, 0);
                *words = v.into_boxed_slice();
            }
            words[word] |= bit;
        }
    }

    #[inline]
    pub(crate) fn contains(&self, slot: usize) -> bool {
        if slot < 128 {
            (self.lo & (1u128 << slot)) != 0
        } else if let Some(words) = &self.hi {
            let word = (slot - 128) >> 6;
            word < words.len() && (words[word] & (1u64 << ((slot - 128) & 63))) != 0
        } else {
            false
        }
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.lo == 0
            && self
                .hi
                .as_ref()
                .is_none_or(|words| words.iter().all(|&w| w == 0))
    }

    #[inline]
    pub(crate) fn intersects(&self, other: &Self) -> bool {
        if (self.lo & other.lo) != 0 {
            return true;
        }
        if let (Some(a), Some(b)) = (&self.hi, &other.hi) {
            return a.iter().zip(b.iter()).any(|(&x, &y)| (x & y) != 0);
        }
        false
    }
}

/// Rust-only (performance divergence): arena-stored reaching definition for the dense lattice.
#[derive(Clone)]
pub(crate) struct DenseDef {
    pub(crate) node: NodeId,
    pub(crate) depends: DenseVarSet,
    pub(crate) unknown_dependencies: bool,
}

const SLOT_UNSET: u32 = u32::MAX;
const SLOT_BOTTOM: u32 = u32::MAX - 1;
#[derive(Debug)]
pub struct Definition {
    pub node: NodeId,
    pub depends: IndexSet<VarId>,
    unknown_dependencies: bool,
}
impl Definition {
    // port: MustBeReachingVariableDef.Definition#Definition
    pub fn new(node: NodeId) -> Self {
        Self {
            node,
            depends: IndexSet::<_>::default(),
            unknown_dependencies: false,
        }
    }
    fn record_dependency(&mut self, name: &JsString, variables: &IndexMap<JsString, VarId>) {
        if let Some(&var) = variables.get(name) {
            self.depends.insert(var);
        } else {
            self.unknown_dependencies = true;
        }
    }

    // port: MustBeReachingVariableDef.Definition#toString
    pub fn to_string(&self, compiler: &AbstractCompiler) -> String {
        format!("Definition@{}", self.node.to_string(compiler))
    }
    // port: MustBeReachingVariableDef.Definition#hashCode
    pub fn hash_code(&self) -> i32 {
        self.node.hash_code()
    }
}
impl PartialEq for Definition {
    // port: MustBeReachingVariableDef.Definition#equals
    fn eq(&self, other: &Self) -> bool {
        self.node == other.node
    }
}
impl Eq for Definition {}
/// Rust-only (performance divergence): the map is shared copy-on-write (`Arc::make_mut` before a
/// change), so the lattice elements DataFlowAnalysis copies (Java shares references to them) cost
/// no map copy.
#[derive(Clone, Default)]
pub struct MustDef {
    pub reaching_def: Arc<IndexMap<VarId, Option<Arc<Definition>>>>,
}
impl MustDef {
    // port: MustBeReachingVariableDef.MustDef#MustDef()
    pub fn new() -> Self {
        Self::default()
    }
    // port: MustBeReachingVariableDef.MustDef#MustDef(Collection)
    pub fn new_with_vars(
        compiler: &AbstractCompiler,
        vars: impl IntoIterator<Item = VarId>,
    ) -> Self {
        Self::new_with_var_scope_roots(
            vars.into_iter()
                .map(|var| (var, var.get_scope(compiler).get_root_node(compiler))),
        )
    }

    /// Rust-only: `new_with_vars` with the root of each variable's scope given.
    pub(crate) fn new_with_var_scope_roots(
        vars: impl IntoIterator<Item = (VarId, NodeId)>,
    ) -> Self {
        let mut result = Self::new();
        let reaching_def = Arc::make_mut(&mut result.reaching_def);
        for (var, scope_root) in vars {
            reaching_def.insert(var, Some(Arc::new(Definition::new(scope_root))));
        }
        result
    }
    // port: MustBeReachingVariableDef.MustDef#MustDef(MustDef)
    pub fn copy(other: &Self) -> Self {
        Self {
            reaching_def: other.reaching_def.clone(),
        }
    }
    // port: MustBeReachingVariableDef.MustDef#hashCode
    pub fn hash_code(&self) -> i32 {
        self.reaching_def.iter().fold(0i32, |sum, (v, def)| {
            sum.wrapping_add(JavaHashCode::hash_code(v) ^ def.as_ref().map_or(0, |d| d.hash_code()))
        })
    }
}
impl PartialEq for MustDef {
    // port: MustBeReachingVariableDef.MustDef#equals
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.reaching_def, &other.reaching_def)
            || self.reaching_def.len() == other.reaching_def.len()
                && self
                    .reaching_def
                    .iter()
                    .all(|(k, v)| other.reaching_def.get(k) == Some(v))
    }
}
impl LatticeEquals for MustDef {
    // Rust-only (LatticeEquals): MustBeReachingVariableDef.MustDef#equals, as DataFlowAnalysis#flow calls it
    fn lattice_equals(&self, _compiler: &mut AbstractCompiler, other: &Self) -> bool {
        self == other
    }
}
pub struct MustDefJoin {
    result: MustDef,
}
impl MustDefJoin {
    // port: MustBeReachingVariableDef.MustDefJoin#mergeVarDef
    fn merge_var_def(&mut self, var: VarId, def: &Option<Arc<Definition>>) {
        Self::merge_var_def_into(&mut self.result, var, def);
    }

    fn merge_var_def_into(result: &mut MustDef, var: VarId, def: &Option<Arc<Definition>>) {
        let result_def = match result.reaching_def.get(&var) {
            None => def.clone(),
            Some(existing) if existing.is_none() || existing == def => return,
            Some(_) => None,
        };
        Arc::make_mut(&mut result.reaching_def).insert(var, result_def);
    }

    fn join_into(result: &mut MustDef, input: &MustDef) {
        if result.reaching_def.is_empty() {
            *result = input.clone();
            return;
        }
        if Arc::ptr_eq(&result.reaching_def, &input.reaching_def) {
            return;
        }
        for (&var, def) in input.reaching_def.iter() {
            Self::merge_var_def_into(result, var, def);
        }
    }
}
impl FlowJoiner<MustDef> for MustDefJoin {
    // port: MustBeReachingVariableDef.MustDefJoin#joinFlow
    fn join_flow(&mut self, _compiler: &mut AbstractCompiler, input: MustDef) {
        // Rust-only shortcut: merging into an empty result inserts every entry of the input in
        // order, which gives the input itself.
        if self.result.reaching_def.is_empty() {
            self.result = input;
            return;
        }
        if Arc::ptr_eq(&self.result.reaching_def, &input.reaching_def) {
            return;
        }
        for (var, def) in input.reaching_def.iter() {
            self.merge_var_def(*var, def);
        }
    }
    // port: MustBeReachingVariableDef.MustDefJoin#finish
    fn finish(self: Box<Self>) -> MustDef {
        self.result
    }
}

struct LegacyPreparedMustDef {
    escaped_var_ids: IndexSet<VarId>,
    param_var_ids: IndexSet<VarId>,
    all_vars_in_fn: IndexMap<JsString, VarId>,
    entry_lattice: MustDef,
}

/// Rust-only (performance divergence): precomputed per-function metadata for read-only
/// `MustBeReachingVariableDef` (and `MaybeReachingVariableUse`) execution on `&Ast`, using
/// dense variable slots `0..vars.all.len()` with zero per-CFG-node `IndexMap`/`Arc` churn.
pub(crate) struct PreparedMustDef<'a> {
    vars: &'a crate::function_vars::FunctionVars,
    name_bits: u64,
    num_vars: usize,
    escaped: DenseVarSet,
    params: DenseVarSet,
    param_slots: Vec<u32>,
    legacy: Option<Box<LegacyPreparedMustDef>>,
}

enum BorrowedMustDefInner {
    Dense {
        cfg: ControlFlowGraph<NodeId>,
        /// Flat `node_count * num_vars` table of `IN` slots (`SLOT_UNSET`, `SLOT_BOTTOM`, or `def_idx`).
        in_slots: Vec<u32>,
        defs: Vec<DenseDef>,
    },
    Legacy {
        state: DataFlowAnalysisState<NodeId>,
    },
}

pub(crate) struct BorrowedMustDef<'a> {
    inner: BorrowedMustDefInner,
    prepared: &'a PreparedMustDef<'a>,
}

impl<'a> BorrowedMustDef<'a> {
    pub(crate) fn cfg(&self) -> &ControlFlowGraph<NodeId> {
        match &self.inner {
            BorrowedMustDefInner::Dense { cfg, .. } => cfg,
            BorrowedMustDefInner::Legacy { state } => &state.cfg,
        }
    }

    /// Returns `(var_slot, def)` if `name` has a unique reaching definition at `use_node` that
    /// has no unknown dependencies and does not depend on any variable in `catch_slots`.
    pub(crate) fn get_candidate_def(
        &self,
        name: &JsString,
        use_node: NodeId,
        catch_slots: &DenseVarSet,
    ) -> Option<(usize, DenseDef)> {
        let slot = self.prepared.lookup_slot(name)?;
        match &self.inner {
            BorrowedMustDefInner::Dense {
                cfg,
                in_slots,
                defs,
            } => {
                let n = cfg.get_node(&Some(use_node))?;
                let def_id = in_slots[n.0 * self.prepared.num_vars + slot];
                if def_id >= SLOT_BOTTOM {
                    return None;
                }
                let def = &defs[def_id as usize];
                if def.unknown_dependencies || def.depends.intersects(catch_slots) {
                    return None;
                }
                Some((slot, def.clone()))
            }
            BorrowedMustDefInner::Legacy { state } => {
                let n = state.cfg.get_node(&Some(use_node))?;
                let legacy = self.prepared.legacy.as_deref().unwrap();
                let var = legacy.all_vars_in_fn.get(name)?;
                let def = state
                    .node_flow::<MustDef>(n)
                    .get_in()
                    .reaching_def
                    .get(var)?
                    .as_ref()?;
                if def.unknown_dependencies {
                    return None;
                }
                let mut depends = DenseVarSet::default();
                for &dep_var in &def.depends {
                    let dep_name = &self.prepared.vars.ordered
                        [crate::function_vars::FunctionVars::index(dep_var)]
                    .name;
                    if let Some(dep_slot) = self.prepared.lookup_slot(dep_name) {
                        depends.insert(dep_slot);
                    }
                }
                if depends.intersects(catch_slots) {
                    return None;
                }
                Some((
                    slot,
                    DenseDef {
                        node: def.node,
                        depends,
                        unknown_dependencies: false,
                    },
                ))
            }
        }
    }

    pub(crate) fn into_cfg(self) -> ControlFlowGraph<NodeId> {
        match self.inner {
            BorrowedMustDefInner::Dense { cfg, .. } => cfg,
            BorrowedMustDefInner::Legacy { state } => state.into_cfg(),
        }
    }
}

impl<'a> PreparedMustDef<'a> {
    fn build_legacy_from_compiler(
        compiler: &AbstractCompiler,
        escaped: &IndexSet<VarId>,
        all_vars_in_fn: IndexMap<JsString, VarId>,
    ) -> LegacyPreparedMustDef {
        let mut escaped_var_ids = IndexSet::default();
        let mut param_var_ids = IndexSet::default();
        let escaped_keys: Option<IndexSet<(JsString, NodeId)>> = if escaped.len() > 4 {
            let mut set = IndexSet::default();
            set.reserve(escaped.len());
            for &e in escaped {
                set.insert((e.get_name(compiler), e.get_scope_root(compiler)));
            }
            Some(set)
        } else {
            None
        };
        for &var in all_vars_in_fn.values() {
            let is_esc = if escaped.is_empty() {
                false
            } else if escaped.contains(&var) {
                true
            } else if let Some(keys) = &escaped_keys {
                keys.contains(&(var.get_name(compiler), var.get_scope_root(compiler)))
            } else {
                escaped.iter().any(|e| e.equals(compiler, var))
            };
            if is_esc {
                escaped_var_ids.insert(var);
            }
            if var.is_param(compiler) {
                param_var_ids.insert(var);
            }
        }
        let entry_lattice = MustDef::new_with_vars(compiler, all_vars_in_fn.values().copied());
        LegacyPreparedMustDef {
            escaped_var_ids,
            param_var_ids,
            all_vars_in_fn,
            entry_lattice,
        }
    }

    fn build_legacy_from_function_vars(
        vars: &crate::function_vars::FunctionVars,
        escaped: &[usize],
    ) -> LegacyPreparedMustDef {
        use crate::function_vars::FunctionVars;
        let all_vars_in_fn = vars.all_vars_in_fn();
        let mut escaped_var_ids = IndexSet::default();
        let mut param_var_ids = IndexSet::default();
        // Two variables of a function are equal only if they are the same variable.
        for &var in all_vars_in_fn.values() {
            let index = FunctionVars::index(var);
            if escaped.contains(&index) {
                escaped_var_ids.insert(var);
            }
            if vars.ordered[index].is_param() {
                param_var_ids.insert(var);
            }
        }
        let entry_lattice = MustDef::new_with_var_scope_roots(
            all_vars_in_fn
                .values()
                .map(|&var| (var, vars.scope_root(FunctionVars::index(var)))),
        );
        LegacyPreparedMustDef {
            escaped_var_ids,
            param_var_ids,
            all_vars_in_fn,
            entry_lattice,
        }
    }

    /// Rust-only (performance divergence): precomputes dense variable slot metadata directly from
    /// `FunctionVars` (borrowing `vars.all` without allocating a second variable map).
    pub(crate) fn from_function_vars(
        vars: &'a crate::function_vars::FunctionVars,
        escaped: &[usize],
    ) -> Self {
        let num_vars = vars.all.len();
        let mut name_bits = 0u64;
        let mut escaped_set = DenseVarSet::default();
        let mut params_set = DenseVarSet::default();
        let mut param_slots = Vec::new();
        for (slot, (name, &ordered_idx)) in vars.all.iter().enumerate() {
            name_bits |= 1u64 << (name.hash_code() as u32 & 63);
            if escaped.contains(&ordered_idx) {
                escaped_set.insert(slot);
            }
            if vars.ordered[ordered_idx].is_param() {
                params_set.insert(slot);
                param_slots.push(slot as u32);
            }
        }
        let need_legacy = *DENSE_MUST_DEF_MODE != DenseMustDefMode::On
            || crate::maybe_reaching_variable_use::dense_maybe_use_needs_legacy();
        let legacy =
            need_legacy.then(|| Box::new(Self::build_legacy_from_function_vars(vars, escaped)));
        Self {
            vars,
            name_bits,
            num_vars,
            escaped: escaped_set,
            params: params_set,
            param_slots,
            legacy,
        }
    }

    #[inline]
    pub(crate) fn num_vars(&self) -> usize {
        self.num_vars
    }

    #[inline]
    pub(crate) fn lookup_slot(&self, name: &JsString) -> Option<usize> {
        let bit = 1u64 << (name.hash_code() as u32 & 63);
        if (self.name_bits & bit) == 0 {
            return None;
        }
        self.vars.all.get_index_of(name)
    }

    #[inline]
    pub(crate) fn lookup_non_escaped_slot(&self, name: &JsString) -> Option<usize> {
        let slot = self.lookup_slot(name)?;
        (!self.escaped.contains(slot)).then_some(slot)
    }

    #[inline]
    pub(crate) fn slot_name(&self, slot: usize) -> &'a JsString {
        self.vars.all.get_index(slot).unwrap().0
    }

    #[inline]
    pub(crate) fn slot_ordered_index(&self, slot: usize) -> usize {
        *self.vars.all.get_index(slot).unwrap().1
    }

    pub(crate) fn legacy_parts(&self) -> (&IndexSet<VarId>, &IndexMap<JsString, VarId>) {
        let legacy = self
            .legacy
            .as_deref()
            .expect("legacy PreparedMustDef parts requested when legacy was disabled");
        (&legacy.escaped_var_ids, &legacy.all_vars_in_fn)
    }

    fn run_legacy(
        &self,
        ast: &Ast,
        cfg: ControlFlowGraph<NodeId>,
    ) -> DataFlowAnalysisState<NodeId> {
        let legacy = self.legacy.as_deref().unwrap();
        let mut state = DataFlowAnalysisState::new(cfg, true, false);
        let entry = &legacy.entry_lattice;
        state.run_indexed_readonly(
            ast,
            true,
            MustDef::new,
            || entry.clone(),
            MustDefJoin::join_into,
            |_cfg, _cfg_node, n, mut output| {
                MustBeReachingVariableDef::compute_must_def_ast(
                    ast,
                    n,
                    n,
                    &mut output,
                    false,
                    &legacy.all_vars_in_fn,
                    &legacy.escaped_var_ids,
                    &legacy.param_var_ids,
                );
                output
            },
        );
        state
    }

    fn run_dense(
        &self,
        ast: &Ast,
        cfg: ControlFlowGraph<NodeId>,
    ) -> (ControlFlowGraph<NodeId>, Vec<u32>, Vec<DenseDef>) {
        let node_count = cfg.get_node_count();
        let num_vars = self.num_vars;
        let implicit_return = cfg.get_implicit_return();
        let entry_node = cfg.get_entry();

        let mut defs = Vec::with_capacity(num_vars * 2 + 8);
        for (_, &ordered_idx) in &self.vars.all {
            defs.push(DenseDef {
                node: self.vars.scope_root(ordered_idx),
                depends: DenseVarSet::default(),
                unknown_dependencies: false,
            });
        }
        if num_vars == 0 {
            return (cfg, Vec::new(), defs);
        }

        let total_slots = node_count * num_vars;
        let mut in_slots = vec![SLOT_UNSET; total_slots];
        let mut out_slots = vec![SLOT_UNSET; total_slots];
        let mut step_counts = vec![0i32; node_count];
        let mut tmp = vec![SLOT_UNSET; num_vars];
        let mut def_cache: LookupMap<(NodeId, Option<NodeId>), u32> = LookupMap::default();
        let mut work_queue = UniqueQueue::for_cfg(&cfg, true);
        work_queue.init_all_except(node_count, implicit_return);

        let join_for_node = |cfg: &ControlFlowGraph<NodeId>,
                             in_slots: &mut [u32],
                             out_slots: &[u32],
                             defs: &[DenseDef],
                             node: DiGraphNode| {
            let dst_base = node.0 * num_vars;
            let dst = &mut in_slots[dst_base..dst_base + num_vars];
            if entry_node == node {
                for (slot, dst_slot) in dst.iter_mut().enumerate() {
                    *dst_slot = slot as u32;
                }
                return;
            }
            let edges = cfg.node_in_edges(node);
            match edges.len() {
                0 => {}
                1 => {
                    let src_base = cfg.edge_node_a(edges[0]).0 * num_vars;
                    dst.copy_from_slice(&out_slots[src_base..src_base + num_vars]);
                }
                _ => {
                    let first_base = cfg.edge_node_a(edges[0]).0 * num_vars;
                    dst.copy_from_slice(&out_slots[first_base..first_base + num_vars]);
                    for &edge in &edges[1..] {
                        let src_base = cfg.edge_node_a(edge).0 * num_vars;
                        let src = &out_slots[src_base..src_base + num_vars];
                        for (d, &s) in dst.iter_mut().zip(src.iter()) {
                            let existing = *d;
                            if existing == SLOT_BOTTOM || s == SLOT_UNSET {
                                continue;
                            }
                            if existing == SLOT_UNSET {
                                *d = s;
                            } else if s == SLOT_BOTTOM
                                || (existing != s
                                    && defs[existing as usize].node != defs[s as usize].node)
                            {
                                *d = SLOT_BOTTOM;
                            }
                        }
                    }
                }
            }
        };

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
            join_for_node(&cfg, &mut in_slots, &out_slots, &defs, cur_node);
            let base = cur_node.0 * num_vars;
            tmp.copy_from_slice(&in_slots[base..base + num_vars]);
            let value = cur_node.get_value(&cfg).unwrap();
            self.compute_must_def_dense(
                ast,
                value,
                value,
                &mut tmp,
                false,
                &mut defs,
                &mut def_cache,
            );
            let out_slice = &mut out_slots[base..base + num_vars];
            let unchanged = if out_slice == tmp.as_slice() {
                true
            } else {
                out_slice.iter().zip(tmp.iter()).all(|(&a, &b)| {
                    a == b
                        || (a < SLOT_BOTTOM
                            && b < SLOT_BOTTOM
                            && defs[a as usize].node == defs[b as usize].node)
                })
            };
            out_slice.copy_from_slice(&tmp);
            if !unchanged {
                for &edge in cfg.node_out_edges(cur_node) {
                    let next_node = cfg.edge_node_b(edge);
                    if next_node != implicit_return {
                        work_queue.add(next_node);
                    }
                }
            }
        }
        join_for_node(&cfg, &mut in_slots, &out_slots, &defs, implicit_return);
        (cfg, in_slots, defs)
    }

    #[allow(clippy::too_many_arguments)]
    fn compute_must_def_dense(
        &self,
        ast: &Ast,
        n: NodeId,
        cfg_node: NodeId,
        output: &mut [u32],
        conditional: bool,
        defs: &mut Vec<DenseDef>,
        def_cache: &mut LookupMap<(NodeId, Option<NodeId>), u32>,
    ) {
        match n.get_token(ast) {
            Token::BLOCK | Token::ROOT | Token::FUNCTION => {}
            Token::WHILE | Token::DO | Token::IF | Token::FOR => self.compute_must_def_dense(
                ast,
                NodeUtil::get_condition_expression(ast, n).unwrap(),
                cfg_node,
                output,
                conditional,
                defs,
                def_cache,
            ),
            Token::FOR_IN | Token::FOR_OF | Token::FOR_AWAIT_OF => {
                let mut lhs = n.get_first_child(ast).unwrap();
                let rhs = lhs.get_next(ast).unwrap();
                if NodeUtil::is_name_declaration(ast, Some(lhs)) {
                    lhs = lhs.get_last_child(ast).unwrap();
                }
                if lhs.is_name(ast) {
                    self.add_to_def_if_local_dense(
                        ast,
                        lhs.get_string_ref(ast),
                        None,
                        Some(rhs),
                        output,
                        defs,
                        def_cache,
                    );
                } else if lhs.is_destructuring_lhs(ast) {
                    lhs = lhs.get_first_child(ast).unwrap();
                }
                if lhs.is_destructuring_pattern(ast) {
                    self.compute_must_def_dense(ast, lhs, cfg_node, output, true, defs, def_cache);
                }
            }
            Token::OPTCHAIN_GETPROP => self.compute_must_def_dense(
                ast,
                n.get_first_child(ast).unwrap(),
                cfg_node,
                output,
                conditional,
                defs,
                def_cache,
            ),
            Token::AND | Token::OR | Token::COALESCE | Token::OPTCHAIN_GETELEM => {
                self.compute_must_def_dense(
                    ast,
                    n.get_first_child(ast).unwrap(),
                    cfg_node,
                    output,
                    conditional,
                    defs,
                    def_cache,
                );
                self.compute_must_def_dense(
                    ast,
                    n.get_last_child(ast).unwrap(),
                    cfg_node,
                    output,
                    true,
                    defs,
                    def_cache,
                );
            }
            Token::OPTCHAIN_CALL => {
                self.compute_must_def_dense(
                    ast,
                    n.get_first_child(ast).unwrap(),
                    cfg_node,
                    output,
                    conditional,
                    defs,
                    def_cache,
                );
                let mut c = n.get_second_child(ast);
                while let Some(child) = c {
                    self.compute_must_def_dense(
                        ast, child, cfg_node, output, true, defs, def_cache,
                    );
                    c = child.get_next(ast);
                }
            }
            Token::HOOK => {
                self.compute_must_def_dense(
                    ast,
                    n.get_first_child(ast).unwrap(),
                    cfg_node,
                    output,
                    conditional,
                    defs,
                    def_cache,
                );
                self.compute_must_def_dense(
                    ast,
                    n.get_second_child(ast).unwrap(),
                    cfg_node,
                    output,
                    true,
                    defs,
                    def_cache,
                );
                self.compute_must_def_dense(
                    ast,
                    n.get_last_child(ast).unwrap(),
                    cfg_node,
                    output,
                    true,
                    defs,
                    def_cache,
                );
            }
            Token::LET | Token::CONST | Token::VAR => {
                let mut c = n.get_first_child(ast);
                while let Some(child) = c {
                    if child.has_children(ast) {
                        if child.is_name(ast) {
                            let init = child.get_first_child(ast).unwrap();
                            self.compute_must_def_dense(
                                ast,
                                init,
                                cfg_node,
                                output,
                                conditional,
                                defs,
                                def_cache,
                            );
                            self.add_to_def_if_local_dense(
                                ast,
                                child.get_string_ref(ast),
                                if conditional { None } else { Some(cfg_node) },
                                Some(init),
                                output,
                                defs,
                                def_cache,
                            );
                        } else {
                            check_state!(
                                child.is_destructuring_lhs(ast),
                                "%s",
                                child.to_string(ast)
                            );
                            self.compute_must_def_dense(
                                ast,
                                child.get_second_child(ast).unwrap(),
                                cfg_node,
                                output,
                                conditional,
                                defs,
                                def_cache,
                            );
                            self.compute_must_def_dense(
                                ast,
                                child.get_first_child(ast).unwrap(),
                                cfg_node,
                                output,
                                conditional,
                                defs,
                                def_cache,
                            );
                        }
                    }
                    c = child.get_next(ast);
                }
            }
            Token::DEFAULT_VALUE => {
                let first = n.get_first_child(ast).unwrap();
                let second = n.get_second_child(ast).unwrap();
                if first.is_destructuring_pattern(ast) {
                    self.compute_must_def_dense(
                        ast, second, cfg_node, output, true, defs, def_cache,
                    );
                    self.compute_must_def_dense(
                        ast,
                        first,
                        cfg_node,
                        output,
                        conditional,
                        defs,
                        def_cache,
                    );
                } else if first.is_name(ast) {
                    self.compute_must_def_dense(
                        ast, second, cfg_node, output, true, defs, def_cache,
                    );
                    self.add_to_def_if_local_dense(
                        ast,
                        first.get_string_ref(ast),
                        if conditional { None } else { Some(cfg_node) },
                        None,
                        output,
                        defs,
                        def_cache,
                    );
                } else {
                    self.compute_must_def_dense(
                        ast,
                        first,
                        cfg_node,
                        output,
                        conditional,
                        defs,
                        def_cache,
                    );
                    self.compute_must_def_dense(
                        ast, second, cfg_node, output, true, defs, def_cache,
                    );
                }
            }
            Token::NAME => {
                if NodeUtil::is_lhs_by_destructuring(ast, n) {
                    self.add_to_def_if_local_dense(
                        ast,
                        n.get_string_ref(ast),
                        if conditional { None } else { Some(cfg_node) },
                        None,
                        output,
                        defs,
                        def_cache,
                    );
                } else if !self.param_slots.is_empty() && n.get_string_ref(ast) == "arguments" {
                    self.escape_parameters_dense(output, defs);
                }
            }
            _ => {
                if NodeUtil::is_assignment_op(ast, n) {
                    let lhs = n.get_first_child(ast).unwrap();
                    if lhs.is_name(ast) {
                        self.compute_must_def_dense(
                            ast,
                            lhs.get_next(ast).unwrap(),
                            cfg_node,
                            output,
                            conditional,
                            defs,
                            def_cache,
                        );
                        self.add_to_def_if_local_dense(
                            ast,
                            lhs.get_string_ref(ast),
                            if conditional { None } else { Some(cfg_node) },
                            n.get_last_child(ast),
                            output,
                            defs,
                            def_cache,
                        );
                        return;
                    } else if NodeUtil::is_normal_get(ast, lhs) {
                        if !self.param_slots.is_empty() {
                            let obj = n.get_first_first_child(ast).unwrap();
                            if obj.is_name(ast) && obj.get_string_ref(ast) == "arguments" {
                                self.escape_parameters_dense(output, defs);
                            }
                        }
                    } else if lhs.is_destructuring_pattern(ast) {
                        self.compute_must_def_dense(
                            ast,
                            n.get_second_child(ast).unwrap(),
                            cfg_node,
                            output,
                            conditional,
                            defs,
                            def_cache,
                        );
                        self.compute_must_def_dense(
                            ast,
                            lhs,
                            cfg_node,
                            output,
                            conditional,
                            defs,
                            def_cache,
                        );
                        return;
                    }
                }
                if n.is_dec(ast) || n.is_inc(ast) {
                    let target = n.get_first_child(ast).unwrap();
                    if target.is_name(ast) {
                        self.add_to_def_if_local_dense(
                            ast,
                            target.get_string_ref(ast),
                            if conditional { None } else { Some(cfg_node) },
                            None,
                            output,
                            defs,
                            def_cache,
                        );
                        return;
                    }
                }
                let mut c = n.get_first_child(ast);
                while let Some(child) = c {
                    self.compute_must_def_dense(
                        ast,
                        child,
                        cfg_node,
                        output,
                        conditional,
                        defs,
                        def_cache,
                    );
                    c = child.get_next(ast);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn add_to_def_if_local_dense(
        &self,
        ast: &Ast,
        name: &JsString,
        node: Option<NodeId>,
        r_value: Option<NodeId>,
        output: &mut [u32],
        defs: &mut Vec<DenseDef>,
        def_cache: &mut LookupMap<(NodeId, Option<NodeId>), u32>,
    ) {
        let Some(var_slot) = self.lookup_slot(name) else {
            return;
        };
        for slot in output.iter_mut() {
            let d = *slot;
            if d < SLOT_BOTTOM && defs[d as usize].depends.contains(var_slot) {
                *slot = SLOT_BOTTOM;
            }
        }
        if !self.escaped.contains(var_slot) {
            if let Some(node) = node {
                let def_idx = if let Some(&cached) = def_cache.get(&(node, r_value)) {
                    cached
                } else {
                    let mut def = DenseDef {
                        node,
                        depends: DenseVarSet::default(),
                        unknown_dependencies: false,
                    };
                    if let Some(r_value) = r_value {
                        self.compute_dependence_dense(ast, &mut def, r_value);
                    }
                    let idx = defs.len() as u32;
                    defs.push(def);
                    def_cache.insert((node, r_value), idx);
                    idx
                };
                output[var_slot] = def_idx;
            } else {
                output[var_slot] = SLOT_BOTTOM;
            }
        }
    }

    fn escape_parameters_dense(&self, output: &mut [u32], defs: &[DenseDef]) {
        for &p in &self.param_slots {
            output[p as usize] = SLOT_BOTTOM;
        }
        for slot in output.iter_mut() {
            let d = *slot;
            if d < SLOT_BOTTOM && defs[d as usize].depends.intersects(&self.params) {
                *slot = SLOT_BOTTOM;
            }
        }
    }

    fn compute_dependence_dense(&self, ast: &Ast, def: &mut DenseDef, r_value: NodeId) {
        let mut receiver = r_value;
        while matches!(
            receiver.get_token(ast),
            Token::GETPROP | Token::OPTCHAIN_GETPROP
        ) && receiver.has_one_child(ast)
        {
            receiver = receiver.get_first_child(ast).unwrap();
        }
        if !receiver.has_children(ast) {
            match receiver.get_token(ast) {
                Token::NAME => {
                    if let Some(name) = receiver.string_payload(ast) {
                        if let Some(slot) = self.lookup_slot(name) {
                            def.depends.insert(slot);
                        } else {
                            def.unknown_dependencies = true;
                        }
                        return;
                    }
                }
                Token::NUMBER
                | Token::BIGINT
                | Token::STRINGLIT
                | Token::TRUE
                | Token::FALSE
                | Token::NULL
                | Token::THIS => return,
                _ => {}
            }
        }
        fn walk(ast: &Ast, n: NodeId, def: &mut DenseDef, prepared: &PreparedMustDef<'_>) {
            if n.is_name(ast) {
                if let Some(slot) = prepared.lookup_slot(n.get_string_ref(ast)) {
                    def.depends.insert(slot);
                } else {
                    def.unknown_dependencies = true;
                }
            }
            ControlFlowGraph::for_each_same_cfg_child(ast, n, |child| {
                walk(ast, child, def, prepared);
            });
        }
        walk(ast, r_value, def, self);
    }

    pub(crate) fn run_borrowed(
        &self,
        ast: &Ast,
        cfg: ControlFlowGraph<NodeId>,
    ) -> BorrowedMustDef<'_> {
        match *DENSE_MUST_DEF_MODE {
            DenseMustDefMode::Off => BorrowedMustDef {
                inner: BorrowedMustDefInner::Legacy {
                    state: self.run_legacy(ast, cfg),
                },
                prepared: self,
            },
            DenseMustDefMode::On => {
                let (cfg, in_slots, defs) = self.run_dense(ast, cfg);
                BorrowedMustDef {
                    inner: BorrowedMustDefInner::Dense {
                        cfg,
                        in_slots,
                        defs,
                    },
                    prepared: self,
                }
            }
            DenseMustDefMode::Verify => {
                let (cfg, in_slots, defs) = self.run_dense(ast, cfg);
                let legacy_state = self.run_legacy(ast, cfg);
                let legacy = self.legacy.as_deref().unwrap();
                let node_count = legacy_state.cfg.get_node_count();
                for node_idx in 0..node_count {
                    let gn = DiGraphNode(node_idx);
                    let leg_in = &legacy_state.node_flow::<MustDef>(gn).get_in().reaching_def;
                    for (slot, (name, _)) in self.vars.all.iter().enumerate() {
                        let var = legacy.all_vars_in_fn.get(name).unwrap();
                        let d_slot = in_slots[node_idx * self.num_vars + slot];
                        match (d_slot, leg_in.get(var)) {
                            (SLOT_UNSET, None) => {}
                            (SLOT_BOTTOM, Some(None)) => {}
                            (idx, Some(Some(leg_def))) if idx < SLOT_BOTTOM => {
                                let d = &defs[idx as usize];
                                assert_eq!(
                                    d.node, leg_def.node,
                                    "CLOSURE_RS_DENSE_MUST_DEF=verify: node mismatch"
                                );
                                assert_eq!(
                                    d.unknown_dependencies, leg_def.unknown_dependencies,
                                    "CLOSURE_RS_DENSE_MUST_DEF=verify: unknown_dependencies mismatch"
                                );
                                let mut leg_deps = DenseVarSet::default();
                                for &dep_var in &leg_def.depends {
                                    let dep_name = &self.vars.ordered
                                        [crate::function_vars::FunctionVars::index(dep_var)]
                                    .name;
                                    leg_deps.insert(self.lookup_slot(dep_name).unwrap());
                                }
                                assert!(
                                    d.depends == leg_deps,
                                    "CLOSURE_RS_DENSE_MUST_DEF=verify: depends mismatch"
                                );
                            }
                            other => panic!(
                                "CLOSURE_RS_DENSE_MUST_DEF=verify: slot mismatch for {} at node {}: {:?}",
                                name, node_idx, other.0
                            ),
                        }
                    }
                }
                BorrowedMustDef {
                    inner: BorrowedMustDefInner::Dense {
                        cfg: legacy_state.into_cfg(),
                        in_slots,
                        defs,
                    },
                    prepared: self,
                }
            }
        }
    }
}

pub struct MustBeReachingVariableDef {
    state: DataFlowAnalysisState<NodeId>,
    escaped: IndexSet<VarId>,
    escaped_var_ids: IndexSet<VarId>,
    param_var_ids: IndexSet<VarId>,
    all_vars_in_fn: IndexMap<JsString, VarId>,
    entry_lattice: MustDef,
}
impl MustBeReachingVariableDef {
    // port: MustBeReachingVariableDef#MustBeReachingVariableDef
    pub fn new(
        compiler: &AbstractCompiler,
        cfg: ControlFlowGraph<NodeId>,
        escaped: IndexSet<VarId>,
        all_vars_in_fn: IndexMap<JsString, VarId>,
    ) -> Self {
        let prepared =
            PreparedMustDef::build_legacy_from_compiler(compiler, &escaped, all_vars_in_fn);
        Self {
            state: DataFlowAnalysisState::new(cfg, true, false),
            escaped,
            escaped_var_ids: prepared.escaped_var_ids,
            param_var_ids: prepared.param_var_ids,
            all_vars_in_fn: prepared.all_vars_in_fn,
            entry_lattice: prepared.entry_lattice,
        }
    }
    pub fn into_cfg(self) -> ControlFlowGraph<NodeId> {
        self.state.into_cfg()
    }
    pub(crate) fn into_use_analysis(
        self,
    ) -> crate::maybe_reaching_variable_use::MaybeReachingVariableUse {
        crate::maybe_reaching_variable_use::MaybeReachingVariableUse::new_with_escaped_ids(
            self.state.into_cfg(),
            self.escaped,
            self.escaped_var_ids,
            self.all_vars_in_fn,
        )
    }
    pub(crate) fn analyze_readonly(&mut self, ast: &Ast) {
        let entry = &self.entry_lattice;
        let all_vars_in_fn = &self.all_vars_in_fn;
        let escaped_var_ids = &self.escaped_var_ids;
        let param_var_ids = &self.param_var_ids;
        self.state.run_indexed_readonly(
            ast,
            true,
            MustDef::new,
            || entry.clone(),
            MustDefJoin::join_into,
            |_cfg, _cfg_node, n, mut output| {
                Self::compute_must_def_ast(
                    ast,
                    n,
                    n,
                    &mut output,
                    false,
                    all_vars_in_fn,
                    escaped_var_ids,
                    param_var_ids,
                );
                output
            },
        );
    }
    // port: MustBeReachingVariableDef#computeMustDef
    #[allow(clippy::too_many_arguments)]
    fn compute_must_def_ast(
        ast: &Ast,
        n: NodeId,
        cfg_node: NodeId,
        output: &mut MustDef,
        conditional: bool,
        all_vars_in_fn: &IndexMap<JsString, VarId>,
        escaped_var_ids: &IndexSet<VarId>,
        param_var_ids: &IndexSet<VarId>,
    ) {
        match n.get_token(ast) {
            Token::BLOCK | Token::ROOT | Token::FUNCTION => {}
            Token::WHILE | Token::DO | Token::IF | Token::FOR => Self::compute_must_def_ast(
                ast,
                NodeUtil::get_condition_expression(ast, n).unwrap(),
                cfg_node,
                output,
                conditional,
                all_vars_in_fn,
                escaped_var_ids,
                param_var_ids,
            ),
            Token::FOR_IN | Token::FOR_OF | Token::FOR_AWAIT_OF => {
                let mut lhs = n.get_first_child(ast).unwrap();
                let rhs = lhs.get_next(ast).unwrap();
                if NodeUtil::is_name_declaration(ast, Some(lhs)) {
                    lhs = lhs.get_last_child(ast).unwrap();
                }
                if lhs.is_name(ast) {
                    Self::add_to_def_if_local_ast(
                        ast,
                        lhs.get_string_ref(ast),
                        None,
                        Some(rhs),
                        output,
                        all_vars_in_fn,
                        escaped_var_ids,
                    );
                } else if lhs.is_destructuring_lhs(ast) {
                    lhs = lhs.get_first_child(ast).unwrap();
                }
                if lhs.is_destructuring_pattern(ast) {
                    Self::compute_must_def_ast(
                        ast,
                        lhs,
                        cfg_node,
                        output,
                        true,
                        all_vars_in_fn,
                        escaped_var_ids,
                        param_var_ids,
                    );
                }
            }
            Token::OPTCHAIN_GETPROP => Self::compute_must_def_ast(
                ast,
                n.get_first_child(ast).unwrap(),
                cfg_node,
                output,
                conditional,
                all_vars_in_fn,
                escaped_var_ids,
                param_var_ids,
            ),
            Token::AND | Token::OR | Token::COALESCE | Token::OPTCHAIN_GETELEM => {
                Self::compute_must_def_ast(
                    ast,
                    n.get_first_child(ast).unwrap(),
                    cfg_node,
                    output,
                    conditional,
                    all_vars_in_fn,
                    escaped_var_ids,
                    param_var_ids,
                );
                Self::compute_must_def_ast(
                    ast,
                    n.get_last_child(ast).unwrap(),
                    cfg_node,
                    output,
                    true,
                    all_vars_in_fn,
                    escaped_var_ids,
                    param_var_ids,
                );
            }
            Token::OPTCHAIN_CALL => {
                Self::compute_must_def_ast(
                    ast,
                    n.get_first_child(ast).unwrap(),
                    cfg_node,
                    output,
                    conditional,
                    all_vars_in_fn,
                    escaped_var_ids,
                    param_var_ids,
                );
                let mut c = n.get_second_child(ast);
                while let Some(child) = c {
                    Self::compute_must_def_ast(
                        ast,
                        child,
                        cfg_node,
                        output,
                        true,
                        all_vars_in_fn,
                        escaped_var_ids,
                        param_var_ids,
                    );
                    c = child.get_next(ast);
                }
            }
            Token::HOOK => {
                Self::compute_must_def_ast(
                    ast,
                    n.get_first_child(ast).unwrap(),
                    cfg_node,
                    output,
                    conditional,
                    all_vars_in_fn,
                    escaped_var_ids,
                    param_var_ids,
                );
                Self::compute_must_def_ast(
                    ast,
                    n.get_second_child(ast).unwrap(),
                    cfg_node,
                    output,
                    true,
                    all_vars_in_fn,
                    escaped_var_ids,
                    param_var_ids,
                );
                Self::compute_must_def_ast(
                    ast,
                    n.get_last_child(ast).unwrap(),
                    cfg_node,
                    output,
                    true,
                    all_vars_in_fn,
                    escaped_var_ids,
                    param_var_ids,
                );
            }
            Token::LET | Token::CONST | Token::VAR => {
                let mut c = n.get_first_child(ast);
                while let Some(child) = c {
                    if child.has_children(ast) {
                        if child.is_name(ast) {
                            Self::compute_must_def_ast(
                                ast,
                                child.get_first_child(ast).unwrap(),
                                cfg_node,
                                output,
                                conditional,
                                all_vars_in_fn,
                                escaped_var_ids,
                                param_var_ids,
                            );
                            Self::add_to_def_if_local_ast(
                                ast,
                                child.get_string_ref(ast),
                                if conditional { None } else { Some(cfg_node) },
                                child.get_first_child(ast),
                                output,
                                all_vars_in_fn,
                                escaped_var_ids,
                            );
                        } else {
                            check_state!(
                                child.is_destructuring_lhs(ast),
                                "%s",
                                child.to_string(ast)
                            );
                            Self::compute_must_def_ast(
                                ast,
                                child.get_second_child(ast).unwrap(),
                                cfg_node,
                                output,
                                conditional,
                                all_vars_in_fn,
                                escaped_var_ids,
                                param_var_ids,
                            );
                            Self::compute_must_def_ast(
                                ast,
                                child.get_first_child(ast).unwrap(),
                                cfg_node,
                                output,
                                conditional,
                                all_vars_in_fn,
                                escaped_var_ids,
                                param_var_ids,
                            );
                        }
                    }
                    c = child.get_next(ast);
                }
            }
            Token::DEFAULT_VALUE => {
                let first = n.get_first_child(ast).unwrap();
                let second = n.get_second_child(ast).unwrap();
                if first.is_destructuring_pattern(ast) {
                    Self::compute_must_def_ast(
                        ast,
                        second,
                        cfg_node,
                        output,
                        true,
                        all_vars_in_fn,
                        escaped_var_ids,
                        param_var_ids,
                    );
                    Self::compute_must_def_ast(
                        ast,
                        first,
                        cfg_node,
                        output,
                        conditional,
                        all_vars_in_fn,
                        escaped_var_ids,
                        param_var_ids,
                    );
                } else if first.is_name(ast) {
                    Self::compute_must_def_ast(
                        ast,
                        second,
                        cfg_node,
                        output,
                        true,
                        all_vars_in_fn,
                        escaped_var_ids,
                        param_var_ids,
                    );
                    Self::add_to_def_if_local_ast(
                        ast,
                        first.get_string_ref(ast),
                        if conditional { None } else { Some(cfg_node) },
                        None,
                        output,
                        all_vars_in_fn,
                        escaped_var_ids,
                    );
                } else {
                    Self::compute_must_def_ast(
                        ast,
                        first,
                        cfg_node,
                        output,
                        conditional,
                        all_vars_in_fn,
                        escaped_var_ids,
                        param_var_ids,
                    );
                    Self::compute_must_def_ast(
                        ast,
                        second,
                        cfg_node,
                        output,
                        true,
                        all_vars_in_fn,
                        escaped_var_ids,
                        param_var_ids,
                    );
                }
            }
            Token::NAME => {
                if NodeUtil::is_lhs_by_destructuring(ast, n) {
                    Self::add_to_def_if_local_ast(
                        ast,
                        n.get_string_ref(ast),
                        if conditional { None } else { Some(cfg_node) },
                        None,
                        output,
                        all_vars_in_fn,
                        escaped_var_ids,
                    );
                } else if n.get_string_ref(ast) == "arguments" {
                    Self::escape_parameters_ast(output, param_var_ids);
                }
            }
            _ => {
                if NodeUtil::is_assignment_op(ast, n) {
                    let lhs = n.get_first_child(ast).unwrap();
                    if lhs.is_name(ast) {
                        Self::compute_must_def_ast(
                            ast,
                            lhs.get_next(ast).unwrap(),
                            cfg_node,
                            output,
                            conditional,
                            all_vars_in_fn,
                            escaped_var_ids,
                            param_var_ids,
                        );
                        Self::add_to_def_if_local_ast(
                            ast,
                            lhs.get_string_ref(ast),
                            if conditional { None } else { Some(cfg_node) },
                            n.get_last_child(ast),
                            output,
                            all_vars_in_fn,
                            escaped_var_ids,
                        );
                        return;
                    } else if NodeUtil::is_normal_get(ast, lhs) {
                        let obj = n.get_first_first_child(ast).unwrap();
                        if obj.is_name(ast) && obj.get_string_ref(ast) == "arguments" {
                            Self::escape_parameters_ast(output, param_var_ids);
                        }
                    } else if lhs.is_destructuring_pattern(ast) {
                        Self::compute_must_def_ast(
                            ast,
                            n.get_second_child(ast).unwrap(),
                            cfg_node,
                            output,
                            conditional,
                            all_vars_in_fn,
                            escaped_var_ids,
                            param_var_ids,
                        );
                        Self::compute_must_def_ast(
                            ast,
                            lhs,
                            cfg_node,
                            output,
                            conditional,
                            all_vars_in_fn,
                            escaped_var_ids,
                            param_var_ids,
                        );
                        return;
                    }
                }
                if n.is_dec(ast) || n.is_inc(ast) {
                    let target = n.get_first_child(ast).unwrap();
                    if target.is_name(ast) {
                        Self::add_to_def_if_local_ast(
                            ast,
                            target.get_string_ref(ast),
                            if conditional { None } else { Some(cfg_node) },
                            None,
                            output,
                            all_vars_in_fn,
                            escaped_var_ids,
                        );
                        return;
                    }
                }
                let mut c = n.get_first_child(ast);
                while let Some(child) = c {
                    Self::compute_must_def_ast(
                        ast,
                        child,
                        cfg_node,
                        output,
                        conditional,
                        all_vars_in_fn,
                        escaped_var_ids,
                        param_var_ids,
                    );
                    c = child.get_next(ast);
                }
            }
        }
    }
    // port: MustBeReachingVariableDef#addToDefIfLocal
    fn add_to_def_if_local_ast(
        ast: &Ast,
        name: &JsString,
        node: Option<NodeId>,
        r_value: Option<NodeId>,
        def: &mut MustDef,
        all_vars_in_fn: &IndexMap<JsString, VarId>,
        escaped_var_ids: &IndexSet<VarId>,
    ) {
        let Some(&var) = all_vars_in_fn.get(name) else {
            return;
        };
        let depends_on_var = |other: &Option<Arc<Definition>>| {
            other.as_ref().is_some_and(|d| d.depends.contains(&var))
        };
        if def.reaching_def.values().any(depends_on_var) {
            for other in Arc::make_mut(&mut def.reaching_def).values_mut() {
                if depends_on_var(other) {
                    *other = None;
                }
            }
        }
        if !escaped_var_ids.contains(&var) {
            if let Some(node) = node {
                let mut definition = Definition::new(node);
                if let Some(r_value) = r_value {
                    Self::compute_dependence_ast(ast, &mut definition, r_value, all_vars_in_fn);
                }
                Arc::make_mut(&mut def.reaching_def).insert(var, Some(Arc::new(definition)));
            } else {
                Arc::make_mut(&mut def.reaching_def).insert(var, None);
            }
        }
    }
    // port: MustBeReachingVariableDef#escapeParameters
    fn escape_parameters_ast(output: &mut MustDef, param_var_ids: &IndexSet<VarId>) {
        if param_var_ids.is_empty() {
            return;
        }
        for &v in param_var_ids {
            Arc::make_mut(&mut output.reaching_def).insert(v, None);
        }
        let depends_on_parameter = |value: &Option<Arc<Definition>>| {
            value
                .as_ref()
                .is_some_and(|d| d.depends.iter().any(|dep| param_var_ids.contains(dep)))
        };
        if output.reaching_def.values().any(depends_on_parameter) {
            for value in Arc::make_mut(&mut output.reaching_def).values_mut() {
                if depends_on_parameter(value) {
                    *value = None;
                }
            }
        }
    }
    // port: MustBeReachingVariableDef#computeDependence
    fn compute_dependence_ast(
        ast: &Ast,
        def: &mut Definition,
        r_value: NodeId,
        all_vars_in_fn: &IndexMap<JsString, VarId>,
    ) {
        // A dotted access stores the property spelling on the node. Only its receiver
        // can reference a variable, and primitive literal leaves have no dependencies.
        let mut receiver = r_value;
        while matches!(
            receiver.get_token(ast),
            Token::GETPROP | Token::OPTCHAIN_GETPROP
        ) && receiver.has_one_child(ast)
        {
            receiver = receiver.get_first_child(ast).unwrap();
        }
        if !receiver.has_children(ast) {
            match receiver.get_token(ast) {
                Token::NAME => {
                    if let Some(name) = receiver.string_payload(ast) {
                        def.record_dependency(name, all_vars_in_fn);
                        return;
                    }
                }
                Token::NUMBER
                | Token::BIGINT
                | Token::STRINGLIT
                | Token::TRUE
                | Token::FALSE
                | Token::NULL
                | Token::THIS => return,
                _ => {}
            }
        }

        // Rust-only (performance divergence): walk CFG node directly on `&Ast` instead of
        // allocating a `NodeTraversal` per non-trivial assignment.
        // port: MustBeReachingVariableDef#computeDependence.visit
        fn walk(
            ast: &Ast,
            n: NodeId,
            def: &mut Definition,
            all_vars_in_fn: &IndexMap<JsString, VarId>,
        ) {
            if n.is_name(ast) {
                def.record_dependency(n.get_string_ref(ast), all_vars_in_fn);
            }
            ControlFlowGraph::for_each_same_cfg_child(ast, n, |child| {
                walk(ast, child, def, all_vars_in_fn);
            });
        }
        walk(ast, r_value, def, all_vars_in_fn);
    }
    // port: MustBeReachingVariableDef#getDef
    pub fn get_def(&self, name: &JsString, use_node: NodeId) -> Option<Arc<Definition>> {
        check_argument!(self.get_cfg().has_node(&Some(use_node)));
        let n = self.get_cfg().get_node(&Some(use_node)).unwrap();
        let state = self.flow_state(n);
        self.all_vars_in_fn
            .get(name)
            .and_then(|var| state.get_in().reaching_def.get(var))
            .cloned()
            .flatten()
    }
    // port: MustBeReachingVariableDef#getDefNode
    pub fn get_def_node(&self, name: &JsString, use_node: NodeId) -> Option<NodeId> {
        self.get_def(name, use_node).map(|d| d.node)
    }
    // port: MustBeReachingVariableDef#dependsOnOuterScopeVars
    pub fn depends_on_outer_scope_vars(
        &self,
        compiler: &AbstractCompiler,
        def: &Definition,
    ) -> bool {
        if def.unknown_dependencies {
            return true;
        }
        for &s in &def.depends {
            if s.get_scope(compiler).is_catch_scope(compiler) {
                return true;
            }
        }
        false
    }
}
impl DataFlowAnalysis<NodeId, MustDef> for MustBeReachingVariableDef {
    fn state(&self) -> &DataFlowAnalysisState<NodeId> {
        &self.state
    }
    fn state_mut(&mut self) -> &mut DataFlowAnalysisState<NodeId> {
        &mut self.state
    }
    fn analyze_indexed(&mut self, compiler: &mut AbstractCompiler) {
        self.analyze_readonly(&compiler.ast);
    }
    // port: MustBeReachingVariableDef#isForward
    fn is_forward(&self) -> bool {
        true
    }
    // port: MustBeReachingVariableDef#createEntryLattice
    fn create_entry_lattice(&mut self, _compiler: &mut AbstractCompiler) -> MustDef {
        self.entry_lattice.clone()
    }
    // port: MustBeReachingVariableDef#createInitialEstimateLattice
    fn create_initial_estimate_lattice(&self) -> MustDef {
        MustDef::new()
    }
    // port: MustBeReachingVariableDef#createFlowJoiner
    fn create_flow_joiner(&self) -> Box<dyn FlowJoiner<MustDef>> {
        Box::new(MustDefJoin {
            result: MustDef::new(),
        })
    }
    // port: MustBeReachingVariableDef#flowThrough
    fn flow_through(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        input: MustDef,
    ) -> MustDef {
        // Java copies the shared input; here the input is owned (performance divergence).
        let mut output = input;
        Self::compute_must_def_ast(
            &compiler.ast,
            n,
            n,
            &mut output,
            false,
            &self.all_vars_in_fn,
            &self.escaped_var_ids,
            &self.param_var_ids,
        );
        output
    }
    fn node_to_string(&self, compiler: &AbstractCompiler, node: NodeId) -> String {
        node.to_string(compiler)
    }
}

impl crate::graph::annotation::Annotation for MustDef {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
    // port: Object#toString (MustDef inherits Object's hashCode call)
    fn to_string(&self) -> String {
        format!(
            "com.google.javascript.jscomp.MustBeReachingVariableDef$MustDef@{:x}",
            self.hash_code() as u32
        )
    }
}
