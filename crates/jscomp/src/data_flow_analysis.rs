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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 9e36fe5:
//   src/com/google/javascript/jscomp/DataFlowAnalysis.java.

use crate::graph::{
    adjacency_graph::AdjacencyGraph, annotatable::Annotatable, graph::GraphEdge,
    graph_node::GraphNode,
};
use crate::{
    AbstractCompiler,
    control_flow_graph::{Branch, ControlFlowGraph, NodeComparator},
    graph::{
        di_graph::{DiGraph, DiGraphEdge, DiGraphNode},
        graph::Graph,
    },
};
use closure_rhino::check_state;
use closure_rhino::fast_hash::IndexSet;
use std::{
    cmp::Reverse,
    collections::{BinaryHeap, VecDeque},
    fmt,
    hash::Hash,
};

pub const MAX_STEPS_PER_NODE: i32 = 20000;
/// Rust-only: Java's `Object#equals` on lattice elements, as DataFlowAnalysis#flow uses it
/// (`!before.equals(after)`). It receives the compiler because LinkedFlowScope#equals reads the
/// compiler-owned typed scopes (TypeInference's lattice); value lattices compare with `==`.
pub trait LatticeEquals {
    fn lattice_equals(&self, compiler: &mut AbstractCompiler, other: &Self) -> bool;
}
/// The join operation. Java joiners that need the compiler hold it (LinkedFlowScope's
/// FlowScopeJoinOp); here it is passed to each call (DESIGN §6).
pub trait FlowJoiner<L> {
    // port: DataFlowAnalysis.FlowJoiner#joinFlow
    fn join_flow(&mut self, compiler: &mut AbstractCompiler, input: L);
    // port: DataFlowAnalysis.FlowJoiner#finish
    fn finish(self: Box<Self>) -> L;
}
/// The branch operation. `A` is the analysis that created the brancher: a Java brancher is an
/// inner class of its analysis (TypeInference#createFlowBrancher), so it is handed the analysis.
pub trait FlowBrancher<L, A: ?Sized> {
    // port: DataFlowAnalysis.FlowBrancher#branchFlow
    fn branch_flow(
        &mut self,
        analysis: &mut A,
        compiler: &mut AbstractCompiler,
        branch: Branch,
    ) -> L;
}
impl<L, A: ?Sized, F: FnMut(Branch) -> L> FlowBrancher<L, A> for F {
    fn branch_flow(
        &mut self,
        _analysis: &mut A,
        _compiler: &mut AbstractCompiler,
        branch: Branch,
    ) -> L {
        self(branch)
    }
}
/// Indexed by the graph's stable arena IDs. Disconnected edges can leave holes.
struct IndexedFlows<L> {
    nodes: Vec<LinearFlowState<L>>,
    edges: Vec<Option<L>>,
}

pub struct DataFlowAnalysisState<N: Clone + Eq + Hash> {
    pub cfg: ControlFlowGraph<N>,
    work_queue: UniqueQueue,
    indexed: Option<Box<dyn std::any::Any + Send + Sync>>,
}
impl<N: Clone + Eq + Hash> DataFlowAnalysisState<N> {
    // port: DataFlowAnalysis#DataFlowAnalysis
    pub fn new(cfg: ControlFlowGraph<N>, is_forward: bool, is_branched: bool) -> Self {
        if is_branched {
            check_state!(is_forward);
        }
        let work_queue = UniqueQueue::for_cfg(&cfg, is_forward);
        Self {
            cfg,
            work_queue,
            indexed: None,
        }
    }
    fn indexed<L: 'static>(&self) -> Option<&IndexedFlows<L>> {
        self.indexed
            .as_ref()
            .map(|v| v.downcast_ref().expect("inconsistent dataflow lattice"))
    }
    pub(crate) fn node_flow<L: crate::graph::annotation::Annotation>(
        &self,
        node: DiGraphNode,
    ) -> &LinearFlowState<L> {
        if let Some(flows) = self.indexed::<L>() {
            &flows.nodes[node.0]
        } else {
            node.get_annotation_as(&self.cfg).unwrap()
        }
    }
    fn node_flow_mut<L: crate::graph::annotation::Annotation>(
        &mut self,
        node: DiGraphNode,
    ) -> &mut LinearFlowState<L> {
        if let Some(flows) = &mut self.indexed {
            &mut flows.downcast_mut::<IndexedFlows<L>>().unwrap().nodes[node.0]
        } else {
            node.get_annotation_as_mut(&mut self.cfg).unwrap()
        }
    }
    fn edge_flow<L: crate::graph::annotation::Annotation>(&self, edge: DiGraphEdge) -> &L {
        if let Some(flows) = self.indexed::<L>() {
            flows.edges[edge.0].as_ref().unwrap()
        } else {
            edge.get_annotation_as(&self.cfg).unwrap()
        }
    }
    fn set_edge_flow<L: crate::graph::annotation::Annotation>(
        &mut self,
        edge: DiGraphEdge,
        value: L,
    ) {
        if let Some(flows) = &mut self.indexed {
            flows.downcast_mut::<IndexedFlows<L>>().unwrap().edges[edge.0] = Some(value);
        } else {
            edge.set_annotation(&mut self.cfg, Some(Box::new(value)));
        }
    }
    pub fn into_cfg(self) -> ControlFlowGraph<N> {
        self.cfg
    }
}

