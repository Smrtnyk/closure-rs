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
    CleanRun, FLAG_CHECK_LOCAL_VALUE, FLAG_CHECK_RESULT_BIT, LeafFunctionSummary, MAX_FLAG_CHECKS,
    MAX_LEAF_OUTER_VARS, MAX_LEAF_POLYFILL_REFS, MIN_STAGED_FN_CHARS, NESTED_LEAF_RECORDING,
    OUTER_MARK_NOT_REMOVABLE, OUTER_REQUIRES_NO_FN_CLASS, OUTER_REQUIRES_NON_REMOVABLE,
    PROP_EXTERN_BIT, PROTOTYPE_JS_STR, RemoveUnusedCode, STAGED_MODE, STAGED_OUTER_IDX_MASK_PUB,
    StagedMode, StagedRecorder, SummarySlot, expr_reads_call_flags, expr_reads_new_flags,
    is_assignment_to_prototype, is_dot_prototype, is_jscomp_create_data_property_call,
    is_jscomp_polyfill, is_name_dot_prototype, is_object_define_properties_second_argument,
    maybe_unwrap_qname_or_default_value_node, prop_access_bloom_bits,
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
    closure_rhino::helper_threads::run_on_threads(
        worker_count,
        || crate::parallel_parse::worker_thread(thread_name),
        || {
            let mut state = init_state();
            loop {
                let idx = next.fetch_add(1, Ordering::Relaxed);
                let Some(item) = items.get(idx) else {
                    break;
                };
                work(&mut state, idx, item);
            }
            finish(state)
        },
    )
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
    global_polyfill_bits: u128,
    polyfill_summary_refs: bool,
    prop_lookup: &'a LookupMap<JsString, u32>,
    summaries: &'a LookupMap<NodeId, SummarySlot>,
    prev_fn_class_globals: &'a LookupSet<JsString>,
    flags: u16,
    nested_enabled: bool,
    tracks_removable_properties: bool,
    remove_local_vars: bool,
    remove_globals: bool,
    remove_unused_prototype_properties: bool,
    remove_unused_this_properties: bool,
    remove_unused_object_define_properties_definitions: bool,
    remove_unused_polyfills: bool,
    assume_getters_are_pure: bool,
    has_let_const: bool,
    max_leaf_chars: i32,
    max_leaf_locals: usize,
    build_staged: bool,
}

struct PrecomputedLeaf {
    function: NodeId,
    summary: Arc<LeafFunctionSummary>,
}

struct PrecomputedBatch {
    leaves: Vec<PrecomputedLeaf>,
    new_props: IndexSet<JsString>,
}

#[derive(Clone, Copy)]
enum SimWork {
    Node(NodeId, usize, u32),
    FunctionDecl(NodeId, usize, u32),
    NestedFn(NodeId, usize, u32),
}

impl SimWork {
    #[inline]
    fn gate(self) -> u32 {
        match self {
            Self::Node(_, _, g) | Self::FunctionDecl(_, _, g) | Self::NestedFn(_, _, g) => g,
        }
    }
}

/// Two-tier work queue ensuring all unconditional (`gate == 0`) work runs before any
/// property-gated (`gate != 0`) work, so unconditionally live locals receive `marked_gate = 0`
/// rather than inheriting a spurious property gate from a gated method.
struct SimWorkQueue {
    root: VecDeque<SimWork>,
    gated: VecDeque<SimWork>,
}

impl SimWorkQueue {
    fn with_capacity(cap: usize) -> Self {
        Self {
            root: VecDeque::with_capacity(cap),
            gated: VecDeque::new(),
        }
    }

    #[inline]
    fn clear(&mut self) {
        self.root.clear();
        self.gated.clear();
    }

    #[inline]
    fn push_back(&mut self, w: SimWork) {
        if w.gate() == 0 {
            self.root.push_back(w);
        } else {
            self.gated.push_back(w);
        }
    }

    #[inline]
    fn pop_front(&mut self) -> Option<SimWork> {
        self.root.pop_front().or_else(|| self.gated.pop_front())
    }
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

#[derive(Clone, Copy)]
struct DeferredLocalProp {
    /// Property ID (or `u32::MAX` for extern/exported/untracked -> unconditional).
    prop_id: u32,
    is_indep: bool,
    cont_node: Option<NodeId>,
    scope_idx: usize,
    created_gate: u32,
    is_named_prop_on_var: bool,
}

#[derive(Default)]
enum PendingLocalProps {
    #[default]
    Empty,
    One(DeferredLocalProp),
    Many(Vec<DeferredLocalProp>),
}

impl PendingLocalProps {
    #[inline]
    fn push(&mut self, item: DeferredLocalProp) {
        match self {
            Self::Empty => *self = Self::One(item),
            Self::One(first) => *self = Self::Many(vec![*first, item]),
            Self::Many(vec) => vec.push(item),
        }
    }
}

struct LocalVar {
    decl_name: NodeId,
    is_removable: bool,
    has_non_local: bool,
    has_function_literal: bool,
    requires_local_literal: bool,
    has_removables: bool,
    is_benign_unused_param: bool,
    had_named_prop_assign: bool,
    marked_gate: u32,
    non_local_gate: u32,
    req_local_gate: u32,
    fn_class_gate: u32,
    continuations: SimPending,
    deferred_props: PendingLocalProps,
}

/// Caps for Run 0 leaf prefill (before dead code removal mutates large wrapper IIFEs).
const MAX_LEAF_LOCALS: usize = 256;
const MAX_LEAF_CHARS: i32 = 64_000;
/// Raised caps for Run 1+ bottom-up changed-wave prefill so giant module IIFEs summarize (and
/// build `StagedSummary`s) in parallel across worker threads instead of serially on the main thread.
const MAX_BIG_FN_LOCALS: usize = 8_192;
const MAX_BIG_FN_CHARS: i32 = 2_000_000;

struct LocalScope<'a> {
    parent: Option<usize>,
    /// 64-bit Bloom mask over `hash & 63` of declared local names in this scope, rejecting
    /// outer-variable references in a single bitwise AND without scanning `vars` or probing `map`.
    hash_mask: u64,
    /// Compact 16-byte `(hash, local_idx, name)` tuples (4 per cache line): comparing inline
    /// `hash` first avoids dereferencing cold AST node `JsString` pointers on non-matching locals.
    vars: Vec<(u32, u32, &'a JsString)>,
    // After 16 declarations the map owns the complete lookup table. The
    // short list is only needed to populate it once.
    map: LookupMap<&'a JsString, usize>,
}

impl<'a> LocalScope<'a> {
    #[inline]
    fn new(parent: Option<usize>) -> Self {
        Self {
            parent,
            hash_mask: 0,
            vars: Vec::new(),
            map: LookupMap::default(),
        }
    }

    #[inline]
    fn reset(&mut self, parent: Option<usize>) {
        self.parent = parent;
        self.hash_mask = 0;
        self.vars.clear();
        self.map.clear();
    }

    #[inline]
    fn get(&self, name: &JsString, hash: u32) -> Option<usize> {
        if (self.hash_mask & (1u64 << (hash & 63))) == 0 {
            return None;
        }
        if !self.map.is_empty() {
            return self.map.get(name).copied();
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
        if !self.map.is_empty() {
            self.map.insert(name, idx);
        } else {
            self.vars.push((hash, idx as u32, name));
            if self.vars.len() == 16 {
                self.map.reserve(32);
                for &(_, v, k) in &self.vars {
                    self.map.insert(k, v as usize);
                }
            }
        }
    }
}

/// Reusable worker-thread scratch buffers for [`summarize_leaf`], avoiding per-function heap
/// allocations across thousands of functions in a batch.
struct LeafSimScratch<'a> {
    locals: Vec<LocalVar>,
    /// Range `param_start..param_end` in `locals` that are function parameters (index 0 may hold a
    /// named function expression's own local binding when `param_start == 1`).
    param_start: usize,
    param_end: usize,
    /// `(default_expr, param_idx, param_node)` entries for `DEFAULT_VALUE(NAME, default_expr)`
    /// parameters discovered while scanning `paramlist`.
    param_defaults: Vec<(NodeId, usize, NodeId)>,
    /// `scopes[0]` merges parameters and body `var`/hoisted-`function` declarations into one flat
    /// scope so `resolve_local` checks a single scope in the 99% common case.
    scopes: Vec<LocalScope<'a>>,
    // Reset and reuse block scopes on demand, retaining worker-local buffers.
    next_scope: usize,
    block_scopes: LookupMap<NodeId, usize>,
    outer_vars: Vec<(u32, &'a JsString, NodeId, u8)>,
    outer_vars_map: LookupMap<&'a JsString, u16>,
    pinned_props: PinnedIdSet,
    required_pinned_props: SmallIdSet,
    worklist: SimWorkQueue,
    flag_checks: Vec<(NodeId, u8)>,
    polyfill_ref_nodes: Vec<(NodeId, u128)>,
    /// Small unsummarized nested functions directly in `fbody_scope` deferred onto `StagedFallbacks`
    /// for outermost `>= MIN_STAGED_FN_CHARS` functions.
    fallback_fns: Vec<NodeId>,
    fallback_fns_visited: usize,
    fallback_local_refs: Vec<usize>,
    // Carry the token already read by the literal screen. It fits in the
    // padding of (NodeId, usize) on 64-bit targets.
    scan: Vec<(NodeId, Token, usize)>,
    /// Worker-local cache mapping property name -> `prop_universe` / `NEW_PROP_BIT` ID (with
    /// optional `PROP_EXPORTED_*` bits), or `u32::MAX` for extern properties. Safe for `'a`
    /// (`&'a Ast` is immutable) and turns repeat `GETPROP` / `this.prop` lookups across all work
    /// units processed by a worker thread into a single `JsString` hash+ptr-eq hit.
    prop_cache: LookupMap<&'a JsString, u32>,
    staged_recorder: Option<StagedRecorder<u16>>,
}

impl<'a> Default for LeafSimScratch<'a> {
    fn default() -> Self {
        Self {
            locals: Vec::with_capacity(16),
            param_start: 0,
            param_end: 0,
            param_defaults: Vec::new(),
            scopes: vec![LocalScope::new(None)],
            next_scope: 1,
            block_scopes: LookupMap::default(),
            outer_vars: Vec::with_capacity(16),
            outer_vars_map: LookupMap::default(),
            pinned_props: PinnedIdSet::default(),
            required_pinned_props: SmallIdSet::default(),
            worklist: SimWorkQueue::with_capacity(16),
            flag_checks: Vec::new(),
            polyfill_ref_nodes: Vec::new(),
            fallback_fns: Vec::new(),
            fallback_fns_visited: 0,
            fallback_local_refs: Vec::new(),
            scan: Vec::with_capacity(32),
            prop_cache: LookupMap::default(),
            staged_recorder: None,
        }
    }
}

impl<'a> LeafSimScratch<'a> {
    #[inline]
    fn new_block_scope(&mut self, n: NodeId, parent: usize) -> usize {
        let id = self.next_scope;
        self.next_scope += 1;
        if id == self.scopes.len() {
            self.scopes.push(LocalScope::new(Some(parent)));
        } else {
            self.scopes[id].reset(Some(parent));
        }
        self.block_scopes.insert(n, id);
        id
    }

