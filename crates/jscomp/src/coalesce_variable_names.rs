/*
 * Copyright 2004 The Closure Compiler Authors.
 * Copyright 2008 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/CoalesceVariableNames.java,
//   src/com/google/javascript/jscomp/MemoizedScopeCreator.java,
//   src/com/google/javascript/jscomp/NodeTraversal.java.

//! Port of `CoalesceVariableNames.java`.
//!
//! Reuse variable names if possible.
//!
//! For example, from `var x = 1; print(x); var y = 2; print(y);` to
//! `var x = 1; print(x); x = 2; print(x)`. The benefits are slightly shorter code because of the
//! removed `var` declaration, less unique variables in hope for better renaming, and finally
//! better gzip compression.
//!
//! The pass operates similar to a typical register allocator found in an optimizing compiler by
//! first computing live ranges with `LiveVariablesAnalysis` and a variable interference graph.
//! It colors the graph in the same order as `GreedyGraphColoring` to determine which variable
//! names can be merged safely.
use crate::{
    AbstractCompiler, AllVarsDeclaredInFunction,
    abstract_compiler::LifeCycleStage,
    ast_factory::AstFactory,
    compiler_pass::CompilerPass,
    control_flow_analysis::ControlFlowAnalysis,
    control_flow_graph::ControlFlowGraph,
    data_flow_analysis::DataFlowAnalysis,
    function_vars::{
        CollectedVars, FunctionVar, FunctionVars, IIFE_SPLIT_MAX_DEPTH, IIFE_SPLIT_MIN_CHARS,
        callee_iife_function, lpt_indices, splittable_iife_body, unwrap_iife_call,
    },
    graph::{adjacency_graph::AdjacencyGraph, di_graph::DiGraphNode, graph_node::GraphNode},
    live_variables_analysis::{
        BorrowedLiveness, LiveVariableLattice, LiveVariablesAnalysis, MAX_VARIABLES_TO_ANALYZE,
        NodeGenKill, PreparedLiveness,
    },
    memoized_scope_creator::MemoizedScopeCreator,
    node_traversal::{Callback, NodeTraversal, ScopedCallback},
    node_util::NodeUtil,
    parallel_parse::ParallelAnalysisMode,
    scope::ScopeId,
    scope_creator::ScopeCreator,
    structured_liveness::{NodeReader, visit_live_variables},
    syntactic_scope_creator::{SyntacticScopeCreator, ensure_ancestor_scope},
    var::VarId,
};
use closure_parsing::parser::feature_set::FeatureSet;
use closure_rhino::fast_hash::{IndexMap, IndexSet, LookupMap, LookupSet};
use closure_rhino::{
    check_not_null, check_state,
    js_string::JsString,
    node::{Ast, NodeId},
    token::Token,
};
use std::{
    cell::RefCell,
    collections::{BTreeSet, VecDeque},
    rc::Rc,
    sync::LazyLock,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum DirectApplyMode {
    Off,
    On,
    Verify,
}

/// `CLOSURE_RS_COALESCE_DIRECT_APPLY=off` disables scope-free `DirectColoring` rewriting;
/// `=verify` compares a read-only `DirectColoring` dry run against the scope-based
/// `NodeTraversal` rewrite on every `screen()`-handled merging function.
static DIRECT_APPLY_MODE: LazyLock<DirectApplyMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_COALESCE_DIRECT_APPLY").as_deref() {
            Ok("off") => DirectApplyMode::Off,
            Ok("verify") => DirectApplyMode::Verify,
            _ => DirectApplyMode::On,
        },
    );

// Rust-only: Java shares one MemoizedScopeCreator object between this pass (the field) and its
// NodeTraversal. The traversal borrows its creator mutably while it runs, so both hold this
// shared handle.
#[derive(Clone)]
struct SharedScopeCreator(Rc<RefCell<MemoizedScopeCreator<'static>>>);

impl ScopeCreator for SharedScopeCreator {
    // port: MemoizedScopeCreator#createScope
    fn create_scope(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        parent: Option<ScopeId>,
    ) -> ScopeId {
        self.0.borrow_mut().create_scope(compiler, n, parent)
    }
}

// Rust-only (performance divergence): the pass only analyzes functions below the Java
// variable limit. Each row of the interference graph fits in one mask.
const _: () = assert!(MAX_VARIABLES_TO_ANALYZE <= u128::BITS as i32);

struct Coloring {
    colors: IndexMap<VarId, usize>,
    representatives: Vec<Option<VarId>>,
}

impl Coloring {
    /// GreedyGraphColoring colors each maximal independent set in stable order.
    fn from_interference(
        variables: &[VarId],
        neighbors: &[u128],
        eligible: u128,
        tie_breaker: impl Fn(VarId) -> i32,
    ) -> Self {
        let mut order = Vec::new();
        for (index, &var) in variables.iter().enumerate() {
            let bit = 1u128 << index;
            if eligible & bit != 0 {
                // LinkedUndirectedGraph counts both ends of a self-edge in the degree.
                let degree = neighbors[index].count_ones() + u32::from(neighbors[index] & bit != 0);
                order.push((index, std::cmp::Reverse(degree), tie_breaker(var)));
            }
        }
        order.sort_by_key(|&(_, degree, tie)| (degree, tie));

        let mut colors = IndexMap::with_capacity_and_hasher(order.len(), Default::default());
        let mut representatives = Vec::new();
        let mut remaining = eligible;
        while remaining != 0 {
            let mut blocked = 0;
            for &(index, _, _) in &order {
                let bit = 1u128 << index;
                if remaining & bit != 0 && blocked & bit == 0 {
                    colors.insert(variables[index], representatives.len());
                    remaining &= !bit;
                    blocked |= neighbors[index];
                }
            }
            // getPartitionSuperNode picks the first member encountered during AST traversal.
            representatives.push(None);
        }
        Self {
            colors,
            representatives,
        }
    }
}

enum DirectVarLookup {
    Small {
        entries: [(u32, u8, u8); 12],
        len: u8,
    },
    Map(LookupMap<JsString, (u8, u8)>),
}

impl DirectVarLookup {
    #[inline]
    fn get(&self, name: &JsString) -> Option<(u8, u8)> {
        match self {
            Self::Small { entries, len } => {
                let pid = name.interned_pool_id()?;
                for &(k, var_idx, color) in &entries[..usize::from(*len)] {
                    if k == pid {
                        return Some((var_idx, color));
                    }
                }
                None
            }
            Self::Map(map) => map.get(name).copied(),
        }
    }
}

/// Rust-only (performance divergence): scope-free coloring metadata for a normalized function
/// with unique variable names when `!use_pseudo_names`. Stores only variables belonging to
/// multi-variable color groups so renames apply directly without `SyntacticScope`/`VarId`
/// allocations.
struct DirectColoring {
    /// Bloom mask over `JsString::hash_bits_u32() & 63` of merged variable names so non-matching
    /// `NAME` nodes skip lookup in two instructions.
    name_bits: u64,
    /// Maps variable name -> `(compact_var_idx, compact_color)` for multi-var colors only.
    vars_by_name: DirectVarLookup,
    /// Variable spelling, indexed by `compact_var_idx`.
    var_names: Box<[JsString]>,
    /// Declaration `NAME` node, indexed by `compact_var_idx`.
    decl_nodes: Box<[NodeId]>,
    /// Bit `compact_var_idx` set iff declaration is `let` or `const`.
    is_let_or_const: u128,
    /// Bit `compact_var_idx` set iff variable is a live uninitialized loop `let`.
    live_uninit_mask: u128,
    /// First-encountered representative `compact_var_idx` per `compact_color` (`u8::MAX` = unset).
    representatives: Box<[u8]>,
}

#[derive(Clone, Copy)]
struct DirectDeclUpdate {
    make_decl_var_node: Option<NodeId>,
    orig_live_uninit: bool,
}

#[derive(Clone, Copy)]
struct DirectEdit {
    node: NodeId,
    new_name_idx: u8,
    decl_update: Option<DirectDeclUpdate>,
}

/// Rust-only (performance divergence): exact post-order rename/declaration edits precomputed on
/// `&Ast` worker threads for a leaf normalized function (zero nested functions, so `too_many_vars`
/// cannot affect traversal). Applies directly on the main thread with zero AST traversal.
struct DirectPlan {
    var_names: Box<[JsString]>,
    edits: Vec<DirectEdit>,
}

enum DirectApply {
    Plan(DirectPlan),
    Coloring(DirectColoring),
}

impl DirectColoring {
    #[inline]
    fn name_bit(name: &JsString) -> u64 {
        1u64 << (name.hash_bits_u32() & 63)
    }

    fn from_screen(vars: FunctionVars, out: &CompactColoringOutput) -> Self {
        let len = vars.ordered.len();
        let mut color_counts = [0u8; MAX_VARIABLES_TO_ANALYZE as usize];
        for &c in &out.color_by_var[..len] {
            if c != u8::MAX {
                color_counts[usize::from(c)] += 1;
            }
        }
        let mut color_remap = [u8::MAX; MAX_VARIABLES_TO_ANALYZE as usize];
        let mut num_multi_colors = 0u8;
        let mut merged_var_count = 0usize;
        for c in 0..usize::from(out.num_colors) {
            if color_counts[c] >= 2 {
                color_remap[c] = num_multi_colors;
                num_multi_colors += 1;
                merged_var_count += usize::from(color_counts[c]);
            }
        }
        let mut name_bits = 0u64;
        let mut var_names: Vec<JsString> = Vec::with_capacity(merged_var_count);
        let mut decl_nodes = Vec::with_capacity(merged_var_count);
        let mut is_let_or_const = 0u128;
        let mut live_uninit_mask = 0u128;
        let mut small_entries = [(0u32, 0u8, 0u8); 12];
        let mut use_small = merged_var_count <= small_entries.len();
        let mut map_opt = (!use_small).then(|| LookupMap::with_capacity(merged_var_count));
        for (orig_idx, var) in vars.ordered.into_iter().enumerate() {
            let orig_color = out.color_by_var[orig_idx];
            if orig_color == u8::MAX {
                continue;
            }
            let compact_color = color_remap[usize::from(orig_color)];
            if compact_color == u8::MAX {
                continue;
            }
            let compact_idx = var_names.len() as u8;
            if var.is_let_or_const() {
                is_let_or_const |= 1u128 << compact_idx;
            }
            if out.live_uninit_mask & (1u128 << orig_idx) != 0 {
                live_uninit_mask |= 1u128 << compact_idx;
            }
            name_bits |= Self::name_bit(&var.name);
            if use_small {
                if let Some(pid) = var.name.interned_pool_id() {
                    small_entries[usize::from(compact_idx)] = (pid, compact_idx, compact_color);
                } else {
                    use_small = false;
                    let mut map = LookupMap::with_capacity(merged_var_count);
                    for i in 0..usize::from(compact_idx) {
                        let (_, vi, ci) = small_entries[i];
                        map.insert(var_names[i].clone(), (vi, ci));
                    }
                    map.insert(var.name.clone(), (compact_idx, compact_color));
                    map_opt = Some(map);
                }
            } else {
                map_opt
                    .as_mut()
                    .unwrap()
                    .insert(var.name.clone(), (compact_idx, compact_color));
            }
            var_names.push(var.name);
            decl_nodes.push(var.name_node);
        }
        let vars_by_name = if use_small {
            DirectVarLookup::Small {
                entries: small_entries,
                len: var_names.len() as u8,
            }
        } else {
            DirectVarLookup::Map(map_opt.unwrap())
        };
        Self {
            name_bits,
            vars_by_name,
            var_names: var_names.into_boxed_slice(),
            decl_nodes: decl_nodes.into_boxed_slice(),
            is_let_or_const,
            live_uninit_mask,
            representatives: vec![u8::MAX; usize::from(num_multi_colors)].into_boxed_slice(),
        }
    }

    fn try_into_plan(mut self, ast: &Ast, fn_node: NodeId, is_leaf: bool) -> DirectApply {
        fn is_in_destructuring_assign(ast: &Ast, n: NodeId) -> bool {
            let enclosing_target = NodeUtil::get_root_target(ast, n);
            enclosing_target.is_destructuring_pattern(ast)
                && enclosing_target.get_parent(ast).unwrap().is_assign(ast)
        }
        fn walk(
            ast: &Ast,
            n: NodeId,
            parent: NodeId,
            is_leaf: bool,
            coloring: &mut DirectColoring,
            edits: &mut Vec<DirectEdit>,
        ) -> bool {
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
                | Token::DEBUGGER => return true,
                Token::GETPROP | Token::OPTCHAIN_GETPROP => {
                    return match n.get_first_child(ast) {
                        Some(c) => walk(ast, c, n, is_leaf, coloring, edits),
                        None => true,
                    };
                }
                Token::FUNCTION => {
                    if !is_leaf {
                        // Only fall back to serial `DirectColoring` if a nested function could be
                        // skipped by `MAX_VARIABLES_TO_ANALYZE` (in which case `NodeTraversal`
                        // reuses the outer coloring inside it).
                        return !FunctionVars::might_be_too_many_for_coalesce(ast, n);
                    }
                    return true;
                }
                Token::NAME => {
                    if let Some(mut c) = n.get_first_child(ast) {
                        loop {
                            let next = c.get_next(ast);
                            if !walk(ast, c, n, is_leaf, coloring, edits) {
                                return false;
                            }
                            let Some(nx) = next else {
                                break;
                            };
                            c = nx;
                        }
                    }
                    if parent.is_function(ast) {
                        return true;
                    }
                    let name_ref = n.get_string_ref(ast);
                    if coloring.name_bits & DirectColoring::name_bit(name_ref) == 0 {
                        return true;
                    }
                    let Some((var_idx, color)) = coloring.vars_by_name.get(name_ref) else {
                        return true;
                    };
                    let rep_slot = &mut coloring.representatives[usize::from(color)];
                    if *rep_slot == u8::MAX {
                        *rep_slot = var_idx;
                        return true;
                    }
                    let coalesced_idx = *rep_slot;
                    if var_idx == coalesced_idx {
                        return true;
                    }
                    let update_decl = NodeUtil::is_name_declaration(ast, Some(parent))
                        || (NodeUtil::is_lhs_by_destructuring(ast, n)
                            && NodeUtil::get_enclosing_type(ast, n, Token::DESTRUCTURING_LHS)
                                .is_some()
                            && !is_in_destructuring_assign(ast, n));
                    let decl_update = if update_decl {
                        let bit = 1u128 << coalesced_idx;
                        let make_decl_var_node = if coloring.is_let_or_const & bit != 0 {
                            coloring.is_let_or_const &= !bit;
                            Some(coloring.decl_nodes[usize::from(coalesced_idx)])
                        } else {
                            None
                        };
                        let orig_live_uninit =
                            CoalesceVariableNames::is_uninitialized_let_name_in_loop_body(ast, n)
                                && (coloring.live_uninit_mask & (1u128 << var_idx)) != 0;
                        Some(DirectDeclUpdate {
                            make_decl_var_node,
                            orig_live_uninit,
                        })
                    } else {
                        None
                    };
                    edits.push(DirectEdit {
                        node: n,
                        new_name_idx: coalesced_idx,
                        decl_update,
                    });
                    return true;
                }
                _ => {}
            }
            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                let next = c.get_next(ast);
                if !walk(ast, c, n, is_leaf, coloring, edits) {
                    return false;
                }
                child = next;
            }
            true
        }
        let orig_is_let_or_const = self.is_let_or_const;
        let mut edits = Vec::new();
        let fn_name = fn_node.get_first_child(ast).unwrap();
        let params = fn_name.get_next(ast).unwrap();
        let body = params.get_next(ast).unwrap();
        if walk(ast, params, fn_node, is_leaf, &mut self, &mut edits)
            && walk(ast, body, fn_node, is_leaf, &mut self, &mut edits)
        {
            DirectApply::Plan(DirectPlan {
                var_names: self.var_names,
                edits,
            })
        } else {
            self.is_let_or_const = orig_is_let_or_const;
            self.representatives.fill(u8::MAX);
            DirectApply::Coloring(self)
        }
    }
}

/// Rust-only: action log entry used by `CLOSURE_RS_COALESCE_DIRECT_APPLY=verify`.
#[derive(Debug, PartialEq, Eq)]
struct CoalesceVerifyAction {
    node: NodeId,
    new_name: JsString,
    update_decl: bool,
    make_decl_var_node: Option<NodeId>,
    orig_live_uninit: bool,
}

/// Rust-only (performance divergence): what `CoalesceVariableNames::screen` settles for a function.
enum Screened {
    /// `process` skips the function (`MAX_VARIABLES_TO_ANALYZE`).
    TooManyVariables,
    /// `process` records that the function merges no variables.
    NoMerge,
    /// Direct scope-free rewrite plan or coloring for a normalized function with unique names.
    DirectMerge(Box<DirectApply>),
    /// For `CLOSURE_RS_COALESCE_DIRECT_APPLY=verify`: carries both `DirectApply` and the
    /// scope-materializable `CompactColoringOutput`.
    VerifyDirectMerge(Box<(DirectApply, Vec<JsString>, CompactColoringOutput)>),
    /// The job's output for the variables named, in their order; `process` materializes it with
    /// the variables of the scopes when those have the same names in the same order.
    Merge(Box<(Vec<JsString>, CompactColoringOutput)>),
}

struct FunctionColoring {
    all_vars: IndexMap<JsString, VarId>,
    ordered_vars: Vec<VarId>,
    live_uninit_loop_lets: IndexSet<VarId>,
    coloring: Coloring,
}

/// Rust-only (performance divergence): per-function inputs prepared on the main thread so CFG,
/// liveness, interference-graph construction, and greedy coloring can run concurrently on worker
/// threads without retaining CFGs or liveness lattices in memory.
struct PreparedCoalesceJob {
    fn_node: NodeId,
    prepared: PreparedLiveness,
    es3_escape_2_params: bool,
    variables_by_name: LookupMap<JsString, u128>,
    name_bits: u64,
    base_eligible: u128,
    parameters: u128,
    var_indices: Vec<i32>,
    uninit_loop_lets: Vec<(usize, NodeId, i32)>,
}

/// Rust-only (performance divergence): compact fixed-size coloring result returned by worker
/// threads without heap allocations (zero cross-thread frees). `color_by_var[i]` holds the color
/// index of `ordered_vars[i]` or `u8::MAX` if ineligible.
#[derive(PartialEq, Eq)]
struct CompactColoringOutput {
    color_by_var: [u8; MAX_VARIABLES_TO_ANALYZE as usize],
    num_colors: u8,
    live_uninit_mask: u128,
}

#[allow(clippy::too_many_arguments)]
fn run_coalesce_coloring(
    ast: &Ast,
    borrowed: &BorrowedLiveness,
    num_vars: usize,
    base_eligible: u128,
    parameters: u128,
    var_indices: &[i32],
    uninit_loop_lets: &[(usize, NodeId, i32)],
    var_lookup: VarBitLookup<'_>,
    name_bits: u64,
) -> Option<CompactColoringOutput> {
    let eligible = base_eligible & !borrowed.ordered_escaped_mask_u128();
    if eligible.count_ones() < 2 {
        return None;
    }
    let cfg_ref = borrowed.cfg();
    let implicit_return = cfg_ref.get_implicit_return();
    let mut neighbors = [0u128; MAX_VARIABLES_TO_ANALYZE as usize];
    let neighbors = &mut neighbors[..num_vars];
    for id in 0..cfg_ref.get_node_count() {
        let cfg_node = DiGraphNode(id);
        if cfg_node == implicit_return {
            continue;
        }
        mark_conflicts_of_node(
            ast,
            neighbors,
            cfg_node.get_value(cfg_ref).unwrap(),
            borrowed.in_bits_u128(cfg_node),
            borrowed.out_bits_u128(cfg_node),
            var_lookup,
            name_bits,
        );
    }
    let mut out = color_conflicts(neighbors, eligible, parameters, var_indices)?;
    for &(var_ord_idx, let_node, var_index) in uninit_loop_lets {
        if var_index >= 0
            && let Some(cfg_node) = cfg_ref.get_node(&Some(let_node))
            && borrowed.is_live_out(cfg_node, var_index)
        {
            out.live_uninit_mask |= 1u128 << var_ord_idx;
        }
    }
    Some(out)
}

/// Marks what the graph node `root` makes conflict.
fn mark_conflicts_of_node(
    ast: &Ast,
    neighbors: &mut [u128],
    root: NodeId,
    live_in: u128,
    live_out: u128,
    var_lookup: VarBitLookup<'_>,
    name_bits: u64,
) {
    mark_conflicts(neighbors, live_in, live_in);
    mark_conflicts(neighbors, live_out, live_out);
    let mut live_range_checker = LiveRangeChecker {
        vars: var_lookup,
        name_bits,
        writes: 0,
        reads: 0,
    };
    live_range_checker.check(ast, root, root.get_parent(ast));
    live_range_checker.set_crossing_variables(neighbors, live_out);
}

/// Colors the `eligible` variables, or returns None when no two of them get the same color.
fn color_conflicts(
    neighbors: &mut [u128],
    eligible: u128,
    parameters: u128,
    var_indices: &[i32],
) -> Option<CompactColoringOutput> {
    let num_vars = neighbors.len();
    let parameters = parameters & eligible;
    for (index, row) in neighbors.iter_mut().enumerate() {
        *row &= eligible;
        if parameters & (1u128 << index) != 0 {
            *row |= parameters;
        }
    }
    let mut order: [(usize, std::cmp::Reverse<u32>, i32); MAX_VARIABLES_TO_ANALYZE as usize] =
        [(0, std::cmp::Reverse(0), 0); MAX_VARIABLES_TO_ANALYZE as usize];
    let mut order_len = 0usize;
    for (index, &row) in neighbors.iter().enumerate().take(num_vars) {
        let bit = 1u128 << index;
        if eligible & bit != 0 {
            let degree = row.count_ones() + u32::from(row & bit != 0);
            order[order_len] = (index, std::cmp::Reverse(degree), var_indices[index]);
            order_len += 1;
        }
    }
    let order = &mut order[..order_len];
    order.sort_by_key(|&(_, degree, tie)| (degree, tie));
    let mut color_by_var = [u8::MAX; MAX_VARIABLES_TO_ANALYZE as usize];
    let mut num_colors = 0u8;
    let mut remaining = eligible;
    while remaining != 0 {
        let mut blocked = 0u128;
        for &(index, _, _) in order.iter() {
            let bit = 1u128 << index;
            if remaining & bit != 0 && blocked & bit == 0 {
                color_by_var[index] = num_colors;
                remaining &= !bit;
                blocked |= neighbors[index];
            }
        }
        num_colors += 1;
    }
    // When every color group has size 1, no variable is renamed to another representative.
    if usize::from(num_colors) == order_len {
        return None;
    }
    Some(CompactColoringOutput {
        color_by_var,
        num_colors,
        live_uninit_mask: 0,
    })
}

/// Rust-only (performance divergence): `run_coalesce_coloring` for `structured_liveness`, which
/// finds the same live variables in functions with simple control flow without building the graph.
/// `CLOSURE_RS_COALESCE_STRUCTURED=off` always builds it; `=verify` also builds it and compares.
#[derive(Clone, Copy, PartialEq, Eq)]
enum StructuredMode {
    Off,
    On,
    Verify,
}

static STRUCTURED_MODE: LazyLock<StructuredMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_COALESCE_STRUCTURED").as_deref() {
            Ok("off") => StructuredMode::Off,
            Ok("verify") => StructuredMode::Verify,
            _ => StructuredMode::On,
        },
    );

struct ConflictReader<'a> {
    gen_kill: NodeGenKill<'a>,
    neighbors: &'a mut [u128],
    uninit_loop_lets: &'a [(usize, NodeId, i32)],
    live_uninit_mask: u128,
    var_lookup: VarBitLookup<'a>,
    name_bits: u64,
}

#[derive(Clone, Copy)]
struct ConflictNode {
    root: NodeId,
    r#gen: u128,
    kill: u128,
    has_write: bool,
}

impl NodeReader for ConflictReader<'_> {
    type Node = ConflictNode;
    const NESTED_FUNCTIONS: bool = true;

    fn read(&mut self, ast: &Ast, root: NodeId, _in_loop_head: bool) -> Option<ConflictNode> {
        let (r#gen, kill, has_write) = self.gen_kill.of_with_has_write(ast, root)?;
        Some(ConflictNode {
            root,
            r#gen,
            kill,
            has_write,
        })
    }

    #[inline]
    fn live_before(node: ConflictNode, after: u128) -> u128 {
        (after & !node.kill) | node.r#gen
    }

    fn visit(&mut self, ast: &Ast, node: ConflictNode, before: u128, after: u128) {
        mark_conflicts(self.neighbors, before, before);
        mark_conflicts(self.neighbors, after, after);
        if node.has_write {
            let mut live_range_checker = LiveRangeChecker {
                vars: self.var_lookup,
                name_bits: self.name_bits,
                writes: 0,
                reads: 0,
            };
            live_range_checker.check(ast, node.root, node.root.get_parent(ast));
            live_range_checker.set_crossing_variables(self.neighbors, after);
        }
        if !self.uninit_loop_lets.is_empty() {
            for &(var_ord_idx, let_node, var_index) in self.uninit_loop_lets {
                if let_node == node.root && var_index >= 0 && after & (1u128 << var_index) != 0 {
                    self.live_uninit_mask |= 1u128 << var_ord_idx;
                }
            }
        }
    }
}

/// None when the function needs its graph.
#[allow(clippy::too_many_arguments)]
fn run_structured_coloring(
    ast: &Ast,
    fn_node: NodeId,
    gen_kill: NodeGenKill<'_>,
    num_vars: usize,
    base_eligible: u128,
    parameters: u128,
    var_indices: &[i32],
    uninit_loop_lets: &[(usize, NodeId, i32)],
    var_lookup: VarBitLookup<'_>,
    name_bits: u64,
) -> Option<Option<CompactColoringOutput>> {
    let eligible = base_eligible & !gen_kill.ordered_escaped_mask();
    if eligible.count_ones() < 2 {
        return Some(None);
    }
    let mut neighbors = [0u128; MAX_VARIABLES_TO_ANALYZE as usize];
    let mut reader = ConflictReader {
        gen_kill,
        neighbors: &mut neighbors[..num_vars],
        uninit_loop_lets,
        live_uninit_mask: 0,
        var_lookup,
        name_bits,
    };
    visit_live_variables(ast, fn_node, &mut reader)?;
    let live_uninit_mask = reader.live_uninit_mask;
    Some(
        color_conflicts(
            &mut neighbors[..num_vars],
            eligible,
            parameters,
            var_indices,
        )
        .map(|out| CompactColoringOutput {
            live_uninit_mask,
            ..out
        }),
    )
}

impl PreparedCoalesceJob {
    fn run_borrowed(
        &self,
        ast: &Ast,
        can_continue_after_errors: bool,
    ) -> Option<CompactColoringOutput> {
        let cfg = ControlFlowAnalysis::compute_cfg_readonly(
            ast,
            can_continue_after_errors,
            self.fn_node,
            false,
            true,
        );
        let borrowed = self
            .prepared
            .run_borrowed(ast, cfg, self.es3_escape_2_params);
        run_coalesce_coloring(
            ast,
            &borrowed,
            self.prepared.ordered_vars().len(),
            self.base_eligible,
            self.parameters,
            &self.var_indices,
            &self.uninit_loop_lets,
            VarBitLookup::MaskMap(&self.variables_by_name),
            self.name_bits,
        )
    }

    fn materialize(self, out: CompactColoringOutput) -> FunctionColoring {
        let ordered = self.prepared.ordered_vars().to_vec();
        materialize_vars(&ordered, self.prepared.into_all_vars(), &out)
    }
}

/// `PreparedCoalesceJob::materialize` with the job's variables given.
fn materialize_vars(
    ordered: &[VarId],
    all_vars: IndexMap<JsString, VarId>,
    out: &CompactColoringOutput,
) -> FunctionColoring {
    {
        let mut colors = IndexMap::with_capacity_and_hasher(ordered.len(), Default::default());
        let mut live_uninit_loop_lets = IndexSet::default();
        for (index, &v) in ordered.iter().enumerate() {
            let color = out.color_by_var[index];
            if color != u8::MAX {
                colors.insert(v, usize::from(color));
            }
            if out.live_uninit_mask & (1u128 << index) != 0 {
                live_uninit_loop_lets.insert(v);
            }
        }
        let coloring = Coloring {
            colors,
            representatives: vec![None; usize::from(out.num_colors)],
        };
        FunctionColoring {
            all_vars,
            ordered_vars: Vec::new(),
            live_uninit_loop_lets,
            coloring,
        }
    }
}

pub struct CoalesceVariableNames {
    scope_creator: SharedScopeCreator,
    // An eligible function with no possible merges still hides its enclosing coloring.
    colorings: Vec<Option<FunctionColoring>>,
    use_pseudo_names: bool,
    ast_factory: AstFactory,
    /// A stack of shouldOptimizeScope results.
    should_optimize_scope_stack: VecDeque<bool>,
    // Rust-only: the cfg-root stack of the NodeTraversal.AbstractCfgCallback superclass.
    cfgs: VecDeque<NodeId>,
    /// Rust-only (performance divergence): precomputed merging colorings for fallback functions
    /// when `!use_pseudo_names && export_tests_are_pure()`. Functions not in `too_many_vars` and
    /// absent from `precomputed` had `NoMerge` or were already rewritten by `DirectColoring`.
    precomputed: Option<LookupMap<NodeId, FunctionColoring>>,
    /// Rust-only (performance divergence): with `precomputed`, functions skipped for
    /// `MAX_VARIABLES_TO_ANALYZE` (which do NOT push a coloring frame in `enter_scope_with_cfg`).
    too_many_vars: Option<LookupSet<NodeId>>,
    /// Rust-only (performance divergence): with `precomputed`, the nodes (by arena index, as
    /// bits) on the path from the root to a function with a coloring (see `process`).
    on_path_to_coloring: Option<Vec<u64>>,
    /// Rust-only: active function stack & per-function action logs for
    /// `CLOSURE_RS_COALESCE_DIRECT_APPLY=verify`.
    verify_fn_stack: Vec<NodeId>,
    verify_actions: Option<LookupMap<NodeId, Vec<CoalesceVerifyAction>>>,
}

impl CoalesceVariableNames {
    /// `use_pseudo_names`: For debug purposes, when merging variable foo and bar to foo, rename
    /// both variable to foo_bar.
    // port: CoalesceVariableNames#CoalesceVariableNames
    pub fn new(compiler: &mut AbstractCompiler, use_pseudo_names: bool) -> Self {
        // The code is normalized at this point in the compilation process. This allows us to use
        // the fact that all variables have been given unique names. We can hoist coalesced
        // variables to VARS because we know that shadowing can't occur.
        check_state!(compiler.get_life_cycle_stage().is_normalized());

        Self {
            colorings: Vec::new(),
            use_pseudo_names,
            ast_factory: compiler.create_ast_factory(),
            scope_creator: SharedScopeCreator(Rc::new(RefCell::new(MemoizedScopeCreator::new(
                Box::new(SyntacticScopeCreator::new()),
            )))),
            should_optimize_scope_stack: VecDeque::new(),
            cfgs: VecDeque::new(),
            precomputed: None,
            too_many_vars: None,
            on_path_to_coloring: None,
            verify_fn_stack: Vec::new(),
            verify_actions: None,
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

    /// Returns populated AllVarsDeclaredInFunction object iff shouldOptimizeScope is true.
    // port: CoalesceVariableNames#shouldOptimizeScope
    fn should_optimize_scope(
        t: &mut NodeTraversal<'_>,
        scope_creator: &mut dyn ScopeCreator,
    ) -> Option<AllVarsDeclaredInFunction> {
        // TODO(user): We CAN do this in the global scope, just need to be
        // careful when something is exported. Liveness uses bit-vector for live
        // sets so I don't see compilation time will be a problem for running this
        // pass in the global scope.

        if t.get_scope_root().unwrap().is_function(t) {
            let scope = t.get_scope();
            let all_vars_declared_in_function =
                NodeUtil::get_all_vars_declared_in_function(t.get_compiler(), scope_creator, scope);
            if MAX_VARIABLES_TO_ANALYZE
                > all_vars_declared_in_function
                    .get_all_variables_in_order()
                    .len() as i32
            {
                return Some(all_vars_declared_in_function);
            }
        }

        None
    }

    // port: CoalesceVariableNames#enterScopeWithCfg
    fn enter_scope_with_cfg(&mut self, t: &mut NodeTraversal<'_>) {
        if let Some(precomputed) = &mut self.precomputed {
            let scope_root = t.get_scope_root().unwrap();
            let is_too_many = self
                .too_many_vars
                .as_ref()
                .is_some_and(|set| set.contains(&scope_root));
            if scope_root.is_function(t) && !is_too_many {
                self.should_optimize_scope_stack.push_front(true);
                self.colorings.push(precomputed.remove(&scope_root));
                if self.verify_actions.is_some() {
                    self.verify_fn_stack.push(scope_root);
                }
            } else {
                self.should_optimize_scope_stack.push_front(false);
            }
            return;
        }
        let mut scope_creator = self.scope_creator.clone();
        let Some(all_vars_declared_in_function) =
            Self::should_optimize_scope(t, &mut scope_creator)
        else {
            self.should_optimize_scope_stack.push_front(false);
            return;
        };
        self.should_optimize_scope_stack.push_front(true);
        let variables = all_vars_declared_in_function.get_all_variables_in_order();
        let compiler = t.get_compiler();
        // Parameters always interfere with one another. Preserve the escape analysis's
        // export callbacks for coding conventions that can observe those calls.
        if (variables.len() < 2 || variables.iter().all(|v| v.is_param(compiler)))
            && compiler.get_coding_convention().export_tests_are_pure()
        {
            self.colorings.push(None);
            return;
        }

        let scope = t.get_scope();
        check_state!(
            scope.is_function_scope(t.get_compiler()),
            "%s",
            scope.to_string(t.get_compiler())
        );

        // live variables analysis is based off of the control flow graph
        let cfg = self.get_control_flow_graph(t.get_compiler());

        let compiler = t.get_compiler();
        let mut liveness = LiveVariablesAnalysis::new(
            compiler,
            cfg,
            scope,
            None,
            &mut scope_creator,
            all_vars_declared_in_function,
        );

        if FeatureSet::ES3.contains(compiler.get_options().get_output_feature_set()) {
            // If the function has exactly 2 params, mark them as escaped. This is a work-around
            // for a bug in IE 8 and below, where it throws an exception if you write to the
            // parameters of the callback in a sort(). See
            // http://blickly.github.io/closure-compiler-issues/#58 and
            // https://www.zachleat.com/web/array-sort/
            let enclosing_function = scope.get_root_node(compiler);
            if NodeUtil::get_function_parameters(compiler, enclosing_function)
                .has_two_children(compiler)
            {
                liveness.mark_all_parameters_escaped(compiler);
            }
        }

        liveness.analyze_indexed(compiler);
        let coloring = Self::compute_variable_names_interference_graph(compiler, &liveness);
        if !self.use_pseudo_names && coloring.representatives.len() == coloring.colors.len() {
            self.colorings.push(None);
            return;
        }
        let mut live_uninit_loop_lets = IndexSet::default();
        let cfg = liveness.get_cfg();
        for &v in liveness.get_all_variables_in_order() {
            if let Some(name_node) = v.get_name_node(compiler)
                && Self::is_uninitialized_let_name_in_loop_body(compiler, name_node)
            {
                let let_node = name_node.get_parent(compiler).unwrap();
                let cfg_node = check_not_null!(cfg.get_node(&Some(let_node)));
                let var_index = liveness.get_var_index(&v.get_name(compiler));
                if var_index >= 0 && liveness.flow_state(cfg_node).get_out().is_live(var_index) {
                    live_uninit_loop_lets.insert(v);
                }
            }
        }
        let ordered_vars = if self.use_pseudo_names {
            liveness.get_all_variables_in_order().to_vec()
        } else {
            Vec::new()
        };
        let all_vars = liveness.into_all_vars();
        self.colorings.push(Some(FunctionColoring {
            all_vars,
            ordered_vars,
            live_uninit_loop_lets,
            coloring,
        }));
    }

    // port: CoalesceVariableNames#exitScopeWithCfg
    fn exit_scope_with_cfg(&mut self, _t: &mut NodeTraversal<'_>) {
        if !self.should_optimize_scope_stack.pop_front().unwrap() {
            return;
        }
        self.colorings.pop().unwrap();
        if self.verify_actions.is_some() {
            self.verify_fn_stack.pop();
        }
    }

    /// Updates declarations of the given name node and the coalesced variable. Firstly, it
    /// converts the coalesced variable's declaration into a `var` if it is a `const` or a `let`.
    /// Secondly, it removes the declaration of the given name node if it is under a parent which
    /// is a name declaration or if the given name is a destructuring LHS name under a
    /// destructuring LHS declaration.
    ///
    /// For example, when coalescing the names `a` and `b` below, it changes:
    ///
    /// ```text
    ///   const a = 1;
    ///   const [{prop: b} = {prop: undefined}] = [{prop: 10}]; // declares `b`
    /// ```
    ///
    /// to
    ///
    /// ```text
    ///   var a = 1;
    ///   [{prop: a} = {prop: undefined}] = [{prop: 10}]; // coalescing renames `b` to `a` and this
    ///                                                   // method undeclares it by removing the
    ///                                                   // `const`
    /// ```
    // port: CoalesceVariableNames#updateDeclarationsPostCoalescing
    fn update_declarations_post_coalescing(
        &self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        coalesced_var: VarId,
        original_var: VarId,
        parent: NodeId,
    ) {
        check_state!(
            n.is_name(compiler),
            "trying to update the declaration of a non-name node"
        );
        if NodeUtil::is_name_declaration(compiler, Some(parent))
            || (NodeUtil::is_lhs_by_destructuring(compiler, n)
                && NodeUtil::get_enclosing_type(compiler, n, Token::DESTRUCTURING_LHS).is_some()
                // Consider this to be a destructuring LHS declaration only if we don't hit an
                // assignment like `[a,b] = [3,4]` first.
                && !self.is_name_inside_destructuring_assignment(compiler, n))
        {
            // convert the coalesced variable's declaration into a `var` if it is a `const` or a
            // `let`
            self.make_declaration_var(compiler, coalesced_var);
            // remove the declaration of the given name node as it has been coalesced with
            // coalescedVar
            self.remove_var_declaration(compiler, n, original_var);
        }
    }

    /// Is the given name node inside the LHS of a destructuring pattern assignment like
    /// `[a,b,c] = [1,2,3]`.
    ///
    /// Importantly, for this pass, it means that the name is not inside a declaration like
    /// `const [a,b,c] = [1,2,3]` and must not be undeclared.
    // port: CoalesceVariableNames#isNameInsideDestructuringAssignment
    fn is_name_inside_destructuring_assignment(
        &self,
        compiler: &AbstractCompiler,
        n: NodeId,
    ) -> bool {
        let enclosing_target = NodeUtil::get_root_target(compiler, n);
        if enclosing_target.is_destructuring_pattern(compiler)
            && enclosing_target
                .get_parent(compiler)
                .unwrap()
                .is_assign(compiler)
        {
            // This is a destructuring pattern assignment.
            return true;
        }
        false
    }

    /// In order to determine when it is appropriate to coalesce two variables, we use a live
    /// variables analysis to make sure they are not alive at the same time. We take every CFG
    /// node and determine which pairs of variables are alive at the same time. These pairs are
    /// set to true in a bit map. We take every pairing of variables and use the bit map to check
    /// if the two variables are alive at the same time. If two variables are alive at the same
    /// time, we create an edge between them in the interference graph. The interference graph is
    /// the input to a graph coloring algorithm that ensures any interfering variables are marked
    /// in different color groups, while variables that can safely be coalesced are assigned the
    /// same color group.
    ///
    /// The cfg and the escaped set (we don't want to coalesce any escaped variables) are those of
    /// `liveness`, which owns them in Rust.
    // port: CoalesceVariableNames#computeVariableNamesInterferenceGraph
    fn compute_variable_names_interference_graph(
        compiler: &mut AbstractCompiler,
        liveness: &LiveVariablesAnalysis,
    ) -> Coloring {
        let escaped = liveness.get_escaped_locals();
        let variables = liveness.get_all_variables_in_order();
        let mut eligible = 0u128;
        let mut parameters = 0u128;
        let mut name_bits = 0u64;
        let mut variables_by_name = LookupMap::<JsString, u128>::with_capacity(variables.len());
        let mut var_indices = Vec::with_capacity(variables.len());
        for (index, &v) in variables.iter().enumerate() {
            let bit = 1u128 << index;
            let name = v.get_name(compiler);
            name_bits |= 1u64 << (name.hash_bits_u32() & 63);
            var_indices.push(liveness.get_var_index(&name));
            // LiveRangeChecker matches by spelling, including declarations in different scopes.
            *variables_by_name.entry(name).or_default() |= bit;
            // Java Set<Var>.contains uses the inherited ScopedName equality.
            if escaped.iter().any(|e| e.equals(compiler, v)) {
                continue;
            }

            // NOTE(user): In theory, we CAN coalesce function names just like any variables. Our
            // Liveness analysis captures this just like it as described in the specification.
            // However, we saw some zipped and unzipped size increase after this. We are not
            // totally sure why that is but, for now, we will respect the dead functions and not
            // play around with it
            if v.get_parent_node(compiler).unwrap().is_function(compiler) {
                continue;
            }

            // NOTE: we skip class declarations for a combination of two reasons:
            // 1. they are block-scoped, so we would need to rewrite them as class expressions
            //      e.g. `class C {}` -> `var C = class {}` to avoid incorrect semantics
            //      (see testDontCoalesceClassDeclarationsWithDestructuringDeclaration).
            //    This is possible but increases pre-gzip code size and complexity.
            // 2. since function declaration coalescing seems to cause a size regression (as
            //    discussed above) we assume that coalescing class names may cause a similar size
            //    regression.
            if v.get_parent_node(compiler).unwrap().is_class(compiler) {
                continue;
            }

            // Skip lets and consts that have multiple variables declared in them, otherwise this
            // produces incorrect semantics. See test case "testCapture".
            // Skipping vars technically isn't needed for correct semantics, but works around a
            // Safari bug for var redeclarations
            // (https://github.com/google/closure-compiler/issues/3164)
            if Self::is_in_multiple_lvalue_decl(compiler, v) {
                continue;
            }

            eligible |= bit;
            if v.is_param(compiler) {
                parameters |= bit;
            }
        }
        Self::compute_coloring_readonly(
            &compiler.ast,
            liveness,
            &variables_by_name,
            name_bits,
            eligible,
            parameters,
            &var_indices,
        )
    }

    fn compute_coloring_readonly(
        ast: &Ast,
        liveness: &LiveVariablesAnalysis,
        variables_by_name: &LookupMap<JsString, u128>,
        name_bits: u64,
        eligible: u128,
        parameters: u128,
        var_indices: &[i32],
    ) -> Coloring {
        let cfg = liveness.get_cfg();
        let variables = liveness.get_all_variables_in_order();
        let mut neighbors = vec![0u128; variables.len()];
        // Go through every CFG node in the program and look at variables that are live.
        // Set the pair of live variables in interferenceBitSet so we can add an edge between them.
        for cfg_idx in 0..cfg.get_node_count() {
            let cfg_node = DiGraphNode(cfg_idx);
            if cfg.is_implicit_return(cfg_node) {
                continue;
            }

            let state = liveness.flow_state(cfg_node);

            // Check the live states and add edge when possible. An edge between two variables
            // means that they are alive at overlapping times, which means that their
            // variable names cannot be coalesced.
            let live_in = live_bits(state.get_in());
            let live_out = live_bits(state.get_out());
            mark_conflicts(&mut neighbors, live_in, live_in);
            mark_conflicts(&mut neighbors, live_out, live_out);

            let root = cfg_node.get_value(cfg).unwrap();
            let mut live_range_checker = LiveRangeChecker {
                vars: VarBitLookup::MaskMap(variables_by_name),
                name_bits,
                writes: 0,
                reads: 0,
            };
            live_range_checker.check(ast, root, root.get_parent(ast));
            live_range_checker.set_crossing_variables(&mut neighbors, live_out);
        }

        for (index, row) in neighbors.iter_mut().enumerate() {
            *row &= eligible;
            if parameters & (1u128 << index) != 0 {
                *row |= parameters;
            }
        }
        let mut index_by_var = LookupMap::<VarId, i32>::with_capacity(variables.len());
        for (&v, &idx) in variables.iter().zip(var_indices.iter()) {
            index_by_var.insert(v, idx);
        }
        Coloring::from_interference(variables, &neighbors, eligible, |v| {
            *index_by_var.get(&v).unwrap()
        })
    }

    /// Returns whether this variable's declaration also declares other names.
    ///
    /// For example, this would return true for `x` in `let [x, y, z] = []`;
    // port: CoalesceVariableNames#isInMultipleLvalueDecl
    fn is_in_multiple_lvalue_decl(compiler: &mut AbstractCompiler, v: VarId) -> bool {
        let declaration_type = v.declaration_type(compiler);
        match declaration_type {
            Some(Token::LET | Token::CONST | Token::VAR) => {
                let name_decl = NodeUtil::get_enclosing_node(
                    compiler,
                    v.get_node(compiler).unwrap(),
                    &|ast, n| NodeUtil::is_name_declaration(ast, Some(n)),
                )
                .unwrap();

                let mut count = 0; // for lambda access
                NodeUtil::visit_lhs_nodes_in_node(compiler, name_decl, &mut |_, _lhs| count += 1);
                count > 1
            }
            _ => false,
        }
    }

    /// Remove variable declaration if the variable has been coalesced with another variable that
    /// has already been declared.
    ///
    /// A precondition is that if the variable has already been declared, it must be the only
    /// lvalue in said declaration. For example, this method will not accept `var x = 1, y = 2`.
    /// In theory we could leave in the `var` declaration, but var shadowing of params triggers a
    /// Safari bug: https://bugs.webkit.org/show_bug.cgi?id=182414 Another
    ///
    /// `name`: name node of the variable being coalesced
    // port: CoalesceVariableNames#removeVarDeclaration
    fn remove_var_declaration(
        &self,
        compiler: &mut AbstractCompiler,
        name: NodeId,
        original_var: VarId,
    ) {
        let orig_live_uninit =
            self.is_uninitialized_let_name_in_loop_body_and_live(compiler, name, original_var);
        self.remove_var_declaration_inner(compiler, name, orig_live_uninit);
    }

    fn remove_var_declaration_inner(
        &self,
        compiler: &mut AbstractCompiler,
        name: NodeId,
        orig_live_uninit: bool,
    ) {
        let direct_parent = name.get_parent(compiler).unwrap();
        let var = if NodeUtil::is_name_declaration(compiler, Some(direct_parent)) {
            direct_parent
        } else {
            NodeUtil::get_enclosing_node(compiler, name, &|ast, n| {
                NodeUtil::is_name_declaration(ast, Some(n))
            })
            .unwrap()
        };
        let parent = var.get_parent(compiler).unwrap();

        if var
            .get_first_child(compiler)
            .unwrap()
            .is_destructuring_lhs(compiler)
        {
            // convert `const [x] = arr` to `[x] = arr`
            // a precondition for this method is that `x` is the only lvalue in the destructuring
            // pattern
            let destructuring_lhs = var.get_first_child(compiler).unwrap();
            let pattern = destructuring_lhs.remove_first_child(compiler).unwrap();
            if NodeUtil::is_enhanced_for(compiler, parent) {
                var.replace_with(compiler, pattern);
            } else {
                let rvalue = var
                    .get_first_first_child(compiler)
                    .unwrap()
                    .detach(compiler);
                let assign = self
                    .ast_factory
                    .create_assign(compiler, pattern, rvalue)
                    .srcref(compiler, var);
                let expr = NodeUtil::new_expr(compiler, assign);
                var.replace_with(compiler, expr);
            }
        } else if NodeUtil::is_enhanced_for(compiler, parent) {
            // convert `for (let x of ...` to `for (x of ...`
            let detached = name.detach(compiler);
            var.replace_with(compiler, detached);
        } else {
            // either `var x = 0;` or `var x;`
            check_state!(
                var.has_one_child(compiler) && var.get_first_child(compiler) == Some(name),
                "%s",
                var.to_string(compiler)
            );
            if name.has_children(compiler) {
                // convert `let x = 0;` to `x = 0;`
                let value = name.remove_first_child(compiler).unwrap();
                name.detach(compiler);
                let mut assign = self
                    .ast_factory
                    .create_assign(compiler, name, value)
                    .srcref(compiler, name);

                // We don't need to wrapped it with EXPR node if it is within a FOR.
                if !parent.is_vanilla_for(compiler) {
                    assign = NodeUtil::new_expr(compiler, assign);
                }
                var.replace_with(compiler, assign);
            } else if orig_live_uninit {
                name.detach(compiler);
                let undefined_value = self
                    .ast_factory
                    .create_undefined_value(compiler)
                    .srcref_tree(compiler, name);
                let mut assign = self
                    .ast_factory
                    .create_assign(compiler, name, undefined_value)
                    .srcref(compiler, name);
                if !parent.is_vanilla_for(compiler) {
                    assign = NodeUtil::new_expr(compiler, assign);
                }
                var.replace_with(compiler, assign);
            } else {
                // convert `let x;` to ``
                // and `for (let x;;) {}` to `for (;;) {}`
                // We can expect uninitialized declarations at this point and it's okay to remove
                // them and they've been coalesced with another declaration.
                NodeUtil::remove_child(compiler, parent, var);
            }
        }
    }

    /// Convert `const` or `let` declarations to `var` declarations.
    ///
    /// This method should be called on the first declared variable of a group that are being
    /// coalesced.
    ///
    /// Because the code has already been normalized by the time this pass runs, we can safely
    /// redeclare any let and const coalesced variables as vars
    // port: CoalesceVariableNames#makeDeclarationVar
    fn make_declaration_var(&self, compiler: &mut AbstractCompiler, coalesced_name: VarId) {
        if coalesced_name.is_const(compiler) || coalesced_name.is_let(compiler) {
            let name_node = check_not_null!(
                coalesced_name.get_name_node(compiler),
                "%s",
                coalesced_name.to_string(compiler)
            );
            if Self::is_uninitialized_let_name_in_loop_body(compiler, name_node) {
                // We need to make sure that within a loop:
                //
                // `let x;`
                // becomes
                // `var x = void 0;`
                //
                // If we don't we won't be correctly resetting the variable to undefined on each
                // loop iteration once we turn it into a var declaration.
                //
                // Note that all other cases will already have an initializer.
                // const x = 1; // constant requires an initializer
                // let {x, y} = obj; // destructuring requires an initializer
                // let [x, y] = iterable; // destructuring requires an initializer
                let undefined_value = self
                    .ast_factory
                    .create_undefined_value(compiler)
                    .srcref_tree(compiler, name_node);
                name_node.add_child_to_front(compiler, undefined_value);
            }
            // find the declaration node in a way that works normal and destructuring
            // declarations.
            let decl_node = NodeUtil::get_enclosing_node(
                compiler,
                name_node.get_parent(compiler).unwrap(),
                &|ast, n| NodeUtil::is_name_declaration(ast, Some(n)),
            )
            .unwrap();
            // normalization ensures that all variables in a function are uniquely named, so it's
            // OK to turn a `const` or `let` into a `var`.
            decl_node.set_token(compiler, Token::VAR);
        }
    }

    // port: CoalesceVariableNames#isUninitializedLetNameInLoopBody
    fn is_uninitialized_let_name_in_loop_body(compiler: &Ast, name_node: NodeId) -> bool {
        check_state!(
            name_node.is_name(compiler),
            "%s",
            name_node.to_string(compiler)
        );
        let let_node = name_node.get_parent(compiler).unwrap();
        if !let_node.is_let(compiler) {
            // We're looking for `let name;`
            // Note that in the case of destructuring an initializer always exists.
            // `let {name} = initializerRequiredHere;
            return false;
        }
        if name_node.has_one_child(compiler) {
            // `let name = child;` has an initializer
            return false;
        }

        let let_parent = let_node.get_parent(compiler).unwrap();
        if NodeUtil::is_loop_structure(compiler, let_parent) {
            // `for (let x; ...`
            // `for (let x in ...`
            // `for (let x of ...`
            // `for await (let x of ...`
            // In all these cases the variable gets initialized on each loop iteration
            return false;
        }
        // Inside a loop body, but not the loop control node itself
        NodeUtil::is_within_loop(compiler, let_parent)
    }

    // port: CoalesceVariableNames#isUninitializedLetNameInLoopBodyAndLive
    fn is_uninitialized_let_name_in_loop_body_and_live(
        &self,
        compiler: &AbstractCompiler,
        name_node: NodeId,
        original_var: VarId,
    ) -> bool {
        if !Self::is_uninitialized_let_name_in_loop_body(compiler, name_node) {
            return false;
        }
        self.colorings
            .last()
            .unwrap()
            .as_ref()
            .unwrap()
            .live_uninit_loop_lets
            .contains(&original_var)
    }

    /// Rust-only (performance divergence): what the parallel part of `process` finds for the
    /// function `fn_node`, found from the `Ast` alone (on a worker thread), or `None` when the
    /// function needs its scopes to tell (or may merge variables).
    ///
    /// For a function `FunctionVars::collect` handles, it builds the job `process` builds, with
    /// the variables `FunctionVars` lists instead of those of its scopes: the same names, scopes,
    /// declarations and escaped variables in the same order (`CLOSURE_RS_PARALLEL_ANALYSIS=verify`
    /// compares them), so `run_borrowed` finds the same. `process` analyses every function before
    /// it renames anything.
    fn screen(
        ast: &Ast,
        convention: &dyn crate::coding_convention::CodingConvention,
        is_es3: bool,
        can_continue_after_errors: bool,
        fn_node: NodeId,
        direct_mode: DirectApplyMode,
        parallel_verify: bool,
    ) -> Option<Screened> {
        let vars = match FunctionVars::collect_for_coalesce(ast, fn_node)? {
            CollectedVars::TooManyVars => return Some(Screened::TooManyVariables),
            CollectedVars::NoMerge => return Some(Screened::NoMerge),
            CollectedVars::Vars(vars) => vars,
        };
        let escaped = vars.escaped(convention);
        let unique_names = vars.has_unique_names();
        let mut base_eligible = 0u128;
        let mut parameters = 0u128;
        let mut name_bits = 0u64;
        let mut var_indices = [0i32; MAX_VARIABLES_TO_ANALYZE as usize];
        let mut uninit_loop_lets = Vec::new();
        let mut dup_variables_by_name: Option<LookupMap<JsString, u128>> =
            (!unique_names).then(|| LookupMap::with_capacity(vars.ordered.len()));
        for (index, v) in vars.ordered.iter().enumerate() {
            let bit = 1u128 << index;
            name_bits |= 1u64 << (v.name.hash_bits_u32() & 63);
            let var_index = if unique_names {
                index as i32
            } else {
                *vars.all.get(&v.name).unwrap() as i32
            };
            var_indices[index] = var_index;
            if let Some(map) = &mut dup_variables_by_name {
                *map.entry(v.name.clone()).or_default() |= bit;
            }
            if Self::is_uninitialized_let_name_in_loop_body(ast, v.name_node) {
                let let_node = v.name_node.get_parent(ast)?;
                uninit_loop_lets.push((index, let_node, var_index));
            }
            let parent = v.name_node.get_parent(ast)?;
            if parent.is_function(ast)
                || parent.is_class(ast)
                || Self::is_in_multiple_lvalue_decl_ast(ast, v)?
            {
                continue;
            }
            base_eligible |= bit;
            if v.is_param() {
                parameters |= bit;
            }
        }
        let mut quick_eligible = base_eligible;
        for &e in &escaped {
            quick_eligible &= !(1u128 << e);
        }
        if quick_eligible.count_ones() < 2 || (quick_eligible & !parameters) == 0 {
            return Some(Screened::NoMerge);
        }
        let es3_escape_2_params =
            is_es3 && NodeUtil::get_function_parameters(ast, fn_node).has_two_children(ast);
        let mut small_pool = [(0u32, 0u8); 16];
        let small_pool_len = if dup_variables_by_name.is_none() && vars.all.len() <= 16 {
            let mut ok = true;
            for (slot, (name, &idx)) in vars.all.iter().enumerate() {
                if let Some(pid) = name.interned_pool_id()
                    && idx <= u8::MAX as usize
                {
                    small_pool[slot] = (pid, idx as u8);
                } else {
                    ok = false;
                    break;
                }
            }
            if ok { Some(vars.all.len()) } else { None }
        } else {
            None
        };
        let var_lookup = match &dup_variables_by_name {
            Some(map) => VarBitLookup::MaskMap(map),
            None => match small_pool_len {
                Some(len) => VarBitLookup::SmallUnique(&small_pool[..len], &vars.all),
                None => VarBitLookup::UniqueVars(&vars.all),
            },
        };
        let structured = if *STRUCTURED_MODE == StructuredMode::Off {
            None
        } else {
            NodeGenKill::new(ast, fn_node, &vars, &escaped, es3_escape_2_params).and_then(
                |gen_kill| {
                    run_structured_coloring(
                        ast,
                        fn_node,
                        gen_kill,
                        vars.ordered.len(),
                        base_eligible,
                        parameters,
                        &var_indices[..vars.ordered.len()],
                        &uninit_loop_lets,
                        var_lookup,
                        name_bits,
                    )
                },
            )
        };
        let coloring = match structured {
            Some(coloring) if *STRUCTURED_MODE == StructuredMode::On => coloring,
            structured => {
                let cfg = ControlFlowAnalysis::compute_cfg_readonly(
                    ast,
                    can_continue_after_errors,
                    fn_node,
                    false,
                    true,
                );
                let borrowed = PreparedLiveness::run_for_function_vars(
                    ast,
                    fn_node,
                    &vars,
                    &escaped,
                    cfg,
                    es3_escape_2_params,
                )?;
                let coloring = run_coalesce_coloring(
                    ast,
                    &borrowed,
                    vars.ordered.len(),
                    base_eligible,
                    parameters,
                    &var_indices[..vars.ordered.len()],
                    &uninit_loop_lets,
                    var_lookup,
                    name_bits,
                );
                if let Some(structured) = structured
                    && structured != coloring
                {
                    // Not a panic, which would only leave the function to the serial path.
                    eprintln!(
                        "CLOSURE_RS_COALESCE_STRUCTURED=verify: another coloring for {}",
                        fn_node.to_string(ast)
                    );
                    std::process::abort();
                }
                coloring
            }
        };
        match coloring {
            None => Some(Screened::NoMerge),
            Some(out) => {
                if vars.has_unique_names() {
                    let is_leaf = !vars.has_nested_function();
                    match direct_mode {
                        DirectApplyMode::On if !parallel_verify => {
                            let apply = DirectColoring::from_screen(vars, &out)
                                .try_into_plan(ast, fn_node, is_leaf);
                            return Some(Screened::DirectMerge(Box::new(apply)));
                        }
                        DirectApplyMode::Verify => {
                            let names: Vec<JsString> =
                                vars.ordered.iter().map(|var| var.name.clone()).collect();
                            let apply = DirectColoring::from_screen(vars, &out)
                                .try_into_plan(ast, fn_node, is_leaf);
                            return Some(Screened::VerifyDirectMerge(Box::new((
                                apply, names, out,
                            ))));
                        }
                        DirectApplyMode::On | DirectApplyMode::Off => {}
                    }
                }
                Some(Screened::Merge(Box::new((
                    vars.ordered.into_iter().map(|var| var.name).collect(),
                    out,
                ))))
            }
        }
    }

    /// Rust-only (performance divergence): applies a precomputed `DirectPlan` without
    /// traversing the function's AST on the main thread. All edits belong strictly to `fn_node`
    /// (never inside a nested function), so `report_change_to_change_scope(fn_node)` is reported
    /// once per non-empty plan instead of walking parent chains on every renamed `NAME`.
    fn apply_direct_plan(
        &self,
        compiler: &mut AbstractCompiler,
        fn_node: NodeId,
        plan: &DirectPlan,
    ) {
        if plan.edits.is_empty() {
            return;
        }
        for edit in &plan.edits {
            let coalesced_name = plan.var_names[usize::from(edit.new_name_idx)].clone();
            edit.node.set_string(compiler, coalesced_name);
            if let Some(decl) = edit.decl_update {
                if let Some(name_node) = decl.make_decl_var_node {
                    if Self::is_uninitialized_let_name_in_loop_body(compiler, name_node) {
                        let undefined_value = self
                            .ast_factory
                            .create_undefined_value(compiler)
                            .srcref_tree(compiler, name_node);
                        name_node.add_child_to_front(compiler, undefined_value);
                    }
                    let decl_node = NodeUtil::get_enclosing_node(
                        compiler,
                        name_node.get_parent(compiler).unwrap(),
                        &|ast, n| NodeUtil::is_name_declaration(ast, Some(n)),
                    )
                    .unwrap();
                    decl_node.set_token(compiler, Token::VAR);
                }
                self.remove_var_declaration_inner(compiler, edit.node, decl.orig_live_uninit);
            }
        }
        compiler.report_change_to_change_scope(fn_node);
    }

    /// Rust-only (performance divergence): applies a scope-free `DirectColoring` rewrite to
    /// `fn_node` in exact `NodeTraversal` post-order.
    fn apply_direct_coloring(
        &self,
        compiler: &mut AbstractCompiler,
        fn_node: NodeId,
        coloring: &mut DirectColoring,
        too_many_vars: &LookupSet<NodeId>,
    ) {
        let fn_name = fn_node.get_first_child(compiler).unwrap();
        let params = fn_name.get_next(compiler).unwrap();
        let body = params.get_next(compiler).unwrap();
        self.rewrite_direct_subtree(compiler, params, fn_node, coloring, too_many_vars);
        self.rewrite_direct_subtree(compiler, body, fn_node, coloring, too_many_vars);
    }

    fn rewrite_direct_subtree(
        &self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        parent: NodeId,
        coloring: &mut DirectColoring,
        too_many_vars: &LookupSet<NodeId>,
    ) {
        if n.is_function(compiler) {
            if too_many_vars.contains(&n) {
                let fn_name = n.get_first_child(compiler).unwrap();
                let params = fn_name.get_next(compiler).unwrap();
                let body = params.get_next(compiler).unwrap();
                self.rewrite_direct_subtree(compiler, params, n, coloring, too_many_vars);
                self.rewrite_direct_subtree(compiler, body, n, coloring, too_many_vars);
            }
            return;
        }
        let mut child = n.get_first_child(compiler);
        while let Some(c) = child {
            let next = c.get_next(compiler);
            self.rewrite_direct_subtree(compiler, c, n, coloring, too_many_vars);
            child = next;
        }
        if !n.is_name(compiler) || parent.is_function(compiler) {
            return;
        }
        let name_ref = n.get_string_ref(compiler);
        if coloring.name_bits & DirectColoring::name_bit(name_ref) == 0 {
            return;
        }
        let Some((var_idx, color)) = coloring.vars_by_name.get(name_ref) else {
            return;
        };
        let rep_slot = &mut coloring.representatives[usize::from(color)];
        if *rep_slot == u8::MAX {
            *rep_slot = var_idx;
            return;
        }
        let coalesced_idx = *rep_slot;
        if var_idx == coalesced_idx {
            return;
        }
        let coalesced_name = coloring.var_names[usize::from(coalesced_idx)].clone();
        n.set_string(compiler, coalesced_name);
        compiler.report_change_to_enclosing_scope(n);
        self.update_declarations_post_coalescing_direct(
            compiler,
            n,
            coalesced_idx,
            var_idx,
            parent,
            coloring,
        );
    }

    fn update_declarations_post_coalescing_direct(
        &self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        coalesced_idx: u8,
        original_idx: u8,
        parent: NodeId,
        coloring: &mut DirectColoring,
    ) {
        check_state!(
            n.is_name(compiler),
            "trying to update the declaration of a non-name node"
        );
        if NodeUtil::is_name_declaration(compiler, Some(parent))
            || (NodeUtil::is_lhs_by_destructuring(compiler, n)
                && NodeUtil::get_enclosing_type(compiler, n, Token::DESTRUCTURING_LHS).is_some()
                && !self.is_name_inside_destructuring_assignment(compiler, n))
        {
            let bit = 1u128 << coalesced_idx;
            if coloring.is_let_or_const & bit != 0 {
                let name_node = coloring.decl_nodes[usize::from(coalesced_idx)];
                if Self::is_uninitialized_let_name_in_loop_body(compiler, name_node) {
                    let undefined_value = self
                        .ast_factory
                        .create_undefined_value(compiler)
                        .srcref_tree(compiler, name_node);
                    name_node.add_child_to_front(compiler, undefined_value);
                }
                let decl_node = NodeUtil::get_enclosing_node(
                    compiler,
                    name_node.get_parent(compiler).unwrap(),
                    &|ast, n| NodeUtil::is_name_declaration(ast, Some(n)),
                )
                .unwrap();
                decl_node.set_token(compiler, Token::VAR);
                coloring.is_let_or_const &= !bit;
            }
            let orig_live_uninit = Self::is_uninitialized_let_name_in_loop_body(compiler, n)
                && (coloring.live_uninit_mask & (1u128 << original_idx)) != 0;
            self.remove_var_declaration_inner(compiler, n, orig_live_uninit);
        }
    }

    /// Rust-only: read-only dry-run of `DirectApply` used by
    /// `CLOSURE_RS_COALESCE_DIRECT_APPLY=verify` to compare against scope-based `NodeTraversal`.
    fn dry_run_direct_apply(
        ast: &Ast,
        fn_node: NodeId,
        apply: &mut DirectApply,
        too_many_vars: &LookupSet<NodeId>,
        out: &mut Vec<CoalesceVerifyAction>,
    ) {
        match apply {
            DirectApply::Plan(plan) => {
                for edit in &plan.edits {
                    out.push(CoalesceVerifyAction {
                        node: edit.node,
                        new_name: plan.var_names[usize::from(edit.new_name_idx)].clone(),
                        update_decl: edit.decl_update.is_some(),
                        make_decl_var_node: edit.decl_update.and_then(|d| d.make_decl_var_node),
                        orig_live_uninit: edit.decl_update.is_some_and(|d| d.orig_live_uninit),
                    });
                }
            }
            DirectApply::Coloring(coloring) => {
                Self::dry_run_direct_coloring(ast, fn_node, coloring, too_many_vars, out);
            }
        }
    }

    fn dry_run_direct_coloring(
        ast: &Ast,
        fn_node: NodeId,
        coloring: &mut DirectColoring,
        too_many_vars: &LookupSet<NodeId>,
        out: &mut Vec<CoalesceVerifyAction>,
    ) {
        fn is_in_destructuring_assign(ast: &Ast, n: NodeId) -> bool {
            let enclosing_target = NodeUtil::get_root_target(ast, n);
            enclosing_target.is_destructuring_pattern(ast)
                && enclosing_target.get_parent(ast).unwrap().is_assign(ast)
        }
        fn walk(
            ast: &Ast,
            n: NodeId,
            parent: NodeId,
            coloring: &mut DirectColoring,
            too_many_vars: &LookupSet<NodeId>,
            out: &mut Vec<CoalesceVerifyAction>,
        ) {
            if n.is_function(ast) {
                if too_many_vars.contains(&n) {
                    let fn_name = n.get_first_child(ast).unwrap();
                    let params = fn_name.get_next(ast).unwrap();
                    let body = params.get_next(ast).unwrap();
                    walk(ast, params, n, coloring, too_many_vars, out);
                    walk(ast, body, n, coloring, too_many_vars, out);
                }
                return;
            }
            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                let next = c.get_next(ast);
                walk(ast, c, n, coloring, too_many_vars, out);
                child = next;
            }
            if !n.is_name(ast) || parent.is_function(ast) {
                return;
            }
            let Some((var_idx, color)) = coloring.vars_by_name.get(n.get_string_ref(ast)) else {
                return;
            };
            let rep_slot = &mut coloring.representatives[usize::from(color)];
            if *rep_slot == u8::MAX {
                *rep_slot = var_idx;
                return;
            }
            let coalesced_idx = *rep_slot;
            if var_idx == coalesced_idx {
                return;
            }
            let new_name = coloring.var_names[usize::from(coalesced_idx)].clone();
            let update_decl = NodeUtil::is_name_declaration(ast, Some(parent))
                || (NodeUtil::is_lhs_by_destructuring(ast, n)
                    && NodeUtil::get_enclosing_type(ast, n, Token::DESTRUCTURING_LHS).is_some()
                    && !is_in_destructuring_assign(ast, n));
            let bit = 1u128 << coalesced_idx;
            let make_decl_var_node = if update_decl && (coloring.is_let_or_const & bit != 0) {
                coloring.is_let_or_const &= !bit;
                Some(coloring.decl_nodes[usize::from(coalesced_idx)])
            } else {
                None
            };
            let orig_live_uninit = update_decl
                && CoalesceVariableNames::is_uninitialized_let_name_in_loop_body(ast, n)
                && (coloring.live_uninit_mask & (1u128 << var_idx)) != 0;
            out.push(CoalesceVerifyAction {
                node: n,
                new_name,
                update_decl,
                make_decl_var_node,
                orig_live_uninit,
            });
        }
        let fn_name = fn_node.get_first_child(ast).unwrap();
        let params = fn_name.get_next(ast).unwrap();
        let body = params.get_next(ast).unwrap();
        walk(ast, params, fn_node, coloring, too_many_vars, out);
        walk(ast, body, fn_node, coloring, too_many_vars, out);
    }

    /// Rust-only (performance divergence): for `CLOSURE_RS_PARALLEL_ANALYSIS=verify`, panics
    /// unless the job's output `out` for a function is what `screen` found for it.
    fn check_screen(
        compiler: &AbstractCompiler,
        fn_node: NodeId,
        screen: Option<&Screened>,
        out: Option<&CompactColoringOutput>,
    ) {
        let agrees = match (screen, out) {
            (None, _) | (Some(Screened::NoMerge), None) => true,
            (Some(Screened::Merge(merge)), Some(out)) => {
                let mine = &merge.1;
                mine.num_colors == out.num_colors
                    && mine.live_uninit_mask == out.live_uninit_mask
                    && mine.color_by_var == out.color_by_var
            }
            (Some(Screened::VerifyDirectMerge(merge)), Some(out)) => {
                let mine = &merge.2;
                mine.num_colors == out.num_colors
                    && mine.live_uninit_mask == out.live_uninit_mask
                    && mine.color_by_var == out.color_by_var
            }
            _ => false,
        };
        check_state!(
            agrees,
            "CLOSURE_RS_PARALLEL_ANALYSIS=verify: CoalesceVariableNames screen differs for %s",
            fn_node.to_string(compiler)
        );
    }

    /// Rust-only (performance divergence): `is_in_multiple_lvalue_decl` for a variable of
    /// `FunctionVars`.
    fn is_in_multiple_lvalue_decl_ast(ast: &Ast, v: &FunctionVar) -> Option<bool> {
        match v.declaration_type {
            Token::LET | Token::CONST | Token::VAR => {
                let name_decl = NodeUtil::get_enclosing_node(ast, v.name_node, &|ast, n| {
                    NodeUtil::is_name_declaration(ast, Some(n))
                })?;
                let mut count = 0;
                NodeUtil::visit_lhs_nodes_in_node_readonly(ast, name_decl, &mut |_| count += 1);
                Some(count > 1)
            }
            _ => Some(false),
        }
    }

    fn collect_functions(ast: &Ast, n: NodeId, out: &mut Vec<NodeId>) {
        if !n.subtree_tokens(ast).may_have_function_or_class() {
            return;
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
            | Token::DEBUGGER => return,
            Token::NAME => {
                if let Some(mut c) = n.get_first_child(ast) {
                    loop {
                        Self::collect_functions(ast, c, out);
                        let Some(next) = c.get_next(ast) else {
                            break;
                        };
                        c = next;
                    }
                }
                return;
            }
            Token::GETPROP | Token::OPTCHAIN_GETPROP => {
                if let Some(c) = n.get_first_child(ast) {
                    Self::collect_functions(ast, c, out);
                }
                return;
            }
            Token::FUNCTION => {
                out.push(n);
            }
            _ => {}
        }
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            let next = c.get_next(ast);
            Self::collect_functions(ast, c, out);
            child = next;
        }
    }

    fn push_fn_split_units(ast: &Ast, stmt: NodeId, depth: u8, out: &mut Vec<CoalesceWalkUnit>) {
        if depth < IIFE_SPLIT_MAX_DEPTH
            && (stmt.get_length(ast).max(0) as usize) >= IIFE_SPLIT_MIN_CHARS
            && let Some((call, assign_lhs)) = unwrap_iife_call(ast, stmt)
            && let Some(callee) = call.get_first_child(ast)
        {
            let callee_fn = callee_iife_function(ast, callee)
                .and_then(|f| splittable_iife_body(ast, f).map(|body| (f, body)));
            let mut any_splittable_arg = false;
            if callee_fn.is_none() {
                let mut arg = callee.get_next(ast);
                while let Some(a) = arg {
                    if a.is_function(ast) && splittable_iife_body(ast, a).is_some() {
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
                    out.push(CoalesceWalkUnit::Subtree(lhs));
                }
                if let Some((f, body)) = callee_fn {
                    out.push(CoalesceWalkUnit::FunctionOnly(f));
                    if let Some(params) = f.get_second_child(ast)
                        && params.has_children(ast)
                    {
                        out.push(CoalesceWalkUnit::Subtree(params));
                    }
                    let mut s = body.get_first_child(ast);
                    while let Some(cur) = s {
                        Self::push_fn_split_units(ast, cur, depth + 1, out);
                        s = cur.get_next(ast);
                    }
                } else {
                    out.push(CoalesceWalkUnit::Subtree(callee));
                }
                let mut arg = callee.get_next(ast);
                while let Some(a) = arg {
                    if a.is_function(ast)
                        && let Some(body) = splittable_iife_body(ast, a)
                    {
                        out.push(CoalesceWalkUnit::FunctionOnly(a));
                        if let Some(params) = a.get_second_child(ast)
                            && params.has_children(ast)
                        {
                            out.push(CoalesceWalkUnit::Subtree(params));
                        }
                        let mut s = body.get_first_child(ast);
                        while let Some(cur) = s {
                            Self::push_fn_split_units(ast, cur, depth + 1, out);
                            s = cur.get_next(ast);
                        }
                    } else {
                        out.push(CoalesceWalkUnit::Subtree(a));
                    }
                    arg = a.get_next(ast);
                }
                return;
            }
        }
        out.push(CoalesceWalkUnit::Subtree(stmt));
    }

    fn collect_functions_parallel(ast: &Ast, root: NodeId) -> Vec<NodeId> {
        let root_chars = crate::parallel_parse::root_source_chars(ast, root);
        if *crate::parallel_parse::PARALLEL_ANALYSIS != ParallelAnalysisMode::Off
            && crate::parallel_parse::parallel_thread_count_for_long_pass(usize::MAX, 2, root_chars)
                > 1
        {
            let mut units = Vec::new();
            for stmt in crate::parallel_parse::statement_units(ast, root) {
                Self::push_fn_split_units(ast, stmt, 0, &mut units);
            }
            let threads = crate::parallel_parse::parallel_thread_count_for_long_pass(
                units.len(),
                2,
                root_chars,
            );
            if threads > 1 {
                let runs: Vec<&[CoalesceWalkUnit]> = units
                    .chunks(units.len().div_ceil((threads * 4).max(1)).max(1))
                    .collect();
                let mut outputs: Vec<Option<Vec<NodeId>>> = (0..runs.len()).map(|_| None).collect();
                let batches = crate::parallel_parse::run_scoped_indexed(
                    "closure-coalesce",
                    threads,
                    &runs,
                    |_, run| {
                        Some(crate::parallel_parse::catch_unwind_quietly(|| {
                            let mut out = Vec::new();
                            for &unit in *run {
                                match unit {
                                    CoalesceWalkUnit::Subtree(node) => {
                                        Self::collect_functions(ast, node, &mut out);
                                    }
                                    CoalesceWalkUnit::FunctionOnly(fn_node) => {
                                        out.push(fn_node);
                                    }
                                }
                            }
                            out
                        }))
                    },
                );
                let mut ok = true;
                for (idx, out) in batches.into_iter().flatten() {
                    if let Some(v) = out {
                        outputs[idx] = Some(v);
                    } else {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    let mut all = Vec::new();
                    for out in outputs {
                        all.extend(out.unwrap());
                    }
                    return all;
                }
            }
        }
        let mut functions = Vec::new();
        Self::collect_functions(ast, root, &mut functions);
        functions
    }
}

#[derive(Clone, Copy)]
enum CoalesceWalkUnit {
    Subtree(NodeId),
    FunctionOnly(NodeId),
}

impl CompilerPass for CoalesceVariableNames {
    // port: CoalesceVariableNames#process
    fn process(&mut self, compiler: &mut AbstractCompiler, _externs: NodeId, root: NodeId) {
        // checkNotNull(externs) and checkNotNull(root): a NodeId is never null.
        let mut scope_creator = self.scope_creator.clone();
        // Rust-only (performance divergence): precompute CFG, liveness, interference graphs, and
        // greedy colorings in parallel across functions (dropping CFGs and liveness immediately on
        // workers), then apply scope-free `DirectPlan` / `DirectColoring` rewrites directly for
        // normalized functions and fall back to `NodeTraversal` only for unusual functions.
        if !self.use_pseudo_names && compiler.get_coding_convention().export_tests_are_pure() {
            let functions = Self::collect_functions_parallel(&compiler.ast, root);
            let mode = *crate::parallel_parse::PARALLEL_ANALYSIS;
            let direct_mode = if compiler.get_change_tracker_ref().change_times_are_shown() {
                DirectApplyMode::Off
            } else {
                *DIRECT_APPLY_MODE
            };
            let root_chars = crate::parallel_parse::root_source_chars(&compiler.ast, root);
            let screen_threads = crate::parallel_parse::parallel_thread_count_for_chars(
                functions.len(),
                128,
                root_chars,
                250_000,
                8,
            );
            // Rust-only (performance divergence): without worker threads this path runs too, on
            // this thread, when the screen is on: the functions the screen settles need no scopes.
            if screen_threads > 1 || mode != ParallelAnalysisMode::Off {
                let is_es3 =
                    FeatureSet::ES3.contains(compiler.get_options().get_output_feature_set());
                let can_continue_after_errors = compiler.get_options().can_continue_after_errors();
                let mut scope_memo = IndexMap::default();
                let mut precomputed: LookupMap<NodeId, FunctionColoring> = LookupMap::default();
                let mut precomputed_fns: Vec<NodeId> = Vec::new();
                let mut too_many_vars: LookupSet<NodeId> = LookupSet::default();
                let mut direct_merges: Vec<(NodeId, Box<DirectApply>)> = Vec::new();
                let mut verify_direct_merges: Vec<(NodeId, DirectApply)> = Vec::new();
                // Rust-only (performance divergence): the functions `screen` settles need no
                // scopes and no job (with `verify`, they get both, and the job must agree).
                let verify = mode == ParallelAnalysisMode::Verify;
                let mut screened: Vec<Option<Screened>> = if mode == ParallelAnalysisMode::Off {
                    Vec::new()
                } else {
                    let mut slots: Vec<Option<Screened>> =
                        (0..functions.len()).map(|_| None).collect();
                    let ast = &compiler.ast;
                    let convention = compiler.get_coding_convention();
                    if screen_threads < 2 {
                        for (idx, &fn_node) in functions.iter().enumerate() {
                            slots[idx] = crate::parallel_parse::catch_unwind_quietly(|| {
                                Self::screen(
                                    ast,
                                    convention,
                                    is_es3,
                                    can_continue_after_errors,
                                    fn_node,
                                    direct_mode,
                                    verify,
                                )
                            })
                            .flatten();
                        }
                    } else {
                        // LPT order + char-budgeted batches: giant functions start at t=0 on
                        // separate threads while tiny functions batch by 64 to avoid atomic
                        // work-stealing contention across 50K+ functions.
                        let order = lpt_indices(functions.len(), |i| {
                            functions[i].get_length(ast).max(0) as usize
                        });
                        let mut batches_idx: Vec<(usize, usize)> = Vec::new();
                        let mut start = 0usize;
                        let mut acc_chars = 0usize;
                        for pos in 0..order.len() {
                            let c = functions[order[pos]].get_length(ast).max(0) as usize;
                            if pos > start && (pos - start >= 64 || acc_chars + c > 64_000) {
                                batches_idx.push((start, pos));
                                start = pos;
                                acc_chars = 0;
                            }
                            acc_chars += c;
                        }
                        if start < order.len() {
                            batches_idx.push((start, order.len()));
                        }
                        for worker_out in crate::parallel_parse::run_scoped_indexed(
                            "closure-coalesce",
                            screen_threads,
                            &batches_idx,
                            |_, &(s, e)| {
                                let mut out = Vec::with_capacity(e - s);
                                for &fn_idx in &order[s..e] {
                                    let fn_node = functions[fn_idx];
                                    if let Some(res) =
                                        crate::parallel_parse::catch_unwind_quietly(|| {
                                            Self::screen(
                                                ast,
                                                convention,
                                                is_es3,
                                                can_continue_after_errors,
                                                fn_node,
                                                direct_mode,
                                                verify,
                                            )
                                        })
                                        .flatten()
                                    {
                                        out.push((fn_idx, res));
                                    }
                                }
                                Some(out)
                            },
                        ) {
                            for (_, chunk_out) in worker_out {
                                for (fn_idx, s) in chunk_out {
                                    slots[fn_idx] = Some(s);
                                }
                            }
                        }
                    }
                    slots
                };
                const CHUNK_SIZE: usize = 4096;
                for (chunk_idx, chunk) in functions.chunks(CHUNK_SIZE).enumerate() {
                    let base = chunk_idx * CHUNK_SIZE;
                    let mut jobs = Vec::new();
                    for (offset, &fn_node) in chunk.iter().enumerate() {
                        let fn_idx = base + offset;
                        let screen_opt = screened.get_mut(fn_idx);
                        if !verify {
                            match screen_opt.and_then(Option::take) {
                                Some(Screened::TooManyVariables) => {
                                    too_many_vars.insert(fn_node);
                                    continue;
                                }
                                Some(Screened::NoMerge) => continue,
                                Some(Screened::DirectMerge(direct)) => {
                                    direct_merges.push((fn_node, direct));
                                    continue;
                                }
                                Some(Screened::VerifyDirectMerge(boxed)) => {
                                    let (direct, names, out) = *boxed;
                                    verify_direct_merges.push((fn_node, direct));
                                    let scope = ensure_ancestor_scope(
                                        compiler,
                                        &mut scope_creator,
                                        &mut scope_memo,
                                        root,
                                        fn_node,
                                    );
                                    let all_vars = NodeUtil::get_all_vars_declared_in_function(
                                        compiler,
                                        &mut scope_creator,
                                        scope,
                                    );
                                    assert!(
                                        all_vars.get_all_variables_in_order().len() == names.len()
                                            && all_vars
                                                .get_all_variables_in_order()
                                                .iter()
                                                .zip(&names)
                                                .all(|(var, name)| var.get_name(compiler) == *name),
                                        "CLOSURE_RS_COALESCE_DIRECT_APPLY=verify: FunctionVars mismatch for {}",
                                        fn_node.to_string(&compiler.ast)
                                    );
                                    let (all_vars_in_fn, ordered) = all_vars.into_parts();
                                    precomputed.insert(
                                        fn_node,
                                        materialize_vars(&ordered, all_vars_in_fn, &out),
                                    );
                                    precomputed_fns.push(fn_node);
                                    continue;
                                }
                                Some(Screened::Merge(merge)) => {
                                    let scope = ensure_ancestor_scope(
                                        compiler,
                                        &mut scope_creator,
                                        &mut scope_memo,
                                        root,
                                        fn_node,
                                    );
                                    let all_vars = NodeUtil::get_all_vars_declared_in_function(
                                        compiler,
                                        &mut scope_creator,
                                        scope,
                                    );
                                    if all_vars.get_all_variables_in_order().len() == merge.0.len()
                                        && all_vars
                                            .get_all_variables_in_order()
                                            .iter()
                                            .zip(&merge.0)
                                            .all(|(var, name)| var.get_name(compiler) == *name)
                                    {
                                        let (all_vars_in_fn, ordered) = all_vars.into_parts();
                                        precomputed.insert(
                                            fn_node,
                                            materialize_vars(&ordered, all_vars_in_fn, &merge.1),
                                        );
                                        precomputed_fns.push(fn_node);
                                        continue;
                                    }
                                }
                                None => {}
                            }
                        }
                        let screen = screened.get(fn_idx).and_then(Option::as_ref);
                        if verify && let Some(Screened::VerifyDirectMerge(boxed)) = screen {
                            let names = &boxed.1;
                            let out = &boxed.2;
                            // Reconstruct DirectApply cleanly for dry-run verify.
                            if let Some(fv) = FunctionVars::collect(&compiler.ast, fn_node) {
                                let _ = names;
                                let is_leaf = !fv.has_nested_function();
                                let apply = DirectColoring::from_screen(fv, out).try_into_plan(
                                    &compiler.ast,
                                    fn_node,
                                    is_leaf,
                                );
                                verify_direct_merges.push((fn_node, apply));
                            }
                        }
                        let scope = ensure_ancestor_scope(
                            compiler,
                            &mut scope_creator,
                            &mut scope_memo,
                            root,
                            fn_node,
                        );
                        let all_vars = NodeUtil::get_all_vars_declared_in_function(
                            compiler,
                            &mut scope_creator,
                            scope,
                        );
                        let vars = all_vars.get_all_variables_in_order();
                        let early_settled = MAX_VARIABLES_TO_ANALYZE <= vars.len() as i32
                            || vars.len() < 2
                            || vars.iter().all(|v| v.is_param(compiler));
                        if screen.is_some()
                            && (!early_settled
                                || !matches!(
                                    screen,
                                    Some(Screened::TooManyVariables | Screened::NoMerge)
                                ))
                        {
                            let mut escaped = IndexSet::default();
                            crate::data_flow_analysis::compute_escaped(
                                compiler,
                                scope,
                                &mut escaped,
                                &mut scope_creator,
                                all_vars.get_all_variables(),
                            );
                            FunctionVars::collect(&compiler.ast, fn_node)
                                .unwrap()
                                .verify(compiler, &all_vars, None, &escaped);
                        }
                        if MAX_VARIABLES_TO_ANALYZE <= vars.len() as i32 {
                            check_state!(
                                screen.is_none_or(|s| matches!(s, Screened::TooManyVariables)),
                                "CLOSURE_RS_PARALLEL_ANALYSIS=verify: CoalesceVariableNames screen"
                            );
                            too_many_vars.insert(fn_node);
                            continue;
                        }
                        check_state!(
                            !matches!(screen, Some(Screened::TooManyVariables)),
                            "CLOSURE_RS_PARALLEL_ANALYSIS=verify: CoalesceVariableNames screen"
                        );
                        if vars.len() < 2 || vars.iter().all(|v| v.is_param(compiler)) {
                            continue;
                        }
                        let prepared = PreparedLiveness::new(
                            compiler,
                            scope,
                            None,
                            &mut scope_creator,
                            all_vars,
                        );
                        let ordered = prepared.ordered_vars();
                        let mut base_eligible = 0u128;
                        let mut parameters = 0u128;
                        let mut variables_by_name =
                            LookupMap::<JsString, u128>::with_capacity(ordered.len());
                        let mut var_indices = Vec::with_capacity(ordered.len());
                        let mut uninit_loop_lets = Vec::new();
                        let mut name_to_index =
                            LookupMap::<JsString, i32>::with_capacity(ordered.len());
                        for (idx, &v) in ordered.iter().enumerate() {
                            name_to_index.insert(v.get_name(compiler), idx as i32);
                        }
                        let mut name_bits = 0u64;
                        for (index, &v) in ordered.iter().enumerate() {
                            let bit = 1u128 << index;
                            let name = v.get_name(compiler);
                            name_bits |= 1u64 << (name.hash_bits_u32() & 63);
                            let var_index = *name_to_index.get(&name).unwrap();
                            var_indices.push(var_index);
                            *variables_by_name.entry(name).or_default() |= bit;
                            if let Some(name_node) = v.get_name_node(compiler)
                                && Self::is_uninitialized_let_name_in_loop_body(compiler, name_node)
                            {
                                let let_node = name_node.get_parent(compiler).unwrap();
                                uninit_loop_lets.push((index, let_node, var_index));
                            }
                            if v.get_parent_node(compiler).unwrap().is_function(compiler)
                                || v.get_parent_node(compiler).unwrap().is_class(compiler)
                                || Self::is_in_multiple_lvalue_decl(compiler, v)
                            {
                                continue;
                            }
                            base_eligible |= bit;
                            if v.is_param(compiler) {
                                parameters |= bit;
                            }
                        }
                        let es3_escape_2_params = is_es3
                            && NodeUtil::get_function_parameters(compiler, fn_node)
                                .has_two_children(compiler);
                        jobs.push((
                            fn_idx,
                            PreparedCoalesceJob {
                                fn_node,
                                prepared,
                                es3_escape_2_params,
                                variables_by_name,
                                name_bits,
                                base_eligible,
                                parameters,
                                var_indices,
                                uninit_loop_lets,
                            },
                        ));
                    }
                    let jobs_chars: usize = jobs
                        .iter()
                        .map(|(_, j)| j.fn_node.get_length(&compiler.ast).max(0) as usize)
                        .sum();
                    let threads = crate::parallel_parse::parallel_thread_count_for_chars(
                        jobs.len(),
                        64,
                        jobs_chars,
                        100_000,
                        8,
                    );
                    if threads < 2 {
                        for (fn_idx, job) in jobs {
                            let fn_node = job.fn_node;
                            let out = job.run_borrowed(&compiler.ast, can_continue_after_errors);
                            if verify {
                                Self::check_screen(
                                    compiler,
                                    fn_node,
                                    screened.get(fn_idx).and_then(Option::as_ref),
                                    out.as_ref(),
                                );
                            }
                            if let Some(o) = out {
                                precomputed.insert(fn_node, job.materialize(o));
                                precomputed_fns.push(fn_node);
                            }
                        }
                    } else {
                        let ast = &compiler.ast;
                        let mut outputs: Vec<Option<CompactColoringOutput>> =
                            (0..jobs.len()).map(|_| None).collect();
                        let worker_batches = crate::parallel_parse::run_scoped_indexed(
                            "closure-coalesce",
                            threads,
                            &jobs,
                            |_idx, (_, job)| job.run_borrowed(ast, can_continue_after_errors),
                        );
                        for batch in worker_batches {
                            for (idx, out) in batch {
                                outputs[idx] = Some(out);
                            }
                        }
                        for ((fn_idx, job), out) in jobs.into_iter().zip(outputs) {
                            let fn_node = job.fn_node;
                            if verify {
                                Self::check_screen(
                                    compiler,
                                    fn_node,
                                    screened.get(fn_idx).and_then(Option::as_ref),
                                    out.as_ref(),
                                );
                            }
                            if let Some(o) = out {
                                precomputed.insert(fn_node, job.materialize(o));
                                precomputed_fns.push(fn_node);
                            }
                        }
                    }
                }
                if direct_merges.is_empty() && precomputed.is_empty() {
                    compiler.set_life_cycle_stage(LifeCycleStage::RAW);
                    return;
                }
                // Apply scope-free `DirectApply` rewrites directly without `NodeTraversal` or
                // `MemoizedScopeCreator` allocations.
                for (fn_node, direct) in direct_merges {
                    match *direct {
                        DirectApply::Plan(plan) => {
                            self.apply_direct_plan(compiler, fn_node, &plan);
                        }
                        DirectApply::Coloring(mut coloring) => {
                            self.apply_direct_coloring(
                                compiler,
                                fn_node,
                                &mut coloring,
                                &too_many_vars,
                            );
                        }
                    }
                }
                if precomputed.is_empty() {
                    compiler.set_life_cycle_stage(LifeCycleStage::RAW);
                    return;
                }
                let expected_verify_actions: Option<Vec<(NodeId, Vec<CoalesceVerifyAction>)>> =
                    if !verify_direct_merges.is_empty() {
                        let mut expected = Vec::with_capacity(verify_direct_merges.len());
                        for (fn_node, mut direct) in verify_direct_merges {
                            let mut log = Vec::new();
                            Self::dry_run_direct_apply(
                                &compiler.ast,
                                fn_node,
                                &mut direct,
                                &too_many_vars,
                                &mut log,
                            );
                            expected.push((fn_node, log));
                        }
                        self.verify_actions = Some(LookupMap::with_capacity(expected.len()));
                        Some(expected)
                    } else {
                        None
                    };
                // Rust-only (performance divergence): the traversal renames only in the
                // functions with a coloring (and in the functions without an entry below them,
                // which share the enclosing coloring). Below any other node that is not on the
                // path to such a function, every visit returns at once and every scope it enters
                // it leaves again, so the traversal need not go there (`should_traverse`); the
                // nodes it visits, it visits in the same order.
                if mode != ParallelAnalysisMode::Off {
                    let mut on_path = vec![0u64; compiler.ast.node_count().div_ceil(64) as usize];
                    for &function in &precomputed_fns {
                        let mut n = Some(function);
                        while let Some(node) = n {
                            let (word, bit) = (node.arena_index() / 64, node.arena_index() % 64);
                            if on_path[word] & (1 << bit) != 0 {
                                break;
                            }
                            on_path[word] |= 1 << bit;
                            n = node.get_parent(compiler);
                        }
                    }
                    self.on_path_to_coloring = Some(on_path);
                }
                self.precomputed = Some(precomputed);
                self.too_many_vars = Some(too_many_vars);
                NodeTraversal::builder()
                    .set_compiler(compiler)
                    .set_callback(self)
                    .set_scope_creator(&mut scope_creator)
                    .traverse(root);
                self.precomputed = None;
                self.too_many_vars = None;
                self.on_path_to_coloring = None;
                self.verify_fn_stack.clear();
                if let Some(expected) = expected_verify_actions {
                    let mut actual = self.verify_actions.take().unwrap_or_default();
                    for (fn_node, exp_log) in expected {
                        let act_log = actual.remove(&fn_node).unwrap_or_default();
                        assert_eq!(
                            exp_log,
                            act_log,
                            "CLOSURE_RS_COALESCE_DIRECT_APPLY=verify: DirectColoring rewrite diverged from NodeTraversal in {}",
                            fn_node.to_string(&compiler.ast)
                        );
                    }
                }
                compiler.set_life_cycle_stage(LifeCycleStage::RAW);
                return;
            }
        }
        NodeTraversal::builder()
            .set_compiler(compiler)
            .set_callback(self)
            .set_scope_creator(&mut scope_creator)
            .traverse(root);
        self.precomputed = None;
        self.too_many_vars = None;
        self.on_path_to_coloring = None;
        compiler.set_life_cycle_stage(LifeCycleStage::RAW);
    }
}

impl Callback for CoalesceVariableNames {
    // port: NodeTraversal.AbstractCfgCallback#shouldTraverse
    fn should_traverse(
        &mut self,
        _t: &mut NodeTraversal<'_>,
        n: NodeId,
        _parent: Option<NodeId>,
    ) -> bool {
        // Rust-only (performance divergence): see `process`.
        if let Some(on_path) = &self.on_path_to_coloring
            && !matches!(self.colorings.last(), Some(Some(_)))
        {
            let index = n.arena_index();
            return on_path
                .get(index / 64)
                .is_some_and(|w| w & (1 << (index % 64)) != 0);
        }
        true
    }

    // port: CoalesceVariableNames#visit
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, parent: Option<NodeId>) {
        let Some(Some(function)) = self.colorings.last_mut() else {
            return;
        };
        if !n.is_name(t) || parent.unwrap().is_function(t) {
            return;
        }
        let parent = parent.unwrap();
        let Some(&var) = function.all_vars.get(n.get_string_ref(t)) else {
            return;
        };
        let coloring = &mut function.coloring;
        let Some(&color) = coloring.colors.get(&var) else {
            return;
        };
        let coalesced_var = *coloring.representatives[color].get_or_insert(var);

        if !self.use_pseudo_names {
            if var.equals(t.get_compiler(), coalesced_var) {
                // The coalesced name is itself, nothing to do.
                return;
            }

            // Rename.
            let coalesced_name = coalesced_var.get_name(t.get_compiler());
            if self.verify_actions.is_some()
                && let Some(&active_fn) = self.verify_fn_stack.last()
            {
                let compiler = t.get_compiler();
                let update_decl = NodeUtil::is_name_declaration(compiler, Some(parent))
                    || (NodeUtil::is_lhs_by_destructuring(compiler, n)
                        && NodeUtil::get_enclosing_type(compiler, n, Token::DESTRUCTURING_LHS)
                            .is_some()
                        && !self.is_name_inside_destructuring_assignment(compiler, n));
                let make_decl_var_node = if update_decl
                    && (coalesced_var.is_const(compiler) || coalesced_var.is_let(compiler))
                {
                    Some(coalesced_var.get_name_node(compiler).unwrap())
                } else {
                    None
                };
                let orig_live_uninit = update_decl
                    && Self::is_uninitialized_let_name_in_loop_body(compiler, n)
                    && self
                        .colorings
                        .last()
                        .unwrap()
                        .as_ref()
                        .unwrap()
                        .live_uninit_loop_lets
                        .contains(&var);
                self.verify_actions
                    .as_mut()
                    .unwrap()
                    .entry(active_fn)
                    .or_default()
                    .push(CoalesceVerifyAction {
                        node: n,
                        new_name: coalesced_name.clone(),
                        update_decl,
                        make_decl_var_node,
                        orig_live_uninit,
                    });
            }
            n.set_string(t, coalesced_name);
            t.get_compiler().report_change_to_enclosing_scope(n);
            self.update_declarations_post_coalescing(
                t.get_compiler(),
                n,
                coalesced_var,
                var,
                parent,
            );
        } else {
            // This code block is slow but since usePseudoName is for debugging,
            // we should not sacrifice performance for non-debugging compilation to
            // make this fast.
            let mut all_merged_names: BTreeSet<JsString> = BTreeSet::new();
            for &i_var in &function.ordered_vars {
                // Look for all the variables that can be merged (in the graph by now)
                // and it is merged with the current coalescedVar.
                if coloring.colors.get(&i_var) == Some(&color) {
                    all_merged_names.insert(i_var.get_name(t.get_compiler()));
                }
            }

            // Keep its original name.
            if all_merged_names.len() == 1 {
                return;
            }

            // Joiner.on("_").join(allMergedNames)
            let mut pseudo_name = JsString::from("");
            for (i, merged_name) in all_merged_names.iter().enumerate() {
                if i > 0 {
                    pseudo_name = pseudo_name.concat(&JsString::from("_"));
                }
                pseudo_name = pseudo_name.concat(merged_name);
            }

            loop {
                let scope = t.get_scope();
                if !scope.has_slot(t.get_compiler(), &pseudo_name) {
                    break;
                }
                pseudo_name = pseudo_name.concat(&JsString::from("$"));
            }

            // Rename.
            n.set_string(t, pseudo_name);
            t.get_compiler().report_change_to_enclosing_scope(n);

            if var.equals(t.get_compiler(), coalesced_var) {
                return;
            }
            self.update_declarations_post_coalescing(
                t.get_compiler(),
                n,
                coalesced_var,
                var,
                parent,
            );
        }
    }

    fn as_scoped_callback(&mut self) -> Option<&mut dyn ScopedCallback> {
        Some(self)
    }
}

impl ScopedCallback for CoalesceVariableNames {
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

/// The lattice and interference graph share declaration indices.
fn live_bits(state: &LiveVariableLattice) -> u128 {
    let mut bits = 0;
    let mut i = state.next_set_bit(0);
    while i >= 0 {
        bits |= 1u128 << i;
        i = state.next_set_bit(i + 1);
    }
    bits
}

fn mark_conflicts(rows: &mut [u128], mut variables: u128, conflicts: u128) {
    while variables != 0 {
        rows[variables.trailing_zeros() as usize] |= conflicts;
        variables &= variables - 1;
    }
}

#[derive(Clone, Copy)]
enum VarBitLookup<'a> {
    SmallUnique(&'a [(u32, u8)], &'a IndexMap<JsString, usize>),
    UniqueVars(&'a IndexMap<JsString, usize>),
    MaskMap(&'a LookupMap<JsString, u128>),
}

impl VarBitLookup<'_> {
    #[inline]
    fn get(self, name: &JsString) -> u128 {
        match self {
            Self::SmallUnique(entries, fallback) => {
                if let Some(pid) = name.interned_pool_id() {
                    for &(k, idx) in entries {
                        if k == pid {
                            return 1u128 << idx;
                        }
                    }
                    0
                } else {
                    fallback.get(name).map_or(0, |&idx| 1u128 << idx)
                }
            }
            Self::UniqueVars(all) => all.get(name).map_or(0, |&idx| 1u128 << idx),
            Self::MaskMap(map) => map.get(name).copied().unwrap_or(0),
        }
    }
}

/// Track writes and the reads that follow the first write in one CFG node.
struct LiveRangeChecker<'a> {
    vars: VarBitLookup<'a>,
    name_bits: u64,
    writes: u128,
    reads: u128,
}

impl LiveRangeChecker<'_> {
    // port: CoalesceVariableNames.LiveRangeChecker#check
    fn check(&mut self, compiler: &Ast, n: NodeId, parent: Option<NodeId>) {
        // Rust-only (performance divergence): dispatch once on `n`'s token to both prune
        // children that enter new CFG nodes and visit children in exact `EvaluationOrder`,
        // avoiding per-child `get_parent()` calls in `is_entering_new_cfg_node` and
        // `get_next_evaluated_sibling`.
        let token = n.get_token(compiler);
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
            | Token::DEBUGGER => return,
            Token::GETPROP | Token::OPTCHAIN_GETPROP => {
                if let Some(c) = n.get_first_child(compiler) {
                    self.check(compiler, c, Some(n));
                }
                return;
            }
            Token::NAME => {
                if let Some(mut c) = n.get_first_child(compiler) {
                    loop {
                        self.check(compiler, c, Some(n));
                        let Some(next) = c.get_next(compiler) else {
                            break;
                        };
                        c = next;
                    }
                }
                if let Some(p) = parent {
                    // port: CoalesceVariableNames.LiveRangeChecker#isAssignTo
                    let ptok = p.get_token(compiler);
                    let is_write = ptok == Token::PARAM_LIST
                        || (matches!(ptok, Token::VAR | Token::LET | Token::CONST)
                            && n.has_children(compiler))
                        || NodeUtil::is_lhs_by_destructuring(compiler, n);
                    if is_write || self.writes != 0 {
                        let name = n.get_string_ref(compiler);
                        if (self.name_bits & (1u64 << (name.hash_bits_u32() & 63))) != 0 {
                            let bits = self.vars.get(name);
                            if bits != 0 {
                                if is_write {
                                    self.writes |= bits;
                                }
                                // port: CoalesceVariableNames.LiveRangeChecker#isReadFrom
                                if self.writes != 0
                                    && !NodeUtil::is_name_decl_or_simple_assign_lhs(compiler, n, p)
                                {
                                    self.reads |= bits;
                                }
                            }
                        }
                    }
                }
                return;
            }
            t if ControlFlowGraph::children_start_new_cfg_nodes(t) => {}
            Token::FUNCTION | Token::FOR => {
                if let Some(second) = n.get_second_child(compiler) {
                    self.check(compiler, second, Some(n));
                }
            }
            Token::WHILE
            | Token::IF
            | Token::FOR_IN
            | Token::FOR_OF
            | Token::FOR_AWAIT_OF
            | Token::CASE
            | Token::CATCH
            | Token::WITH => {
                if let Some(first) = n.get_first_child(compiler) {
                    self.check(compiler, first, Some(n));
                }
            }
            Token::DO => {
                if let Some(last) = n.get_last_child(compiler) {
                    self.check(compiler, last, Some(n));
                }
            }
            Token::DESTRUCTURING_LHS if n.has_two_children(compiler) => {
                let first = n.get_first_child(compiler).unwrap();
                let second = first.get_next(compiler).unwrap();
                self.check(compiler, second, Some(n));
                self.check(compiler, first, Some(n));
            }
            Token::ASSIGN
                if n.get_first_child(compiler)
                    .unwrap()
                    .is_destructuring_pattern(compiler) =>
            {
                let first = n.get_first_child(compiler).unwrap();
                let second = first.get_next(compiler).unwrap();
                self.check(compiler, second, Some(n));
                self.check(compiler, first, Some(n));
            }
            Token::DEFAULT_VALUE
                if {
                    let target = n.get_first_child(compiler).unwrap();
                    target.is_name(compiler) || target.is_destructuring_pattern(compiler)
                } =>
            {
                let first = n.get_first_child(compiler).unwrap();
                let second = first.get_next(compiler).unwrap();
                self.check(compiler, second, Some(n));
                self.check(compiler, first, Some(n));
            }
            _ => {
                let mut c = n.get_first_child(compiler);
                while let Some(cur) = c {
                    self.check(compiler, cur, Some(n));
                    c = cur.get_next(compiler);
                }
            }
        }
        // port: CoalesceVariableNames.LiveRangeChecker#visit
        if NodeUtil::is_assignment_op(compiler, n) {
            let lhs = n.get_first_child(compiler).unwrap();
            if lhs.is_name(compiler) {
                let name = lhs.get_string_ref(compiler);
                if (self.name_bits & (1u64 << (name.hash_bits_u32() & 63))) != 0 {
                    self.writes |= self.vars.get(name);
                }
            }
        }
    }

    // port: CoalesceVariableNames.LiveRangeChecker#setCrossingVariables
    fn set_crossing_variables(&self, rows: &mut [u128], live_out: u128) {
        if self.writes != 0 {
            // Every value live on exit crosses every write, even the last write in the node.
            let reads = self.reads | live_out;
            mark_conflicts(rows, self.writes, reads);
            mark_conflicts(rows, reads, self.writes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{
        graph::Graph,
        graph_coloring::{GraphColoring, GreedyGraphColoring},
        linked_undirected_graph::LinkedUndirectedGraph,
    };
    use std::num::NonZeroU32;

    #[test]
    fn compact_coloring_matches_linked_graph_partitions() {
        // Include both mask words, isolated vertices, self-edges and equal tie breakers.
        for (count, density) in [(1, 0), (12, 0), (12, 100), (65, 15), (99, 35)] {
            let mut graph = LinkedUndirectedGraph::<VarId, ()>::new_with_value_to_strings(
                true,
                true,
                |v| format!("{v:?}"),
                |_| String::new(),
            );
            let variables: Vec<_> = (1..=count)
                .map(|i| VarId(NonZeroU32::new(i).unwrap()))
                .collect();
            let mut neighbors = vec![0u128; variables.len()];
            let mut eligible = 0;
            for (i, &var) in variables.iter().enumerate() {
                if i % 7 != 1 {
                    graph.create_node(var);
                    eligible |= 1u128 << i;
                }
            }
            let mut sample = 42u32;
            for (i, &left) in variables.iter().enumerate() {
                for (j, &right) in variables.iter().enumerate().skip(i) {
                    sample = sample.wrapping_mul(1664525).wrapping_add(1013904223);
                    if eligible & (1u128 << i) != 0
                        && eligible & (1u128 << j) != 0
                        && sample % 100 < density
                    {
                        graph.connect_if_not_found(left, (), right);
                        neighbors[i] |= 1u128 << j;
                        neighbors[j] |= 1u128 << i;
                    }
                }
            }
            let tie = |v: VarId| (v.0.get() % 5) as i32;
            let mut reference =
                GreedyGraphColoring::with_tie_breaker(Some(Box::new(move |a, b| {
                    tie(*a).cmp(&tie(*b))
                })));
            reference.color(&mut graph);
            let mut compact = Coloring::from_interference(&variables, &neighbors, eligible, tie);
            // Visit in reverse declaration order to exercise lazy representative selection.
            for (i, &var) in variables.iter().enumerate().rev() {
                if eligible & (1u128 << i) == 0 {
                    assert!(!compact.colors.contains_key(&var));
                    continue;
                }
                let color = compact.colors[&var];
                assert_eq!(
                    *compact.representatives[color].get_or_insert(var),
                    reference.get_partition_super_node(&graph, var)
                );
            }
        }
    }
}