impl DataFlowAnalysisState<closure_rhino::node::NodeId> {
    /// Rust-only (performance divergence): runs a non-branched indexed dataflow analysis
    /// read-only against `&Ast` without requiring `&mut AbstractCompiler`, `Box<dyn FlowJoiner>`,
    /// or per-node edge `Vec` allocations. Safe to execute concurrently across worker threads.
    pub(crate) fn run_indexed_readonly<L>(
        &mut self,
        ast: &closure_rhino::node::Ast,
        is_forward: bool,
        mut create_initial: impl FnMut() -> L,
        mut create_entry: impl FnMut() -> L,
        mut join_into: impl FnMut(&mut L, &L),
        mut flow_through: impl FnMut(
            &ControlFlowGraph<closure_rhino::node::NodeId>,
            DiGraphNode,
            closure_rhino::node::NodeId,
            L,
        ) -> L,
    ) where
        L: Clone + PartialEq + crate::graph::annotation::Annotation,
    {
        self.indexed = None;
        let implicit_return = self.cfg.get_implicit_return();
        let entry_node = self.cfg.get_entry();
        let node_count = self.cfg.get_node_count();
        let mut nodes = Vec::with_capacity(node_count);
        for _ in 0..node_count {
            nodes.push(LinearFlowState::new(create_initial(), create_initial()));
        }
        self.work_queue.init_all_except(node_count, implicit_return);
        let join_for_node = |cfg: &ControlFlowGraph<closure_rhino::node::NodeId>,
                             nodes: &mut [LinearFlowState<L>],
                             node: DiGraphNode,
                             create_entry: &mut dyn FnMut() -> L,
                             join_into: &mut dyn FnMut(&mut L, &L)| {
            if is_forward && entry_node == node {
                nodes[node.0].set_in(create_entry());
                return;
            }
            let edges = if is_forward {
                cfg.node_in_edges(node)
            } else {
                cfg.node_out_edges(node)
            };
            let result = match edges.len() {
                0 => return,
                1 => {
                    let edge = edges[0];
                    if is_forward {
                        nodes[cfg.edge_node_a(edge).0].get_out().clone()
                    } else {
                        let dest = cfg.edge_node_b(edge);
                        if dest == implicit_return {
                            create_entry()
                        } else {
                            nodes[dest.0].get_in().clone()
                        }
                    }
                }
                _ => {
                    let first_edge = edges[0];
                    let mut acc = if is_forward {
                        nodes[cfg.edge_node_a(first_edge).0].get_out().clone()
                    } else {
                        let dest = cfg.edge_node_b(first_edge);
                        if dest == implicit_return {
                            create_entry()
                        } else {
                            nodes[dest.0].get_in().clone()
                        }
                    };
                    for &edge in &edges[1..] {
                        if is_forward {
                            join_into(&mut acc, nodes[cfg.edge_node_a(edge).0].get_out());
                        } else {
                            let dest = cfg.edge_node_b(edge);
                            if dest == implicit_return {
                                let entry = create_entry();
                                join_into(&mut acc, &entry);
                            } else {
                                join_into(&mut acc, nodes[dest.0].get_in());
                            }
                        }
                    }
                    acc
                }
            };
            if is_forward {
                nodes[node.0].set_in(result);
            } else {
                nodes[node.0].set_out(result);
            }
        };

        while !self.work_queue.is_empty() {
            let cur_node = self.work_queue.remove_first();
            let steps = nodes[cur_node.0].step_count;
            nodes[cur_node.0].step_count += 1;
            if steps > MAX_STEPS_PER_NODE {
                let value = cur_node.get_value(&self.cfg).unwrap();
                panic!(
                    "Dataflow analysis appears to diverge around: {}",
                    value.to_string(ast)
                );
            }
            join_for_node(
                &self.cfg,
                &mut nodes,
                cur_node,
                &mut create_entry,
                &mut join_into,
            );
            let value = cur_node.get_value(&self.cfg).unwrap();
            let changed = if is_forward {
                let input = nodes[cur_node.0].get_in().clone();
                let out = flow_through(&self.cfg, cur_node, value, input);
                let changed = nodes[cur_node.0].get_out() != &out;
                nodes[cur_node.0].set_out(out);
                changed
            } else {
                let input = nodes[cur_node.0].get_out().clone();
                let result = flow_through(&self.cfg, cur_node, value, input);
                let changed = nodes[cur_node.0].get_in() != &result;
                nodes[cur_node.0].set_in(result);
                changed
            };
            if changed {
                if is_forward {
                    for &edge in self.cfg.node_out_edges(cur_node) {
                        let next_node = self.cfg.edge_node_b(edge);
                        if next_node != implicit_return {
                            self.work_queue.add(next_node);
                        }
                    }
                } else {
                    for &edge in self.cfg.node_in_edges(cur_node) {
                        let next_node = self.cfg.edge_node_a(edge);
                        if next_node != implicit_return {
                            self.work_queue.add(next_node);
                        }
                    }
                }
            }
        }
        if is_forward {
            join_for_node(
                &self.cfg,
                &mut nodes,
                implicit_return,
                &mut create_entry,
                &mut join_into,
            );
        }
        self.indexed = Some(Box::new(IndexedFlows {
            nodes,
            edges: Vec::new(),
        }));
    }
}
pub trait DataFlowAnalysis<
    N: Clone + Eq + Hash,
    L: Clone + LatticeEquals + crate::graph::annotation::Annotation,
