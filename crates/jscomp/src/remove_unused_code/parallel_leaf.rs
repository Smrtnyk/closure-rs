/*
 * Copyright 2026 The closure-rs Authors.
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

//! Rust-only (performance divergence): pre-summarizes unchanged/unsummarized leaf (and bottom-up
//! nested function-expression / local-function-declaration) `FUNCTION` subtrees for
//! `RemoveUnusedCode` on worker threads using only `&Ast` before the main worklist starts,
//! populating the existing `RemoveUnusedCodeCache::summaries` table.
//!
//! Run 1 partitions `root`'s scripts/top-level statements across worker threads (no serial full-AST
//! walk). Later runs query `SyntacticScopeCache::nodes_changed_since` (plus any summaries dropped
//! by accessor changes) so quiet runs skip in O(1), flag-only updates whose recorded flag checks
//! still hold update in place without re-summarizing, and active runs prefill changed `FUNCTION`s
//! in bottom-up waves.
//!
//! Any function containing constructs outside the supported subset returns `None` and falls back
//! to the normal serial traversal on the compiler thread.
//!
//! `CLOSURE_RS_RUC_PARALLEL_PREFILL=off` disables pre-summarization; `=verify` forces prefill
//! even on single-threaded runs and verifies every hit against Java's traversal via
//! `RemoveUnusedCode::verify_same_summary`.

use super::{
    CleanRun, FLAG_CHECK_LOCAL_VALUE, LeafFunctionSummary, MAX_FLAG_CHECKS, MAX_LEAF_OUTER_VARS,
    MAX_LEAF_POLYFILL_REFS, NESTED_LEAF_RECORDING, OUTER_MARK_NOT_REMOVABLE,
    OUTER_REQUIRES_NON_REMOVABLE, PROP_EXTERN_BIT, PROTOTYPE_JS_STR, RemoveUnusedCode, SummarySlot,
    expr_reads_call_flags, expr_reads_new_flags, is_assignment_to_prototype, is_dot_prototype,
    is_jscomp_polyfill, is_name_dot_prototype, is_object_define_properties_second_argument,
    maybe_unwrap_qname_or_default_value_node,
};
use crate::{
    abstract_compiler::AbstractCompiler,
    accessor_summary::{AccessorSummary, PropertyAccessKind},
    ast_analyzer::{AstAnalyzer, TypedAstAnalyzerContext},
    coding_convention::CodingConvention,
    node_util::NodeUtil,
    parallel_parse::parallel_thread_count,
    syntactic_scope_cache::{DeepFunctionStamp, SyntacticScopeCache},
};
use closure_rhino::{
    fast_hash::{IndexSet, LookupMap, LookupSet},
    js_string::JsString,
    node::{Ast, NodeId},
    rhino_string_pool::RhinoStringPool,
    token::Token,
};
use std::{
    collections::VecDeque,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

/// Rust-only (performance divergence): tokens that are strictly childless leaf literals/atoms
/// with no variable, property, polyfill, or scope effects in `RemoveUnusedCode`.
#[inline]
fn is_noop_leaf_token(tok: Token) -> bool {
    matches!(
        tok,
        Token::NUMBER
            | Token::STRINGLIT
            | Token::THIS
            | Token::TRUE
            | Token::FALSE
            | Token::NULL
            | Token::EMPTY
            | Token::BIGINT
    )
}

/// Rust-only (performance divergence): parallel work-stealing helper that allocates ONE mutable
/// worker state per thread (preserving warm `prop_cache` and deduplicated `new_props` across all
/// work units on that thread) instead of constructing fresh scratch tables per work unit.
fn run_scoped_with_state<T: Sync, S, R: Send>(
    thread_name: &str,
    threads: usize,
    items: &[T],
    init_state: impl Fn() -> S + Sync,
    work: impl Fn(&mut S, usize, &T) + Sync,
    finish: impl Fn(S) -> R + Sync,
) -> Vec<R> {
    if items.is_empty() {
        return Vec::new();
    }
    let worker_count = threads.min(items.len()).max(1);
    if worker_count < 2 {
        let mut state = init_state();
        for (idx, item) in items.iter().enumerate() {
            work(&mut state, idx, item);
        }
        return vec![finish(state)];
    }
    let next = AtomicUsize::new(0);
    let init_ref = &init_state;
    let work_ref = &work;
    let finish_ref = &finish;
    std::thread::scope(|scope| {
        let spawn_count = worker_count - 1;
        let mut handles = Vec::with_capacity(spawn_count);
        for _ in 0..spawn_count {
            let next = &next;
            let handle = std::thread::Builder::new()
                .name(thread_name.into())
                .stack_size(crate::compiler_executor::COMPILER_STACK_SIZE)
                .spawn_scoped(scope, move || {
                    let mut state = init_ref();
                    loop {
                        let idx = next.fetch_add(1, Ordering::Relaxed);
                        let Some(item) = items.get(idx) else {
                            break;
                        };
                        work_ref(&mut state, idx, item);
                    }
                    finish_ref(state)
                })
                .expect("spawn scoped worker");
            handles.push(handle);
        }
        let mut caller_state = init_ref();
        loop {
            let idx = next.fetch_add(1, Ordering::Relaxed);
            let Some(item) = items.get(idx) else {
                break;
            };
            work_ref(&mut caller_state, idx, item);
        }
        let mut results = Vec::with_capacity(worker_count);
        results.push(finish_ref(caller_state));
        for handle in handles {
            results.push(handle.join().expect("scoped worker panicked"));
        }
        results
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ParallelPrefillMode {
    Off,
    On,
    Verify,
}

pub(super) static PARALLEL_PREFILL_MODE: LazyLock<ParallelPrefillMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_RUC_PARALLEL_PREFILL").as_deref() {
            Ok("off") => ParallelPrefillMode::Off,
            Ok("verify") => ParallelPrefillMode::Verify,
            _ => ParallelPrefillMode::On,
        },
    );

/// High bit tagging a batch-local newly discovered property ID (not yet in `ctx.prop_universe`).
const NEW_PROP_BIT: u32 = 0x8000_0000;
/// Worker-local `prop_cache` flag bits for `is_exported(prop, false)` memoization (masked off
/// before storing IDs in `pinned_props` / `required_pinned_props`).
const PROP_EXPORTED_BIT: u32 = 0x4000_0000;
const PROP_EXPORTED_CHECKED_BIT: u32 = 0x2000_0000;
const PROP_ID_MASK: u32 = !(PROP_EXPORTED_BIT | PROP_EXPORTED_CHECKED_BIT);

/// Interned `"arguments"` / `"eval"` strings for 2-instruction pointer equality in `parallel_leaf`.
static ARGUMENTS_JS_STR: LazyLock<JsString> =
    LazyLock::new(|| RhinoStringPool::add_or_get("arguments"));
static EVAL_JS_STR: LazyLock<JsString> = LazyLock::new(|| RhinoStringPool::add_or_get("eval"));

/// Compact insertion-order-preserving `u32` ID set that avoids allocating a hash table for the
/// common case of <= 16 property IDs per function.
#[derive(Default)]
struct SmallIdSet {
    vec: Vec<u32>,
    set: LookupSet<u32>,
}

impl SmallIdSet {
    #[inline]
    fn clear(&mut self) {
        self.vec.clear();
        self.set.clear();
    }

    #[inline]
    fn insert(&mut self, id: u32) {
        if !self.set.is_empty() {
            if self.set.insert(id) {
                self.vec.push(id);
            }
            return;
        }
        if self.vec.contains(&id) {
            return;
        }
        if self.vec.len() == 16 {
            self.set.reserve(32);
            for &existing in &self.vec {
                self.set.insert(existing);
            }
            self.set.insert(id);
        }
        self.vec.push(id);
    }

    #[inline]
    fn contains(&self, id: u32) -> bool {
        if !self.set.is_empty() {
            self.set.contains(&id)
        } else {
            self.vec.contains(&id)
        }
    }

    #[inline]
    fn to_boxed_slice(&self) -> Box<[u32]> {
        self.vec.as_slice().into()
    }
}

/// Compact insertion-order-preserving `u32` ID set that also tracks whether each ID was pinned
/// directly in the function's own body (via an inline `u64` bitmask for the first 64 entries),
/// avoiding a second `SmallIdSet` and second lookup/insert on every `GETPROP` / `STRING_KEY`.
#[derive(Default)]
struct PinnedIdSet {
    vec: Vec<u32>,
    direct_bits: u64,
    direct_extra: LookupSet<u32>,
    set: LookupMap<u32, usize>,
}

impl PinnedIdSet {
    #[inline]
    fn clear(&mut self) {
        self.vec.clear();
        self.direct_bits = 0;
        self.direct_extra.clear();
        self.set.clear();
    }

    #[inline]
    fn has_any_direct(&self) -> bool {
        self.direct_bits != 0 || !self.direct_extra.is_empty()
    }

    #[inline]
    fn mark_direct_idx(&mut self, idx: usize, id: u32) {
        if idx < 64 {
            self.direct_bits |= 1u64 << idx;
        } else {
            self.direct_extra.insert(id);
        }
    }

    #[inline]
    fn insert(&mut self, id: u32, is_direct: bool) {
        if !self.set.is_empty() {
            if let Some(&idx) = self.set.get(&id) {
                if is_direct {
                    self.mark_direct_idx(idx, id);
                }
                return;
            }
            let idx = self.vec.len();
            self.vec.push(id);
            self.set.insert(id, idx);
            if is_direct {
                self.mark_direct_idx(idx, id);
            }
            return;
        }
        for (idx, &existing) in self.vec.iter().enumerate() {
            if existing == id {
                if is_direct {
                    self.direct_bits |= 1u64 << idx;
                }
                return;
            }
        }
        let idx = self.vec.len();
        if idx == 16 {
            self.set.reserve(32);
            for (i, &existing) in self.vec.iter().enumerate() {
                self.set.insert(existing, i);
            }
            self.set.insert(id, idx);
        }
        self.vec.push(id);
        if is_direct {
            self.direct_bits |= 1u64 << idx;
        }
    }

    #[inline]
    fn is_direct(&self, id: u32) -> bool {
        if !self.set.is_empty() {
            match self.set.get(&id) {
                Some(&idx) if idx < 64 => (self.direct_bits & (1u64 << idx)) != 0,
                Some(_) => self.direct_extra.contains(&id),
                None => false,
            }
        } else {
            self.vec
                .iter()
                .position(|&x| x == id)
                .is_some_and(|idx| (self.direct_bits & (1u64 << idx)) != 0)
        }
    }

    #[inline]
    fn to_boxed_slice(&self) -> Box<[u32]> {
        self.vec.as_slice().into()
    }
}

struct SharedCtx<'a> {
    ast: &'a Ast,
    ast_analyzer: &'a AstAnalyzer,
    accessor_summary: &'a AccessorSummary,
    coding_convention: &'a dyn CodingConvention,
    extern_properties: &'a IndexSet<JsString>,
    polyfill_bits: &'a LookupMap<JsString, u128>,
    polyfill_key_mask: u64,
    iterator_polyfill_bits: u128,
    polyfill_summary_refs: bool,
    prop_universe: &'a IndexSet<JsString>,
    prop_lookup: &'a LookupMap<JsString, u32>,
    summaries: &'a LookupMap<NodeId, SummarySlot>,
    flags: u16,
    nested_enabled: bool,
    tracks_removable_properties: bool,
    remove_local_vars: bool,
    remove_globals: bool,
    remove_unused_this_properties: bool,
    remove_unused_polyfills: bool,
    assume_getters_are_pure: bool,
    has_let_const: bool,
}

struct PrecomputedLeaf {
    function: NodeId,
    stamp: DeepFunctionStamp,
    reads_flags: bool,
    flag_checks_overflow: bool,
    flag_checks: Box<[(NodeId, u8)]>,
    prop_access_mask: u64,
    parent: Option<NodeId>,
    has_name: bool,
    name_value_used: bool,
    name_non_local: bool,
    required_used_polyfills: u128,
    polyfill_replay_bits: u128,
    polyfill_ref_bits: u128,
    polyfill_ref_nodes: Box<[(NodeId, u128)]>,
    outer_vars: Box<[(NodeId, u8)]>,
    /// Property IDs: either direct `prop_universe` indices (`id < NEW_PROP_BIT`) or indices into
    /// the enclosing [`PrecomputedBatch::new_props`] table (`id | NEW_PROP_BIT`).
    pinned_props: Box<[u32]>,
    required_pinned_props: Box<[u32]>,
}

struct PrecomputedBatch {
    leaves: Vec<PrecomputedLeaf>,
    new_props: IndexSet<JsString>,
}

#[derive(Clone, Copy)]
enum SimWork {
    Node(NodeId, usize),
    FunctionDecl(NodeId, usize),
}

#[derive(Default)]
enum SimPending {
    #[default]
    Empty,
    One(SimWork),
    Many(Vec<SimWork>),
}

impl SimPending {
    #[inline]
    fn push(&mut self, work: SimWork) {
        match self {
            Self::Empty => *self = Self::One(work),
            Self::One(first) => *self = Self::Many(vec![*first, work]),
            Self::Many(vec) => vec.push(work),
        }
    }
}

struct LocalVar {
    is_removable: bool,
    has_non_local: bool,
    has_function_literal: bool,
    requires_local_literal: bool,
    has_removables: bool,
    is_benign_unused_param: bool,
    continuations: SimPending,
    deferred_props: Vec<u32>,
    had_named_prop_assign: bool,
}

/// Caps for `summarize_leaf` so giant wrapper IIFEs (which carry hundreds/thousands of locals and
/// almost always fail leaf preconditions) bail out in O(1) instead of burning single-thread tail
/// time.
const MAX_LEAF_LOCALS: usize = 256;
const MAX_LEAF_CHARS: i32 = 64_000;

struct LocalScope<'a> {
    parent: Option<usize>,
    /// 64-bit Bloom mask over `hash & 63` of declared local names in this scope, rejecting
    /// outer-variable references in a single bitwise AND without scanning `vars` or probing `map`.
    hash_mask: u64,
    /// Compact 16-byte `(hash, local_idx, name)` tuples (4 per cache line): comparing inline
    /// `hash` first avoids dereferencing cold AST node `JsString` pointers on non-matching locals.
    vars: Vec<(u32, u32, &'a JsString)>,
    map: Option<LookupMap<&'a JsString, usize>>,
    use_map: bool,
}

impl<'a> LocalScope<'a> {
    #[inline]
    fn new(parent: Option<usize>) -> Self {
        Self {
            parent,
            hash_mask: 0,
            vars: Vec::new(),
            map: None,
            use_map: false,
        }
    }

    #[inline]
    fn reset(&mut self, parent: Option<usize>) {
        self.parent = parent;
        self.hash_mask = 0;
        self.vars.clear();
        if self.use_map {
            self.use_map = false;
            if let Some(map) = &mut self.map {
                map.clear();
            }
        }
    }

    #[inline]
    fn get(&self, name: &JsString, hash: u32) -> Option<usize> {
        if (self.hash_mask & (1u64 << (hash & 63))) == 0 {
            return None;
        }
        if self.use_map {
            return self.map.as_ref().unwrap().get(name).copied();
        }
        for &(h, v, k) in &self.vars {
            if h == hash && k == name {
                return Some(v as usize);
            }
        }
        None
    }

    #[inline]
    fn contains(&self, name: &JsString, hash: u32) -> bool {
        self.get(name, hash).is_some()
    }

    #[inline]
    fn insert(&mut self, name: &'a JsString, hash: u32, idx: usize) {
        self.hash_mask |= 1u64 << (hash & 63);
        if self.use_map {
            self.map.as_mut().unwrap().insert(name, idx);
            self.vars.push((hash, idx as u32, name));
        } else {
            self.vars.push((hash, idx as u32, name));
            if self.vars.len() == 16 {
                let map = self.map.get_or_insert_with(|| LookupMap::with_capacity(32));
                for &(_, v, k) in &self.vars {
                    map.insert(k, v as usize);
                }
                self.use_map = true;
            }
        }
    }
}

/// Reusable worker-thread scratch buffers for [`summarize_leaf`], avoiding per-function heap
/// allocations across thousands of functions in a batch.
struct LeafSimScratch<'a> {
    locals: Vec<LocalVar>,
    /// Number of leading entries in `locals` (`0..param_count`) that are function parameters.
    param_count: usize,
    /// `scopes[0]` merges parameters and body `var`/hoisted-`function` declarations into one flat
    /// scope so `resolve_local` checks a single scope in the 99% common case.
    scopes: Vec<LocalScope<'a>>,
    block_scopes: LookupMap<NodeId, usize>,
    outer_vars: Vec<(u32, &'a JsString, NodeId, u8)>,
    pinned_props: PinnedIdSet,
    required_pinned_props: SmallIdSet,
    worklist: VecDeque<SimWork>,
    flag_checks: Vec<(NodeId, u8)>,
    polyfill_ref_nodes: Vec<(NodeId, u128)>,
    scan: Vec<(NodeId, usize)>,
    /// Worker-local cache mapping property name -> `prop_universe` / `NEW_PROP_BIT` ID (with
    /// optional `PROP_EXPORTED_*` bits), or `u32::MAX` for extern properties. Safe for `'a`
    /// (`&'a Ast` is immutable) and turns repeat `GETPROP` / `this.prop` lookups across all work
    /// units processed by a worker thread into a single `JsString` hash+ptr-eq hit.
    prop_cache: LookupMap<&'a JsString, u32>,
}

impl<'a> Default for LeafSimScratch<'a> {
    fn default() -> Self {
        Self {
            locals: Vec::with_capacity(16),
            param_count: 0,
            scopes: vec![LocalScope::new(None)],
            block_scopes: LookupMap::default(),
            outer_vars: Vec::with_capacity(16),
            pinned_props: PinnedIdSet::default(),
            required_pinned_props: SmallIdSet::default(),
            worklist: VecDeque::with_capacity(16),
            flag_checks: Vec::new(),
            polyfill_ref_nodes: Vec::new(),
            scan: Vec::with_capacity(32),
            prop_cache: LookupMap::default(),
        }
    }
}

impl<'a> LeafSimScratch<'a> {
    #[inline]
    fn reset_for_function(&mut self) {
        self.locals.clear();
        self.param_count = 0;
        if self.scopes.is_empty() {
            self.scopes.push(LocalScope::new(None));
        } else {
            self.scopes.truncate(1);
            self.scopes[0].reset(None);
        }
        self.block_scopes.clear();
        self.outer_vars.clear();
        self.pinned_props.clear();
        self.required_pinned_props.clear();
        self.worklist.clear();
        self.flag_checks.clear();
        self.polyfill_ref_nodes.clear();
        self.scan.clear();
    }
}

/// Resolves any batch-local `NEW_PROP_BIT` IDs in `props` into global `prop_universe` IDs via
/// `remapped`. When `remapped` is empty (all IDs are already interned in `prop_universe`), this
/// is a zero-cost pass-through.
#[inline]
fn resolve_prop_ids(mut props: Box<[u32]>, remapped: &[u32]) -> Box<[u32]> {
    if !remapped.is_empty() {
        for id in &mut props {
            if *id & NEW_PROP_BIT != 0 {
                *id = remapped[(*id & !NEW_PROP_BIT) as usize];
            }
        }
    }
    props
}

fn commit_precomputed_batches(
    compiler: &mut AbstractCompiler,
    flags: u16,
    valid_epoch: u32,
    batches: Vec<PrecomputedBatch>,
) {
    let mut remapped: Vec<u32> = Vec::new();
    for batch in batches {
        if batch.leaves.is_empty() {
            continue;
        }
        remapped.clear();
        if !batch.new_props.is_empty() {
            remapped.reserve(batch.new_props.len());
            for prop in batch.new_props {
                remapped.push(compiler.remove_unused_code_cache.intern_prop(prop));
            }
        }
        for leaf in batch.leaves {
            let pinned_props = resolve_prop_ids(leaf.pinned_props, &remapped);
            let required_pinned_props = resolve_prop_ids(leaf.required_pinned_props, &remapped);
            let has_req_non_removable_outer = leaf
                .outer_vars
                .iter()
                .any(|&(_, f)| (f & OUTER_REQUIRES_NON_REMOVABLE) != 0);
            let summary = Arc::new(LeafFunctionSummary {
                stamp: leaf.stamp,
                reads_flags: leaf.reads_flags,
                flag_checks_overflow: leaf.flag_checks_overflow,
                flag_checks: leaf.flag_checks,
                prop_access_mask: leaf.prop_access_mask,
                parent: leaf.parent,
                has_name: leaf.has_name,
                name_value_used: leaf.name_value_used,
                name_non_local: leaf.name_non_local,
                has_req_non_removable_outer,
                flags,
                // Verified to contain no NAME matching any polyfill key in `root`, and any
                // GETPROP/OPTCHAIN_GETPROP matching a polyfill key is recorded in
                // `required_used_polyfills`.
                polyfill_mask: u128::MAX,
                required_used_polyfills: leaf.required_used_polyfills,
                polyfill_replay_bits: leaf.polyfill_replay_bits,
                polyfill_ref_bits: leaf.polyfill_ref_bits,
                polyfill_ref_nodes: leaf.polyfill_ref_nodes,
                outer_vars: leaf.outer_vars,
                pinned_props,
                required_pinned_props,
                staged: None,
            });
            compiler
                .remove_unused_code_cache
                .summaries
                .insert(leaf.function, SummarySlot::new(summary, valid_epoch));
        }
    }
}

impl RemoveUnusedCode {
    /// Rust-only (performance divergence): pre-fills `RemoveUnusedCodeCache::summaries` for
    /// unsummarized leaf (and nested-leaf) functions in parallel before `drain_worklist` runs.
    pub(super) fn prefill_leaf_summaries_parallel(
        &mut self,
        compiler: &mut AbstractCompiler,
        root: NodeId,
    ) {
        let mode = *PARALLEL_PREFILL_MODE;
        if mode == ParallelPrefillMode::Off
            || !self.can_use_leaf_cache
            || self.polyfill_mask_overflow
        {
            return;
        }
        let Some(accessor_summary) = compiler.get_accessor_summary().cloned() else {
            return;
        };
        // Ensure stamps are up-to-date once before reading them immutably.
        SyntacticScopeCache::deep_function_stamp(compiler, root);
        let valid_epoch = Self::sync_summary_stamps(compiler);
        let now_mark = SyntacticScopeCache::change_mark(compiler);

        let flags = self.flags_bits();
        let prev_mark = if compiler.remove_unused_code_cache.prefill_flags == Some(flags) {
            compiler.remove_unused_code_cache.prefill_mark
        } else {
            None
        };
        let accessor_dropped =
            std::mem::take(&mut compiler.remove_unused_code_cache.accessor_dropped);

        // On later runs with the same flags, collect only the changed FUNCTION nodes directly from
        // `SyntacticScopeCache::nodes_changed_since` (plus any functions dropped for accessor
        // changes), re-validating flag-only updates in place via `flag_checks` and grouping
        // remaining functions into bottom-up nesting waves.
        type PrefillWaves = Vec<Vec<(NodeId, DeepFunctionStamp)>>;
        let changed_waves: Option<(PrefillWaves, usize)> = if let Some(mark) = prev_mark {
            let struct_nodes = SyntacticScopeCache::nodes_changed_since(compiler, &mark, false);
            let flag_nodes = SyntacticScopeCache::nodes_changed_since(compiler, &mark, true);
            if let (Some(sn), Some(fn_nodes)) = (struct_nodes, flag_nodes) {
                let mut fn_depth: LookupMap<NodeId, u8> = LookupMap::default();
                let mut flag_candidates: Vec<(NodeId, DeepFunctionStamp)> = Vec::new();
                let mut enclosing: Vec<NodeId> = Vec::new();
                let mut candidates: Vec<(NodeId, DeepFunctionStamp)> = Vec::new();
                let mut changed_scripts: Vec<NodeId> = Vec::new();
                let mut seen_scripts: LookupSet<NodeId> = LookupSet::default();
                {
                    let ast: &Ast = compiler;
                    let scope_cache = &compiler.syntactic_scope_cache;
                    let summaries = &compiler.remove_unused_code_cache.summaries;
                    for &n in &sn {
                        if n.is_script(ast)
                            && n.get_parent(ast) == Some(root)
                            && seen_scripts.insert(n)
                        {
                            changed_scripts.push(n);
                        }
                    }
                    'nodes: for n in sn.into_iter().chain(fn_nodes).chain(accessor_dropped) {
                        let mut cur = Some(n);
                        let mut under_root = false;
                        enclosing.clear();
                        while let Some(c) = cur {
                            if c == root {
                                under_root = true;
                                break;
                            }
                            if c.is_function(ast) {
                                if let Some(&known) = fn_depth.get(&c) {
                                    if known == u8::MAX {
                                        under_root = false;
                                        break;
                                    }
                                    if enclosing.is_empty() {
                                        continue 'nodes;
                                    }
                                    under_root = true;
                                    if (enclosing.len() as u8).min(2) <= known {
                                        break;
                                    }
                                }
                                enclosing.push(c);
                            }
                            cur = c.get_parent(ast);
                        }
                        if !under_root {
                            for &f in &enclosing {
                                fn_depth.insert(f, u8::MAX);
                            }
                            continue;
                        }
                        if enclosing.is_empty() {
                            continue;
                        }
                        let mut depth = 0u8;
                        for &f in &enclosing {
                            let prev_entry = fn_depth.get_mut(&f);
                            if let Some(prev_d) = prev_entry {
                                if depth > *prev_d {
                                    *prev_d = depth;
                                }
                                depth = (*prev_d).saturating_add(1).min(2);
                                continue;
                            }
                            fn_depth.insert(f, depth);
                            let stamp = scope_cache.recorded_deep_stamp(f);
                            let parent = f.get_parent(ast);
                            let nvu = Self::function_name_value_used_ast(ast, f);
                            let mut already_valid = false;
                            let mut check_flags_only = false;
                            if let Some(slot) = summaries.get(&f) {
                                let s = &slot.summary;
                                if s.flags == flags
                                    && s.parent == parent
                                    && s.name_value_used == nvu
                                    && s.stamp.structural_eq(stamp)
                                {
                                    if !s.reads_flags || s.stamp == stamp {
                                        already_valid = true;
                                    } else if !s.flag_checks_overflow {
                                        check_flags_only = true;
                                    }
                                }
                            }
                            if !already_valid {
                                if check_flags_only {
                                    flag_candidates.push((f, stamp));
                                } else if f.get_length(ast) <= MAX_LEAF_CHARS
                                    && (!self.remove_globals
                                        || !Self::trailing_parameter_is_empty_pattern(ast, f))
                                {
                                    candidates.push((f, stamp));
                                }
                            }
                            depth = depth.saturating_add(1).min(2);
                        }
                    }
                    // Discover newly inserted or moved `FUNCTION` nodes under structurally
                    // changed `SCRIPT`s (e.g. after `CrossChunkCodeMotion` or
                    // `InlineFunctions`), skipping any `FUNCTION` subtree whose summary stamp
                    // is already valid in O(1).
                    if !changed_scripts.is_empty() {
                        let mut stack: Vec<(NodeId, bool)> = Vec::with_capacity(64);
                        let mut depth_stack: Vec<u8> = Vec::with_capacity(16);
                        for script in changed_scripts {
                            stack.clear();
                            depth_stack.clear();
                            let mut ch = script.get_first_child(ast);
                            while let Some(c) = ch {
                                stack.push((c, false));
                                ch = c.get_next(ast);
                            }
                            while let Some((node, is_exit)) = stack.pop() {
                                if is_exit {
                                    let my_depth = depth_stack.pop().unwrap_or(0);
                                    if let Some(parent_d) = depth_stack.last_mut() {
                                        let next_d = my_depth.saturating_add(1).min(2);
                                        if next_d > *parent_d {
                                            *parent_d = next_d;
                                        }
                                    }
                                    if !fn_depth.contains_key(&node) {
                                        fn_depth.insert(node, my_depth);
                                        if node.get_length(ast) <= MAX_LEAF_CHARS
                                            && (!self.remove_globals
                                                || !Self::trailing_parameter_is_empty_pattern(
                                                    ast, node,
                                                ))
                                        {
                                            let stamp = scope_cache.recorded_deep_stamp(node);
                                            candidates.push((node, stamp));
                                        }
                                    }
                                    continue;
                                }
                                if node.is_function(ast) {
                                    if node.get_length(ast) > MAX_LEAF_CHARS
                                        || fn_depth.contains_key(&node)
                                    {
                                        continue;
                                    }
                                    let stamp = scope_cache.recorded_deep_stamp(node);
                                    let parent = node.get_parent(ast);
                                    let nvu = Self::function_name_value_used_ast(ast, node);
                                    let already_valid = summaries.get(&node).is_some_and(|slot| {
                                        let s = &slot.summary;
                                        s.flags == flags
                                            && s.parent == parent
                                            && s.name_value_used == nvu
                                            && if s.reads_flags {
                                                s.stamp == stamp
                                            } else {
                                                s.stamp.structural_eq(stamp)
                                            }
                                    });
                                    if already_valid {
                                        continue;
                                    }
                                    stack.push((node, true));
                                    depth_stack.push(0);
                                }
                                let mut c = node.get_first_child(ast);
                                while let Some(ch) = c {
                                    stack.push((ch, false));
                                    c = ch.get_next(ast);
                                }
                            }
                        }
                    }
                }
                // Narrow flag-only invalidations: re-evaluate the 1..32 recorded flag checks
                // directly on unchanged-structure functions and refresh `stamp` in place when
                // no queried decision actually changed.
                for (f, stamp) in flag_candidates {
                    let checks = compiler
                        .remove_unused_code_cache
                        .summaries
                        .get(&f)
                        .map(|slot| Arc::clone(&slot.summary));
                    if let Some(summary) = checks {
                        let holds = self.flag_checks_hold(compiler, &summary.flag_checks);
                        drop(summary);
                        if holds {
                            if let Some(slot) =
                                compiler.remove_unused_code_cache.summaries.get_mut(&f)
                            {
                                Arc::make_mut(&mut slot.summary).stamp = stamp;
                                slot.validated_epoch = valid_epoch;
                            }
                        } else if !self.remove_globals
                            || !Self::trailing_parameter_is_empty_pattern(&compiler.ast, f)
                        {
                            candidates.push((f, stamp));
                        }
                    }
                }
                let total = candidates.len();
                let mut waves: Vec<Vec<(NodeId, DeepFunctionStamp)>> = Vec::new();
                for (f, stamp) in candidates {
                    let d = fn_depth.get(&f).copied().unwrap_or(0) as usize;
                    if waves.len() <= d {
                        waves.resize_with(d + 1, Vec::new);
                    }
                    waves[d].push((f, stamp));
                }
                Some((waves, total))
            } else {
                None
            }
        } else {
            None
        };

        // Fast exit on quiet later runs without touching polyfills or spawning workers.
        let est_nodes = compiler.estimated_program_nodes();
        if let Some((_, total)) = &changed_waves {
            if *total == 0 {
                compiler.remove_unused_code_cache.prefill_flags = Some(flags);
                compiler.remove_unused_code_cache.prefill_mark = Some(now_mark);
                return;
            }
            if mode != ParallelPrefillMode::Verify {
                let ast: &Ast = compiler;
                let capped_chars: usize = changed_waves
                    .as_ref()
                    .unwrap()
                    .0
                    .iter()
                    .flatten()
                    .map(|&(f, _)| (f.get_length(ast).max(0) as usize).min(32_000))
                    .sum();
                if *total < 64 || capped_chars < 64_000 || est_nodes < 50_000 {
                    compiler.remove_unused_code_cache.prefill_flags = Some(flags);
                    compiler.remove_unused_code_cache.prefill_mark = Some(now_mark);
                    return;
                }
            }
        }

        // Collect polyfill keys from previous runs + top-level `$jscomp.polyfill(...)` statements
        // and assign stable `u128` bits from `polyfill_universe`.
        let mut polyfill_bits: LookupMap<JsString, u128> = LookupMap::default();
        let mut polyfill_key_mask = 0u64;
        if self.remove_unused_polyfills {
            let mut top_keys: Vec<(JsString, bool)> = Vec::new();
            {
                let ast: &Ast = compiler;
                let mut script = root.get_first_child(ast);
                while let Some(s) = script {
                    collect_top_level_polyfills(ast, s, &mut top_keys);
                    script = s.get_next(ast);
                }
            }
            for (key, is_iterator) in top_keys {
                let Some(bit) = compiler.remove_unused_code_cache.polyfill_bit(&key) else {
                    self.polyfill_mask_overflow = true;
                    return;
                };
                if is_iterator {
                    compiler.remove_unused_code_cache.iterator_polyfill_bits |= bit;
                }
            }
            for (idx, key) in compiler
                .remove_unused_code_cache
                .polyfill_universe
                .iter()
                .enumerate()
            {
                if idx >= 128 {
                    self.polyfill_mask_overflow = true;
                    return;
                }
                let bit = 1u128 << idx;
                polyfill_key_mask |= 1u64 << (key.hash_code() as u32 & 63);
                polyfill_bits.insert(key.clone(), bit);
            }
        }

        let has_let_const =
            compiler.ast.has_seen_token(Token::LET) || compiler.ast.has_seen_token(Token::CONST);
        if let Some((waves, _)) = changed_waves {
            let saw_nested_polyfill = AtomicBool::new(false);
            let discovered_polyfills: std::sync::Mutex<Vec<JsString>> =
                std::sync::Mutex::new(Vec::new());
            for mut fns in waves {
                if fns.is_empty() {
                    continue;
                }
                let wave_chars: usize = {
                    let ast: &Ast = compiler;
                    // Longest-processing-time-first for balanced worker tails.
                    fns.sort_unstable_by_key(|b| std::cmp::Reverse(b.0.get_length(ast)));
                    fns.iter()
                        .map(|&(f, _)| f.get_length(ast).max(0) as usize)
                        .sum()
                };
                let threads = if mode == ParallelPrefillMode::Verify {
                    parallel_thread_count(fns.len(), 1, 8).max(1)
                } else if fns.len() < 16 || wave_chars < 64_000 {
                    1
                } else {
                    crate::parallel_parse::parallel_thread_count_for_chars(
                        fns.len(),
                        16,
                        wave_chars,
                        64_000,
                        8,
                    )
                };
                // Group changed functions into small work-stealing chunks while keeping one
                // persistent `LeafSimScratch` + `new_props` table per worker thread.
                let chunk_size = if threads <= 1 {
                    fns.len()
                } else {
                    (fns.len() / (threads * 4)).clamp(4, 64)
                };
                let chunks: Vec<&[(NodeId, DeepFunctionStamp)]> = fns.chunks(chunk_size).collect();
                let batches: Vec<PrecomputedBatch> = {
                    let ctx = SharedCtx {
                        ast: &compiler.ast,
                        ast_analyzer: &self.ast_analyzer,
                        accessor_summary: &accessor_summary,
                        coding_convention: compiler.get_coding_convention(),
                        extern_properties: &self.extern_properties,
                        polyfill_bits: &polyfill_bits,
                        polyfill_key_mask,
                        iterator_polyfill_bits: if self.disambiguate_properties {
                            compiler.remove_unused_code_cache.iterator_polyfill_bits
                        } else {
                            0
                        },
                        polyfill_summary_refs: self.use_polyfill_summary_refs(),
                        prop_universe: &compiler.remove_unused_code_cache.prop_universe,
                        prop_lookup: &compiler.remove_unused_code_cache.prop_lookup,
                        summaries: &compiler.remove_unused_code_cache.summaries,
                        flags,
                        nested_enabled: *NESTED_LEAF_RECORDING,
                        tracks_removable_properties: self.tracks_removable_properties(),
                        remove_local_vars: self.remove_local_vars,
                        remove_globals: self.remove_globals,
                        remove_unused_this_properties: self.remove_unused_this_properties,
                        remove_unused_polyfills: self.remove_unused_polyfills,
                        assume_getters_are_pure: self.assume_getters_are_pure,
                        has_let_const,
                    };
                    let scope_cache = &compiler.syntactic_scope_cache;
                    let empty_local: Vec<PrecomputedLeaf> = Vec::new();
                    let empty_map: LookupMap<NodeId, usize> = LookupMap::default();
                    run_scoped_with_state(
                        "closure-ruc-leaf",
                        threads,
                        &chunks,
                        || (Vec::new(), IndexSet::default(), LeafSimScratch::default()),
                        |(leaves, new_props, scratch), _, chunk| {
                            for &(f, st) in *chunk {
                                if let Some(leaf) = summarize_leaf(
                                    &ctx,
                                    scope_cache,
                                    &empty_local,
                                    &empty_map,
                                    new_props,
                                    scratch,
                                    f,
                                    st,
                                    &saw_nested_polyfill,
                                    Some(&discovered_polyfills),
                                ) {
                                    leaves.push(leaf);
                                }
                            }
                        },
                        |(leaves, new_props, _)| PrecomputedBatch { leaves, new_props },
                    )
                };
                if saw_nested_polyfill.load(Ordering::Relaxed) {
                    return;
                }
                commit_precomputed_batches(compiler, flags, valid_epoch, batches);
            }
        } else {
            // Full run (Run 1 or flags/environment reset): partition scripts/statements/sub-IIFE
            // bodies into balanced chunks in parallel.
            let ast: &Ast = compiler;
            let mut work_units: Vec<WorkUnit> = Vec::new();
            let mut total_chars = 0usize;
            let mut script = root.get_first_child(ast);
            while let Some(s) = script {
                let len = s.get_length(ast).max(0) as usize;
                total_chars += len;
                if len >= WORK_UNIT_SPLIT_CHARS {
                    let container = s
                        .get_first_child(ast)
                        .filter(|c| c.is_module_body(ast))
                        .unwrap_or(s);
                    push_sibling_chunks(ast, container.get_first_child(ast), &mut work_units, 0);
                } else {
                    work_units.push(WorkUnit {
                        first: s,
                        count: 1,
                        weight: len.min(u32::MAX as usize) as u32,
                    });
                }
                script = s.get_next(ast);
            }
            work_units.sort_unstable_by_key(|u| std::cmp::Reverse(u.weight));

            let threads = if mode == ParallelPrefillMode::Verify {
                parallel_thread_count(work_units.len(), 1, 8).max(1)
            } else if total_chars < 1_000_000 {
                1
            } else {
                crate::parallel_parse::parallel_thread_count_for_chars(
                    work_units.len(),
                    4,
                    total_chars,
                    500_000,
                    8,
                )
            };
            if mode != ParallelPrefillMode::Verify && threads < 2 {
                return;
            }
            if work_units.is_empty() {
                return;
            }

            // Allow one retry if workers discover nested `$jscomp.polyfill(...)` keys that were
            // not direct top-level statements: add those keys to `polyfill_universe` and re-scan.
            let mut completed_batches: Option<Vec<PrecomputedBatch>> = None;
            for attempt in 0..2 {
                let saw_nested_polyfill = AtomicBool::new(false);
                let discovered_polyfills: std::sync::Mutex<Vec<JsString>> =
                    std::sync::Mutex::new(Vec::new());
                let batches = {
                    let ctx = SharedCtx {
                        ast: &compiler.ast,
                        ast_analyzer: &self.ast_analyzer,
                        accessor_summary: &accessor_summary,
                        coding_convention: compiler.get_coding_convention(),
                        extern_properties: &self.extern_properties,
                        polyfill_bits: &polyfill_bits,
                        polyfill_key_mask,
                        iterator_polyfill_bits: if self.disambiguate_properties {
                            compiler.remove_unused_code_cache.iterator_polyfill_bits
                        } else {
                            0
                        },
                        polyfill_summary_refs: self.use_polyfill_summary_refs(),
                        prop_universe: &compiler.remove_unused_code_cache.prop_universe,
                        prop_lookup: &compiler.remove_unused_code_cache.prop_lookup,
                        summaries: &compiler.remove_unused_code_cache.summaries,
                        flags,
                        nested_enabled: *NESTED_LEAF_RECORDING,
                        tracks_removable_properties: self.tracks_removable_properties(),
                        remove_local_vars: self.remove_local_vars,
                        remove_globals: self.remove_globals,
                        remove_unused_this_properties: self.remove_unused_this_properties,
                        remove_unused_polyfills: self.remove_unused_polyfills,
                        assume_getters_are_pure: self.assume_getters_are_pure,
                        has_let_const,
                    };
                    let scope_cache = &compiler.syntactic_scope_cache;
                    run_scoped_with_state(
                        "closure-ruc-leaf",
                        threads,
                        &work_units,
                        WorkUnitWorkerState::default,
                        |state, _, &unit| {
                            if !saw_nested_polyfill.load(Ordering::Relaxed) {
                                summarize_work_unit_into(
                                    &ctx,
                                    scope_cache,
                                    unit,
                                    state,
                                    &saw_nested_polyfill,
                                    &discovered_polyfills,
                                );
                            }
                        },
                        |state| PrecomputedBatch {
                            leaves: state.leaves,
                            new_props: state.new_props,
                        },
                    )
                };
                if !saw_nested_polyfill.load(Ordering::Relaxed) {
                    completed_batches = Some(batches);
                    break;
                }
                let discovered = discovered_polyfills.into_inner().unwrap();
                if attempt == 1 || discovered.is_empty() {
                    return;
                }
                for key in discovered {
                    if let Some(bit) = compiler.remove_unused_code_cache.polyfill_bit(&key) {
                        polyfill_key_mask |= 1u64 << (key.hash_code() as u32 & 63);
                        polyfill_bits.insert(key, bit);
                    } else {
                        self.polyfill_mask_overflow = true;
                        return;
                    }
                }
            }
            let Some(batches) = completed_batches else {
                return;
            };
            commit_precomputed_batches(compiler, flags, valid_epoch, batches);
        }

        compiler.remove_unused_code_cache.prefill_flags = Some(flags);
        compiler.remove_unused_code_cache.prefill_mark = Some(now_mark);
        self.grow_dense_prop_tables(&compiler.remove_unused_code_cache);
    }

    /// Rust-only (performance divergence): verifies changed functions covered by a previous
    /// `CleanRun` in parallel on `&Ast` via `summarize_leaf`, returning `None` if any function's
    /// contribution changed, or `Some(fallback)` for functions outside `summarize_leaf`'s subset
    /// that must be verified serially with `verifier.verify_contribution`.
    pub(super) fn verify_clean_contributions_parallel(
        &self,
        compiler: &mut AbstractCompiler,
        root: NodeId,
        clean: &mut CleanRun,
        candidates: &[NodeId],
    ) -> Option<Vec<NodeId>> {
        let mode = *PARALLEL_PREFILL_MODE;
        if mode == ParallelPrefillMode::Off {
            return Some(candidates.to_vec());
        }
        let Some(accessor_summary) = compiler.get_accessor_summary().cloned() else {
            return Some(candidates.to_vec());
        };
        let flags = self.flags_bits();
        let mut polyfill_bits: LookupMap<JsString, u128> = LookupMap::default();
        let mut polyfill_key_mask = 0u64;
        if self.remove_unused_polyfills {
            let mut top_keys: Vec<(JsString, bool)> = Vec::new();
            {
                let ast: &Ast = compiler;
                let mut script = root.get_first_child(ast);
                while let Some(s) = script {
                    collect_top_level_polyfills(ast, s, &mut top_keys);
                    script = s.get_next(ast);
                }
            }
            for (key, is_iterator) in top_keys {
                let Some(bit) = compiler.remove_unused_code_cache.polyfill_bit(&key) else {
                    return Some(candidates.to_vec());
                };
                if is_iterator {
                    compiler.remove_unused_code_cache.iterator_polyfill_bits |= bit;
                }
            }
            for (idx, key) in compiler
                .remove_unused_code_cache
                .polyfill_universe
                .iter()
                .enumerate()
            {
                if idx >= 128 {
                    return Some(candidates.to_vec());
                }
                let bit = 1u128 << idx;
                polyfill_key_mask |= 1u64 << (key.hash_code() as u32 & 63);
                polyfill_bits.insert(key.clone(), bit);
            }
        }

        let cand_chars: usize = {
            let ast: &Ast = compiler;
            candidates
                .iter()
                .map(|&f| f.get_length(ast).max(0) as usize)
                .sum()
        };
        let threads = if mode == ParallelPrefillMode::Verify {
            parallel_thread_count(candidates.len(), 1, 8).max(1)
        } else if candidates.len() < 16 || cand_chars < 64_000 {
            1
        } else {
            crate::parallel_parse::parallel_thread_count_for_chars(
                candidates.len(),
                16,
                cand_chars,
                64_000,
                8,
            )
        };

        let valid_epoch = Self::sync_summary_stamps(compiler);
        let has_let_const =
            compiler.ast.has_seen_token(Token::LET) || compiler.ast.has_seen_token(Token::CONST);
        let ctx = SharedCtx {
            ast: &compiler.ast,
            ast_analyzer: &self.ast_analyzer,
            accessor_summary: &accessor_summary,
            coding_convention: compiler.get_coding_convention(),
            extern_properties: &clean.extern_properties,
            polyfill_bits: &polyfill_bits,
            polyfill_key_mask,
            iterator_polyfill_bits: if self.disambiguate_properties {
                compiler.remove_unused_code_cache.iterator_polyfill_bits
            } else {
                0
            },
            polyfill_summary_refs: self.use_polyfill_summary_refs(),
            prop_universe: &compiler.remove_unused_code_cache.prop_universe,
            prop_lookup: &compiler.remove_unused_code_cache.prop_lookup,
            summaries: &compiler.remove_unused_code_cache.summaries,
            flags,
            nested_enabled: *NESTED_LEAF_RECORDING,
            tracks_removable_properties: self.tracks_removable_properties(),
            remove_local_vars: self.remove_local_vars,
            remove_globals: self.remove_globals,
            remove_unused_this_properties: self.remove_unused_this_properties,
            remove_unused_polyfills: self.remove_unused_polyfills,
            assume_getters_are_pure: self.assume_getters_are_pure,
            has_let_const,
        };
        let scope_cache = &compiler.syntactic_scope_cache;
        let saw_nested_polyfill = AtomicBool::new(false);
        let any_mismatch = AtomicBool::new(false);
        let covered = &clean.covered;
        let clean_pinned = &clean.pinned;
        let empty_local: Vec<PrecomputedLeaf> = Vec::new();
        let empty_map: LookupMap<NodeId, usize> = LookupMap::default();

        let batches = run_scoped_with_state(
            "closure-ruc-clean",
            threads,
            candidates,
            || {
                (
                    Vec::<(usize, CleanVerifyOutcome)>::new(),
                    IndexSet::<JsString>::default(),
                    LeafSimScratch::default(),
                )
            },
            |(out, new_props, scratch), idx, &function| {
                if any_mismatch.load(Ordering::Relaxed)
                    || saw_nested_polyfill.load(Ordering::Relaxed)
                {
                    return;
                }
                let Some(old) = covered.get(&function) else {
                    return;
                };
                if old.name_non_local
                    || old.required_used_polyfills != 0
                    || old.polyfill_replay_bits != 0
                    || (ctx.remove_globals
                        && RemoveUnusedCode::trailing_parameter_is_empty_pattern(ctx.ast, function))
                    || !function_has_standard_enclosing_scope(ctx.ast, root, function)
                {
                    out.push((idx, CleanVerifyOutcome::Fallback(function)));
                    return;
                }
                let stamp = scope_cache.recorded_deep_stamp(function);
                new_props.clear();
                let Some(leaf) = summarize_leaf(
                    &ctx,
                    scope_cache,
                    &empty_local,
                    &empty_map,
                    new_props,
                    scratch,
                    function,
                    stamp,
                    &saw_nested_polyfill,
                    None,
                ) else {
                    out.push((idx, CleanVerifyOutcome::Fallback(function)));
                    return;
                };
                if new_props.is_empty()
                    && leaf_matches_clean_old(ctx.ast, ctx.prop_universe, clean_pinned, &leaf, old)
                {
                    out.push((idx, CleanVerifyOutcome::Matched(leaf)));
                } else {
                    any_mismatch.store(true, Ordering::Relaxed);
                    out.push((idx, CleanVerifyOutcome::Mismatch));
                }
            },
            |(out, _, _)| out,
        );

        if saw_nested_polyfill.load(Ordering::Relaxed) {
            return Some(candidates.to_vec());
        }
        if any_mismatch.load(Ordering::Relaxed) {
            return None;
        }
        let mut ordered: Vec<(usize, CleanVerifyOutcome)> = Vec::new();
        for batch in batches {
            ordered.extend(batch);
        }
        ordered.sort_unstable_by_key(|(idx, _)| *idx);
        let mut fallback: Vec<NodeId> = Vec::new();
        for (_, outcome) in ordered {
            match outcome {
                CleanVerifyOutcome::Mismatch => return None,
                CleanVerifyOutcome::Fallback(f) => fallback.push(f),
                CleanVerifyOutcome::Matched(leaf) => {
                    let has_req_non_removable_outer = leaf
                        .outer_vars
                        .iter()
                        .any(|&(_, f)| (f & OUTER_REQUIRES_NON_REMOVABLE) != 0);
                    let summary = Arc::new(LeafFunctionSummary {
                        stamp: leaf.stamp,
                        reads_flags: leaf.reads_flags,
                        flag_checks_overflow: leaf.flag_checks_overflow,
                        flag_checks: leaf.flag_checks,
                        prop_access_mask: leaf.prop_access_mask,
                        parent: leaf.parent,
                        has_name: leaf.has_name,
                        name_value_used: leaf.name_value_used,
                        name_non_local: leaf.name_non_local,
                        has_req_non_removable_outer,
                        flags,
                        polyfill_mask: u128::MAX,
                        required_used_polyfills: leaf.required_used_polyfills,
                        polyfill_replay_bits: leaf.polyfill_replay_bits,
                        polyfill_ref_bits: leaf.polyfill_ref_bits,
                        polyfill_ref_nodes: leaf.polyfill_ref_nodes,
                        outer_vars: leaf.outer_vars,
                        pinned_props: leaf.pinned_props,
                        required_pinned_props: leaf.required_pinned_props,
                        staged: None,
                    });
                    clean.covered.insert(leaf.function, Arc::clone(&summary));
                    compiler
                        .remove_unused_code_cache
                        .summaries
                        .insert(leaf.function, SummarySlot::new(summary, valid_epoch));
                }
            }
        }
        Some(fallback)
    }
}

enum CleanVerifyOutcome {
    Matched(PrecomputedLeaf),
    Mismatch,
    Fallback(NodeId),
}

fn function_has_standard_enclosing_scope(ast: &Ast, root: NodeId, function: NodeId) -> bool {
    let mut cur = function;
    while let Some(parent) = cur.get_parent(ast) {
        if parent == root {
            return true;
        }
        match parent.get_token(ast) {
            Token::BLOCK | Token::SWITCH_BODY
                if parent
                    .get_parent(ast)
                    .is_some_and(|gp| gp.is_class_members(ast)) =>
            {
                return false;
            }
            Token::CLASS if parent.get_last_child(ast) != Some(cur) => {
                return false;
            }
            _ => {}
        }
        cur = parent;
    }
    false
}

fn leaf_matches_clean_old(
    ast: &Ast,
    prop_universe: &IndexSet<JsString>,
    clean_pinned: &LookupSet<JsString>,
    leaf: &PrecomputedLeaf,
    old: &LeafFunctionSummary,
) -> bool {
    if leaf.name_non_local != old.name_non_local
        || leaf.required_used_polyfills != old.required_used_polyfills
        || leaf.outer_vars.len() != old.outer_vars.len()
        || leaf.pinned_props.len() != old.pinned_props.len()
        || leaf.required_pinned_props.len() != old.required_pinned_props.len()
    {
        return false;
    }
    if !leaf
        .required_pinned_props
        .iter()
        .all(|&id| id & NEW_PROP_BIT == 0 && clean_pinned.contains(&prop_universe[id as usize]))
    {
        return false;
    }
    if !leaf.pinned_props.is_empty() {
        let mut old_pinned: LookupSet<u32> = LookupSet::with_capacity(old.pinned_props.len());
        for &id in &old.pinned_props {
            old_pinned.insert(id);
        }
        if old_pinned.len() != leaf.pinned_props.len()
            || !leaf.pinned_props.iter().all(|id| old_pinned.contains(id))
        {
            return false;
        }
    }
    if !leaf.required_pinned_props.is_empty() {
        let mut old_req: LookupSet<u32> = LookupSet::with_capacity(old.required_pinned_props.len());
        for &id in &old.required_pinned_props {
            old_req.insert(id);
        }
        if old_req.len() != leaf.required_pinned_props.len()
            || !leaf
                .required_pinned_props
                .iter()
                .all(|id| old_req.contains(id))
        {
            return false;
        }
    }
    if !leaf.outer_vars.is_empty() {
        let mut old_outer: LookupSet<(&JsString, u8)> =
            LookupSet::with_capacity(old.outer_vars.len());
        for &(node, flags) in &old.outer_vars {
            old_outer.insert((node.get_string_ref(ast), flags));
        }
        if old_outer.len() != leaf.outer_vars.len()
            || !leaf
                .outer_vars
                .iter()
                .all(|&(node, flags)| old_outer.contains(&(node.get_string_ref(ast), flags)))
        {
            return false;
        }
    }
    true
}

const WORK_UNIT_SPLIT_CHARS: usize = 16_000;
const WORK_UNIT_CHUNK_CHARS: usize = 20_000;

#[derive(Clone, Copy)]
struct WorkUnit {
    first: NodeId,
    count: u32,
    weight: u32,
}

fn unwrap_iife_call(ast: &Ast, stmt: NodeId) -> Option<(NodeId, Option<NodeId>)> {
    let expr = match stmt.get_token(ast) {
        Token::EXPR_RESULT => stmt.get_first_child(ast)?,
        Token::VAR | Token::LET | Token::CONST => {
            let name = stmt.get_first_child(ast)?;
            if name.get_next(ast).is_some() || !name.is_name(ast) {
                return None;
            }
            name.get_first_child(ast)?
        }
        _ => return None,
    };
    let mut cur = expr;
    let mut assign_lhs = None;
    for _ in 0..3 {
        match cur.get_token(ast) {
            Token::NOT | Token::VOID | Token::POS | Token::NEG | Token::BITNOT => {
                cur = cur.get_first_child(ast)?;
            }
            Token::ASSIGN => {
                if assign_lhs.is_none() {
                    assign_lhs = cur.get_first_child(ast);
                }
                cur = cur.get_last_child(ast)?;
            }
            Token::CALL => return Some((cur, assign_lhs)),
            _ => return None,
        }
    }
    cur.is_call(ast).then_some((cur, assign_lhs))
}

fn callee_iife_function(ast: &Ast, callee: NodeId) -> Option<NodeId> {
    if callee.is_function(ast) {
        Some(callee)
    } else if callee.is_get_prop(ast) {
        let prop = callee.get_string_ref(ast);
        if prop == "call" || prop == "apply" {
            callee.get_first_child(ast).filter(|r| r.is_function(ast))
        } else {
            None
        }
    } else {
        None
    }
}

fn is_splittable_iife_fn(ast: &Ast, f: NodeId) -> bool {
    if (f.get_length(ast).max(0) as usize) < WORK_UNIT_SPLIT_CHARS {
        return false;
    }
    let Some(body) = f.get_last_child(ast).filter(|b| b.is_block(ast)) else {
        return false;
    };
    // Require at least 4 top-level body statements so a single giant leaf function is kept whole.
    body.get_first_child(ast)
        .and_then(|c| c.get_next(ast))
        .and_then(|c| c.get_next(ast))
        .and_then(|c| c.get_next(ast))
        .is_some()
}

fn can_split_giant_iife_stmt(ast: &Ast, stmt: NodeId) -> bool {
    let Some((call, _)) = unwrap_iife_call(ast, stmt) else {
        return false;
    };
    let Some(callee) = call.get_first_child(ast) else {
        return false;
    };
    let Some(callee_fn) = callee_iife_function(ast, callee) else {
        return false;
    };
    if is_splittable_iife_fn(ast, callee_fn) {
        return true;
    }
    let mut arg = callee.get_next(ast);
    while let Some(a) = arg {
        if a.is_function(ast) && is_splittable_iife_fn(ast, a) {
            return true;
        }
        arg = a.get_next(ast);
    }
    false
}

fn split_giant_iife_stmt(ast: &Ast, stmt: NodeId, out: &mut Vec<WorkUnit>, depth: u8) {
    let Some((call, assign_lhs)) = unwrap_iife_call(ast, stmt) else {
        return;
    };
    if let Some(lhs) = assign_lhs
        && !lhs.is_name(ast)
    {
        out.push(WorkUnit {
            first: lhs,
            count: 1,
            weight: (lhs.get_length(ast).max(0) as usize).min(u32::MAX as usize) as u32,
        });
    }
    let Some(callee) = call.get_first_child(ast) else {
        return;
    };
    let push_fn_or_split = |f: NodeId, orig: NodeId, out: &mut Vec<WorkUnit>| {
        if is_splittable_iife_fn(ast, f) {
            let paramlist = f.get_second_child(ast);
            if let Some(pl) = paramlist
                && pl.has_children(ast)
            {
                out.push(WorkUnit {
                    first: pl,
                    count: 1,
                    weight: (pl.get_length(ast).max(0) as usize).min(u32::MAX as usize) as u32,
                });
            }
            if let Some(body) = f.get_last_child(ast) {
                push_sibling_chunks(ast, body.get_first_child(ast), out, depth + 1);
            }
        } else {
            out.push(WorkUnit {
                first: orig,
                count: 1,
                weight: (orig.get_length(ast).max(0) as usize).min(u32::MAX as usize) as u32,
            });
        }
    };
    if let Some(callee_fn) = callee_iife_function(ast, callee) {
        push_fn_or_split(callee_fn, callee, out);
    } else {
        out.push(WorkUnit {
            first: callee,
            count: 1,
            weight: (callee.get_length(ast).max(0) as usize).min(u32::MAX as usize) as u32,
        });
    }
    let mut arg = callee.get_next(ast);
    while let Some(a) = arg {
        if a.is_function(ast) {
            push_fn_or_split(a, a, out);
        } else if !a.is_name(ast) && !a.is_this(ast) {
            out.push(WorkUnit {
                first: a,
                count: 1,
                weight: (a.get_length(ast).max(0) as usize).min(u32::MAX as usize) as u32,
            });
        }
        arg = a.get_next(ast);
    }
}

fn push_sibling_chunks(ast: &Ast, first_child: Option<NodeId>, out: &mut Vec<WorkUnit>, depth: u8) {
    let mut chunk_first: Option<NodeId> = None;
    let mut chunk_count: u32 = 0;
    let mut chunk_weight: usize = 0;
    let flush = |first: &mut Option<NodeId>,
                 count: &mut u32,
                 weight: &mut usize,
                 out: &mut Vec<WorkUnit>| {
        if let Some(f) = first.take() {
            out.push(WorkUnit {
                first: f,
                count: *count,
                weight: (*weight).min(u32::MAX as usize) as u32,
            });
            *count = 0;
            *weight = 0;
        }
    };
    let mut cur = first_child;
    while let Some(stmt) = cur {
        let len = stmt.get_length(ast).max(0) as usize;
        if len >= WORK_UNIT_SPLIT_CHARS && depth < 4 && can_split_giant_iife_stmt(ast, stmt) {
            flush(&mut chunk_first, &mut chunk_count, &mut chunk_weight, out);
            split_giant_iife_stmt(ast, stmt, out, depth);
            cur = stmt.get_next(ast);
            continue;
        }
        if len >= WORK_UNIT_CHUNK_CHARS {
            flush(&mut chunk_first, &mut chunk_count, &mut chunk_weight, out);
            out.push(WorkUnit {
                first: stmt,
                count: 1,
                weight: len.min(u32::MAX as usize) as u32,
            });
            cur = stmt.get_next(ast);
            continue;
        }
        if chunk_first.is_some() && chunk_weight + len > WORK_UNIT_CHUNK_CHARS {
            flush(&mut chunk_first, &mut chunk_count, &mut chunk_weight, out);
        }
        if chunk_first.is_none() {
            chunk_first = Some(stmt);
        }
        chunk_count += 1;
        chunk_weight += len.max(64);
        cur = stmt.get_next(ast);
    }
    flush(&mut chunk_first, &mut chunk_count, &mut chunk_weight, out);
}

fn extract_polyfill_key(ast: &Ast, call: NodeId) -> Option<(JsString, bool)> {
    if !(call.is_call(ast) || call.is_opt_chain_call(ast)) {
        return None;
    }
    let callee = call.get_first_child(ast)?;
    if !is_jscomp_polyfill(ast, callee) {
        return None;
    }
    let first_arg = callee.get_next(ast)?;
    if !first_arg.is_string_lit(ast) {
        return None;
    }
    let raw = first_arg.get_string_ref(ast).to_string_lossy();
    let is_typed_array = callee
        .get_string_ref(ast)
        .ends_with("polyfillTypedArrayMethod");
    let is_iterator = !is_typed_array && raw.starts_with("Iterator.prototype.");
    let key = if is_typed_array {
        JsString::from(raw.as_str())
    } else {
        JsString::from(raw.rsplit('.').next().unwrap_or(raw.as_str()))
    };
    Some((key, is_iterator))
}

fn collect_expr_polyfills(ast: &Ast, expr: NodeId, out_keys: &mut Vec<(JsString, bool)>) {
    if expr.is_comma(ast) {
        let mut c = expr.get_first_child(ast);
        while let Some(ch) = c {
            collect_expr_polyfills(ast, ch, out_keys);
            c = ch.get_next(ast);
        }
    } else if let Some(entry) = extract_polyfill_key(ast, expr) {
        out_keys.push(entry);
    }
}

fn collect_top_level_polyfills(ast: &Ast, script: NodeId, out_keys: &mut Vec<(JsString, bool)>) {
    let mut stmt = script.get_first_child(ast);
    while let Some(s) = stmt {
        if s.is_expr_result(ast)
            && let Some(expr) = s.get_first_child(ast)
        {
            collect_expr_polyfills(ast, expr, out_keys);
        }
        stmt = s.get_next(ast);
    }
}

fn is_top_level_expr_polyfill(ast: &Ast, call: NodeId) -> bool {
    let mut cur = call.get_parent(ast);
    while let Some(p) = cur {
        if p.is_comma(ast) {
            cur = p.get_parent(ast);
            continue;
        }
        return p.is_expr_result(ast) && p.get_parent(ast).is_some_and(|g| g.is_script(ast));
    }
    false
}

fn record_nested_polyfill_call(
    ctx: &SharedCtx<'_>,
    call: NodeId,
    saw_nested_polyfill: &AtomicBool,
    discovered_polyfills: Option<&std::sync::Mutex<Vec<JsString>>>,
) {
    if let Some((key, _)) = extract_polyfill_key(ctx.ast, call) {
        if ctx.polyfill_bits.contains_key(&key) {
            return;
        }
        if let Some(discovered) = discovered_polyfills {
            discovered.lock().unwrap().push(key);
        }
    }
    saw_nested_polyfill.store(true, Ordering::Relaxed);
}

#[derive(Default)]
struct WorkUnitWorkerState<'a> {
    leaves: Vec<PrecomputedLeaf>,
    new_props: IndexSet<JsString>,
    local_map: LookupMap<NodeId, usize>,
    scratch: LeafSimScratch<'a>,
    stack: Vec<(NodeId, bool)>,
}

fn summarize_work_unit_into<'a>(
    ctx: &'a SharedCtx<'a>,
    scope_cache: &'a SyntacticScopeCache,
    unit: WorkUnit,
    state: &mut WorkUnitWorkerState<'a>,
    saw_nested_polyfill: &AtomicBool,
    discovered_polyfills: &std::sync::Mutex<Vec<JsString>>,
) {
    let ast = ctx.ast;
    state.local_map.clear();
    let mut cur = Some(unit.first);
    for _ in 0..unit.count {
        let Some(node) = cur else {
            break;
        };
        state.stack.clear();
        state.stack.push((node, false));
        while let Some((n, is_exit)) = state.stack.pop() {
            if is_exit {
                let stamp = scope_cache.recorded_deep_stamp(n);
                let parent = n.get_parent(ast);
                let nvu = RemoveUnusedCode::function_name_value_used_ast(ast, n);
                let already_valid = ctx.summaries.get(&n).is_some_and(|slot| {
                    let s = &slot.summary;
                    s.flags == ctx.flags
                        && s.parent == parent
                        && s.name_value_used == nvu
                        && if s.reads_flags {
                            s.stamp == stamp
                        } else {
                            s.stamp.structural_eq(stamp)
                        }
                });
                if !already_valid
                    && (!ctx.remove_globals
                        || !RemoveUnusedCode::trailing_parameter_is_empty_pattern(ast, n))
                    && let Some(leaf) = summarize_leaf(
                        ctx,
                        scope_cache,
                        &state.leaves,
                        &state.local_map,
                        &mut state.new_props,
                        &mut state.scratch,
                        n,
                        stamp,
                        saw_nested_polyfill,
                        Some(discovered_polyfills),
                    )
                {
                    let idx = state.leaves.len();
                    state.local_map.insert(n, idx);
                    state.leaves.push(leaf);
                }
                continue;
            }
            let tok = n.get_token(ast);
            if tok == Token::FUNCTION {
                state.stack.push((n, true));
            } else if ctx.remove_unused_polyfills
                && (tok == Token::CALL || tok == Token::OPTCHAIN_CALL)
                && let Some(callee) = n.get_first_child(ast)
                && is_jscomp_polyfill(ast, callee)
                && !is_top_level_expr_polyfill(ast, n)
            {
                record_nested_polyfill_call(
                    ctx,
                    n,
                    saw_nested_polyfill,
                    Some(discovered_polyfills),
                );
                if saw_nested_polyfill.load(Ordering::Relaxed) {
                    return;
                }
            }
            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                // Childless leaf nodes (e.g. `NAME`, `NUMBER`, `STRINGLIT`, `THIS`) can never be
                // `FUNCTION`, `CALL`, or ancestors of one.
                if c.has_children(ast) {
                    state.stack.push((c, false));
                }
                child = c.get_next(ast);
            }
        }
        if saw_nested_polyfill.load(Ordering::Relaxed) {
            return;
        }
        cur = node.get_next(ast);
    }
}

enum NestedSummaryRef<'a, 'c> {
    Local(&'c PrecomputedLeaf),
    Cached(&'a LeafFunctionSummary),
}

struct LeafSim<'a, 'b, 'c> {
    ctx: &'a SharedCtx<'a>,
    scope_cache: &'a SyntacticScopeCache,
    local_leaves: &'c [PrecomputedLeaf],
    local_map: &'c LookupMap<NodeId, usize>,
    batch_new_props: &'b mut IndexSet<JsString>,
    scratch: &'b mut LeafSimScratch<'a>,
    in_body: bool,
    reads_flags: bool,
    flag_checks_overflow: bool,
    prop_access_mask: u64,
    required_used_polyfills: u128,
    polyfill_replay_bits: u128,
    polyfill_ref_bits: u128,
}

impl<'a, 'b, 'c> LeafSim<'a, 'b, 'c> {
    #[inline]
    fn polyfill_bit(&self, name: &JsString) -> Option<u128> {
        if self.ctx.remove_unused_polyfills
            && (self.ctx.polyfill_key_mask & (1u64 << (name.hash_code() as u32 & 63)) != 0)
        {
            self.ctx.polyfill_bits.get(name).copied()
        } else {
            None
        }
    }

    #[inline]
    fn may_match_polyfill(&self, name: &JsString) -> bool {
        self.polyfill_bit(name).is_some()
    }

    #[inline]
    fn record_flag_check(&mut self, node: NodeId, tag: u8) {
        self.reads_flags = true;
        if self.flag_checks_overflow {
            return;
        }
        for &(existing, existing_tag) in &self.scratch.flag_checks {
            if existing == node && existing_tag == tag {
                return;
            }
        }
        if self.scratch.flag_checks.len() >= MAX_FLAG_CHECKS {
            self.flag_checks_overflow = true;
            self.scratch.flag_checks.clear();
        } else {
            self.scratch.flag_checks.push((node, tag));
        }
    }

    /// Resolves a property name to its non-extern `u32` ID (`prop_universe` index or
    /// `batch_new_props` index tagged with `NEW_PROP_BIT`), or `None` if it is in
    /// `extern_properties`, using a batch-local per-worker `LookupMap<&'a JsString, u32>` cache.
    #[inline]
    fn resolve_prop_raw(&mut self, prop: &'a JsString) -> u32 {
        if let Some(&id) = self.ctx.prop_lookup.get(prop) {
            if id == PROP_EXTERN_BIT { u32::MAX } else { id }
        } else if self.ctx.extern_properties.contains(prop) {
            u32::MAX
        } else if let Some(id) = self.batch_new_props.get_index_of(prop) {
            (id as u32) | NEW_PROP_BIT
        } else {
            let (id, _) = self.batch_new_props.insert_full(prop.clone());
            (id as u32) | NEW_PROP_BIT
        }
    }

    #[inline]
    fn resolve_non_extern_prop(&mut self, prop: &'a JsString) -> Option<u32> {
        if let Some(&cached) = self.scratch.prop_cache.get(prop) {
            return (cached != u32::MAX).then_some(cached & PROP_ID_MASK);
        }
        let val = self.resolve_prop_raw(prop);
        self.scratch.prop_cache.insert(prop, val);
        (val != u32::MAX).then_some(val)
    }

    #[inline]
    fn resolve_non_extern_unexported_prop(&mut self, prop: &'a JsString) -> Option<u32> {
        if let Some(entry) = self.scratch.prop_cache.get_mut(prop) {
            let cached = *entry;
            if cached == u32::MAX {
                return None;
            }
            if (cached & PROP_EXPORTED_CHECKED_BIT) != 0 {
                return ((cached & PROP_EXPORTED_BIT) == 0).then_some(cached & PROP_ID_MASK);
            }
            let exported = self.ctx.coding_convention.is_exported(prop, false);
            *entry =
                cached | PROP_EXPORTED_CHECKED_BIT | if exported { PROP_EXPORTED_BIT } else { 0 };
            return (!exported).then_some(cached & PROP_ID_MASK);
        }
        let val = self.resolve_prop_raw(prop);
        if val == u32::MAX {
            self.scratch.prop_cache.insert(prop, u32::MAX);
            return None;
        }
        let exported = self.ctx.coding_convention.is_exported(prop, false);
        self.scratch.prop_cache.insert(
            prop,
            val | PROP_EXPORTED_CHECKED_BIT | if exported { PROP_EXPORTED_BIT } else { 0 },
        );
        (!exported).then_some(val)
    }

    #[inline]
    fn record_polyfill_ref(
        &mut self,
        node: NodeId,
        bit: u128,
        is_complete_unguarded: bool,
    ) -> bool {
        if is_complete_unguarded && (self.polyfill_ref_bits & bit) != 0 {
            return true;
        }
        if !self
            .scratch
            .polyfill_ref_nodes
            .iter()
            .any(|&(n, _)| n == node)
        {
            if self.scratch.polyfill_ref_nodes.len() >= MAX_LEAF_POLYFILL_REFS {
                return false;
            }
            self.scratch.polyfill_ref_nodes.push((node, bit));
        }
        self.polyfill_replay_bits |= bit;
        if is_complete_unguarded {
            self.polyfill_ref_bits |= bit;
        }
        true
    }

    fn lookup_nested_summary(&self, f: NodeId) -> Option<NestedSummaryRef<'a, 'c>> {
        if !self.ctx.nested_enabled {
            return None;
        }
        if let Some(&idx) = self.local_map.get(&f) {
            let leaf = &self.local_leaves[idx];
            if !leaf.name_non_local {
                return Some(NestedSummaryRef::Local(leaf));
            }
            return None;
        }
        let s = &self.ctx.summaries.get(&f)?.summary;
        let ast = self.ctx.ast;
        let stamp = self.scope_cache.recorded_deep_stamp(f);
        let stamp_ok = if s.reads_flags {
            s.stamp == stamp
        } else {
            s.stamp.structural_eq(stamp)
        };
        if s.flags == self.ctx.flags
            && s.polyfill_mask == u128::MAX
            && !s.name_non_local
            && s.parent == f.get_parent(ast)
            && (!s.has_name
                || s.name_value_used == RemoveUnusedCode::function_name_value_used_ast(ast, f))
            && stamp_ok
        {
            Some(NestedSummaryRef::Cached(s))
        } else {
            None
        }
    }

    #[inline]
    fn resolve_local(&self, scope_idx: usize, name: &JsString) -> Option<usize> {
        let hash = name.hash_code() as u32;
        let scope = &self.scratch.scopes[scope_idx];
        if let Some(v) = scope.get(name, hash) {
            return Some(v);
        }
        let mut cur = scope.parent;
        while let Some(idx) = cur {
            let s = &self.scratch.scopes[idx];
            if let Some(v) = s.get(name, hash) {
                return Some(v);
            }
            cur = s.parent;
        }
        None
    }

    fn record_outer(&mut self, name_node: NodeId, flags: u8) -> bool {
        let name = name_node.get_string_ref(self.ctx.ast);
        if name == &*ARGUMENTS_JS_STR {
            return false;
        }
        let hash = name.hash_code() as u32;
        for (existing_h, existing, _, existing_flags) in &mut self.scratch.outer_vars {
            if *existing_h == hash && *existing == name {
                *existing_flags |= flags;
                return true;
            }
        }
        if self.scratch.outer_vars.len() >= MAX_LEAF_OUTER_VARS {
            return false;
        }
        self.scratch.outer_vars.push((hash, name, name_node, flags));
        true
    }

    #[inline]
    fn pin_prop(&mut self, prop: &'a JsString) {
        if self.ctx.tracks_removable_properties
            && let Some(id) = self.resolve_non_extern_prop(prop)
        {
            self.scratch.pinned_props.insert(id, self.in_body);
        }
    }

    #[inline]
    fn pin_prop_id(&mut self, id: u32) {
        if self.ctx.tracks_removable_properties {
            self.scratch.pinned_props.insert(id, false);
        }
    }

    #[inline]
    fn require_pinned_prop_id(&mut self, id: u32) {
        if self.ctx.tracks_removable_properties {
            self.scratch.required_pinned_props.insert(id);
        }
    }

    fn mark_local_not_removable(&mut self, idx: usize) {
        let lv = &mut self.scratch.locals[idx];
        if lv.is_removable {
            lv.is_removable = false;
            let conts = std::mem::take(&mut lv.continuations);
            let props = std::mem::take(&mut lv.deferred_props);
            match conts {
                SimPending::Empty => {}
                SimPending::One(cont) => self.scratch.worklist.push_back(cont),
                SimPending::Many(vec) => {
                    for cont in vec {
                        self.scratch.worklist.push_back(cont);
                    }
                }
            }
            for prop_id in props {
                self.scratch.pinned_props.insert(prop_id, self.in_body);
            }
        }
    }

    #[inline]
    fn may_have_side_effects(&mut self, node: NodeId) -> Option<bool> {
        let ast = self.ctx.ast;
        match node.get_token(ast) {
            Token::NUMBER
            | Token::STRINGLIT
            | Token::TRUE
            | Token::FALSE
            | Token::NULL
            | Token::THIS
            | Token::BIGINT => return Some(false),
            Token::NAME => return Some(node.has_children(ast)),
            Token::FUNCTION => return Some(NodeUtil::is_function_declaration(ast, node)),
            _ => {}
        }
        let reads_call = expr_reads_call_flags(ast, node);
        let res = if node.is_call(ast)
            && let Some(info) = node.get_jsdoc_info_ref(ast)
            && info.is_pure_or_break_my_code()
        {
            false
        } else {
            if self.ctx.ast_analyzer.uses_types_for_local_optimization()
                && subtree_has_uncolored_jstype(ast, node)
            {
                return None;
            }
            let mut cx = TypedAstAnalyzerContext {
                ast,
                type_registry: None,
            };
            self.ctx.ast_analyzer.may_have_side_effects(&mut cx, node)
        };
        if reads_call {
            self.record_flag_check(node, u8::from(res));
        }
        Some(res)
    }

    fn consider_accessor(&mut self, getprop: NodeId, usage: PropertyAccessKind) -> bool {
        let prop_name = getprop.get_string_ref(self.ctx.ast);
        let recorded = self.ctx.accessor_summary.get_kind(prop_name);
        if (recorded.has_getter() && usage.has_getter() && !self.ctx.assume_getters_are_pure)
            || (recorded.has_setter() && usage.has_setter())
        {
            self.pin_prop(prop_name);
            return true;
        }
        false
    }

    fn sim_nested_function(&mut self, n: NodeId, scope_idx: usize) -> Option<()> {
        let ast = self.ctx.ast;
        let nested = self.lookup_nested_summary(n)?;
        let (
            reads_flags,
            flag_checks_overflow,
            flag_checks,
            prop_access_mask,
            required_used_polyfills,
            nested_polyfill_ref_bits,
            nested_polyfill_ref_nodes,
            outer_vars,
            pinned_props,
            required_pinned_props,
        ) = match nested {
            NestedSummaryRef::Local(leaf) => (
                leaf.reads_flags,
                leaf.flag_checks_overflow,
                &leaf.flag_checks[..],
                leaf.prop_access_mask,
                leaf.required_used_polyfills,
                leaf.polyfill_ref_bits,
                &leaf.polyfill_ref_nodes[..],
                &leaf.outer_vars[..],
                &leaf.pinned_props[..],
                &leaf.required_pinned_props[..],
            ),
            NestedSummaryRef::Cached(s) => (
                s.reads_flags,
                s.flag_checks_overflow,
                &s.flag_checks[..],
                s.prop_access_mask,
                s.required_used_polyfills,
                s.polyfill_ref_bits,
                &s.polyfill_ref_nodes[..],
                &s.outer_vars[..],
                &s.pinned_props[..],
                &s.required_pinned_props[..],
            ),
        };
        if reads_flags {
            if flag_checks_overflow {
                self.reads_flags = true;
                self.flag_checks_overflow = true;
                self.scratch.flag_checks.clear();
            } else {
                for &(node, tag) in flag_checks {
                    self.record_flag_check(node, tag);
                }
                self.reads_flags = true;
            }
        }
        self.prop_access_mask |= prop_access_mask;
        self.required_used_polyfills |= required_used_polyfills;
        for &(ref_node, bit) in nested_polyfill_ref_nodes {
            let complete = (nested_polyfill_ref_bits & bit) != 0;
            if !self.record_polyfill_ref(ref_node, bit, complete) {
                return None;
            }
        }
        let prev_in_body = std::mem::replace(&mut self.in_body, false);
        for &(name_node, outer_flags) in outer_vars {
            let name = name_node.get_string_ref(ast);
            if let Some(idx) = self.resolve_local(scope_idx, name) {
                if outer_flags & OUTER_REQUIRES_NON_REMOVABLE != 0
                    && self.scratch.locals[idx].is_removable
                {
                    // A nested function with `OUTER_REQUIRES_NON_REMOVABLE` on a local of this
                    // enclosing function can only hit when that local is non-removable; if the
                    // local is still removable here, our enclosing function must abort and fall
                    // back.
                    self.in_body = prev_in_body;
                    return None;
                }
                if outer_flags & OUTER_MARK_NOT_REMOVABLE != 0 {
                    self.mark_local_not_removable(idx);
                }
            } else if !self.record_outer(name_node, outer_flags) {
                self.in_body = prev_in_body;
                return None;
            }
        }
        self.in_body = prev_in_body;
        for &prop_id in pinned_props {
            self.pin_prop_id(prop_id);
        }
        for &prop_id in required_pinned_props {
            self.scratch.required_pinned_props.insert(prop_id);
        }
        Some(())
    }

    fn sim_children(&mut self, n: NodeId, scope_idx: usize) -> Option<()> {
        let ast = self.ctx.ast;
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            if !is_noop_leaf_token(c.get_token(ast)) {
                self.sim_node(c, scope_idx)?;
            }
            child = c.get_next(ast);
        }
        Some(())
    }

    fn sim_node(&mut self, n: NodeId, scope_idx: usize) -> Option<()> {
        let ast = self.ctx.ast;
        match n.get_token(ast) {
            Token::FUNCTION => {
                if NodeUtil::is_function_declaration(ast, n) {
                    let fn_name_node = n.get_first_child(ast).unwrap();
                    let idx = self.resolve_local(scope_idx, fn_name_node.get_string_ref(ast))?;
                    let lv = &mut self.scratch.locals[idx];
                    if lv.had_named_prop_assign && self.ctx.remove_unused_this_properties {
                        return None;
                    }
                    lv.has_function_literal = true;
                    lv.has_removables = true;
                    if lv.is_removable {
                        lv.continuations.push(SimWork::FunctionDecl(n, scope_idx));
                    } else {
                        self.scratch
                            .worklist
                            .push_back(SimWork::FunctionDecl(n, scope_idx));
                    }
                    Some(())
                } else {
                    self.sim_nested_function(n, scope_idx)
                }
            }
            Token::INSTANCEOF => {
                let lhs = n.get_first_child(ast).unwrap();
                let rhs = lhs.get_next(ast).unwrap();
                self.sim_node(lhs, scope_idx)?;
                if rhs.is_name(ast) {
                    let name = rhs.get_string_ref(ast);
                    if name == &*ARGUMENTS_JS_STR {
                        return None;
                    }
                    if let Some(idx) = self.resolve_local(scope_idx, name) {
                        let lv = &mut self.scratch.locals[idx];
                        lv.has_removables = true;
                        lv.requires_local_literal = true;
                        if lv.has_non_local {
                            self.mark_local_not_removable(idx);
                        }
                    } else if !self.record_outer(rhs, OUTER_REQUIRES_NON_REMOVABLE) {
                        return None;
                    }
                    Some(())
                } else {
                    self.sim_node(rhs, scope_idx)
                }
            }
            Token::CATCH => {
                let catch_scope = *self.scratch.block_scopes.get(&n)?;
                let exc = n.get_first_child(ast).unwrap();
                let block = exc.get_next(ast).unwrap();
                if exc.is_name(ast) {
                    let idx = self.resolve_local(catch_scope, exc.get_string_ref(ast))?;
                    self.mark_local_not_removable(idx);
                }
                self.sim_node(block, catch_scope)
            }
            Token::ASSIGN => self.sim_assign(n, scope_idx),
            Token::ASSIGN_BITOR
            | Token::ASSIGN_BITXOR
            | Token::ASSIGN_BITAND
            | Token::ASSIGN_LSH
            | Token::ASSIGN_RSH
            | Token::ASSIGN_URSH
            | Token::ASSIGN_ADD
            | Token::ASSIGN_SUB
            | Token::ASSIGN_MUL
            | Token::ASSIGN_EXPONENT
            | Token::ASSIGN_DIV
            | Token::ASSIGN_MOD => self.sim_compound_assign(n, scope_idx),
            Token::INC | Token::DEC => self.sim_inc_dec(n, scope_idx),
            Token::CALL | Token::OPTCHAIN_CALL => {
                let callee = n.get_first_child(ast).unwrap();
                if let Some(arg) = callee.get_next(ast)
                    && arg.is_string_lit(ast)
                    && self
                        .ctx
                        .coding_convention
                        .is_property_rename_function(ast, callee)
                {
                    self.pin_prop(arg.get_string_ref(ast));
                }
                self.sim_children(n, scope_idx)
            }
            Token::SWITCH_BODY | Token::BLOCK => {
                let next_scope = if self.scratch.block_scopes.is_empty() {
                    scope_idx
                } else {
                    self.scratch
                        .block_scopes
                        .get(&n)
                        .copied()
                        .unwrap_or(scope_idx)
                };
                self.sim_children(n, next_scope)
            }
            Token::OBJECTLIT => {
                let mut prop = n.get_first_child(ast);
                while let Some(p) = prop {
                    if p.is_string_key(ast) {
                        self.pin_prop(p.get_string_ref(ast));
                        self.sim_node(p.get_first_child(ast).unwrap(), scope_idx)?;
                    } else {
                        self.sim_node(p, scope_idx)?;
                    }
                    prop = p.get_next(ast);
                }
                Some(())
            }
            Token::FOR => {
                let for_scope = if self.scratch.block_scopes.is_empty() {
                    scope_idx
                } else {
                    self.scratch
                        .block_scopes
                        .get(&n)
                        .copied()
                        .unwrap_or(scope_idx)
                };
                let init = n.get_first_child(ast).unwrap();
                let cond = init.get_next(ast).unwrap();
                let update = cond.get_next(ast).unwrap();
                let block = update.get_next(ast).unwrap();
                if NodeUtil::is_name_declaration(ast, Some(init)) {
                    self.sim_for_name_decls(init, for_scope)?;
                } else {
                    self.sim_node(init, for_scope)?;
                }
                self.sim_node(cond, for_scope)?;
                self.sim_node(update, for_scope)?;
                self.sim_node(block, for_scope)
            }
            Token::FOR_IN | Token::FOR_OF | Token::FOR_AWAIT_OF => {
                let for_scope = if self.scratch.block_scopes.is_empty() {
                    scope_idx
                } else {
                    self.scratch
                        .block_scopes
                        .get(&n)
                        .copied()
                        .unwrap_or(scope_idx)
                };
                let target = n.get_first_child(ast).unwrap();
                let collection = target.get_next(ast).unwrap();
                let body = collection.get_next(ast).unwrap();
                if target.is_name(ast) {
                    let name = target.get_string_ref(ast);
                    if let Some(idx) = self.resolve_local(for_scope, name) {
                        self.mark_local_not_removable(idx);
                    } else if !self.record_outer(target, OUTER_MARK_NOT_REMOVABLE) {
                        return None;
                    }
                } else if NodeUtil::is_name_declaration(ast, Some(target)) {
                    let decl = target.get_only_child(ast);
                    if !decl.is_name(ast) || decl.has_children(ast) {
                        return None;
                    }
                    let idx = self.resolve_local(for_scope, decl.get_string_ref(ast))?;
                    self.mark_local_not_removable(idx);
                } else {
                    self.sim_node(target, for_scope)?;
                }
                self.sim_node(collection, for_scope)?;
                self.sim_node(body, for_scope)
            }
            Token::LET | Token::CONST | Token::VAR => self.sim_decl_stmt(n, scope_idx),
            Token::NAME => {
                let parent = n.get_parent(ast).unwrap();
                if !parent.is_param_list(ast) {
                    let name = n.get_string_ref(ast);
                    if name == &*ARGUMENTS_JS_STR {
                        if self.ctx.remove_local_vars {
                            for idx in 0..self.scratch.param_count {
                                self.mark_local_not_removable(idx);
                            }
                        }
                    } else if let Some(idx) = self.resolve_local(scope_idx, name) {
                        self.mark_local_not_removable(idx);
                    } else if !self.record_outer(n, OUTER_MARK_NOT_REMOVABLE) {
                        return None;
                    }
                }
                Some(())
            }
            Token::GETPROP | Token::OPTCHAIN_GETPROP => {
                let prop_ref = n.get_string_ref(ast);
                if let Some(bit) = self.polyfill_bit(prop_ref) {
                    self.required_used_polyfills |= bit;
                    if self.ctx.polyfill_summary_refs
                        && (self.polyfill_ref_bits & bit) == 0
                        && self.scratch.polyfill_ref_nodes.len() < MAX_LEAF_POLYFILL_REFS
                        && !RemoveUnusedCode::can_node_be_guarded_polyfill_use_ast(
                            ast,
                            self.ctx.coding_convention,
                            None,
                            n,
                            32,
                        )
                    {
                        let complete = (self.ctx.iterator_polyfill_bits & bit) == 0;
                        let _ = self.record_polyfill_ref(n, bit, complete);
                    }
                }
                let obj = n.get_first_child(ast).unwrap();
                let obj_tok = obj.get_token(ast);
                if obj_tok != Token::THIS
                    && !((obj_tok == Token::GETPROP || obj_tok == Token::OPTCHAIN_GETPROP)
                        && obj.get_string_ref(ast) == &*PROTOTYPE_JS_STR)
                {
                    self.pin_prop(prop_ref);
                    return self.sim_node(obj, scope_idx);
                }
                if NodeUtil::is_expression_result_used(ast, n)
                    || self.consider_accessor(n, PropertyAccessKind::GETTER_ONLY)
                {
                    self.pin_prop(prop_ref);
                    if obj_tok == Token::THIS {
                        Some(())
                    } else {
                        self.sim_node(obj, scope_idx)
                    }
                } else {
                    None
                }
            }
            _ => self.sim_children(n, scope_idx),
        }
    }

    fn sim_for_name_decls(&mut self, decl: NodeId, scope_idx: usize) -> Option<()> {
        let ast = self.ctx.ast;
        let mut child = decl.get_first_child(ast);
        while let Some(c) = child {
            if !c.is_name(ast) {
                return None;
            }
            let idx = self.resolve_local(scope_idx, c.get_string_ref(ast))?;
            match c.get_first_child(ast) {
                None => {
                    self.scratch.locals[idx].has_removables = true;
                }
                Some(val) => {
                    if self.may_have_side_effects(val)? {
                        self.mark_local_not_removable(idx);
                        self.sim_node(val, scope_idx)?;
                    } else {
                        let unwrapped = maybe_unwrap_qname_or_default_value_node(ast, c, val);
                        let is_local = NodeUtil::evaluates_to_local_value(ast, unwrapped);
                        if expr_reads_new_flags(ast, unwrapped) {
                            self.record_flag_check(
                                unwrapped,
                                FLAG_CHECK_LOCAL_VALUE | u8::from(is_local),
                            );
                        }
                        let lv = &mut self.scratch.locals[idx];
                        lv.has_removables = true;
                        if is_local && unwrapped.is_function(ast) {
                            if lv.had_named_prop_assign && self.ctx.remove_unused_this_properties {
                                return None;
                            }
                            lv.has_function_literal = true;
                        } else if !is_local {
                            lv.has_non_local = true;
                        }
                        if lv.has_non_local && lv.requires_local_literal {
                            self.mark_local_not_removable(idx);
                        }
                        if self.scratch.locals[idx].is_removable {
                            self.scratch.locals[idx]
                                .continuations
                                .push(SimWork::Node(val, scope_idx));
                        } else {
                            self.scratch
                                .worklist
                                .push_back(SimWork::Node(val, scope_idx));
                        }
                    }
                }
            }
            child = c.get_next(ast);
        }
        Some(())
    }

    fn sim_decl_stmt(&mut self, stmt: NodeId, scope_idx: usize) -> Option<()> {
        let ast = self.ctx.ast;
        let name_node = stmt.get_only_child(ast);
        if !name_node.is_name(ast) {
            return None;
        }
        let idx = self.resolve_local(scope_idx, name_node.get_string_ref(ast))?;
        let init = name_node.get_first_child(ast);
        let mut deferred = None;
        if let Some(val) = init {
            if self.may_have_side_effects(val)? {
                self.sim_node(val, scope_idx)?;
            } else {
                deferred = Some(val);
            }
            let unwrapped = maybe_unwrap_qname_or_default_value_node(ast, name_node, val);
            let is_local = NodeUtil::evaluates_to_local_value(ast, unwrapped);
            if expr_reads_new_flags(ast, unwrapped) {
                self.record_flag_check(unwrapped, FLAG_CHECK_LOCAL_VALUE | u8::from(is_local));
            }
            if is_local {
                if unwrapped.is_function(ast) {
                    if self.scratch.locals[idx].had_named_prop_assign
                        && self.ctx.remove_unused_this_properties
                    {
                        return None;
                    }
                    self.scratch.locals[idx].has_function_literal = true;
                }
            } else {
                self.scratch.locals[idx].has_non_local = true;
            }
        }
        let lv = &mut self.scratch.locals[idx];
        lv.has_removables = true;
        if lv.has_non_local && lv.requires_local_literal {
            self.mark_local_not_removable(idx);
        }
        if let Some(val) = deferred {
            if self.scratch.locals[idx].is_removable {
                self.scratch.locals[idx]
                    .continuations
                    .push(SimWork::Node(val, scope_idx));
            } else {
                self.scratch
                    .worklist
                    .push_back(SimWork::Node(val, scope_idx));
            }
        }
        Some(())
    }

    fn sim_assign(&mut self, assign: NodeId, scope_idx: usize) -> Option<()> {
        let ast = self.ctx.ast;
        let lhs = assign.get_first_child(ast).unwrap();
        let rhs = assign.get_last_child(ast).unwrap();
        if lhs.is_name(ast) {
            let result_used = NodeUtil::is_expression_result_used(ast, assign);
            let eager = self.may_have_side_effects(rhs)? || result_used;
            if let Some(idx) = self.resolve_local(scope_idx, lhs.get_string_ref(ast)) {
                if eager {
                    self.sim_node(rhs, scope_idx)?;
                }
                let (is_local, is_fn_lit) = if result_used {
                    (false, false)
                } else {
                    let unwrapped = maybe_unwrap_qname_or_default_value_node(ast, lhs, rhs);
                    let local = NodeUtil::evaluates_to_local_value(ast, unwrapped);
                    if expr_reads_new_flags(ast, unwrapped) {
                        self.record_flag_check(unwrapped, FLAG_CHECK_LOCAL_VALUE | u8::from(local));
                    }
                    (local, local && unwrapped.is_function(ast))
                };
                let lv = &mut self.scratch.locals[idx];
                lv.has_removables = true;
                if is_fn_lit {
                    if lv.had_named_prop_assign && self.ctx.remove_unused_this_properties {
                        return None;
                    }
                    lv.has_function_literal = true;
                } else if !is_local {
                    lv.has_non_local = true;
                }
                if lv.has_non_local && lv.requires_local_literal {
                    self.mark_local_not_removable(idx);
                }
                if !eager {
                    if self.scratch.locals[idx].is_removable {
                        self.scratch.locals[idx]
                            .continuations
                            .push(SimWork::Node(rhs, scope_idx));
                    } else {
                        self.scratch
                            .worklist
                            .push_back(SimWork::Node(rhs, scope_idx));
                    }
                }
                Some(())
            } else {
                // Assignment to an outer variable: safe when the outer var is non-removable and
                // the assigned value is not a function/class literal (which would mutate
                // `has_function_or_class_literal_value`).
                if !result_used {
                    let unwrapped = maybe_unwrap_qname_or_default_value_node(ast, lhs, rhs);
                    let local = NodeUtil::evaluates_to_local_value(ast, unwrapped);
                    if expr_reads_new_flags(ast, unwrapped) {
                        self.record_flag_check(unwrapped, FLAG_CHECK_LOCAL_VALUE | u8::from(local));
                    }
                    if local && (unwrapped.is_function(ast) || unwrapped.is_class(ast)) {
                        return None;
                    }
                }
                if !self.record_outer(lhs, OUTER_REQUIRES_NON_REMOVABLE) {
                    return None;
                }
                if eager {
                    self.sim_node(rhs, scope_idx)?;
                } else {
                    self.scratch
                        .worklist
                        .push_back(SimWork::Node(rhs, scope_idx));
                }
                Some(())
            }
        } else if lhs.is_get_prop(ast) {
            let obj = lhs.get_first_child(ast).unwrap();
            if self.consider_accessor(lhs, PropertyAccessKind::SETTER_ONLY) {
                self.sim_node(obj, scope_idx)?;
                return self.sim_node(rhs, scope_idx);
            }
            if obj.is_name(ast) {
                let prop = lhs.get_string_ref(ast);
                if prop == &*PROTOTYPE_JS_STR {
                    return None;
                }
                if let Some(idx) = self.resolve_local(scope_idx, obj.get_string_ref(ast)) {
                    // Static property assignment (`fn.prop = rhs`) on a local function literal is
                    // independently removable when `remove_unused_this_properties` is enabled.
                    if self.scratch.locals[idx].has_function_literal
                        && self.ctx.remove_unused_this_properties
                    {
                        return None;
                    }
                    let eager = self.may_have_side_effects(rhs)?
                        || NodeUtil::is_expression_result_used(ast, assign);
                    if eager {
                        self.sim_node(rhs, scope_idx)?;
                    }
                    let lv = &mut self.scratch.locals[idx];
                    lv.has_removables = true;
                    lv.had_named_prop_assign = true;
                    lv.requires_local_literal = true;
                    if lv.has_non_local {
                        self.mark_local_not_removable(idx);
                    }
                    let pin_id = if self.ctx.tracks_removable_properties {
                        self.resolve_non_extern_unexported_prop(prop)
                    } else {
                        None
                    };
                    if self.scratch.locals[idx].is_removable {
                        if !eager {
                            self.scratch.locals[idx]
                                .continuations
                                .push(SimWork::Node(rhs, scope_idx));
                        }
                        if let Some(id) = pin_id {
                            self.scratch.locals[idx].deferred_props.push(id);
                        }
                    } else {
                        if !eager {
                            self.scratch
                                .worklist
                                .push_back(SimWork::Node(rhs, scope_idx));
                        }
                        if let Some(id) = pin_id {
                            self.scratch.pinned_props.insert(id, self.in_body);
                        }
                    }
                    Some(())
                } else {
                    // `outerObj.prop = rhs`: safe once `outerObj` is non-removable (and, when
                    // `remove_unused_this_properties` is enabled, once `prop` is already pinned
                    // so `consider_for_independent_removal` does not depend on whether `outerObj`
                    // holds a function/class literal).
                    if !self.record_outer(obj, OUTER_REQUIRES_NON_REMOVABLE) {
                        return None;
                    }
                    let eager = self.may_have_side_effects(rhs)?
                        || NodeUtil::is_expression_result_used(ast, assign);
                    if eager {
                        self.sim_node(rhs, scope_idx)?;
                    } else {
                        self.scratch
                            .worklist
                            .push_back(SimWork::Node(rhs, scope_idx));
                    }
                    if self.ctx.tracks_removable_properties
                        && let Some(id) = self.resolve_non_extern_unexported_prop(prop)
                    {
                        if self.ctx.remove_unused_this_properties {
                            self.require_pinned_prop_id(id);
                        } else {
                            self.scratch.pinned_props.insert(id, self.in_body);
                        }
                    }
                    Some(())
                }
            } else if obj.is_this(ast) {
                let prop = lhs.get_string_ref(ast);
                let eager = self.may_have_side_effects(rhs)?
                    || NodeUtil::is_expression_result_used(ast, assign);
                if eager {
                    self.sim_node(rhs, scope_idx)?;
                } else {
                    self.scratch
                        .worklist
                        .push_back(SimWork::Node(rhs, scope_idx));
                }
                if self.ctx.tracks_removable_properties
                    && let Some(id) = self.resolve_non_extern_unexported_prop(prop)
                {
                    if self.ctx.remove_unused_this_properties {
                        self.require_pinned_prop_id(id);
                    } else {
                        self.scratch.pinned_props.insert(id, self.in_body);
                    }
                }
                Some(())
            } else if is_dot_prototype(ast, obj) {
                None
            } else {
                self.sim_node(lhs, scope_idx)?;
                self.sim_node(rhs, scope_idx)
            }
        } else if lhs.is_get_elem(ast) {
            let obj = lhs.get_first_child(ast).unwrap();
            let key = lhs.get_last_child(ast).unwrap();
            if obj.is_name(ast) {
                let key_eager = self.may_have_side_effects(key)?;
                let rhs_eager = self.may_have_side_effects(rhs)?
                    || NodeUtil::is_expression_result_used(ast, assign);
                if let Some(idx) = self.resolve_local(scope_idx, obj.get_string_ref(ast)) {
                    if key_eager {
                        self.sim_node(key, scope_idx)?;
                    }
                    if rhs_eager {
                        self.sim_node(rhs, scope_idx)?;
                    }
                    let lv = &mut self.scratch.locals[idx];
                    lv.has_removables = true;
                    lv.requires_local_literal = true;
                    if lv.has_non_local {
                        self.mark_local_not_removable(idx);
                    }
                    if self.scratch.locals[idx].is_removable {
                        if !key_eager {
                            self.scratch.locals[idx]
                                .continuations
                                .push(SimWork::Node(key, scope_idx));
                        }
                        if !rhs_eager {
                            self.scratch.locals[idx]
                                .continuations
                                .push(SimWork::Node(rhs, scope_idx));
                        }
                    } else {
                        if !key_eager {
                            self.scratch
                                .worklist
                                .push_back(SimWork::Node(key, scope_idx));
                        }
                        if !rhs_eager {
                            self.scratch
                                .worklist
                                .push_back(SimWork::Node(rhs, scope_idx));
                        }
                    }
                    Some(())
                } else {
                    if !self.record_outer(obj, OUTER_REQUIRES_NON_REMOVABLE) {
                        return None;
                    }
                    if key_eager {
                        self.sim_node(key, scope_idx)?;
                    } else {
                        self.scratch
                            .worklist
                            .push_back(SimWork::Node(key, scope_idx));
                    }
                    if rhs_eager {
                        self.sim_node(rhs, scope_idx)?;
                    } else {
                        self.scratch
                            .worklist
                            .push_back(SimWork::Node(rhs, scope_idx));
                    }
                    Some(())
                }
            } else if is_name_dot_prototype(ast, obj) {
                None
            } else {
                self.sim_node(obj, scope_idx)?;
                self.sim_node(key, scope_idx)?;
                self.sim_node(rhs, scope_idx)
            }
        } else {
            self.sim_node(lhs, scope_idx)?;
            self.sim_node(rhs, scope_idx)
        }
    }

    fn sim_compound_assign(&mut self, assign: NodeId, scope_idx: usize) -> Option<()> {
        let ast = self.ctx.ast;
        let target = assign.get_first_child(ast).unwrap();
        let rhs = assign.get_last_child(ast).unwrap();
        if target.is_get_prop(ast) {
            if self.consider_accessor(target, PropertyAccessKind::GETTER_AND_SETTER) {
                self.sim_node(target.get_first_child(ast).unwrap(), scope_idx)?;
                return self.sim_node(rhs, scope_idx);
            }
            if target.get_first_child(ast).unwrap().is_this(ast)
                && !NodeUtil::is_expression_result_used(ast, assign)
            {
                let prop = target.get_string_ref(ast);
                let eager = self.may_have_side_effects(rhs)?;
                if eager {
                    self.sim_node(rhs, scope_idx)?;
                } else {
                    self.scratch
                        .worklist
                        .push_back(SimWork::Node(rhs, scope_idx));
                }
                if self.ctx.tracks_removable_properties
                    && let Some(id) = self.resolve_non_extern_unexported_prop(prop)
                {
                    if self.ctx.remove_unused_this_properties {
                        self.require_pinned_prop_id(id);
                    } else {
                        self.scratch.pinned_props.insert(id, self.in_body);
                    }
                }
                return Some(());
            }
        }
        self.sim_node(target, scope_idx)?;
        self.sim_node(rhs, scope_idx)
    }

    fn sim_inc_dec(&mut self, op: NodeId, scope_idx: usize) -> Option<()> {
        let ast = self.ctx.ast;
        let arg = op.get_only_child(ast);
        if NodeUtil::is_expression_result_used(ast, op) {
            return self.sim_node(arg, scope_idx);
        }
        if arg.is_get_prop(ast) {
            let obj = arg.get_first_child(ast).unwrap();
            if self.consider_accessor(arg, PropertyAccessKind::GETTER_AND_SETTER) {
                return self.sim_node(obj, scope_idx);
            }
            if obj.is_this(ast) {
                let prop = arg.get_string_ref(ast);
                if self.ctx.tracks_removable_properties
                    && let Some(id) = self.resolve_non_extern_unexported_prop(prop)
                {
                    if self.ctx.remove_unused_this_properties {
                        self.require_pinned_prop_id(id);
                    } else {
                        self.scratch.pinned_props.insert(id, self.in_body);
                    }
                }
                return Some(());
            }
            if is_dot_prototype(ast, obj) {
                return None;
            }
            return self.sim_node(arg, scope_idx);
        }
        self.sim_node(arg, scope_idx)
    }
}

fn subtree_has_uncolored_jstype(ast: &Ast, root: NodeId) -> bool {
    if root.has_jstype(ast) {
        return true;
    }
    let mut child = root.get_first_child(ast);
    while let Some(c) = child {
        if subtree_has_uncolored_jstype(ast, c) {
            return true;
        }
        child = c.get_next(ast);
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn summarize_leaf<'a, 'c>(
    ctx: &'a SharedCtx<'a>,
    scope_cache: &'a SyntacticScopeCache,
    local_leaves: &'c [PrecomputedLeaf],
    local_map: &'c LookupMap<NodeId, usize>,
    batch_new_props: &mut IndexSet<JsString>,
    scratch: &mut LeafSimScratch<'a>,
    function: NodeId,
    stamp: DeepFunctionStamp,
    saw_nested_polyfill: &AtomicBool,
    discovered_polyfills: Option<&std::sync::Mutex<Vec<JsString>>>,
) -> Option<PrecomputedLeaf> {
    let ast = ctx.ast;
    if function.get_length(ast) > MAX_LEAF_CHARS {
        return None;
    }
    let name_node = function.get_first_child(ast)?;
    let paramlist = name_node.get_next(ast)?;
    let body = paramlist.get_next(ast)?;
    if body.get_next(ast).is_some() || !body.is_block(ast) {
        return None;
    }

    let fn_name_ref = name_node.get_string_ref(ast);
    let is_named = !fn_name_ref.is_empty();
    let is_fn_decl = is_named && NodeUtil::is_function_declaration(ast, function);
    let name_value_used = is_named && NodeUtil::is_expression_result_used(ast, function);
    let parent = function.get_parent(ast);
    // Support top-level script function declarations (`is_fn_decl && name_value_used &&
    // parent.is_script`), which mark `name_non_local = true` on their first outer var.
    let name_non_local = is_fn_decl && name_value_used;
    if is_named
        && (!is_fn_decl
            || (name_value_used && !parent.is_some_and(|p| p.is_script(ast)))
            || fn_name_ref == &*ARGUMENTS_JS_STR
            || fn_name_ref == &*EVAL_JS_STR
            || (ctx.remove_unused_polyfills
                && (ctx.polyfill_key_mask & (1u64 << (fn_name_ref.hash_code() as u32 & 63)) != 0)
                && ctx.polyfill_bits.contains_key(fn_name_ref)))
    {
        return None;
    }

    scratch.reset_for_function();
    let mut sim = LeafSim {
        ctx,
        scope_cache,
        local_leaves,
        local_map,
        batch_new_props,
        scratch,
        in_body: true,
        reads_flags: false,
        flag_checks_overflow: false,
        prop_access_mask: 0,
        required_used_polyfills: 0,
        polyfill_replay_bits: 0,
        polyfill_ref_bits: 0,
    };

    // Declare simple parameters in scope 0 (`fparam_scope`).
    let mut param = paramlist.get_first_child(ast);
    while let Some(p) = param {
        if !p.is_name(ast) || p.has_children(ast) || sim.scratch.locals.len() >= MAX_LEAF_LOCALS {
            return None;
        }
        let name = p.get_string_ref(ast);
        if name == &*ARGUMENTS_JS_STR || name == &*EVAL_JS_STR || sim.may_match_polyfill(name) {
            return None;
        }
        let hash = name.hash_code() as u32;
        if sim.scratch.scopes[0].contains(name, hash) {
            return None;
        }
        let is_removable = ctx.remove_local_vars && !ctx.coding_convention.is_exported(name, true);
        let is_benign =
            !ctx.remove_globals || (p.is_unused_parameter(ast) && p.get_next(ast).is_some());
        let idx = sim.scratch.locals.len();
        sim.scratch.locals.push(LocalVar {
            is_removable,
            has_non_local: true,
            has_function_literal: false,
            requires_local_literal: false,
            has_removables: false,
            is_benign_unused_param: is_benign,
            continuations: SimPending::Empty,
            deferred_props: Vec::new(),
            had_named_prop_assign: false,
        });
        sim.scratch.scopes[0].insert(name, hash, idx);
        param = p.get_next(ast);
    }
    sim.scratch.param_count = sim.scratch.locals.len();

    // Syntax screen + scope discovery over `body`.
    let mut child = body.get_first_child(ast);
    while let Some(c) = child {
        if !is_noop_leaf_token(c.get_token(ast)) {
            sim.scratch.scan.push((c, 0));
        }
        child = c.get_next(ast);
    }
    while let Some((n, cur_scope)) = sim.scratch.scan.pop() {
        let tok = n.get_token(ast);
        match tok {
            Token::FUNCTION => {
                // Absorb nested function expressions and local function declarations whose own
                // summary is already available (without scanning inside their validated subtrees).
                sim.lookup_nested_summary(n)?;
                if NodeUtil::is_function_declaration(ast, n) {
                    if sim.scratch.locals.len() >= MAX_LEAF_LOCALS {
                        return None;
                    }
                    let fn_parent = n.get_parent(ast)?;
                    let decl_scope = if fn_parent == body {
                        0
                    } else if let Some(&bs) = sim.scratch.block_scopes.get(&fn_parent) {
                        bs
                    } else {
                        return None;
                    };
                    let fn_name = n.get_first_child(ast)?.get_string_ref(ast);
                    if fn_name.is_empty()
                        || fn_name == &*ARGUMENTS_JS_STR
                        || fn_name == &*EVAL_JS_STR
                        || sim.may_match_polyfill(fn_name)
                    {
                        return None;
                    }
                    let hash = fn_name.hash_code() as u32;
                    if sim.scratch.scopes[decl_scope].contains(fn_name, hash) {
                        return None;
                    }
                    let is_removable =
                        ctx.remove_local_vars && !ctx.coding_convention.is_exported(fn_name, true);
                    let idx = sim.scratch.locals.len();
                    sim.scratch.locals.push(LocalVar {
                        is_removable,
                        has_non_local: false,
                        has_function_literal: false,
                        requires_local_literal: false,
                        has_removables: false,
                        is_benign_unused_param: false,
                        continuations: SimPending::Empty,
                        deferred_props: Vec::new(),
                        had_named_prop_assign: false,
                    });
                    sim.scratch.scopes[decl_scope].insert(fn_name, hash, idx);
                }
                continue;
            }
            Token::CLASS
            | Token::CLASS_MEMBERS
            | Token::WITH
            | Token::MODULE_BODY
            | Token::EXPORT
            | Token::OBJECT_PATTERN
            | Token::ARRAY_PATTERN
            | Token::ITER_REST
            | Token::OBJECT_REST
            | Token::DEFAULT_VALUE
            | Token::GETTER_DEF
            | Token::SETTER_DEF
            | Token::COMPUTED_PROP
            | Token::MEMBER_FUNCTION_DEF
            | Token::COMPUTED_FIELD_DEF
            | Token::MEMBER_FIELD_DEF
            | Token::DESTRUCTURING_LHS => return None,
            Token::NAME => {
                let name = n.get_string_ref(ast);
                if name.as_units().first() == Some(&u16::from(b'#')) && n.is_private_identifier(ast)
                {
                    return None;
                }
                if (name == &*ARGUMENTS_JS_STR && function.is_arrow_function(ast))
                    || name == &*EVAL_JS_STR
                    || sim.may_match_polyfill(name)
                {
                    return None;
                }
            }
            Token::GETPROP | Token::OPTCHAIN_GETPROP | Token::STRING_KEY => {
                let s = n.get_string_ref(ast);
                sim.prop_access_mask |= 1u64 << (s.hash_code() as u32 & 63);
            }
            Token::CALL | Token::OPTCHAIN_CALL => {
                let callee = n.get_first_child(ast).unwrap();
                if ctx.remove_unused_polyfills && is_jscomp_polyfill(ast, callee) {
                    record_nested_polyfill_call(ctx, n, saw_nested_polyfill, discovered_polyfills);
                    return None;
                }
                let callee_tok = callee.get_token(ast);
                if callee_tok == Token::GETPROP
                    && callee.get_string_ref(ast).as_units().len() == 16
                    && n.has_x_children(ast, 3)
                    && NodeUtil::is_object_define_properties_definition(ast, n)
                {
                    return None;
                }
                if ((callee_tok == Token::GETPROP
                    && callee.get_string_ref(ast).as_units().len() == 9)
                    || (callee_tok == Token::NAME
                        && callee.get_string_ref(ast).as_units().len() == 14))
                    && n.has_two_children(ast)
                    && callee.get_next(ast).is_some_and(|a| a.is_name(ast))
                    && NodeUtil::is_goog_weak_usage_call(ast, n)
                {
                    return None;
                }
                if n.get_parent(ast).is_some_and(|p| {
                    p.is_expr_result(ast) || (p.is_comma(ast) && p.get_first_child(ast) == Some(n))
                }) && ctx
                    .coding_convention
                    .get_classes_defined_by_call(ast, n)
                    .is_some()
                {
                    return None;
                }
            }
            Token::OBJECTLIT => {
                let lit_parent = n.get_parent(ast).unwrap();
                if is_assignment_to_prototype(ast, lit_parent)
                    || is_object_define_properties_second_argument(ast, n)
                {
                    return None;
                }
            }
            Token::VAR => {
                let mut decl = n.get_first_child(ast);
                while let Some(d) = decl {
                    if !d.is_name(ast) {
                        return None;
                    }
                    let name = d.get_string_ref(ast);
                    if name == &*ARGUMENTS_JS_STR
                        || name == &*EVAL_JS_STR
                        || sim.may_match_polyfill(name)
                    {
                        return None;
                    }
                    let hash = name.hash_code() as u32;
                    match sim.scratch.scopes[0].get(name, hash) {
                        Some(i) if i < sim.scratch.param_count => return None,
                        Some(_) => {}
                        None => {
                            if sim.scratch.locals.len() >= MAX_LEAF_LOCALS {
                                return None;
                            }
                            let is_removable = ctx.remove_local_vars
                                && !ctx.coding_convention.is_exported(name, true);
                            let idx = sim.scratch.locals.len();
                            sim.scratch.locals.push(LocalVar {
                                is_removable,
                                has_non_local: false,
                                has_function_literal: false,
                                requires_local_literal: false,
                                has_removables: false,
                                is_benign_unused_param: false,
                                continuations: SimPending::Empty,
                                deferred_props: Vec::new(),
                                had_named_prop_assign: false,
                            });
                            sim.scratch.scopes[0].insert(name, hash, idx);
                        }
                    }
                    if let Some(init) = d.get_first_child(ast)
                        && !is_noop_leaf_token(init.get_token(ast))
                    {
                        sim.scratch.scan.push((init, cur_scope));
                    }
                    decl = d.get_next(ast);
                }
                continue;
            }
            Token::LET | Token::CONST => {
                let mut decl = n.get_first_child(ast);
                while let Some(d) = decl {
                    if !d.is_name(ast) {
                        return None;
                    }
                    let name = d.get_string_ref(ast);
                    if name == &*ARGUMENTS_JS_STR
                        || name == &*EVAL_JS_STR
                        || sim.may_match_polyfill(name)
                    {
                        return None;
                    }
                    let hash = name.hash_code() as u32;
                    match sim.scratch.scopes[cur_scope].get(name, hash) {
                        Some(i) if cur_scope == 0 && i < sim.scratch.param_count => return None,
                        Some(_) => {}
                        None => {
                            if sim.scratch.locals.len() >= MAX_LEAF_LOCALS {
                                return None;
                            }
                            let is_removable = ctx.remove_local_vars
                                && !ctx.coding_convention.is_exported(name, true);
                            let idx = sim.scratch.locals.len();
                            sim.scratch.locals.push(LocalVar {
                                is_removable,
                                has_non_local: false,
                                has_function_literal: false,
                                requires_local_literal: false,
                                has_removables: false,
                                is_benign_unused_param: false,
                                continuations: SimPending::Empty,
                                deferred_props: Vec::new(),
                                had_named_prop_assign: false,
                            });
                            sim.scratch.scopes[cur_scope].insert(name, hash, idx);
                        }
                    }
                    if let Some(init) = d.get_first_child(ast)
                        && !is_noop_leaf_token(init.get_token(ast))
                    {
                        sim.scratch.scan.push((init, cur_scope));
                    }
                    decl = d.get_next(ast);
                }
                continue;
            }
            Token::CATCH => {
                let exc = n.get_first_child(ast).unwrap();
                let block = exc.get_next(ast).unwrap();
                let catch_scope = sim.scratch.scopes.len();
                sim.scratch.scopes.push(LocalScope::new(Some(cur_scope)));
                sim.scratch.block_scopes.insert(n, catch_scope);
                if exc.is_name(ast) {
                    if sim.scratch.locals.len() >= MAX_LEAF_LOCALS {
                        return None;
                    }
                    let name = exc.get_string_ref(ast);
                    if name == &*ARGUMENTS_JS_STR
                        || name == &*EVAL_JS_STR
                        || sim.may_match_polyfill(name)
                    {
                        return None;
                    }
                    let hash = name.hash_code() as u32;
                    let is_removable =
                        ctx.remove_local_vars && !ctx.coding_convention.is_exported(name, true);
                    let idx = sim.scratch.locals.len();
                    sim.scratch.locals.push(LocalVar {
                        is_removable,
                        has_non_local: false,
                        has_function_literal: false,
                        requires_local_literal: false,
                        has_removables: false,
                        is_benign_unused_param: false,
                        continuations: SimPending::Empty,
                        deferred_props: Vec::new(),
                        had_named_prop_assign: false,
                    });
                    sim.scratch.scopes[catch_scope].insert(name, hash, idx);
                } else if !exc.is_empty(ast) {
                    return None;
                }
                sim.scratch.scan.push((block, catch_scope));
                continue;
            }
            Token::FOR | Token::FOR_IN | Token::FOR_OF | Token::FOR_AWAIT_OF => {
                // Only allocate a block scope for `for*` when its header declares `let`/`const`.
                let next_scope = if ctx.has_let_const
                    && n.get_first_child(ast)
                        .is_some_and(|c| matches!(c.get_token(ast), Token::LET | Token::CONST))
                {
                    let id = sim.scratch.scopes.len();
                    sim.scratch.scopes.push(LocalScope::new(Some(cur_scope)));
                    sim.scratch.block_scopes.insert(n, id);
                    id
                } else {
                    cur_scope
                };
                let mut c = n.get_first_child(ast);
                while let Some(ch) = c {
                    if !is_noop_leaf_token(ch.get_token(ast)) {
                        sim.scratch.scan.push((ch, next_scope));
                    }
                    c = ch.get_next(ast);
                }
                continue;
            }
            Token::BLOCK => {
                // Skip allocating empty block scopes when the block has no direct `let`/`const`/
                // `function` or synthetic-block children.
                let mut needs_scope = false;
                if NodeUtil::creates_block_scope(ast, n) {
                    let mut c = n.get_first_child(ast);
                    while let Some(ch) = c {
                        let ctok = ch.get_token(ast);
                        if matches!(ctok, Token::LET | Token::CONST | Token::FUNCTION)
                            || (ctok == Token::BLOCK && ch.is_synthetic_block(ast))
                        {
                            needs_scope = true;
                            break;
                        }
                        c = ch.get_next(ast);
                    }
                }
                let next_scope = if needs_scope {
                    let id = sim.scratch.scopes.len();
                    sim.scratch.scopes.push(LocalScope::new(Some(cur_scope)));
                    sim.scratch.block_scopes.insert(n, id);
                    id
                } else {
                    cur_scope
                };
                let mut c = n.get_first_child(ast);
                while let Some(ch) = c {
                    if !is_noop_leaf_token(ch.get_token(ast)) {
                        sim.scratch.scan.push((ch, next_scope));
                    }
                    c = ch.get_next(ast);
                }
                continue;
            }
            Token::SWITCH_BODY => {
                let next_scope = if NodeUtil::creates_block_scope(ast, n) {
                    let id = sim.scratch.scopes.len();
                    sim.scratch.scopes.push(LocalScope::new(Some(cur_scope)));
                    sim.scratch.block_scopes.insert(n, id);
                    id
                } else {
                    cur_scope
                };
                let mut c = n.get_first_child(ast);
                while let Some(ch) = c {
                    if !is_noop_leaf_token(ch.get_token(ast)) {
                        sim.scratch.scan.push((ch, next_scope));
                    }
                    c = ch.get_next(ast);
                }
                continue;
            }
            _ => {}
        }
        let mut c = n.get_first_child(ast);
        while let Some(ch) = c {
            if !is_noop_leaf_token(ch.get_token(ast)) {
                sim.scratch.scan.push((ch, cur_scope));
            }
            c = ch.get_next(ast);
        }
    }

    if is_fn_decl && !sim.record_outer(name_node, 0) {
        return None;
    }

    sim.sim_children(body, 0)?;
    sim.in_body = false;
    while let Some(work) = sim.scratch.worklist.pop_front() {
        match work {
            SimWork::Node(node, scope_idx) => sim.sim_node(node, scope_idx)?,
            SimWork::FunctionDecl(fn_node, scope_idx) => {
                sim.sim_nested_function(fn_node, scope_idx)?;
            }
        }
    }

    if !sim
        .scratch
        .locals
        .iter()
        .all(|lv| !lv.is_removable || (lv.is_benign_unused_param && !lv.has_removables))
    {
        return None;
    }

    let required_pinned_props: Box<[u32]> = if !sim.scratch.pinned_props.has_any_direct() {
        sim.scratch.required_pinned_props.to_boxed_slice()
    } else {
        sim.scratch
            .required_pinned_props
            .vec
            .iter()
            .copied()
            .filter(|&id| !sim.scratch.pinned_props.is_direct(id))
            .collect()
    };
    let pinned_props: Box<[u32]> = if required_pinned_props.is_empty() {
        sim.scratch.pinned_props.to_boxed_slice()
    } else {
        sim.scratch
            .pinned_props
            .vec
            .iter()
            .enumerate()
            .filter_map(|(idx, &id)| {
                let is_direct = if idx < 64 {
                    (sim.scratch.pinned_props.direct_bits & (1u64 << idx)) != 0
                } else {
                    sim.scratch.pinned_props.direct_extra.contains(&id)
                };
                (is_direct || !sim.scratch.required_pinned_props.contains(id)).then_some(id)
            })
            .collect()
    };

    Some(PrecomputedLeaf {
        function,
        stamp,
        reads_flags: sim.reads_flags,
        flag_checks_overflow: sim.flag_checks_overflow,
        flag_checks: sim.scratch.flag_checks.as_slice().into(),
        prop_access_mask: sim.prop_access_mask,
        parent,
        has_name: is_named,
        name_value_used,
        name_non_local,
        required_used_polyfills: sim.required_used_polyfills,
        polyfill_replay_bits: sim.polyfill_replay_bits,
        polyfill_ref_bits: sim.polyfill_ref_bits,
        polyfill_ref_nodes: sim.scratch.polyfill_ref_nodes.as_slice().into(),
        outer_vars: sim
            .scratch
            .outer_vars
            .iter()
            .map(|&(_, _, node, f)| (node, f))
            .collect(),
        pinned_props,
        required_pinned_props,
    })
}