    #[inline]
    fn reset_for_function(&mut self) {
        self.locals.clear();
        self.param_start = 0;
        self.param_end = 0;
        self.param_defaults.clear();
        self.next_scope = 1;
        self.scopes[0].reset(None);
        self.block_scopes.clear();
        self.outer_vars.clear();
        self.outer_vars_map.clear();
        self.pinned_props.clear();
        self.required_pinned_props.clear();
        self.worklist.clear();
        self.flag_checks.clear();
        self.polyfill_ref_nodes.clear();
        self.fallback_fns.clear();
        self.fallback_fns_visited = 0;
        self.fallback_local_refs.clear();
        self.scan.clear();
    }
}

/// Resolves any batch-local `NEW_PROP_BIT` IDs in `props` in-place into global `prop_universe` IDs
/// via `remapped`.
#[inline]
fn resolve_prop_ids_in_place(props: &mut [u32], remapped: &[u32]) {
    for id in props {
        if *id & NEW_PROP_BIT != 0 {
            *id = remapped[(*id & !NEW_PROP_BIT) as usize];
        }
    }
}

fn commit_precomputed_batches(
    compiler: &mut AbstractCompiler,
    valid_epoch: u32,
    batches: Vec<PrecomputedBatch>,
) {
    let total_leaves: usize = batches.iter().map(|b| b.leaves.len()).sum();
    if total_leaves == 0 {
        return;
    }
    compiler
        .remove_unused_code_cache
        .summaries
        .reserve(total_leaves);
    let verify_staged = *STAGED_MODE == StagedMode::Verify;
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
        let has_remap = !remapped.is_empty();
        for mut leaf in batch.leaves {
            if has_remap {
                let s = Arc::make_mut(&mut leaf.summary);
                resolve_prop_ids_in_place(&mut s.pinned_props, &remapped);
                resolve_prop_ids_in_place(&mut s.required_pinned_props, &remapped);
                if let Some(staged) = s.staged.as_deref_mut() {
                    resolve_prop_ids_in_place(&mut staged.req_props, &remapped);
                    resolve_prop_ids_in_place(&mut staged.pinned_props, &remapped);
                }
            }
            if verify_staged && let Some(staged) = leaf.summary.staged.as_deref() {
                RemoveUnusedCode::verify_staged_summary(
                    compiler,
                    leaf.function,
                    &leaf.summary,
                    staged,
                );
            }
            compiler
                .remove_unused_code_cache
                .summaries
                .insert(leaf.function, SummarySlot::new(leaf.summary, valid_epoch));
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
        let unstaged_big_fns = if self.cache_run_count > 0 && *STAGED_MODE != StagedMode::Off {
            std::mem::take(&mut compiler.remove_unused_code_cache.unstaged_big_fns)
        } else {
            Vec::new()
        };
        let want_big_staged = self.cache_run_count > 0 && *STAGED_MODE != StagedMode::Off;

        // On later runs with the same flags, collect only the changed FUNCTION nodes directly from
        // `SyntacticScopeCache::nodes_changed_since` (plus any functions dropped for accessor
        // changes or queued for staged prefill), re-validating flag-only updates in place via
        // `flag_checks` and grouping remaining functions into bottom-up nesting waves.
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
                let mut unstaged_set: LookupSet<NodeId> = LookupSet::default();
                for &f in &unstaged_big_fns {
                    unstaged_set.insert(f);
                }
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
                    'nodes: for n in sn
                        .into_iter()
                        .chain(fn_nodes)
                        .chain(accessor_dropped)
                        .chain(unstaged_big_fns)
                    {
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
                                    if (enclosing.len() as u8).min(7) <= known {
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
                                depth = (*prev_d).saturating_add(1).min(7);
                                continue;
                            }
                            fn_depth.insert(f, depth);
                            let stamp = scope_cache.recorded_deep_stamp(f);
                            let parent = f.get_parent(ast);
                            let nvu = Self::function_name_value_used_ast(ast, f);
                            let mut already_valid = false;
                            let mut check_flags_only = false;
                            let force_staged_rebuild = want_big_staged && unstaged_set.contains(&f);
                            if !force_staged_rebuild && let Some(slot) = summaries.get(&f) {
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
                                } else if f.get_length(ast) <= MAX_BIG_FN_CHARS
                                    && (!self.remove_globals
                                        || !Self::trailing_parameter_is_empty_pattern(ast, f))
                                {
                                    candidates.push((f, stamp));
                                }
                            }
                            depth = depth.saturating_add(1).min(7);
                        }
                    }
                    // Discover newly inserted or moved `FUNCTION` nodes under structurally
                    // changed `SCRIPT`s (e.g. after `CrossChunkCodeMotion` or
                    // `InlineFunctions`), skipping any `FUNCTION` subtree whose summary stamp
                    // is already valid in O(1), while descending into invalidated giant functions
                    // so newly inserted nested functions inside UMD/module wrappers are found.
                    if !changed_scripts.is_empty() {
                        let scan_one_script = |script: NodeId,
                                               stack: &mut Vec<(NodeId, bool, bool)>,
                                               depth_stack: &mut Vec<u8>,
                                               out: &mut Vec<(NodeId, DeepFunctionStamp, u8)>| {
                            let may_contain_function = |n: NodeId| {
                                n.subtree_tokens(ast).may_have_function_or_class()
                                    && (n.has_children(ast) || n.is_function(ast))
                            };
                            stack.clear();
                            depth_stack.clear();
                            let mut ch = script.get_first_child(ast);
                            while let Some(c) = ch {
                                if may_contain_function(c) {
                                    stack.push((c, false, false));
                                }
                                ch = c.get_next(ast);
                            }
                            while let Some((node, is_exit, record_node)) = stack.pop() {
                                if is_exit {
                                    let my_depth = depth_stack.pop().unwrap_or(0);
                                    if let Some(parent_d) = depth_stack.last_mut() {
                                        let next_d = my_depth.saturating_add(1).min(7);
                                        if next_d > *parent_d {
                                            *parent_d = next_d;
                                        }
                                    }
                                    if record_node
                                        && !fn_depth.contains_key(&node)
                                        && node.get_length(ast) <= MAX_BIG_FN_CHARS
                                        && (!self.remove_globals
                                            || !Self::trailing_parameter_is_empty_pattern(
                                                ast, node,
                                            ))
                                    {
                                        let stamp = scope_cache.recorded_deep_stamp(node);
                                        out.push((node, stamp, my_depth));
                                    }
                                    continue;
                                }
                                if node.is_function(ast) {
                                    let already_valid = summaries.get(&node).is_some_and(|slot| {
                                        let s = &slot.summary;
                                        if s.flags != flags {
                                            return false;
                                        }
                                        if slot.validated_epoch != 0
                                            && slot.validated_epoch == valid_epoch
                                            && s.parent == node.get_parent(ast)
                                            && (!s.has_name
                                                || s.name_value_used
                                                    == Self::function_name_value_used_ast(
                                                        ast, node,
                                                    ))
                                        {
                                            return true;
                                        }
                                        let stamp = scope_cache.recorded_deep_stamp(node);
                                        s.parent == node.get_parent(ast)
                                            && (!s.has_name
                                                || s.name_value_used
                                                    == Self::function_name_value_used_ast(
                                                        ast, node,
                                                    ))
                                            && if s.reads_flags {
                                                s.stamp == stamp
                                            } else {
                                                s.stamp.structural_eq(stamp)
                                            }
                                    });
                                    if already_valid {
                                        continue;
                                    }
                                    let should_record = node.get_length(ast) <= MAX_BIG_FN_CHARS
                                        && !fn_depth.contains_key(&node);
                                    stack.push((node, true, should_record));
                                    depth_stack.push(0);
                                }
                                let mut c = node.get_first_child(ast);
                                while let Some(ch) = c {
                                    if may_contain_function(ch) {
                                        stack.push((ch, false, false));
                                    }
                                    c = ch.get_next(ast);
                                }
                            }
                        };
                        let scan_threads = if changed_scripts.len() >= 16 {
                            parallel_thread_count(changed_scripts.len(), 8, 8)
                        } else {
                            1
                        };
                        if scan_threads > 1 {
                            let chunks = run_scoped_with_state(
                                "closure-ruc-scan",
                                scan_threads,
                                &changed_scripts,
                                || (Vec::with_capacity(64), Vec::with_capacity(16), Vec::new()),
                                |(stack, depth_stack, out), _, &script| {
                                    scan_one_script(script, stack, depth_stack, out);
                                },
                                |(_, _, out)| out,
                            );
                            for found in chunks {
                                for (node, stamp, my_depth) in found {
                                    if !fn_depth.contains_key(&node) {
                                        fn_depth.insert(node, my_depth);
                                        candidates.push((node, stamp));
                                    }
                                }
                            }
                        } else {
                            let mut stack = Vec::with_capacity(64);
                            let mut depth_stack = Vec::with_capacity(16);
                            let mut found = Vec::new();
                            for script in changed_scripts {
                                scan_one_script(script, &mut stack, &mut depth_stack, &mut found);
                            }
                            for (node, stamp, my_depth) in found {
                                if !fn_depth.contains_key(&node) {
                                    fn_depth.insert(node, my_depth);
                                    candidates.push((node, stamp));
                                }
                            }
                        }
                    }
                }
                // Narrow flag-only invalidations: re-evaluate the 1..32 recorded flag checks
                // directly on unchanged-structure functions (in parallel when numerous) and
                // refresh `stamp` in place when no queried decision actually changed.
                if flag_candidates.len() >= 64
                    && !self.ast_analyzer.uses_types_for_local_optimization()
                {
                    let flag_threads = parallel_thread_count(flag_candidates.len(), 32, 8);
                    let outcomes: Vec<Vec<(usize, bool)>> = {
                        let ast = &compiler.ast;
                        let ast_analyzer = &self.ast_analyzer;
                        let summaries = &compiler.remove_unused_code_cache.summaries;
                        run_scoped_with_state(
                            "closure-ruc-flags",
                            flag_threads,
                            &flag_candidates,
                            Vec::new,
                            |out, idx, &(f, _)| {
                                if let Some(slot) = summaries.get(&f) {
                                    let holds = flag_checks_hold_ast(
                                        ast,
                                        ast_analyzer,
                                        &slot.summary.flag_checks,
                                    );
                                    out.push((idx, holds));
                                }
                            },
                            |out| out,
                        )
                    };
                    let mut flags_ok = vec![false; flag_candidates.len()];
                    for chunk in outcomes {
                        for (idx, ok) in chunk {
                            flags_ok[idx] = ok;
                        }
                    }
                    for (idx, (f, stamp)) in flag_candidates.into_iter().enumerate() {
                        if flags_ok[idx] {
                            if let Some(slot) =
                                compiler.remove_unused_code_cache.summaries.get_mut(&f)
                            {
                                Arc::make_mut(&mut slot.summary).stamp = stamp;
                                slot.validated_epoch = valid_epoch;
                            }
                        } else if f.get_length(&compiler.ast) <= MAX_BIG_FN_CHARS
                            && (!self.remove_globals
                                || !Self::trailing_parameter_is_empty_pattern(&compiler.ast, f))
                        {
                            candidates.push((f, stamp));
                        }
                    }
                } else {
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
                            } else if f.get_length(&compiler.ast) <= MAX_BIG_FN_CHARS
                                && (!self.remove_globals
                                    || !Self::trailing_parameter_is_empty_pattern(&compiler.ast, f))
                            {
                                candidates.push((f, stamp));
                            }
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
                let mut capped_chars: usize = 0;
                let mut uncapped_chars: usize = 0;
                for &(f, _) in changed_waves.as_ref().unwrap().0.iter().flatten() {
                    let len = f.get_length(ast).max(0) as usize;
                    if len <= MAX_BIG_FN_CHARS as usize {
                        uncapped_chars += len;
                        capped_chars += len.min(32_000);
                    }
                }
                if (*total < 32 && uncapped_chars < 1_200_000)
                    || (*total < 64 && uncapped_chars < 256_000)
                    || capped_chars < 64_000
                    || est_nodes < 50_000
                {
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
            let mut top_keys: Vec<(JsString, bool, bool)> = Vec::new();
            {
                let ast: &Ast = compiler;
                let mut script = root.get_first_child(ast);
                while let Some(s) = script {
                    collect_top_level_polyfills(ast, s, &mut top_keys);
                    script = s.get_next(ast);
                }
            }
            for (key, is_iterator, is_global) in top_keys {
                let Some(bit) = compiler.remove_unused_code_cache.polyfill_bit(&key) else {
                    self.polyfill_mask_overflow = true;
                    return;
                };
                if is_iterator {
                    compiler.remove_unused_code_cache.iterator_polyfill_bits |= bit;
                }
                if is_global {
                    compiler.remove_unused_code_cache.global_polyfill_bits |= bit;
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
                polyfill_key_mask |= 1u64 << (key.hash_bits_u32() & 63);
                polyfill_bits.insert(key.clone(), bit);
            }
        }

        let has_let_const =
            compiler.ast.has_seen_token(Token::LET) || compiler.ast.has_seen_token(Token::CONST);
        let run0_fn_class_hint = if self.remove_unused_this_properties
            && !compiler.remove_unused_code_cache.prev_fn_class_populated
        {
            collect_top_level_fn_class_names(&compiler.ast, root)
        } else {
            LookupSet::default()
        };
        if let Some((waves, _)) = changed_waves {
            let saw_nested_polyfill = AtomicBool::new(false);
            let discovered_polyfills: std::sync::Mutex<Vec<(JsString, bool, bool)>> =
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
                let avg_chars = wave_chars / fns.len().max(1);
                let min_items: usize = if avg_chars >= 16_000 { 1 } else { 16 };
                let threads = if mode == ParallelPrefillMode::Verify {
                    parallel_thread_count(fns.len(), 1, 8).max(1)
                } else if fns.len() < min_items.saturating_mul(2) || wave_chars < 64_000 {
                    1
                } else {
                    crate::parallel_parse::parallel_thread_count_for_chars(
                        fns.len(),
                        min_items,
                        wave_chars,
                        64_000,
                        8,
                    )
                };
                // Group changed functions into small work-stealing chunks while keeping one
                // persistent `LeafSimScratch` + `new_props` table per worker thread.
                let chunk_size = if threads <= 1 {
                    fns.len()
                } else if avg_chars >= 16_000 {
                    1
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
                        global_polyfill_bits: compiler
                            .remove_unused_code_cache
                            .global_polyfill_bits,
                        polyfill_summary_refs: self.use_polyfill_summary_refs(),
                        prop_lookup: &compiler.remove_unused_code_cache.prop_lookup,
                        summaries: &compiler.remove_unused_code_cache.summaries,
                        prev_fn_class_globals: if compiler
                            .remove_unused_code_cache
                            .prev_fn_class_populated
                        {
                            &compiler.remove_unused_code_cache.prev_fn_class_globals
                        } else {
                            &run0_fn_class_hint
                        },
                        flags,
                        nested_enabled: *NESTED_LEAF_RECORDING,
                        tracks_removable_properties: self.tracks_removable_properties(),
                        remove_local_vars: self.remove_local_vars,
                        remove_globals: self.remove_globals,
                        remove_unused_prototype_properties: self.remove_unused_prototype_properties,
                        remove_unused_this_properties: self.remove_unused_this_properties,
                        remove_unused_object_define_properties_definitions: self
                            .remove_unused_object_define_properties_definitions,
                        remove_unused_polyfills: self.remove_unused_polyfills,
                        assume_getters_are_pure: self.assume_getters_are_pure,
                        has_let_const,
                        max_leaf_chars: MAX_BIG_FN_CHARS,
                        max_leaf_locals: MAX_BIG_FN_LOCALS,
                        build_staged: want_big_staged,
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
                commit_precomputed_batches(compiler, valid_epoch, batches);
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
            } else if total_chars < crate::parallel_parse::LONG_PASS_MIN_CHARS {
                1
            } else {
                crate::parallel_parse::parallel_thread_count_for_long_pass(
                    work_units.len(),
                    4,
                    total_chars,
                )
            };
            if (mode != ParallelPrefillMode::Verify && threads < 2) || work_units.is_empty() {
                return;
            }

            // Allow one retry if workers discover nested `$jscomp.polyfill(...)` keys that were
            // not direct top-level statements: add those keys to `polyfill_universe` and re-scan.
            let mut completed_batches: Option<Vec<PrecomputedBatch>> = None;
            for attempt in 0..2 {
                let saw_nested_polyfill = AtomicBool::new(false);
                let discovered_polyfills: std::sync::Mutex<Vec<(JsString, bool, bool)>> =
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
                        global_polyfill_bits: compiler
                            .remove_unused_code_cache
                            .global_polyfill_bits,
                        polyfill_summary_refs: self.use_polyfill_summary_refs(),
                        prop_lookup: &compiler.remove_unused_code_cache.prop_lookup,
                        summaries: &compiler.remove_unused_code_cache.summaries,
                        prev_fn_class_globals: if compiler
                            .remove_unused_code_cache
                            .prev_fn_class_populated
                        {
                            &compiler.remove_unused_code_cache.prev_fn_class_globals
                        } else {
                            &run0_fn_class_hint
                        },
                        flags,
                        nested_enabled: *NESTED_LEAF_RECORDING,
                        tracks_removable_properties: self.tracks_removable_properties(),
                        remove_local_vars: self.remove_local_vars,
                        remove_globals: self.remove_globals,
                        remove_unused_prototype_properties: self.remove_unused_prototype_properties,
                        remove_unused_this_properties: self.remove_unused_this_properties,
                        remove_unused_object_define_properties_definitions: self
                            .remove_unused_object_define_properties_definitions,
                        remove_unused_polyfills: self.remove_unused_polyfills,
                        assume_getters_are_pure: self.assume_getters_are_pure,
                        has_let_const,
                        max_leaf_chars: MAX_LEAF_CHARS,
                        max_leaf_locals: MAX_LEAF_LOCALS,
                        build_staged: false,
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
                for (key, is_iter, is_global) in discovered {
                    if let Some(bit) = compiler.remove_unused_code_cache.polyfill_bit(&key) {
                        polyfill_key_mask |= 1u64 << (key.hash_bits_u32() & 63);
                        polyfill_bits.insert(key, bit);
                        if is_iter {
                            compiler.remove_unused_code_cache.iterator_polyfill_bits |= bit;
                        }
                        if is_global {
                            compiler.remove_unused_code_cache.global_polyfill_bits |= bit;
                        }
                    } else {
                        self.polyfill_mask_overflow = true;
                        return;
                    }
                }
            }
            let Some(batches) = completed_batches else {
                return;
            };
            commit_precomputed_batches(compiler, valid_epoch, batches);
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
            let mut top_keys: Vec<(JsString, bool, bool)> = Vec::new();
            {
                let ast: &Ast = compiler;
                let mut script = root.get_first_child(ast);
                while let Some(s) = script {
                    collect_top_level_polyfills(ast, s, &mut top_keys);
                    script = s.get_next(ast);
                }
            }
            for (key, is_iterator, is_global) in top_keys {
                let Some(bit) = compiler.remove_unused_code_cache.polyfill_bit(&key) else {
                    return Some(candidates.to_vec());
                };
                if is_iterator {
                    compiler.remove_unused_code_cache.iterator_polyfill_bits |= bit;
                }
                if is_global {
                    compiler.remove_unused_code_cache.global_polyfill_bits |= bit;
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
                polyfill_key_mask |= 1u64 << (key.hash_bits_u32() & 63);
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
            global_polyfill_bits: compiler.remove_unused_code_cache.global_polyfill_bits,
            polyfill_summary_refs: self.use_polyfill_summary_refs(),
            prop_lookup: &compiler.remove_unused_code_cache.prop_lookup,
            summaries: &compiler.remove_unused_code_cache.summaries,
            prev_fn_class_globals: &compiler.remove_unused_code_cache.prev_fn_class_globals,
            flags,
            nested_enabled: *NESTED_LEAF_RECORDING,
            tracks_removable_properties: self.tracks_removable_properties(),
            remove_local_vars: self.remove_local_vars,
            remove_globals: self.remove_globals,
            remove_unused_prototype_properties: self.remove_unused_prototype_properties,
            remove_unused_this_properties: self.remove_unused_this_properties,
            remove_unused_object_define_properties_definitions: self
                .remove_unused_object_define_properties_definitions,
            remove_unused_polyfills: self.remove_unused_polyfills,
            assume_getters_are_pure: self.assume_getters_are_pure,
            has_let_const,
            max_leaf_chars: MAX_LEAF_CHARS,
            max_leaf_locals: MAX_LEAF_LOCALS,
            build_staged: false,
        };
        let scope_cache = &compiler.syntactic_scope_cache;
        let saw_nested_polyfill = AtomicBool::new(false);
        let any_mismatch = AtomicBool::new(false);
        let covered = &clean.covered;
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
                if new_props.is_empty() && leaf_matches_clean_old(ctx.ast, &leaf.summary, old) {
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
                    clean
                        .covered
                        .insert(leaf.function, Arc::clone(&leaf.summary));
                    compiler
                        .remove_unused_code_cache
                        .summaries
                        .insert(leaf.function, SummarySlot::new(leaf.summary, valid_epoch));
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

/// Whether `leaf` contributes to a run what `old` did, which `contributes_unconditionally` (see
/// `RemoveUnusedCode::verify_contribution`).
fn leaf_matches_clean_old(
    ast: &Ast,
    leaf: &LeafFunctionSummary,
    old: &LeafFunctionSummary,
) -> bool {
    if leaf.name_non_local != old.name_non_local
        || leaf.required_used_polyfills != old.required_used_polyfills
        || leaf.outer_vars.len() != old.outer_vars.len()
        || leaf.pinned_props.len() != old.pinned_props.len()
        || !leaf.required_pinned_props.is_empty()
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

fn extract_polyfill_key(ast: &Ast, call: NodeId) -> Option<(JsString, bool, bool)> {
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
    let is_global = !is_typed_array && !raw.contains('.');
    let key = if is_typed_array {
        JsString::from(raw.as_str())
    } else {
        JsString::from(raw.rsplit('.').next().unwrap_or(raw.as_str()))
    };
    Some((key, is_iterator, is_global))
}

fn collect_expr_polyfills(ast: &Ast, expr: NodeId, out_keys: &mut Vec<(JsString, bool, bool)>) {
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

fn collect_top_level_polyfills(
    ast: &Ast,
    script: NodeId,
    out_keys: &mut Vec<(JsString, bool, bool)>,
) {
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

fn collect_top_level_fn_class_names(ast: &Ast, root: NodeId) -> LookupSet<JsString> {
    let mut out = LookupSet::default();
    let mut script = root.get_first_child(ast);
    while let Some(s) = script {
        let mut stmt = s.get_first_child(ast);
        while let Some(st) = stmt {
            match st.get_token(ast) {
                Token::FUNCTION | Token::CLASS => {
                    if let Some(name) = st.get_first_child(ast)
                        && name.is_name(ast)
                    {
                        let sr = name.get_string_ref(ast);
                        if !sr.is_empty() {
                            out.insert(sr.clone());
                        }
                    }
                }
                Token::VAR | Token::LET | Token::CONST => {
                    let mut d = st.get_first_child(ast);
                    while let Some(decl) = d {
                        if decl.is_name(ast)
                            && let Some(init) = decl.get_first_child(ast)
                            && (init.is_function(ast) || init.is_class(ast))
                        {
                            out.insert(decl.get_string_ref(ast).clone());
                        }
                        d = decl.get_next(ast);
                    }
                }
                Token::EXPR_RESULT => {
                    if let Some(expr) = st.get_first_child(ast)
                        && expr.is_assign(ast)
                        && let Some(lhs) = expr.get_first_child(ast)
                        && lhs.is_name(ast)
                        && let Some(rhs) = lhs.get_next(ast)
                        && (rhs.is_function(ast) || rhs.is_class(ast))
                    {
                        out.insert(lhs.get_string_ref(ast).clone());
                    }
                }
                _ => {}
            }
            stmt = st.get_next(ast);
        }
        script = s.get_next(ast);
    }
    out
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

type DiscoveredPolyfills = std::sync::Mutex<Vec<(JsString, bool, bool)>>;

fn record_nested_polyfill_call(
    ctx: &SharedCtx<'_>,
    call: NodeId,
    saw_nested_polyfill: &AtomicBool,
    discovered_polyfills: Option<&DiscoveredPolyfills>,
) {
    if let Some((key, is_iter, is_global)) = extract_polyfill_key(ctx.ast, call) {
        if ctx.polyfill_bits.contains_key(&key) {
            return;
        }
        if let Some(discovered) = discovered_polyfills {
            discovered.lock().unwrap().push((key, is_iter, is_global));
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
    discovered_polyfills: &DiscoveredPolyfills,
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
                // Only functions and potential nested polyfill calls are of interest.
                // Leaf nodes cannot contain either, even without a cached summary.
                let groups = c.subtree_tokens(ast);
                if (groups.may_have_function_or_class()
                    || (ctx.remove_unused_polyfills && groups.may_have_call()))
                    && c.has_children(ast)
                {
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

fn flag_checks_hold_ast(ast: &Ast, ast_analyzer: &AstAnalyzer, checks: &[(NodeId, u8)]) -> bool {
    for &(node, tag) in checks {
        let expected = (tag & FLAG_CHECK_RESULT_BIT) != 0;
        let actual = if (tag & FLAG_CHECK_LOCAL_VALUE) != 0 {
            NodeUtil::evaluates_to_local_value(ast, node)
        } else if node.is_call(ast)
            && let Some(info) = node.get_jsdoc_info_ref(ast)
            && info.is_pure_or_break_my_code()
        {
            false
        } else {
            let mut cx = TypedAstAnalyzerContext {
                ast,
                type_registry: None,
            };
            ast_analyzer.may_have_side_effects(&mut cx, node)
        };
        if actual != expected {
            return false;
        }
    }
    true
}

impl LocalVar {
    #[inline]
    fn new(
        decl_name: NodeId,
        is_removable: bool,
        has_non_local: bool,
        is_benign_unused_param: bool,
    ) -> Self {
        Self {
            decl_name,
            is_removable,
            has_non_local,
            has_function_literal: false,
            requires_local_literal: false,
            has_removables: false,
            is_benign_unused_param,
            had_named_prop_assign: false,
            marked_gate: 0,
            non_local_gate: 0,
            req_local_gate: 0,
            fn_class_gate: 0,
            continuations: SimPending::Empty,
            deferred_props: PendingLocalProps::Empty,
        }
    }
}

struct LeafSim<'a, 'b, 'c> {
    ctx: &'a SharedCtx<'a>,
    scope_cache: &'a SyntacticScopeCache,
    local_leaves: &'c [PrecomputedLeaf],
    local_map: &'c LookupMap<NodeId, usize>,
    batch_new_props: &'b mut IndexSet<JsString>,
    scratch: &'b mut LeafSimScratch<'a>,
    saw_nested_polyfill: &'c AtomicBool,
    discovered_polyfills: Option<&'c DiscoveredPolyfills>,
    is_arrow_fn: bool,
    in_body: bool,
    cur_gate: u32,
    use_staged: bool,
    reads_flags: bool,
    flag_checks_overflow: bool,
    prop_access_mask: u128,
    polyfill_mask: u128,
    required_used_polyfills: u128,
    polyfill_replay_bits: u128,
    polyfill_ref_bits: u128,
}

impl<'a, 'b, 'c> LeafSim<'a, 'b, 'c>
where
    'a: 'c,
{
    #[inline]
    fn note_prop_access(&mut self, name: &JsString) {
        self.prop_access_mask |= prop_access_bloom_bits(name);
    }

    #[inline]
    fn staged_union_prop(&mut self, gate: u32, prop_id: u32) -> u32 {
        if !self.use_staged {
            return 0;
        }
        let Some(staged) = self.scratch.staged_recorder.as_mut() else {
            return 0;
        };
        if let Some(next) = staged.union_prop(gate, prop_id) {
            next
        } else {
            self.use_staged = false;
            0
        }
    }

    #[inline]
    fn staged_union_gates(&mut self, g1: u32, g2: u32) -> u32 {
        if !self.use_staged {
            return 0;
        }
        if g1 == 0 {
            return g2;
        }
        if g2 == 0 || g1 == g2 {
            return g1;
        }
        let Some(staged) = self.scratch.staged_recorder.as_mut() else {
            return 0;
        };
        if let Some(next) = staged.union_gates(g1, g2) {
            next
        } else {
            self.use_staged = false;
            0
        }
    }

    #[inline]
    fn staged_union_prop_slice(&mut self, gate: u32, props: &[u32]) -> u32 {
        if !self.use_staged || props.is_empty() {
            return gate;
        }
        let Some(staged) = self.scratch.staged_recorder.as_mut() else {
            return 0;
        };
        if let Some(next) = staged.union_prop_slice(gate, props) {
            next
        } else {
            self.use_staged = false;
            0
        }
    }

    #[inline]
    fn staged_record_pinned(&mut self, gate: u32, prop_id: u32) {
        if self.use_staged
            && let Some(staged) = self.scratch.staged_recorder.as_mut()
        {
            staged.record_pinned(gate, prop_id);
        }
    }

    #[inline]
    fn staged_record_outer(&mut self, gate: u32, outer_idx: u16, mark_flag: u8) {
        if self.use_staged
            && let Some(staged) = self.scratch.staged_recorder.as_mut()
        {
            staged.record_outer_var(gate, outer_idx, mark_flag);
        }
    }

    #[inline]
    fn staged_record_polyfill_ref(&mut self, gate: u32, node: NodeId, bit: u128) {
        if self.use_staged
            && let Some(staged) = self.scratch.staged_recorder.as_mut()
            && !staged.record_polyfill_ref(gate, node, bit)
        {
            self.use_staged = false;
        }
    }

    #[inline]
    fn staged_record_required_polyfill(&mut self, gate: u32, bit: u128) {
        if self.use_staged
            && bit != 0
            && let Some(staged) = self.scratch.staged_recorder.as_mut()
        {
            staged.record_required_polyfill(gate, bit);
        }
    }

    #[inline]
    fn polyfill_bit(&self, name: &JsString) -> Option<u128> {
        if self.ctx.remove_unused_polyfills
            && (self.ctx.polyfill_key_mask & (1u64 << (name.hash_bits_u32() & 63)) != 0)
        {
            self.ctx.polyfill_bits.get(name).copied()
        } else {
            None
        }
    }

    #[inline]
    fn global_polyfill_bit(&self, name: &JsString) -> Option<u128> {
        self.polyfill_bit(name)
            .filter(|&b| (b & self.ctx.global_polyfill_bits) != 0)
    }

    #[inline]
    fn may_match_global_polyfill(&self, name: &JsString) -> bool {
        self.global_polyfill_bit(name).is_some()
    }

    fn note_polyfill_access(&mut self, node: NodeId, bit: u128, check_iterator: bool) {
        self.required_used_polyfills |= bit;
        self.staged_record_required_polyfill(self.cur_gate, bit);
        let mut recorded_complete = (self.polyfill_ref_bits & bit) != 0;
        if recorded_complete {
            if self.use_staged
                && let Some(&(ref_node, _)) = self
                    .scratch
                    .polyfill_ref_nodes
                    .iter()
                    .find(|&&(_, b)| b == bit)
            {
                self.staged_record_polyfill_ref(self.cur_gate, ref_node, bit);
            }
        } else if self.ctx.polyfill_summary_refs
            && self.scratch.polyfill_ref_nodes.len() < MAX_LEAF_POLYFILL_REFS
            && !RemoveUnusedCode::can_node_be_guarded_polyfill_use_ast(
                self.ctx.ast,
                self.ctx.coding_convention,
                None,
                node,
                32,
            )
        {
            let complete = !check_iterator || (self.ctx.iterator_polyfill_bits & bit) == 0;
            if self.record_polyfill_ref(node, bit, complete) && complete {
                recorded_complete = true;
            }
        }
        if !recorded_complete && self.use_staged {
            // Avoid emitting a `StagedSummary` branch gated on a guarded/disjoint polyfill that
            // may never become non-removable and would force the entire wrapper.
            self.use_staged = false;
        }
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
    fn resolve_prop_for_indep(&mut self, prop: &'a JsString) -> u32 {
        if !self.ctx.tracks_removable_properties {
            return u32::MAX;
        }
        self.resolve_non_extern_unexported_prop(prop)
            .unwrap_or(u32::MAX)
    }

    #[inline]
    fn record_polyfill_ref(
        &mut self,
        node: NodeId,
        bit: u128,
        is_complete_unguarded: bool,
    ) -> bool {
        if is_complete_unguarded && (self.polyfill_ref_bits & bit) != 0 {
            self.staged_record_polyfill_ref(self.cur_gate, node, bit);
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
        self.staged_record_polyfill_ref(self.cur_gate, node, bit);
        true
    }

    fn lookup_nested_summary(&self, f: NodeId) -> Option<&'c LeafFunctionSummary> {
        if !self.ctx.nested_enabled {
            return None;
        }
        if let Some(&idx) = self.local_map.get(&f) {
            let s = &self.local_leaves[idx].summary;
            return (!s.name_non_local).then_some(s);
        }
        let s = &self.ctx.summaries.get(&f)?.summary;
        let ast = self.ctx.ast;
        let stamp = self.scope_cache.recorded_deep_stamp(f);
        let stamp_ok = if s.reads_flags {
            s.stamp == stamp
        } else {
            s.stamp.structural_eq(stamp)
        };
        (s.flags == self.ctx.flags
            && !s.name_non_local
            && !s.has_fallback_fns
            && s.parent == f.get_parent(ast)
            && (!s.has_name
                || s.name_value_used == RemoveUnusedCode::function_name_value_used_ast(ast, f))
            && stamp_ok)
            .then_some(s)
    }

    #[inline]
    fn resolve_local(&self, scope_idx: usize, name: &JsString) -> Option<usize> {
        let hash = name.hash_bits_u32();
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
        if !self.record_outer_raw(name_node, flags) {
            return false;
        }
        if let Some(bit) = self.global_polyfill_bit(name_node.get_string_ref(self.ctx.ast)) {
            self.note_polyfill_access(name_node, bit, false);
        }
        true
    }

    fn record_outer_raw(&mut self, name_node: NodeId, flags: u8) -> bool {
        let name = name_node.get_string_ref(self.ctx.ast);
        if name == &*ARGUMENTS_JS_STR || name == &*EVAL_JS_STR {
            return false;
        }
        let mark_flag = flags & OUTER_MARK_NOT_REMOVABLE;
        if !self.scratch.outer_vars_map.is_empty() {
            if let Some(&idx) = self.scratch.outer_vars_map.get(name) {
                self.scratch.outer_vars[idx as usize].3 |= flags;
                self.staged_record_outer(self.cur_gate, idx, mark_flag);
                return true;
            }
            let idx = self.scratch.outer_vars.len();
            if idx >= MAX_LEAF_OUTER_VARS {
                return false;
            }
            let hash = name.hash_bits_u32();
            self.scratch.outer_vars_map.insert(name, idx as u16);
            self.scratch.outer_vars.push((hash, name, name_node, flags));
            self.staged_record_outer(self.cur_gate, idx as u16, mark_flag);
            return true;
        }
        let hash = name.hash_bits_u32();
        for (idx, (existing_h, existing, _, existing_flags)) in
            self.scratch.outer_vars.iter_mut().enumerate()
        {
            if *existing_h == hash && *existing == name {
                *existing_flags |= flags;
                self.staged_record_outer(self.cur_gate, idx as u16, mark_flag);
                return true;
            }
        }
        let idx = self.scratch.outer_vars.len();
        if idx >= MAX_LEAF_OUTER_VARS {
            return false;
        }
        if idx == 16 {
            self.scratch.outer_vars_map.reserve(32);
            for (i, &(_, existing, _, _)) in self.scratch.outer_vars.iter().enumerate() {
                self.scratch.outer_vars_map.insert(existing, i as u16);
            }
            self.scratch.outer_vars_map.insert(name, idx as u16);
        }
        self.scratch.outer_vars.push((hash, name, name_node, flags));
        self.staged_record_outer(self.cur_gate, idx as u16, mark_flag);
        true
    }

    #[inline]
    fn pin_prop(&mut self, prop: &'a JsString) {
        if self.ctx.tracks_removable_properties
            && let Some(id) = self.resolve_non_extern_prop(prop)
        {
            self.scratch
                .pinned_props
                .insert(id, self.in_body && self.cur_gate == 0);
            self.staged_record_pinned(self.cur_gate, id);
        }
    }

    #[inline]
    fn pin_prop_id_gated(&mut self, id: u32, gate: u32, is_direct: bool) {
        if self.ctx.tracks_removable_properties {
            self.scratch.pinned_props.insert(id, is_direct && gate == 0);
            self.staged_record_pinned(gate, id);
        }
    }

    #[inline]
    fn require_pinned_prop_id(&mut self, id: u32) {
        if self.ctx.tracks_removable_properties {
            self.scratch.required_pinned_props.insert(id);
        }
    }

    #[inline]
    fn sim_consider_prop(
        &mut self,
        prop_id: u32,
        is_indep: bool,
        cont: Option<NodeId>,
        scope_idx: usize,
        eff_gate: u32,
        is_direct: bool,
    ) {
        if prop_id == u32::MAX {
            if let Some(c) = cont {
                self.scratch
                    .worklist
                    .push_back(SimWork::Node(c, scope_idx, eff_gate));
            }
        } else if is_indep {
            self.require_pinned_prop_id(prop_id);
            let cont_gate = if eff_gate == 0 && self.scratch.pinned_props.is_direct(prop_id) {
                0
            } else {
                self.staged_union_prop(eff_gate, prop_id)
            };
            if let Some(c) = cont {
                self.scratch
                    .worklist
                    .push_back(SimWork::Node(c, scope_idx, cont_gate));
            }
        } else {
            if let Some(c) = cont {
                self.scratch
                    .worklist
                    .push_back(SimWork::Node(c, scope_idx, eff_gate));
            }
            self.pin_prop_id_gated(prop_id, eff_gate, is_direct);
        }
    }

    #[inline]
    fn set_local_non_local(&mut self, idx: usize) {
        let lv = &mut self.scratch.locals[idx];
        if !lv.has_non_local {
            lv.has_non_local = true;
            lv.non_local_gate = self.cur_gate;
        }
    }

    #[inline]
    fn set_local_requires_literal(&mut self, idx: usize) {
        let lv = &mut self.scratch.locals[idx];
        if !lv.requires_local_literal {
            lv.requires_local_literal = true;
            lv.req_local_gate = self.cur_gate;
        }
    }

    #[inline]
    fn set_local_fn_literal(&mut self, idx: usize) {
        let lv = &mut self.scratch.locals[idx];
        if !lv.has_function_literal {
            lv.has_function_literal = true;
            lv.fn_class_gate = self.cur_gate;
        }
    }

    #[inline]
    fn maybe_trigger_local_not_removable(&mut self, idx: usize) {
        let lv = &self.scratch.locals[idx];
        if lv.is_removable && lv.has_non_local && lv.requires_local_literal {
            let nl = lv.non_local_gate;
            let rl = lv.req_local_gate;
            let mark_gate = self.staged_union_gates(nl, rl);
            self.mark_local_not_removable(idx, mark_gate);
        }
    }

    fn mark_local_not_removable(&mut self, idx: usize, mark_gate: u32) {
        let (conts, props, has_fn_lit, fn_class_gate) = {
            let lv = &mut self.scratch.locals[idx];
            if !lv.is_removable {
                return;
            }
            lv.is_removable = false;
            lv.marked_gate = mark_gate;
            (
                std::mem::take(&mut lv.continuations),
                std::mem::take(&mut lv.deferred_props),
                lv.has_function_literal,
                lv.fn_class_gate,
            )
        };
        let push_work = |sim: &mut Self, w: SimWork| match w {
            SimWork::Node(node, sc, cg) => {
                let g = sim.staged_union_gates(mark_gate, cg);
                sim.scratch.worklist.push_back(SimWork::Node(node, sc, g));
            }
            SimWork::FunctionDecl(node, sc, cg) => {
                let g = sim.staged_union_gates(mark_gate, cg);
                sim.scratch
                    .worklist
                    .push_back(SimWork::FunctionDecl(node, sc, g));
            }
            SimWork::NestedFn(node, sc, cg) => {
                let g = sim.staged_union_gates(mark_gate, cg);
                sim.scratch
                    .worklist
                    .push_back(SimWork::NestedFn(node, sc, g));
            }
        };
        match conts {
            SimPending::Empty => {}
            SimPending::One(cont) => push_work(self, cont),
            SimPending::Many(vec) => {
                for cont in vec {
                    push_work(self, cont);
                }
            }
        }
        let apply_prop = |sim: &mut Self, rem: DeferredLocalProp| {
            let eff_gate = sim.staged_union_gates(mark_gate, rem.created_gate);
            let is_static =
                rem.is_named_prop_on_var && has_fn_lit && sim.ctx.remove_unused_this_properties;
            if is_static && sim.use_staged && fn_class_gate != 0 && fn_class_gate != eff_gate {
                sim.use_staged = false;
            }
            sim.sim_consider_prop(
                rem.prop_id,
                rem.is_indep || is_static,
                rem.cont_node,
                rem.scope_idx,
                eff_gate,
                sim.in_body,
            );
        };
        match props {
            PendingLocalProps::Empty => {}
            PendingLocalProps::One(rem) => apply_prop(self, rem),
            PendingLocalProps::Many(vec) => {
                for rem in vec {
                    apply_prop(self, rem);
                }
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
                && node.subtree_tokens(ast).may_have_call()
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
        if !self.scratch.fallback_fns.is_empty() && self.scratch.fallback_fns.contains(&n) {
            if scope_idx != 0 || !self.use_staged {
                return None;
            }
            let staged = self.scratch.staged_recorder.as_mut()?;
            staged.record_fallback_fn(self.cur_gate, n);
            self.scratch.fallback_fns_visited += 1;
            return Some(());
        }
        let nested = self.lookup_nested_summary(n)?;
        // Pre-check `OUTER_REQUIRES_NON_REMOVABLE` locals before mutating any state: if a
        // referenced local is still removable, defer this nested function onto that local's
        // continuations so it replays as soon as the local is marked non-removable.
        if nested.has_req_non_removable_outer || nested.has_req_no_fn_class_outer {
            for &(name_node, outer_flags) in &nested.outer_vars {
                if let Some(idx) = self.resolve_local(scope_idx, name_node.get_string_ref(ast)) {
                    if (outer_flags & OUTER_REQUIRES_NO_FN_CLASS) != 0
                        && self.ctx.remove_unused_this_properties
                        && self.scratch.locals[idx].has_function_literal
                    {
                        return None;
                    }
                    if (outer_flags & OUTER_REQUIRES_NON_REMOVABLE) != 0
                        && self.scratch.locals[idx].is_removable
                    {
                        self.scratch.locals[idx].has_removables = true;
                        self.scratch.locals[idx]
                            .continuations
                            .push(SimWork::NestedFn(n, scope_idx, self.cur_gate));
                        return Some(());
                    }
                }
            }
        }
        let prev_gate = self.cur_gate;
        let mut hit_gate = prev_gate;
        if self.use_staged {
            if !nested.required_pinned_props.is_empty() {
                hit_gate = self.staged_union_prop_slice(hit_gate, &nested.required_pinned_props);
            }
            if nested.has_req_non_removable_outer && self.use_staged {
                for &(name_node, outer_flags) in &nested.outer_vars {
                    if (outer_flags & OUTER_REQUIRES_NON_REMOVABLE) != 0
                        && let Some(idx) =
                            self.resolve_local(scope_idx, name_node.get_string_ref(ast))
                    {
                        let mg = self.scratch.locals[idx].marked_gate;
                        hit_gate = self.staged_union_gates(hit_gate, mg);
                    }
                }
            }
        }
        self.cur_gate = hit_gate;
        if nested.reads_flags {
            if nested.flag_checks_overflow {
                self.reads_flags = true;
                self.flag_checks_overflow = true;
                self.scratch.flag_checks.clear();
            } else {
                for &(node, tag) in &nested.flag_checks {
                    self.record_flag_check(node, tag);
                }
                self.reads_flags = true;
            }
        }
        self.prop_access_mask |= nested.prop_access_mask;
        self.polyfill_mask &= nested.polyfill_mask;
        self.required_used_polyfills |= nested.required_used_polyfills;
        self.staged_record_required_polyfill(hit_gate, nested.required_used_polyfills);
        for &(ref_node, bit) in &nested.polyfill_ref_nodes {
            let complete = (nested.polyfill_ref_bits & bit) != 0;
            if !self.record_polyfill_ref(ref_node, bit, complete) {
                self.cur_gate = prev_gate;
                return None;
            }
            self.staged_record_polyfill_ref(hit_gate, ref_node, bit);
        }
        let prev_in_body = std::mem::replace(&mut self.in_body, false);
        for &(name_node, outer_flags) in &nested.outer_vars {
            let name = name_node.get_string_ref(ast);
            if let Some(idx) = self.resolve_local(scope_idx, name) {
                if (outer_flags & OUTER_REQUIRES_NO_FN_CLASS) != 0
                    && self.ctx.remove_unused_this_properties
                {
                    self.scratch.locals[idx].had_named_prop_assign = true;
                }
                if outer_flags & OUTER_MARK_NOT_REMOVABLE != 0 {
                    self.mark_local_not_removable(idx, hit_gate);
                }
            } else if !self.record_outer_raw(name_node, outer_flags) {
                self.in_body = prev_in_body;
                self.cur_gate = prev_gate;
                return None;
            }
        }
        self.in_body = prev_in_body;
        for &prop_id in &nested.pinned_props {
            self.pin_prop_id_gated(prop_id, hit_gate, false);
        }
        for &prop_id in &nested.required_pinned_props {
            self.require_pinned_prop_id(prop_id);
        }
        self.cur_gate = prev_gate;
        Some(())
    }

    fn sim_children(&mut self, n: NodeId, scope_idx: usize) -> Option<()> {
        let ast = self.ctx.ast;
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            let tok = c.get_token(ast);
            if !is_noop_leaf_token(tok) {
                self.sim_node_with_token(c, scope_idx, tok)?;
            }
            child = c.get_next(ast);
        }
        Some(())
    }

    #[inline]
    fn sim_node(&mut self, n: NodeId, scope_idx: usize) -> Option<()> {
        self.sim_node_with_token(n, scope_idx, n.get_token(self.ctx.ast))
    }

    fn sim_node_with_token(&mut self, n: NodeId, scope_idx: usize, token: Token) -> Option<()> {
        let ast = self.ctx.ast;
        match token {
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
            | Token::DESTRUCTURING_LHS => None,
            Token::FUNCTION => {
                if NodeUtil::is_function_declaration(ast, n) {
                    let fn_name_node = n.get_first_child(ast).unwrap();
                    let idx = self.resolve_local(scope_idx, fn_name_node.get_string_ref(ast))?;
                    if self.scratch.locals[idx].had_named_prop_assign
                        && self.ctx.remove_unused_this_properties
                    {
                        return None;
                    }
                    self.set_local_fn_literal(idx);
                    let lv = &mut self.scratch.locals[idx];
                    lv.has_removables = true;
                    if lv.is_removable {
                        lv.continuations
                            .push(SimWork::FunctionDecl(n, scope_idx, self.cur_gate));
                    } else {
                        let mg = lv.marked_gate;
                        let eff_gate = self.staged_union_gates(self.cur_gate, mg);
                        self.scratch
                            .worklist
                            .push_back(SimWork::FunctionDecl(n, scope_idx, eff_gate));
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
                    if name == &*ARGUMENTS_JS_STR || name == &*EVAL_JS_STR {
                        return None;
                    }
                    if let Some(idx) = self.resolve_local(scope_idx, name) {
                        self.scratch.locals[idx].has_removables = true;
                        self.set_local_requires_literal(idx);
                        self.maybe_trigger_local_not_removable(idx);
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
                    self.mark_local_not_removable(idx, self.cur_gate);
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
                if self.ctx.remove_unused_polyfills && is_jscomp_polyfill(ast, callee) {
                    record_nested_polyfill_call(
                        self.ctx,
                        n,
                        self.saw_nested_polyfill,
                        self.discovered_polyfills,
                    );
                    return None;
                }
                let callee_tok = callee.get_token(ast);
                if let Some(arg) = callee.get_next(ast)
                    && arg.is_string_lit(ast)
                    && self
                        .ctx
                        .coding_convention
                        .is_property_rename_function(ast, callee)
                {
                    self.pin_prop(arg.get_string_ref(ast));
                    return self.sim_children(n, scope_idx);
                }
                if callee_tok == Token::GETPROP
                    && callee.get_string_ref(ast).as_units().len() == 16
                    && n.has_x_children(ast, 3)
                    && NodeUtil::is_object_define_properties_definition(ast, n)
                {
                    return self.sim_object_define_properties_call(n, scope_idx);
                }
                if is_jscomp_create_data_property_call(ast, callee, n) {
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
                }) && self
                    .ctx
                    .coding_convention
                    .get_classes_defined_by_call(ast, n)
                    .is_some()
                {
                    return None;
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
                let lit_parent = n.get_parent(ast).unwrap();
                if is_assignment_to_prototype(ast, lit_parent) {
                    return self.sim_prototype_literal(n, scope_idx);
                }
                if is_object_define_properties_second_argument(ast, n) {
                    return self.sim_object_define_properties_literal(n, scope_idx);
                }
                let mut prop = n.get_first_child(ast);
                while let Some(p) = prop {
                    if p.is_string_key(ast) {
                        let s = p.get_string_ref(ast);
                        self.note_prop_access(s);
                        self.pin_prop(s);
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
                    if name == &*EVAL_JS_STR {
                        return None;
                    }
                    if let Some(idx) = self.resolve_local(for_scope, name) {
                        self.mark_local_not_removable(idx, self.cur_gate);
                    } else if !self.record_outer(target, OUTER_MARK_NOT_REMOVABLE) {
                        return None;
                    }
                } else if NodeUtil::is_name_declaration(ast, Some(target)) {
                    let decl = target.get_only_child(ast);
                    if !decl.is_name(ast) || decl.has_children(ast) {
                        return None;
                    }
                    let idx = self.resolve_local(for_scope, decl.get_string_ref(ast))?;
                    self.mark_local_not_removable(idx, self.cur_gate);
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
                    if name.as_units().first() == Some(&u16::from(b'#'))
                        && n.is_private_identifier(ast)
                    {
                        return None;
                    }
                    if name == &*EVAL_JS_STR {
                        return None;
                    }
                    if name == &*ARGUMENTS_JS_STR {
                        if self.is_arrow_fn {
                            return None;
                        }
                        if self.ctx.remove_local_vars {
                            for idx in self.scratch.param_start..self.scratch.param_end {
                                self.mark_local_not_removable(idx, self.cur_gate);
                            }
                        }
                    } else if let Some(idx) = self.resolve_local(scope_idx, name) {
                        self.mark_local_not_removable(idx, self.cur_gate);
                    } else if !self.record_outer(n, OUTER_MARK_NOT_REMOVABLE) {
                        return None;
                    }
                }
                Some(())
            }
            Token::GETPROP | Token::OPTCHAIN_GETPROP => {
                let prop_ref = n.get_string_ref(ast);
                self.note_prop_access(prop_ref);
                if let Some(bit) = self.polyfill_bit(prop_ref) {
                    self.note_polyfill_access(n, bit, true);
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

    fn sim_object_define_properties_call(
        &mut self,
        call_node: NodeId,
        scope_idx: usize,
    ) -> Option<()> {
        let ast = self.ctx.ast;
        let callee = call_node.get_first_child(ast).unwrap();
        let target_object = callee.get_next(ast).unwrap();
        let property_definitions = target_object.get_next(ast).unwrap();
        if (target_object.is_name(ast) || is_name_dot_prototype(ast, target_object))
            && !NodeUtil::is_expression_result_used(ast, call_node)
        {
            let name_node = if target_object.is_name(ast) {
                target_object
            } else {
                self.note_prop_access(&PROTOTYPE_JS_STR);
                target_object.get_first_child(ast).unwrap()
            };
            // Only local target_object is supported (outer ClassSetupCall aborts leaf recording).
            let idx = self.resolve_local(scope_idx, name_node.get_string_ref(ast))?;
            let defs_eager = self.may_have_side_effects(property_definitions)?;
            if defs_eager {
                self.sim_node(property_definitions, scope_idx)?;
            }
            self.scratch.locals[idx].has_removables = true;
            self.set_local_requires_literal(idx);
            self.maybe_trigger_local_not_removable(idx);
            let is_rem = self.scratch.locals[idx].is_removable;
            if is_rem {
                let lv = &mut self.scratch.locals[idx];
                lv.continuations
                    .push(SimWork::Node(callee, scope_idx, self.cur_gate));
                if !defs_eager {
                    lv.continuations.push(SimWork::Node(
                        property_definitions,
                        scope_idx,
                        self.cur_gate,
                    ));
                }
            } else {
                let mg = self.scratch.locals[idx].marked_gate;
                let eff_gate = self.staged_union_gates(self.cur_gate, mg);
                self.scratch
                    .worklist
                    .push_back(SimWork::Node(callee, scope_idx, eff_gate));
                if !defs_eager {
                    self.scratch.worklist.push_back(SimWork::Node(
                        property_definitions,
                        scope_idx,
                        eff_gate,
                    ));
                }
            }
            Some(())
        } else {
            self.sim_node(callee, scope_idx)?;
            self.sim_node(target_object, scope_idx)?;
            self.sim_node(property_definitions, scope_idx)
        }
    }

    fn sim_object_define_properties_literal(
        &mut self,
        property_definitions: NodeId,
        scope_idx: usize,
    ) -> Option<()> {
        let ast = self.ctx.ast;
        let mut prop = property_definitions.get_first_child(ast);
        while let Some(p) = prop {
            if p.is_quoted_string_key(ast) {
                let s = p.get_string_ref(ast);
                self.note_prop_access(s);
                self.pin_prop(s);
                self.sim_node(p.get_only_child(ast), scope_idx)?;
            } else if p.is_string_key(ast) {
                let s = p.get_string_ref(ast);
                self.note_prop_access(s);
                let def = p.get_only_child(ast);
                if self.may_have_side_effects(def)? {
                    self.sim_node(def, scope_idx)?;
                } else {
                    let prop_id = self.resolve_prop_for_indep(s);
                    self.sim_consider_prop(
                        prop_id,
                        self.ctx.remove_unused_object_define_properties_definitions,
                        Some(def),
                        scope_idx,
                        self.cur_gate,
                        self.in_body,
                    );
                }
            } else {
                self.sim_node(p, scope_idx)?;
            }
            prop = p.get_next(ast);
        }
        Some(())
    }

    fn sim_prototype_literal(&mut self, object_literal: NodeId, scope_idx: usize) -> Option<()> {
        let ast = self.ctx.ast;
        let mut prop = object_literal.get_first_child(ast);
        while let Some(p) = prop {
            if p.is_string_key(ast) {
                self.note_prop_access(p.get_string_ref(ast));
            }
            if p.is_computed_prop(ast) || p.is_quoted_string_key(ast) {
                self.sim_children(p, scope_idx)?;
            } else if p.is_string_key(ast)
                || p.is_member_function_def(ast)
                || NodeUtil::is_get_or_set_key(ast, p)
            {
                let val = p.get_only_child(ast);
                if self.may_have_side_effects(val)? {
                    self.sim_node(val, scope_idx)?;
                } else {
                    let prop_id = self.resolve_prop_for_indep(p.get_string_ref(ast));
                    self.sim_consider_prop(
                        prop_id,
                        self.ctx.remove_unused_prototype_properties,
                        Some(val),
                        scope_idx,
                        self.cur_gate,
                        self.in_body,
                    );
                }
            } else {
                return None;
            }
            prop = p.get_next(ast);
        }
        Some(())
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
                        self.mark_local_not_removable(idx, self.cur_gate);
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
                        self.scratch.locals[idx].has_removables = true;
                        if is_local && unwrapped.is_function(ast) {
                            if self.scratch.locals[idx].had_named_prop_assign
                                && self.ctx.remove_unused_this_properties
                            {
                                return None;
                            }
                            self.set_local_fn_literal(idx);
                        } else if !is_local {
                            self.set_local_non_local(idx);
                        }
                        self.maybe_trigger_local_not_removable(idx);
                        if self.scratch.locals[idx].is_removable {
                            self.scratch.locals[idx].continuations.push(SimWork::Node(
                                val,
                                scope_idx,
                                self.cur_gate,
                            ));
                        } else {
                            let mg = self.scratch.locals[idx].marked_gate;
                            let eff_gate = self.staged_union_gates(self.cur_gate, mg);
                            self.scratch
                                .worklist
                                .push_back(SimWork::Node(val, scope_idx, eff_gate));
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
                    self.set_local_fn_literal(idx);
                }
            } else {
                self.set_local_non_local(idx);
            }
        }
        self.scratch.locals[idx].has_removables = true;
        self.maybe_trigger_local_not_removable(idx);
        if let Some(val) = deferred {
            if self.scratch.locals[idx].is_removable {
                self.scratch.locals[idx].continuations.push(SimWork::Node(
                    val,
                    scope_idx,
                    self.cur_gate,
                ));
            } else {
                let mg = self.scratch.locals[idx].marked_gate;
                let eff_gate = self.staged_union_gates(self.cur_gate, mg);
                self.scratch
                    .worklist
                    .push_back(SimWork::Node(val, scope_idx, eff_gate));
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
                self.scratch.locals[idx].has_removables = true;
                if is_fn_lit {
                    if self.scratch.locals[idx].had_named_prop_assign
                        && self.ctx.remove_unused_this_properties
                    {
                        return None;
                    }
                    self.set_local_fn_literal(idx);
                } else if !is_local {
                    self.set_local_non_local(idx);
                }
                self.maybe_trigger_local_not_removable(idx);
                if !eager {
                    if self.scratch.locals[idx].is_removable {
                        self.scratch.locals[idx].continuations.push(SimWork::Node(
                            rhs,
                            scope_idx,
                            self.cur_gate,
                        ));
                    } else {
                        let mg = self.scratch.locals[idx].marked_gate;
                        let eff_gate = self.staged_union_gates(self.cur_gate, mg);
                        self.scratch
                            .worklist
                            .push_back(SimWork::Node(rhs, scope_idx, eff_gate));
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
                        .push_back(SimWork::Node(rhs, scope_idx, self.cur_gate));
                }
                Some(())
            }
        } else if lhs.is_get_prop(ast) {
            let obj = lhs.get_first_child(ast).unwrap();
            let prop = lhs.get_string_ref(ast);
            let is_dot_proto = is_dot_prototype(ast, obj);
            self.note_prop_access(prop);
            if is_dot_proto {
                self.note_prop_access(&PROTOTYPE_JS_STR);
            }
            let is_prototype_method_def = is_dot_proto && rhs.is_function(ast);
            if !is_prototype_method_def
                && self.consider_accessor(lhs, PropertyAccessKind::SETTER_ONLY)
            {
                self.sim_node(obj, scope_idx)?;
                return self.sim_node(rhs, scope_idx);
            }
            if obj.is_name(ast) {
                let result_used = NodeUtil::is_expression_result_used(ast, assign);
                let eager = self.may_have_side_effects(rhs)? || result_used;
                let cont = (!eager).then_some(rhs);
                if prop == &*PROTOTYPE_JS_STR {
                    // `varName.prototype = rhs`
                    if let Some(idx) = self.resolve_local(scope_idx, obj.get_string_ref(ast)) {
                        if eager {
                            self.sim_node(rhs, scope_idx)?;
                        }
                        let is_local = if result_used {
                            false
                        } else {
                            let unwrapped = maybe_unwrap_qname_or_default_value_node(ast, lhs, rhs);
                            let local = NodeUtil::evaluates_to_local_value(ast, unwrapped);
                            if expr_reads_new_flags(ast, unwrapped) {
                                self.record_flag_check(
                                    unwrapped,
                                    FLAG_CHECK_LOCAL_VALUE | u8::from(local),
                                );
                            }
                            local
                        };
                        if !is_local {
                            self.set_local_non_local(idx);
                        }
                        self.scratch.locals[idx].has_removables = true;
                        self.set_local_requires_literal(idx);
                        self.maybe_trigger_local_not_removable(idx);
                        let proto_id = self.resolve_prop_for_indep(prop);
                        if self.scratch.locals[idx].is_removable {
                            self.scratch.locals[idx]
                                .deferred_props
                                .push(DeferredLocalProp {
                                    prop_id: proto_id,
                                    is_indep: false,
                                    cont_node: cont,
                                    scope_idx,
                                    created_gate: self.cur_gate,
                                    is_named_prop_on_var: false,
                                });
                        } else {
                            let mg = self.scratch.locals[idx].marked_gate;
                            let eff_gate = self.staged_union_gates(self.cur_gate, mg);
                            self.sim_consider_prop(
                                proto_id,
                                false,
                                cont,
                                scope_idx,
                                eff_gate,
                                self.in_body,
                            );
                        }
                        return Some(());
                    } else {
                        if !self.record_outer(obj, OUTER_REQUIRES_NON_REMOVABLE) {
                            return None;
                        }
                        if eager {
                            self.sim_node(rhs, scope_idx)?;
                        }
                        let proto_id = self.resolve_prop_for_indep(prop);
                        self.sim_consider_prop(
                            proto_id,
                            false,
                            cont,
                            scope_idx,
                            self.cur_gate,
                            self.in_body,
                        );
                        return Some(());
                    }
                }
                if let Some(idx) = self.resolve_local(scope_idx, obj.get_string_ref(ast)) {
                    if eager {
                        self.sim_node(rhs, scope_idx)?;
                    }
                    let has_fn_lit = self.scratch.locals[idx].has_function_literal;
                    if !has_fn_lit {
                        self.scratch.locals[idx].had_named_prop_assign = true;
                    }
                    self.scratch.locals[idx].has_removables = true;
                    self.set_local_requires_literal(idx);
                    self.maybe_trigger_local_not_removable(idx);
                    let prop_id = self.resolve_prop_for_indep(prop);
                    let is_static = has_fn_lit && self.ctx.remove_unused_this_properties;
                    if self.scratch.locals[idx].is_removable {
                        self.scratch.locals[idx]
                            .deferred_props
                            .push(DeferredLocalProp {
                                prop_id,
                                is_indep: is_static,
                                cont_node: cont,
                                scope_idx,
                                created_gate: self.cur_gate,
                                is_named_prop_on_var: true,
                            });
                    } else {
                        let mg = self.scratch.locals[idx].marked_gate;
                        let fcg = self.scratch.locals[idx].fn_class_gate;
                        let eff_gate = self.staged_union_gates(self.cur_gate, mg);
                        if is_static && self.use_staged && fcg != 0 && fcg != eff_gate {
                            self.use_staged = false;
                        }
                        self.sim_consider_prop(
                            prop_id,
                            is_static,
                            cont,
                            scope_idx,
                            eff_gate,
                            self.in_body,
                        );
                    }
                    Some(())
                } else {
                    // `outerObj.prop = rhs`: safe once `outerObj` is non-removable. When
                    // `remove_unused_this_properties` is enabled and `outerObj` is not a known
                    // global function/class, record `OUTER_REQUIRES_NO_FN_CLASS` and pin `prop`
                    // unconditionally (matching serial traversal for plain/extern namespace objects)
                    // rather than gating the branch on `prop`.
                    let prop_id = self.resolve_prop_for_indep(prop);
                    let obj_name = obj.get_string_ref(ast);
                    let is_local_exported = self.ctx.coding_convention.is_exported(obj_name, true);
                    let is_static_outer = self.ctx.remove_unused_this_properties
                        && prop_id != u32::MAX
                        && !is_local_exported
                        && self.ctx.prev_fn_class_globals.contains(obj_name);
                    let outer_flags = if self.ctx.remove_unused_this_properties
                        && prop_id != u32::MAX
                        && !is_local_exported
                        && !is_static_outer
                    {
                        OUTER_REQUIRES_NON_REMOVABLE | OUTER_REQUIRES_NO_FN_CLASS
                    } else {
                        OUTER_REQUIRES_NON_REMOVABLE
                    };
                    if !self.record_outer(obj, outer_flags) {
                        return None;
                    }
                    if eager {
                        self.sim_node(rhs, scope_idx)?;
                    }
                    self.sim_consider_prop(
                        prop_id,
                        is_static_outer,
                        cont,
                        scope_idx,
                        self.cur_gate,
                        self.in_body && !is_static_outer,
                    );
                    Some(())
                }
            } else if is_dot_proto {
                // `objExpr.prototype.prop = rhs`
                let obj_expr = obj.get_first_child(ast).unwrap();
                let eager = self.may_have_side_effects(rhs)?
                    || NodeUtil::is_expression_result_used(ast, assign);
                let cont = (!eager).then_some(rhs);
                if eager {
                    self.sim_node(rhs, scope_idx)?;
                }
                let prop_id = self.resolve_prop_for_indep(prop);
                let is_indep = self.ctx.remove_unused_prototype_properties;
                if obj_expr.is_name(ast) {
                    if let Some(idx) = self.resolve_local(scope_idx, obj_expr.get_string_ref(ast)) {
                        self.scratch.locals[idx].has_removables = true;
                        self.set_local_requires_literal(idx);
                        self.maybe_trigger_local_not_removable(idx);
                        if self.scratch.locals[idx].is_removable {
                            self.scratch.locals[idx]
                                .deferred_props
                                .push(DeferredLocalProp {
                                    prop_id,
                                    is_indep,
                                    cont_node: cont,
                                    scope_idx,
                                    created_gate: self.cur_gate,
                                    is_named_prop_on_var: false,
                                });
                        } else {
                            let mg = self.scratch.locals[idx].marked_gate;
                            let eff_gate = self.staged_union_gates(self.cur_gate, mg);
                            self.sim_consider_prop(
                                prop_id,
                                is_indep,
                                cont,
                                scope_idx,
                                eff_gate,
                                self.in_body,
                            );
                        }
                    } else {
                        if !self.record_outer(obj_expr, OUTER_REQUIRES_NON_REMOVABLE) {
                            return None;
                        }
                        self.sim_consider_prop(
                            prop_id,
                            is_indep,
                            cont,
                            scope_idx,
                            self.cur_gate,
                            self.in_body && !is_indep,
                        );
                    }
                    Some(())
                } else {
                    // `(objExpr).prototype.prop = rhs`
                    let obj_eager = self.may_have_side_effects(obj_expr)?;
                    if obj_eager {
                        self.sim_node(obj_expr, scope_idx)?;
                    }
                    let cont_gate = if prop_id == u32::MAX {
                        self.cur_gate
                    } else if is_indep {
                        self.require_pinned_prop_id(prop_id);
                        self.staged_union_prop(self.cur_gate, prop_id)
                    } else {
                        self.cur_gate
                    };
                    if let Some(c) = cont {
                        self.scratch
                            .worklist
                            .push_back(SimWork::Node(c, scope_idx, cont_gate));
                    }
                    if !obj_eager {
                        self.scratch
                            .worklist
                            .push_back(SimWork::Node(obj_expr, scope_idx, cont_gate));
                    }
                    if prop_id != u32::MAX && !is_indep {
                        self.pin_prop_id_gated(prop_id, self.cur_gate, self.in_body);
                    }
                    Some(())
                }
            } else if obj.is_this(ast) {
                let eager = self.may_have_side_effects(rhs)?
                    || NodeUtil::is_expression_result_used(ast, assign);
                if eager {
                    self.sim_node(rhs, scope_idx)?;
                }
                let prop_id = self.resolve_prop_for_indep(prop);
                self.sim_consider_prop(
                    prop_id,
                    self.ctx.remove_unused_this_properties,
                    (!eager).then_some(rhs),
                    scope_idx,
                    self.cur_gate,
                    self.in_body,
                );
                Some(())
            } else {
                self.sim_node(lhs, scope_idx)?;
                self.sim_node(rhs, scope_idx)
            }
        } else if lhs.is_get_elem(ast) {
            let obj = lhs.get_first_child(ast).unwrap();
            let key = lhs.get_last_child(ast).unwrap();
            let var_name_node = if obj.is_name(ast) {
                Some(obj)
            } else if is_name_dot_prototype(ast, obj) {
                self.note_prop_access(&PROTOTYPE_JS_STR);
                obj.get_first_child(ast)
            } else {
                None
            };
            if let Some(var_name_node) = var_name_node {
                let key_eager = self.may_have_side_effects(key)?;
                let rhs_eager = self.may_have_side_effects(rhs)?
                    || NodeUtil::is_expression_result_used(ast, assign);
                if let Some(idx) = self.resolve_local(scope_idx, var_name_node.get_string_ref(ast))
                {
                    if key_eager {
                        self.sim_node(key, scope_idx)?;
                    }
                    if rhs_eager {
                        self.sim_node(rhs, scope_idx)?;
                    }
                    self.scratch.locals[idx].has_removables = true;
                    self.set_local_requires_literal(idx);
                    self.maybe_trigger_local_not_removable(idx);
                    if self.scratch.locals[idx].is_removable {
                        if !key_eager {
                            self.scratch.locals[idx].continuations.push(SimWork::Node(
                                key,
                                scope_idx,
                                self.cur_gate,
                            ));
                        }
                        if !rhs_eager {
                            self.scratch.locals[idx].continuations.push(SimWork::Node(
                                rhs,
                                scope_idx,
                                self.cur_gate,
                            ));
                        }
                    } else {
                        let mg = self.scratch.locals[idx].marked_gate;
                        let eff_gate = self.staged_union_gates(self.cur_gate, mg);
                        if !key_eager {
                            self.scratch
                                .worklist
                                .push_back(SimWork::Node(key, scope_idx, eff_gate));
                        }
                        if !rhs_eager {
                            self.scratch
                                .worklist
                                .push_back(SimWork::Node(rhs, scope_idx, eff_gate));
                        }
                    }
                    Some(())
                } else {
                    if !self.record_outer(var_name_node, OUTER_REQUIRES_NON_REMOVABLE) {
                        return None;
                    }
                    if key_eager {
                        self.sim_node(key, scope_idx)?;
                    } else {
                        self.scratch.worklist.push_back(SimWork::Node(
                            key,
                            scope_idx,
                            self.cur_gate,
                        ));
                    }
                    if rhs_eager {
                        self.sim_node(rhs, scope_idx)?;
                    } else {
                        self.scratch.worklist.push_back(SimWork::Node(
                            rhs,
                            scope_idx,
                            self.cur_gate,
                        ));
                    }
                    Some(())
                }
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
            self.note_prop_access(target.get_string_ref(ast));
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
                }
                let prop_id = self.resolve_prop_for_indep(prop);
                self.sim_consider_prop(
                    prop_id,
                    self.ctx.remove_unused_this_properties,
                    (!eager).then_some(rhs),
                    scope_idx,
                    self.cur_gate,
                    self.in_body,
                );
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
            self.note_prop_access(arg.get_string_ref(ast));
            if self.consider_accessor(arg, PropertyAccessKind::GETTER_AND_SETTER) {
                return self.sim_node(obj, scope_idx);
            }
            if obj.is_this(ast) {
                let prop = arg.get_string_ref(ast);
                let prop_id = self.resolve_prop_for_indep(prop);
                self.sim_consider_prop(
                    prop_id,
                    self.ctx.remove_unused_this_properties,
                    None,
                    scope_idx,
                    self.cur_gate,
                    self.in_body,
                );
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

#[inline]
fn is_outermost_function(ast: &Ast, parent: Option<NodeId>) -> bool {
    let mut cur = parent;
    while let Some(n) = cur {
        if n.is_function(ast) {
            return false;
        }
        if n.is_script(ast) {
            return true;
        }
        cur = n.get_parent(ast);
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
    saw_nested_polyfill: &'c AtomicBool,
    discovered_polyfills: Option<&'c DiscoveredPolyfills>,
) -> Option<PrecomputedLeaf>
where
    'a: 'c,
{
    let ast = ctx.ast;
    let (arguments, eval) = (&*ARGUMENTS_JS_STR, &*EVAL_JS_STR);
    let fn_len = function.get_length(ast);
    if fn_len > ctx.max_leaf_chars {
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
        && ((is_fn_decl && name_value_used && !parent.is_some_and(|p| p.is_script(ast)))
            || fn_name_ref == arguments
            || fn_name_ref == eval
            || (!is_fn_decl
                && ctx.remove_unused_polyfills
                && (ctx.polyfill_key_mask & (1u64 << (fn_name_ref.hash_bits_u32() & 63)) != 0)
                && ctx
                    .polyfill_bits
                    .get(fn_name_ref)
                    .is_some_and(|&b| (b & ctx.global_polyfill_bits) != 0)))
    {
        return None;
    }

    let use_staged =
        ctx.build_staged && fn_len >= MIN_STAGED_FN_CHARS && is_outermost_function(ast, parent);
    scratch.reset_for_function();
    scratch.param_defaults.clear();
    if use_staged {
        if let Some(sr) = scratch.staged_recorder.as_mut() {
            sr.clear();
        } else {
            scratch.staged_recorder = Some(StagedRecorder::new());
        }
    }

    let mut sim = LeafSim {
        ctx,
        scope_cache,
        local_leaves,
        local_map,
        batch_new_props,
        scratch,
        saw_nested_polyfill,
        discovered_polyfills,
        is_arrow_fn: function.is_arrow_function(ast),
        in_body: true,
        cur_gate: 0,
        use_staged,
        reads_flags: false,
        flag_checks_overflow: false,
        prop_access_mask: 0,
        polyfill_mask: u128::MAX,
        required_used_polyfills: 0,
        polyfill_replay_bits: 0,
        polyfill_ref_bits: 0,
    };

    // Declare optional named function expression binding in scope 0 (`fparam_scope`), then
    // simple, `DEFAULT_VALUE(NAME, expr)`, and `ITER_REST(NAME)` parameters.
    let max_locals = ctx.max_leaf_locals;
    if is_named && !is_fn_decl {
        let is_removable =
            ctx.remove_local_vars && !ctx.coding_convention.is_exported(fn_name_ref, true);
        let hash = fn_name_ref.hash_bits_u32();
        sim.scratch.locals.push(LocalVar::new(
            name_node,
            is_removable,
            name_value_used,
            false,
        ));
        sim.scratch.scopes[0].insert(fn_name_ref, hash, 0);
    }
    sim.scratch.param_start = sim.scratch.locals.len();
    let mut param = paramlist.get_first_child(ast);
    while let Some(p) = param {
        if sim.scratch.locals.len() >= max_locals {
            return None;
        }
        let p_tok = p.get_token(ast);
        let (name_param, default_expr, is_simple_name) = match p_tok {
            Token::NAME if !p.has_children(ast) => (p, None, true),
            Token::ITER_REST => {
                let target = p.get_only_child(ast);
                if !target.is_name(ast) || target.has_children(ast) {
                    return None;
                }
                (target, None, false)
            }
            Token::DEFAULT_VALUE => {
                let target = p.get_first_child(ast)?;
                let def_val = target.get_next(ast)?;
                if !target.is_name(ast)
                    || target.has_children(ast)
                    || def_val.get_next(ast).is_some()
                {
                    return None;
                }
                let dg = def_val.subtree_tokens(ast);
                if dg.may_have_function_or_class() || dg.may_have_declaration() {
                    return None;
                }
                (target, Some(def_val), false)
            }
            _ => return None,
        };
        let name = name_param.get_string_ref(ast);
        if name == arguments || name == eval || sim.may_match_global_polyfill(name) {
            return None;
        }
        let hash = name.hash_bits_u32();
        if sim.scratch.scopes[0].contains(name, hash) {
            return None;
        }
        let is_removable = ctx.remove_local_vars && !ctx.coding_convention.is_exported(name, true);
        let is_benign = is_simple_name
            && (!ctx.remove_globals || (p.is_unused_parameter(ast) && p.get_next(ast).is_some()));
        let idx = sim.scratch.locals.len();
        sim.scratch
            .locals
            .push(LocalVar::new(name_param, is_removable, true, is_benign));
        if !is_simple_name {
            sim.scratch.locals[idx].has_removables = true;
        }
        sim.scratch.scopes[0].insert(name, hash, idx);
        if let Some(def_val) = default_expr {
            sim.scratch.param_defaults.push((def_val, idx, p));
        }
        param = p.get_next(ast);
    }
    sim.scratch.param_end = sim.scratch.locals.len();

    // Pass 1 (declaration & scope discovery over `body`): uses `SubtreeTokens` to skip subtrees
    // that cannot contain `VAR`/`LET`/`CONST`/`CATCH`/`IMPORT`/`FUNCTION`/`CLASS`, avoiding a
    // second full-AST expression walk. Expression-level syntax screens and `prop_access_mask` run
    // directly inside Pass 2 (`sim_node`).
    let body_groups = body.subtree_tokens(ast);
    if body_groups.may_have_declaration() || body_groups.may_have_function_or_class() {
        let mut child = body.get_first_child(ast);
        while let Some(c) = child {
            let g = c.subtree_tokens(ast);
            if g.may_have_declaration() || g.may_have_function_or_class() {
                sim.scratch.scan.push((c, c.get_token(ast), 0));
            }
            child = c.get_next(ast);
        }
    }
    while let Some((n, tok, cur_scope)) = sim.scratch.scan.pop() {
        let mut child_scope = cur_scope;
        match tok {
            Token::FUNCTION => {
                // Absorb nested function expressions and local function declarations whose own
                // summary is already available (without scanning inside their validated subtrees).
                // For outermost `>= MIN_STAGED_FN_CHARS` wrappers, allow up to 32 small directly
                // enclosed (`cur_scope == 0`) unsummarized nested functions to defer onto
                // `StagedFallbacks` instead of aborting the entire wrapper.
                if sim.lookup_nested_summary(n).is_none() {
                    if sim.use_staged
                        && cur_scope == 0
                        && n.get_length(ast) <= 32_768
                        && sim.scratch.fallback_fns.len() < 32
                    {
                        sim.scratch.fallback_fns.push(n);
                    } else {
                        return None;
                    }
                }
                if NodeUtil::is_function_declaration(ast, n) {
                    if sim.scratch.locals.len() >= max_locals {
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
                    let fn_decl_name = n.get_first_child(ast)?;
                    let fn_name = fn_decl_name.get_string_ref(ast);
                    if fn_name.is_empty()
                        || fn_name == arguments
                        || fn_name == eval
                        || sim.may_match_global_polyfill(fn_name)
                    {
                        return None;
                    }
                    let hash = fn_name.hash_bits_u32();
                    if sim.scratch.scopes[decl_scope].contains(fn_name, hash) {
                        return None;
                    }
                    let is_removable =
                        ctx.remove_local_vars && !ctx.coding_convention.is_exported(fn_name, true);
                    let idx = sim.scratch.locals.len();
                    sim.scratch.locals.push(LocalVar::new(
                        fn_decl_name,
                        is_removable,
                        false,
                        false,
                    ));
                    sim.scratch.scopes[decl_scope].insert(fn_name, hash, idx);
                }
                continue;
            }
            Token::CLASS
            | Token::CLASS_MEMBERS
            | Token::WITH
            | Token::MODULE_BODY
            | Token::EXPORT => {
                return None;
            }
            Token::VAR | Token::LET | Token::CONST => {
                // var binds in the function scope. Initializers still use the current
                // lexical scope for all three declaration kinds.
                let scope = if tok == Token::VAR { 0 } else { cur_scope };
                let mut decl = n.get_first_child(ast);
                while let Some(d) = decl {
                    if !d.is_name(ast) {
                        return None;
                    }
                    let name = d.get_string_ref(ast);
                    if name == arguments || name == eval || sim.may_match_global_polyfill(name) {
                        return None;
                    }
                    let hash = name.hash_bits_u32();
                    match sim.scratch.scopes[scope].get(name, hash) {
                        Some(i) if scope == 0 && i < sim.scratch.param_end => return None,
                        Some(_) => {}
                        None => {
                            if sim.scratch.locals.len() >= max_locals {
                                return None;
                            }
                            let is_removable = ctx.remove_local_vars
                                && !ctx.coding_convention.is_exported(name, true);
                            let idx = sim.scratch.locals.len();
                            sim.scratch
                                .locals
                                .push(LocalVar::new(d, is_removable, false, false));
                            sim.scratch.scopes[scope].insert(name, hash, idx);
                        }
                    }
                    if let Some(init) = d.get_first_child(ast) {
                        let g = init.subtree_tokens(ast);
                        if g.may_have_declaration() || g.may_have_function_or_class() {
                            sim.scratch
                                .scan
                                .push((init, init.get_token(ast), cur_scope));
                        }
                    }
                    decl = d.get_next(ast);
                }
                continue;
            }
            Token::CATCH => {
                let exc = n.get_first_child(ast).unwrap();
                let block = exc.get_next(ast).unwrap();
                let catch_scope = sim.scratch.new_block_scope(n, cur_scope);
                if exc.is_name(ast) {
                    if sim.scratch.locals.len() >= max_locals {
                        return None;
                    }
                    let name = exc.get_string_ref(ast);
                    if name == arguments || name == eval || sim.may_match_global_polyfill(name) {
                        return None;
                    }
                    let hash = name.hash_bits_u32();
                    let is_removable =
                        ctx.remove_local_vars && !ctx.coding_convention.is_exported(name, true);
                    let idx = sim.scratch.locals.len();
                    sim.scratch
                        .locals
                        .push(LocalVar::new(exc, is_removable, false, false));
                    sim.scratch.scopes[catch_scope].insert(name, hash, idx);
                } else if !exc.is_empty(ast) {
                    return None;
                }
                let bg = block.subtree_tokens(ast);
                if bg.may_have_declaration() || bg.may_have_function_or_class() {
                    sim.scratch
                        .scan
                        .push((block, block.get_token(ast), catch_scope));
                }
                continue;
            }
            Token::FOR | Token::FOR_IN | Token::FOR_OF | Token::FOR_AWAIT_OF => {
                if ctx.has_let_const
                    && n.get_first_child(ast)
                        .is_some_and(|c| matches!(c.get_token(ast), Token::LET | Token::CONST))
                {
                    child_scope = sim.scratch.new_block_scope(n, cur_scope);
                }
            }
            Token::BLOCK if NodeUtil::creates_block_scope(ast, n) => {
                // Elide a block's scope unless a direct child introduces bindings
                // or it contains a synthetic block.
                let mut c = n.get_first_child(ast);
                while let Some(ch) = c {
                    let token = ch.get_token(ast);
                    if matches!(token, Token::LET | Token::CONST | Token::FUNCTION)
                        || (token == Token::BLOCK && ch.is_synthetic_block(ast))
                    {
                        child_scope = sim.scratch.new_block_scope(n, cur_scope);
                        break;
                    }
                    c = ch.get_next(ast);
                }
            }
            Token::SWITCH_BODY if NodeUtil::creates_block_scope(ast, n) => {
                child_scope = sim.scratch.new_block_scope(n, cur_scope);
            }
            _ => {}
        }
        let mut c = n.get_first_child(ast);
        while let Some(ch) = c {
            let g = ch.subtree_tokens(ast);
            if g.may_have_declaration() || g.may_have_function_or_class() {
                sim.scratch.scan.push((ch, ch.get_token(ast), child_scope));
            }
            c = ch.get_next(ast);
        }
    }

    if is_fn_decl && !sim.record_outer(name_node, 0) {
        return None;
    }

    // Screen `fallback_fns` once Pass 1 has declared all locals in `scopes[0]`: ensure each
    // fallback function contains no `WITH`/`MODULE_BODY`/`EXPORT`/`eval`/polyfill-def, no
    // arrow `arguments`, and (in `remove_unused_this_properties` mode) no `ASSIGN` targeting a
    // local of the wrapper, while recording which wrapper locals it may reference.
    if !sim.scratch.fallback_fns.is_empty() {
        let mut stack: Vec<NodeId> = Vec::with_capacity(32);
        let num_fb = sim.scratch.fallback_fns.len();
        for fi in 0..num_fb {
            let fb_fn = sim.scratch.fallback_fns[fi];
            let fb_is_arrow = fb_fn.is_arrow_function(ast);
            stack.clear();
            stack.push(fb_fn);
            while let Some(node) = stack.pop() {
                match node.get_token(ast) {
                    Token::WITH | Token::MODULE_BODY | Token::EXPORT => return None,
                    Token::CALL | Token::OPTCHAIN_CALL if ctx.remove_unused_polyfills => {
                        if let Some(callee) = node.get_first_child(ast)
                            && is_jscomp_polyfill(ast, callee)
                        {
                            record_nested_polyfill_call(
                                ctx,
                                node,
                                saw_nested_polyfill,
                                discovered_polyfills,
                            );
                            return None;
                        }
                    }
                    Token::NAME => {
                        let s = node.get_string_ref(ast);
                        if s == eval || (fb_is_arrow && s == arguments) {
                            return None;
                        }
                        if let Some(idx) = sim.scratch.scopes[0].get(s, s.hash_bits_u32()) {
                            if ctx.remove_unused_this_properties
                                && let Some(p) = node.get_parent(ast)
                                && p.is_assign(ast)
                                && p.get_first_child(ast) == Some(node)
                            {
                                return None;
                            }
                            if !sim.scratch.fallback_local_refs.contains(&idx) {
                                sim.scratch.fallback_local_refs.push(idx);
                            }
                        }
                    }
                    _ => {}
                }
                let mut c = node.get_first_child(ast);
                while let Some(ch) = c {
                    stack.push(ch);
                    c = ch.get_next(ast);
                }
            }
        }
    }

    // Validate & schedule `DEFAULT_VALUE(NAME, expr)` parameter defaults in `fparam_scope`:
    // ensure no `NAME` inside a default expression collides with its own parameter, a later
    // parameter, or a body `var`/`function` (which lives in `fbody_scope`, not `fparam_scope`).
    if !sim.scratch.param_defaults.is_empty() {
        let mut stack: Vec<NodeId> = Vec::with_capacity(8);
        let num_defs = sim.scratch.param_defaults.len();
        for di in 0..num_defs {
            let (def_val, param_idx, param_node) = sim.scratch.param_defaults[di];
            stack.clear();
            stack.push(def_val);
            while let Some(n) = stack.pop() {
                if n.is_name(ast) {
                    let s = n.get_string_ref(ast);
                    if let Some(hit_idx) = sim.scratch.scopes[0].get(s, s.hash_bits_u32())
                        && hit_idx >= param_idx
                    {
                        return None;
                    }
                }
                let mut c = n.get_first_child(ast);
                while let Some(ch) = c {
                    stack.push(ch);
                    c = ch.get_next(ast);
                }
            }
            let has_se = sim.may_have_side_effects(param_node)?;
            if has_se {
                // `traverse_indirect_assignment` traverses `DEFAULT_VALUE`, whose `NAME` child
                // marks the parameter non-removable and traverses `def_val` immediately.
                sim.mark_local_not_removable(param_idx, 0);
                sim.sim_node(def_val, 0)?;
            } else if sim.scratch.locals[param_idx].is_removable {
                sim.scratch.locals[param_idx]
                    .continuations
                    .push(SimWork::Node(def_val, 0, 0));
            } else {
                sim.scratch.worklist.push_back(SimWork::Node(def_val, 0, 0));
            }
        }
    }

    sim.sim_children(body, 0)?;
    sim.in_body = false;
    while let Some(work) = sim.scratch.worklist.pop_front() {
        match work {
            SimWork::Node(node, scope_idx, gate) => {
                sim.cur_gate = gate;
                sim.sim_node(node, scope_idx)?;
            }
            SimWork::FunctionDecl(fn_node, scope_idx, gate)
            | SimWork::NestedFn(fn_node, scope_idx, gate) => {
                sim.cur_gate = gate;
                sim.sim_nested_function(fn_node, scope_idx)?;
            }
        }
    }
    sim.cur_gate = 0;

    if !sim
        .scratch
        .locals
        .iter()
        .all(|lv| !lv.is_removable || (lv.is_benign_unused_param && !lv.has_removables))
    {
        return None;
    }

    let has_fallback_fns = !sim.scratch.fallback_fns.is_empty();
    let mut fallback_local_decls: Vec<(NodeId, bool)> = Vec::new();
    if has_fallback_fns {
        if !sim.use_staged || sim.scratch.fallback_fns_visited != sim.scratch.fallback_fns.len() {
            return None;
        }
        fallback_local_decls.reserve(sim.scratch.fallback_local_refs.len());
        for &idx in &sim.scratch.fallback_local_refs {
            let lv = &sim.scratch.locals[idx];
            if lv.is_removable
                || lv.marked_gate != 0
                || (lv.has_function_literal && lv.fn_class_gate != 0)
            {
                return None;
            }
            fallback_local_decls.push((lv.decl_name, lv.has_function_literal));
        }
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

    let outer_vars: Box<[(NodeId, u8)]> = sim
        .scratch
        .outer_vars
        .iter()
        .map(|&(_, _, node, f)| (node, f))
        .collect();
    let has_req_non_removable_outer = outer_vars
        .iter()
        .any(|&(_, f)| (f & OUTER_REQUIRES_NON_REMOVABLE) != 0);
    let has_req_no_fn_class_outer = outer_vars
        .iter()
        .any(|&(_, f)| (f & OUTER_REQUIRES_NO_FN_CLASS) != 0);
    let staged = if sim.use_staged && (!required_pinned_props.is_empty() || has_fallback_fns) {
        if let Some(sr) = sim.scratch.staged_recorder.as_ref() {
            RemoveUnusedCode::build_staged_summary_generic(
                sr,
                |idx| (idx <= STAGED_OUTER_IDX_MASK_PUB).then_some(idx),
                outer_vars.len(),
                &fallback_local_decls,
            )
        } else {
            None
        }
    } else {
        None
    };
    if has_fallback_fns && staged.is_none() {
        return None;
    }

    let summary = Arc::new(LeafFunctionSummary {
        stamp,
        reads_flags: sim.reads_flags,
        flag_checks_overflow: sim.flag_checks_overflow,
        flag_checks: sim.scratch.flag_checks.as_slice().into(),
        prop_access_mask: sim.prop_access_mask,
        parent,
        has_name: is_named,
        name_value_used,
        name_non_local,
        has_req_non_removable_outer,
        has_req_no_fn_class_outer,
        polyfill_conservative: true,
        has_fallback_fns,
        flags: ctx.flags,
        polyfill_mask: sim.polyfill_mask,
        required_used_polyfills: sim.required_used_polyfills,
        polyfill_replay_bits: sim.polyfill_replay_bits,
        polyfill_ref_bits: sim.polyfill_ref_bits,
        polyfill_ref_nodes: sim.scratch.polyfill_ref_nodes.as_slice().into(),
        outer_vars,
        pinned_props,
        required_pinned_props,
        staged,
    });

    Some(PrecomputedLeaf { function, summary })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reusing_block_scopes_clears_both_small_and_large_bindings() {
        let mut ast = Ast::new();
        let a = ast.new_node(Token::BLOCK);
        let b = ast.new_node(Token::BLOCK);
        let names: Vec<_> = (0..32)
            .map(|i| JsString::from(format!("local{i}")))
            .collect();
        let mut scratch = LeafSimScratch::default();
        for count in [32, 1, 15, 16, 17] {
            scratch.reset_for_function();
            assert!(scratch.block_scopes.is_empty());
            let outer = scratch.new_block_scope(a, 0);
            let parent = if count % 2 == 0 { outer } else { 0 };
            let inner = scratch.new_block_scope(b, parent);
            let scope = &mut scratch.scopes[inner];
            assert_eq!(scope.parent, Some(parent));
            // Exercise exact comparisons even when the spelling hashes collide.
            for (i, name) in names.iter().take(count).enumerate() {
                scope.insert(name, 0, i);
            }
            for (i, name) in names.iter().enumerate() {
                assert_eq!(scope.get(name, 0), (i < count).then_some(i));
            }
        }
    }
}