>
{
    fn state(&self) -> &DataFlowAnalysisState<N>;
    fn state_mut(&mut self) -> &mut DataFlowAnalysisState<N>;
    // port: DataFlowAnalysis#isForward
    fn is_forward(&self) -> bool;
    // port: DataFlowAnalysis#createFlowJoiner
    fn create_flow_joiner(&self) -> Box<dyn FlowJoiner<L>>;
    // port: DataFlowAnalysis#flowThrough
    fn flow_through(&mut self, compiler: &mut AbstractCompiler, node: N, input: L) -> L;
    // port: DataFlowAnalysis#createInitialEstimateLattice
    fn create_initial_estimate_lattice(&self) -> L;
    // port: DataFlowAnalysis#createEntryLattice
    fn create_entry_lattice(&mut self, compiler: &mut AbstractCompiler) -> L;
    // port: DataFlowAnalysis#isBranched
    fn is_branched(&self) -> bool {
        false
    }
    // port: DataFlowAnalysis#createFlowBrancher
    fn create_flow_brancher(
        &mut self,
        _compiler: &mut AbstractCompiler,
        _node: N,
        _output: L,
    ) -> Box<dyn FlowBrancher<L, Self>> {
        panic!("UnsupportedOperationException")
    }
    // port: DataFlowAnalysis#getCfg
    fn get_cfg(&self) -> &ControlFlowGraph<N> {
        &self.state().cfg
    }
    fn get_cfg_mut(&mut self) -> &mut ControlFlowGraph<N> {
        &mut self.state_mut().cfg
    }
    // port: DataFlowAnalysis#join
    fn join(&self, compiler: &mut AbstractCompiler, lattice_a: L, lattice_b: L) -> L {
        let mut joiner = self.create_flow_joiner();
        joiner.join_flow(compiler, lattice_a);
        joiner.join_flow(compiler, lattice_b);
        joiner.finish()
    }
    fn flow_state<'a>(&'a self, node: DiGraphNode) -> &'a LinearFlowState<L>
    where
        N: 'a,
    {
        self.state().node_flow(node)
    }
    /// Java's public analysis interface leaves its results attached to the graph.
    // port: DataFlowAnalysis#analyze
    fn analyze(&mut self, compiler: &mut AbstractCompiler) {
        self.initialize();
        self.run_analysis(compiler);
    }
    /// Compiler passes that own the graph can query flow_state directly and discard the
    /// whole set of annotations together when the graph passes to the next analysis.
    fn analyze_indexed(&mut self, compiler: &mut AbstractCompiler) {
        self.initialize_flows(true);
        self.run_analysis(compiler);
    }
    fn run_analysis(&mut self, compiler: &mut AbstractCompiler) {
        while !self.state().work_queue.is_empty() {
            let cur_node = self.state_mut().work_queue.remove_first();
            let cur_state = self.state_mut().node_flow_mut::<L>(cur_node);
            let steps = cur_state.step_count;
            cur_state.step_count += 1;
            if steps > MAX_STEPS_PER_NODE {
                panic!(
                    "Dataflow analysis appears to diverge around: {}",
                    self.node_to_string(
                        compiler,
                        cur_node.get_value(self.get_cfg()).clone().unwrap()
                    )
                );
            }
            self.join_inputs(compiler, cur_node);
            if self.flow(compiler, cur_node) {
                // Rust-only (performance divergence): the successors (predecessors) are read from
                // the graph one by one, in getDirectedSuccNodes order, instead of being copied into
                // a new list.
                let forward = self.is_forward();
                let count = if forward {
                    self.get_cfg().node_out_edges(cur_node).len()
                } else {
                    self.get_cfg().node_in_edges(cur_node).len()
                };
                for i in 0..count {
                    let cfg = self.get_cfg();
                    let next_node = if forward {
                        cfg.edge_node_b(cfg.node_out_edges(cur_node)[i])
                    } else {
                        cfg.edge_node_a(cfg.node_in_edges(cur_node)[i])
                    };
                    if next_node != cfg.get_implicit_return() {
                        self.state_mut().work_queue.add(next_node);
                    }
                }
            }
        }
        if self.is_forward() {
            self.join_inputs(compiler, self.get_cfg().get_implicit_return());
        }
    }
    fn node_to_string(&self, compiler: &AbstractCompiler, node: N) -> String {
        self.get_cfg().format_node_value(compiler, Some(&node))
    }
    // port: DataFlowAnalysis#initialize
    fn initialize(&mut self) {
        self.initialize_flows(false);
    }
    fn initialize_flows(&mut self, indexed: bool) {
        self.state_mut().indexed = None;
        let node_count = self.get_cfg().get_node_count();
        let implicit_return = self.get_cfg().get_implicit_return();
        let mut nodes = Vec::new();
        let mut edges = Vec::new();
        if indexed {
            nodes.reserve_exact(node_count);
            for _ in 0..node_count {
                nodes.push(LinearFlowState::new(
                    self.create_initial_estimate_lattice(),
                    self.create_initial_estimate_lattice(),
                ));
            }
            self.state_mut()
                .work_queue
                .init_all_except(node_count, implicit_return);
        } else {
            self.state_mut().work_queue.clear();
            for node in self.get_cfg().get_nodes() {
                let state = LinearFlowState::new(
                    self.create_initial_estimate_lattice(),
                    self.create_initial_estimate_lattice(),
                );
                node.set_annotation(self.get_cfg_mut(), Some(Box::new(state)));
                if node != implicit_return {
                    self.state_mut().work_queue.add(node);
                }
            }
        }
        if self.is_branched() {
            let graph_edges = self.get_cfg().get_edges();
            if indexed && let Some(last) = graph_edges.iter().max() {
                edges.resize_with(last.0 + 1, || None);
            }
            for edge in graph_edges {
                let initial = self.create_initial_estimate_lattice();
                if indexed {
                    edges[edge.0] = Some(initial);
                } else {
                    edge.set_annotation(self.get_cfg_mut(), Some(Box::new(initial)));
                }
            }
        }
        if indexed {
            self.state_mut().indexed = Some(Box::new(IndexedFlows { nodes, edges }));
        }
    }
    // port: DataFlowAnalysis#flow
    fn flow(&mut self, compiler: &mut AbstractCompiler, node: DiGraphNode) -> bool {
        // Rust-only (performance divergence): Java keeps references to the lattice elements; here
        // the stored element is compared with the new one before it is replaced, instead of being
        // cloned first ("before"), and the new element is moved into place. The order of the
        // flowThrough, branchFlow and equals calls is Java's.
        let state = self.flow_state(node);
        let value = node.get_value(self.get_cfg()).clone().unwrap();
        if self.is_forward() {
            let input = state.get_in().clone();
            let out = self.flow_through(compiler, value.clone(), input);
            let mut changed = !self
                .flow_state(node)
                .get_out()
                .lattice_equals(compiler, &out);
            if self.is_branched() {
                self.state_mut()
                    .node_flow_mut::<L>(node)
                    .set_out(out.clone());
                let edges: Vec<_> = node
                    .get_out_edges(self.get_cfg())
                    .iter()
                    .map(|&e| (e, *e.get_value(self.get_cfg())))
                    .collect();
                let mut brancher = self.create_flow_brancher(compiler, value, out);
                for (edge, branch) in edges {
                    let result = brancher.branch_flow(self, compiler, branch);
                    if !changed {
                        changed = !self
                            .state()
                            .edge_flow::<L>(edge)
                            .lattice_equals(compiler, &result);
                    }
                    self.state_mut().set_edge_flow(edge, result);
                }
            } else {
                self.state_mut().node_flow_mut::<L>(node).set_out(out);
            }
            changed
        } else {
            let input = state.get_out().clone();
            let result = self.flow_through(compiler, value, input);
            let changed = !self
                .flow_state(node)
                .get_in()
                .lattice_equals(compiler, &result);
            self.state_mut().node_flow_mut::<L>(node).set_in(result);
            changed
        }
    }
    // port: DataFlowAnalysis#joinInputs
    fn join_inputs(&mut self, compiler: &mut AbstractCompiler, node: DiGraphNode) {
        if self.is_forward() && self.get_cfg().get_entry() == node {
            let entry = self.create_entry_lattice(compiler);
            self.state_mut().node_flow_mut::<L>(node).set_in(entry);
            return;
        }
        let edges = if self.is_forward() {
            node.get_in_edges(self.get_cfg())
        } else {
            node.get_out_edges(self.get_cfg())
        };
        let result = match edges.len() {
            0 => return,
            1 => {
                let edge = edges[0];
                self.get_input_from_edge(compiler, edge)
            }
            _ => {
                let edges = edges.to_vec();
                let mut joiner = self.create_flow_joiner();
                for edge in edges {
                    let input = self.get_input_from_edge(compiler, edge);
                    joiner.join_flow(compiler, input);
                }
                joiner.finish()
            }
        };
        let forward = self.is_forward();
        let state = self.state_mut().node_flow_mut::<L>(node);
        if forward {
            state.set_in(result);
        } else {
            state.set_out(result);
        }
    }
    // port: DataFlowAnalysis#getInputFromEdge
    fn get_input_from_edge(&mut self, compiler: &mut AbstractCompiler, edge: DiGraphEdge) -> L {
        if self.is_branched() {
            self.state().edge_flow::<L>(edge).clone()
        } else if self.is_forward() {
            self.flow_state(edge.get_source(self.get_cfg()))
                .get_out()
                .clone()
        } else {
            let node = edge.get_destination(self.get_cfg());
            if node == self.get_cfg().get_implicit_return() {
                return self.create_entry_lattice(compiler);
            }
            self.flow_state(node).get_in().clone()
        }
    }
}
#[derive(Clone)]
pub struct LinearFlowState<L> {
    step_count: i32,
    input: L,
    output: L,
}
impl<L> LinearFlowState<L> {
    // port: DataFlowAnalysis.LinearFlowState#LinearFlowState
    pub fn new(input: L, output: L) -> Self {
        Self {
            step_count: 0,
            input,
            output,
        }
    }
    // port: DataFlowAnalysis.LinearFlowState#getStepCount
    pub fn get_step_count(&self) -> i32 {
        self.step_count
    }
    // port: DataFlowAnalysis.LinearFlowState#getIn
    pub fn get_in(&self) -> &L {
        &self.input
    }
    // port: DataFlowAnalysis.LinearFlowState#setIn
    fn set_in(&mut self, input: L) {
        self.input = input;
    }
    // port: DataFlowAnalysis.LinearFlowState#getOut
    pub fn get_out(&self) -> &L {
        &self.output
    }
    // port: DataFlowAnalysis.LinearFlowState#setOut
    fn set_out(&mut self, output: L) {
        self.output = output;
    }
}
impl<L: fmt::Display> fmt::Display for LinearFlowState<L> {
    // port: DataFlowAnalysis.LinearFlowState#toString
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "IN: {} OUT: {}", self.input, self.output)
    }
}
/// Rust-only (performance divergence): ControlFlowAnalysis numbers AST nodes from one
/// and assigns the implicit return a new priority at the end. In that case the inverse
/// permutation has one hole. For up to 4095 nodes, two levels of bits give the next
/// priority in constant time, including on loop back-edges. The bits also track membership.
struct RankedQueue {
    ranks: Box<[Rank]>,
    /// For small graphs the entire set fits in `nonempty`. Otherwise each bit of
    /// `nonempty` identifies a word in `pending` that still contains work.
    nonempty: u64,
    /// All valid priority bits when they fit in one word. Build this mask while
    /// checking uniqueness so initializing the worklist only clears one bit.
    small_mask: u64,
    pending: Box<[u64]>,
}

#[derive(Clone, Copy, Default)]
struct Rank {
    /// Indexed by node ID.
    bit: u16,
    /// Indexed by priority bit. Zero marks an unused priority.
    node_plus_one: u16,
}

impl RankedQueue {
    fn new(priorities: impl ExactSizeIterator<Item = i32>, forward: bool) -> Option<Self> {
        let count = priorities.len();
        if count >= 64 * 64 {
            return None;
        }
        let mut ranks = vec![Rank::default(); count + 1].into_boxed_slice();
        let mut small_mask = 0u64;
        for (id, priority) in priorities.enumerate() {
            if priority <= 0 || priority as usize > count + 1 {
                return None;
            }
            // Invert the ranks once so both directions pop the lowest set bit.
            let rank = priority as usize - 1;
            let bit = if forward { rank } else { count - rank };
            if count < 64 {
                let mask = 1u64 << bit;
                if small_mask & mask != 0 {
                    return None;
                }
                small_mask |= mask;
            } else if ranks[bit].node_plus_one != 0 {
                return None;
            }
            ranks[bit].node_plus_one = id as u16 + 1;
            ranks[id].bit = bit as u16;
        }
        Some(Self {
            ranks,
            nonempty: 0,
            small_mask,
            pending: if count < 64 {
                Box::default()
            } else {
                vec![0; (count + 1).div_ceil(64)].into_boxed_slice()
            },
        })
    }

    fn init_all_except(&mut self, count: usize, skip: DiGraphNode) {
        let n = count.min(self.ranks.len() - 1);
        if self.pending.is_empty() && n == self.ranks.len() - 1 {
            self.nonempty = self.small_mask;
            if skip.0 < n {
                self.nonempty &= !(1 << self.ranks[skip.0].bit);
            }
            return;
        }
        self.clear();
        for id in 0..n {
            if id != skip.0 {
                self.add(DiGraphNode(id));
            }
        }
    }

    #[inline]
    fn add(&mut self, node: DiGraphNode) {
        assert!(node.0 < self.ranks.len() - 1);
        let bit = self.ranks[node.0].bit as usize;
        if self.pending.is_empty() {
            self.nonempty |= 1 << bit;
        } else {
            self.pending[bit / 64] |= 1 << (bit % 64);
            self.nonempty |= 1 << (bit / 64);
        }
    }

    #[inline]
    fn remove_first(&mut self) -> DiGraphNode {
        let index = self.nonempty.trailing_zeros() as usize;
        let bit = if self.pending.is_empty() {
            self.nonempty &= self.nonempty - 1;
            index
        } else {
            let word = &mut self.pending[index];
            let bit = index * 64 + word.trailing_zeros() as usize;
            *word &= *word - 1;
            if *word == 0 {
                self.nonempty &= self.nonempty - 1;
            }
            bit
        };
        DiGraphNode(usize::from(self.ranks[bit].node_plus_one) - 1)
    }

    fn clear(&mut self) {
        self.nonempty = 0;
        self.pending.fill(0);
    }
}

/// Use a heap for larger AST graphs or custom priorities, and retain the original
/// comparator and FIFO behavior for other graphs and standalone queues.
enum UniqueQueueStorage {
    Ranked(RankedQueue),
    ForwardHeap {
        priorities: Vec<i32>,
        heap: BinaryHeap<Reverse<(i32, usize)>>,
    },
    BackwardHeap {
        priorities: Vec<i32>,
        heap: BinaryHeap<(i32, usize)>,
    },
    Custom {
        queue: VecDeque<DiGraphNode>,
        priority: Option<NodeComparator>,
    },
}

pub struct UniqueQueue {
    // Graph node IDs are dense. The set also supports standalone queues and nodes added later.
    seen_nodes: Vec<bool>,
    seen_set: IndexSet<DiGraphNode>,
    storage: UniqueQueueStorage,
}
impl UniqueQueue {
    // port: DataFlowAnalysis.UniqueQueue#UniqueQueue
    pub fn new(priority: Option<NodeComparator>) -> Self {
        Self {
            seen_nodes: vec![],
            seen_set: IndexSet::<_>::default(),
            storage: UniqueQueueStorage::Custom {
                queue: VecDeque::new(),
                priority,
            },
        }
    }
    /// Rust-only (performance divergence): constructs a `UniqueQueue` tailored to `cfg`, using
    /// priority bits or a binary heap when `cfg.ast_comparator` is set.
    pub(crate) fn for_cfg<N: Clone + Eq + Hash>(
        cfg: &ControlFlowGraph<N>,
        is_forward: bool,
    ) -> Self {
        let node_count = cfg.get_node_count();
        let storage = if cfg.ast_comparator {
            let priorities = (0..node_count).map(|i| cfg.node_priority(DiGraphNode(i)));
            if let Some(ranked) = RankedQueue::new(priorities.clone(), is_forward) {
                return Self {
                    seen_nodes: Vec::new(),
                    seen_set: IndexSet::default(),
                    storage: UniqueQueueStorage::Ranked(ranked),
                };
            }
            let priorities = priorities.collect();
            if is_forward {
                UniqueQueueStorage::ForwardHeap {
                    priorities,
                    heap: BinaryHeap::new(),
                }
            } else {
                UniqueQueueStorage::BackwardHeap {
                    priorities,
                    heap: BinaryHeap::new(),
                }
            }
        } else {
            UniqueQueueStorage::Custom {
                queue: VecDeque::with_capacity(node_count),
                priority: cfg.get_optional_node_comparator(is_forward),
            }
        };
        Self {
            seen_nodes: vec![false; node_count],
            seen_set: IndexSet::<_>::default(),
            storage,
        }
    }
    /// Rust-only (performance divergence): resets the queue to contain all nodes `0..node_count`
    /// except `skip` using O(N) heapify for heap-backed queues.
    pub(crate) fn init_all_except(&mut self, node_count: usize, skip: DiGraphNode) {
        self.seen_set.clear();
        if !matches!(self.storage, UniqueQueueStorage::Ranked(_))
            && self.seen_nodes.len() < node_count
        {
            self.seen_nodes.resize(node_count, false);
        }
        match &mut self.storage {
            UniqueQueueStorage::Ranked(ranked) => ranked.init_all_except(node_count, skip),
            UniqueQueueStorage::ForwardHeap { priorities, heap } => {
                self.seen_nodes[..node_count].fill(true);
                if skip.0 < node_count {
                    self.seen_nodes[skip.0] = false;
                }
                let mut items = Vec::with_capacity(node_count.saturating_sub(1));
                for (id, &prio) in priorities.iter().enumerate().take(node_count) {
                    if id != skip.0 {
                        items.push(Reverse((prio, id)));
                    }
                }
                *heap = BinaryHeap::from(items);
            }
            UniqueQueueStorage::BackwardHeap { priorities, heap } => {
                self.seen_nodes[..node_count].fill(true);
                if skip.0 < node_count {
                    self.seen_nodes[skip.0] = false;
                }
                let mut items = Vec::with_capacity(node_count.saturating_sub(1));
                for (id, &prio) in priorities.iter().enumerate().take(node_count) {
                    if id != skip.0 {
                        items.push((prio, id));
                    }
                }
                *heap = BinaryHeap::from(items);
            }
            UniqueQueueStorage::Custom { .. } => {
                self.clear();
                for id in 0..node_count {
                    let node = DiGraphNode(id);
                    if node != skip {
                        self.add(node);
                    }
                }
            }
        }
    }
    // port: DataFlowAnalysis.UniqueQueue#isEmpty
    #[inline]
    pub fn is_empty(&self) -> bool {
        match &self.storage {
            UniqueQueueStorage::Ranked(ranked) => ranked.nonempty == 0,
            UniqueQueueStorage::ForwardHeap { heap, .. } => heap.is_empty(),
            UniqueQueueStorage::BackwardHeap { heap, .. } => heap.is_empty(),
            UniqueQueueStorage::Custom { queue, .. } => queue.is_empty(),
        }
    }
    // port: DataFlowAnalysis.UniqueQueue#removeFirst
    #[inline]
    pub fn remove_first(&mut self) -> DiGraphNode {
        let t = match &mut self.storage {
            UniqueQueueStorage::Ranked(ranked) => return ranked.remove_first(),
            UniqueQueueStorage::ForwardHeap { heap, .. } => DiGraphNode(heap.pop().unwrap().0.1),
            UniqueQueueStorage::BackwardHeap { heap, .. } => DiGraphNode(heap.pop().unwrap().1),
            UniqueQueueStorage::Custom { queue, .. } => queue.pop_front().unwrap(),
        };
        if let Some(seen) = self.seen_nodes.get_mut(t.0) {
            *seen = false;
        } else {
            self.seen_set.swap_remove(&t);
        }
        t
    }
    // port: DataFlowAnalysis.UniqueQueue#add
    #[inline]
    pub fn add(&mut self, t: DiGraphNode) {
        let added = if let Some(seen) = self.seen_nodes.get_mut(t.0) {
            !std::mem::replace(seen, true)
        } else {
            // The ranked queue already tracks membership in its priority bits.
            matches!(self.storage, UniqueQueueStorage::Ranked(_)) || self.seen_set.insert(t)
        };
        if added {
            match &mut self.storage {
                UniqueQueueStorage::Ranked(ranked) => ranked.add(t),
                UniqueQueueStorage::ForwardHeap { priorities, heap } => {
                    heap.push(Reverse((priorities[t.0], t.0)));
                }
                UniqueQueueStorage::BackwardHeap { priorities, heap } => {
                    heap.push((priorities[t.0], t.0));
                }
                UniqueQueueStorage::Custom { queue, priority } => {
                    if let Some(compare) = priority {
                        let position = queue.partition_point(|&x| !compare(t, x).is_lt());
                        queue.insert(position, t);
                    } else {
                        queue.push_back(t);
                    }
                }
            }
        }
    }
    // port: DataFlowAnalysis.UniqueQueue#clear
    pub fn clear(&mut self) {
        self.seen_nodes.fill(false);
        self.seen_set.clear();
        match &mut self.storage {
            UniqueQueueStorage::Ranked(ranked) => ranked.clear(),
            UniqueQueueStorage::ForwardHeap { heap, .. } => heap.clear(),
            UniqueQueueStorage::BackwardHeap { heap, .. } => heap.clear(),
            UniqueQueueStorage::Custom { queue, .. } => queue.clear(),
        }
    }
}
// port: DataFlowAnalysis#computeEscaped
pub fn compute_escaped(
    compiler: &mut AbstractCompiler,
    js_scope: crate::scope::ScopeId,
    escaped: &mut IndexSet<crate::var::VarId>,
    scope_creator: &mut dyn crate::scope_creator::ScopeCreator,
    all_vars_in_fn: &closure_rhino::fast_hash::IndexMap<
        closure_rhino::js_string::JsString,
        crate::var::VarId,
    >,
) {
    use crate::node_traversal::{Callback, NodeTraversal};
    use closure_rhino::{check_argument, node::NodeId};
    check_argument!(js_scope.is_function_scope(compiler));
    struct Finder<'a> {
        js_scope: crate::scope::ScopeId,
        escaped: &'a mut IndexSet<crate::var::VarId>,
        last_scope: Option<(crate::scope::ScopeId, bool)>,
    }
    impl Callback for Finder<'_> {
        fn should_traverse(
            &mut self,
            _t: &mut NodeTraversal<'_>,
            _n: NodeId,
            _parent: Option<NodeId>,
        ) -> bool {
            true
        }
        // port: DataFlowAnalysis#computeEscaped.visit
        fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, parent: Option<NodeId>) {
            if !n.is_name(t) || parent.is_some_and(|p| p.is_function(t)) {
                return;
            }
            let scope = t.get_scope();
            let compiler = t.get_compiler();
            let captures = match self.last_scope {
                Some((previous, captures)) if previous == scope => captures,
                _ => {
                    let captures = scope.get_closest_cfg_root_scope(compiler) != self.js_scope
                        || is_referenced_in_non_static_class_field(compiler, scope, self.js_scope);
                    self.last_scope = Some((scope, captures));
                    captures
                }
            };
            // All ordinary lookups in the function's own CFG are read-only. Implicit
            // variables can be created by looking them up, even when they cannot escape.
            if !captures
                && crate::abstract_scope::ImplicitVar::of(n.get_string_ref(compiler)).is_none()
            {
                return;
            }
            if let Some(var) = scope.get_var_of_node(compiler, n)
                && captures
                && var.get_scope(compiler).get_closest_cfg_root_scope(compiler) == self.js_scope
            {
                self.escaped.insert(var);
            }
        }
    }
    // Rust-only (performance divergence): a function with no nested FUNCTION or CLASS cannot
    // contain an inner CFG root or non-static class field, so no local variable can escape via
    // closure capture. Skip the NodeTraversal entirely and only check catch/exported locals.
    let fn_root = js_scope.get_root_node(compiler);
    if contains_nested_cfg_or_class(&compiler.ast, fn_root) {
        let mut finder = Finder {
            js_scope,
            escaped,
            last_scope: None,
        };
        NodeTraversal::builder()
            .set_compiler(compiler)
            .set_scope_creator(scope_creator)
            .set_callback(&mut finder)
            .traverse_at_scope(js_scope);
    }
    for &var in all_vars_in_fn.values() {
        if crate::abstract_var::AbstractVar::is_catch(var, compiler)
            || compiler
                .get_coding_convention()
                .is_exported_name(&var.get_name(compiler))
        {
            escaped.insert(var);
        }
    }
}

pub(crate) fn contains_nested_cfg_or_class(
    ast: &closure_rhino::node::Ast,
    fn_root: closure_rhino::node::NodeId,
) -> bool {
    fn walk(ast: &closure_rhino::node::Ast, n: closure_rhino::node::NodeId) -> bool {
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            if matches!(
                c.get_token(ast),
                closure_rhino::token::Token::FUNCTION | closure_rhino::token::Token::CLASS
            ) || walk(ast, c)
            {
                return true;
            }
            child = c.get_next(ast);
        }
        false
    }
    walk(ast, fn_root)
}
// port: DataFlowAnalysis#isReferencedInNonStaticClassField
fn is_referenced_in_non_static_class_field(
    compiler: &AbstractCompiler,
    ref_scope: crate::scope::ScopeId,
    target_scope: crate::scope::ScopeId,
) -> bool {
    let mut s = Some(ref_scope);
    while let Some(scope) = s {
        if scope == target_scope {
            break;
        }
        let root = scope.get_root_node(compiler);
        if (root.is_member_field_def(compiler) || root.is_computed_field_def(compiler))
            && !root.is_static_member(compiler)
        {
            return true;
        }
        s = scope.get_parent(compiler);
    }
    false
}

impl<L: crate::graph::annotation::Annotation> crate::graph::annotation::Annotation
    for LinearFlowState<L>
{
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
    // port: DataFlowAnalysis.LinearFlowState#toString
    fn to_string(&self) -> String {
        format!(
            "IN: {} OUT: {}",
            self.input.to_string(),
            self.output.to_string()
        )
    }
}

#[cfg(test)]
mod queue_tests {
    use super::*;

    #[test]
    fn priority_bits_preserve_order_and_requeue_nodes() {
        for count in [2, 63, 64, 65, 127, 128, 4095, 4096] {
            let mut cfg = ControlFlowGraph::new(1usize, false, false);
            cfg.ast_comparator = true;
            for id in 2..count {
                cfg.create_node(Some(id));
            }
            // Leave a hole in the middle as ControlFlowAnalysis does when reassigning
            // the implicit return. Priorities run counter to the order of the arena.
            let mut priorities: Vec<_> = (1..=count as i32 + 1).rev().collect();
            priorities.remove(count / 2);
            for (id, &p) in priorities.iter().enumerate() {
                DiGraphNode(id).set_priority(&mut cfg, p);
            }
            let skip = cfg.get_implicit_return();
            for forward in [true, false] {
                let mut queue = UniqueQueue::for_cfg(&cfg, forward);
                assert_eq!(
                    matches!(queue.storage, UniqueQueueStorage::Ranked(_)),
                    count < 4096
                );
                let mut expected = Vec::new();
                queue.init_all_except(count, skip);
                for id in 0..count {
                    if id != skip.0 {
                        queue.add(DiGraphNode(id));
                        expected.push(id);
                    }
                }
                expected.sort_by_key(|&id| {
                    if forward {
                        priorities[id]
                    } else {
                        -priorities[id]
                    }
                });
                let first = queue.remove_first();
                assert_eq!(first, DiGraphNode(expected[0]));
                queue.add(first);
                queue.add(first);
                for id in expected {
                    assert_eq!(queue.remove_first(), DiGraphNode(id));
                }
                assert!(queue.is_empty());
                queue.add(skip);
                queue.clear();
                assert!(queue.is_empty());
                queue.add(skip);
                assert_eq!(queue.remove_first(), skip);
            }
        }
    }

    #[test]
    fn nonstandard_priorities_keep_heap_order() {
        for priorities in [[1, 1], [1, 4], [0, 1], [-1, -1]] {
            assert!(RankedQueue::new(priorities.into_iter(), true).is_none());
        }
    }
}
