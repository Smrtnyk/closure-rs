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
/*
 * Copyright (C) 2007 The Guava Authors
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 * http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 9e36fe5:
//   src/com/google/javascript/jscomp/RemoveUnusedCode.java.
// Ported from Guava 33.4.6-jre (https://github.com/google/guava):
//   com/google/common/collect/AbstractMapBasedMultimap.java,
//   com/google/common/collect/HashMultimap.java.

//! Port of `RemoveUnusedCode.java`.
//!
//! Garbage collection for variable and function definitions. Basically performs a mark-and-sweep
//! type algorithm over the JavaScript parse tree.
//!
//! For each scope: (1) Scan the variable/function declarations at that scope. (2) Traverse the
//! scope for references, marking all referenced variables. Unlike other compiler passes, this is a
//! pre-order traversal, not a post-order traversal. (3) If the traversal encounters an assign
//! without other side-effects, create a continuation. Continue the continuation iff the assigned
//! variable is referenced. (4) When the traversal completes, remove all unreferenced variables.
//!
//! Java's inner `Removable`, `VarInfo` and `PolyfillInfo` objects have identity and mutable state
//! shared between several collections, so they live in arenas owned by the pass and are referred
//! to by `RemovableId`, `VarInfoId` and `PolyfillInfoId` handles (handle equality is Java object
//! identity). Each Java subclass is a variant of the kind enum; each overridden method is a
//! function carrying the subclass's `// port:` marker, and the base-class method dispatches on the
//! kind.
//!
//! Java `HashMap` iteration order (docs/PORTING.md §8): `removablesForPropertyNames` (iterated by
//! `keySet()` in `removeIndependentlyRemovableProperties`) and `polyfills` (iterated by `values()`
//! in `removeUnreferencedVarsAndPolyfills`) are Guava `HashMultimap<String, ...>`s, whose key order
//! is the order of the backing `java.util.HashMap` (`HashMultimap.create()` backs it with a
//! `HashMap` of table length 16, checked against the reference jar). `JavaHashMultimap` below
//! simulates that table exactly (`putVal`, `removeNode`, `resize`, `treeifyBin` for tables under
//! 64 buckets). The values of one key are a Guava `HashSet` keyed by identity hash codes, whose
//! order Java does not fix; they are kept in insertion order.
mod parallel_leaf;

use crate::{
    abstract_compiler::AbstractCompiler,
    accessor_summary::{AccessorSummary, PropertyAccessKind},
    ast_analyzer::AstAnalyzer,
    compiler_pass::CompilerPass,
    diagnostic::log_file::LogFile,
    node_util::NodeUtil,
    polyfill_usage_finder::{PolyfillUsageFinder, Polyfills},
    scope::ScopeId,
    syntactic_scope_cache::{ChangeMark, DeepFunctionStamp, SyntacticScopeCache},
    syntactic_scope_creator::SyntacticScopeCreator,
    var::VarId,
};
use closure_rhino::fast_hash::{IndexMap, IndexSet, LookupMap, LookupSet};
use closure_rhino::{
    check_argument, check_not_null, check_state,
    ir::IR,
    js_string::JsString,
    node::{Ast, NodeId},
    rhino_string_pool::RhinoStringPool,
    token::Token,
};
use std::{
    collections::VecDeque,
    ops::Range,
    sync::{Arc, LazyLock},
};

static USE_LEAF_CACHE: LazyLock<bool> =
    LazyLock::new(|| std::env::var("CLOSURE_RS_RUC_CACHE").as_deref() != Ok("off"));

/// `CLOSURE_RS_RUC_GUARD_DEFER=off`: the guarded polyfill traversal of a script traverses every
/// isolated function without kept usages (`PolyfillUsageFinder::traverse_only_guarded_cached`).
static DEFER_GUARDED_FUNCTIONS: LazyLock<bool> =
    LazyLock::new(|| std::env::var("CLOSURE_RS_RUC_GUARD_DEFER").as_deref() != Ok("off"));

/// `CLOSURE_RS_RUC_NESTED=off`: a function traversed without a summary ends the recordings of the
/// functions around it (`LeafRecorder::outer`).
static NESTED_LEAF_RECORDING: LazyLock<bool> =
    LazyLock::new(|| std::env::var("CLOSURE_RS_RUC_NESTED").as_deref() != Ok("off"));

/// `CLOSURE_RS_RUC_ACCESSOR_KEY=off`: a new accessor summary drops every function summary
/// (`RemoveUnusedCodeCache::drop_summaries_reading_changed_accessors`).
static ACCESSOR_KEYED_SUMMARIES: LazyLock<bool> =
    LazyLock::new(|| std::env::var("CLOSURE_RS_RUC_ACCESSOR_KEY").as_deref() != Ok("off"));

/// `CLOSURE_RS_RUC_CACHE=verify`: every cached collection of guarded polyfill usages is compared
/// with a full traversal, and every function a summary would be replayed for is traversed and
/// recorded again, the new summary compared with the kept one (`verify_same_summary`).
static VERIFY_GUARD_CACHE: LazyLock<bool> =
    LazyLock::new(|| std::env::var("CLOSURE_RS_RUC_CACHE").as_deref() == Ok("verify"));

/// `CLOSURE_RS_RUC_POLYFILL_SUMMARY=off`: disables recording polyfill reference nodes in
/// `LeafFunctionSummary`, which allows functions (including giant module IIFEs in both SIMPLE and
/// ADVANCED modes) that touch polyfills to be summarized and hit across rounds regardless of
/// polyfill-marking order.
static POLYFILL_SUMMARY_REFS: LazyLock<bool> =
    LazyLock::new(|| std::env::var("CLOSURE_RS_RUC_POLYFILL_SUMMARY").as_deref() != Ok("off"));

/// `CLOSURE_RS_RUC_DENSE_PROPS=off`: disables dense `prop_id`-indexed pending-removable and
/// pinned-property tracking during worklist traversal (falls back to `LookupSet<JsString>` and
/// `JavaHashMultimap<RemovableId>`).
static DENSE_PROPS: LazyLock<bool> =
    LazyLock::new(|| std::env::var("CLOSURE_RS_RUC_DENSE_PROPS").as_deref() != Ok("off"));

/// `CLOSURE_RS_RUC_GUARD_FAST=off`: disables the O(depth) ancestor-chain guard screener in
/// `RemoveUnusedCode::is_guarded_polyfill_use` and falls back to `PolyfillUsageFinder`'s
/// script/function traversal; `=verify`: runs both and asserts that every screened-out node is
/// also unguarded under `PolyfillUsageFinder`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum GuardFastMode {
    Off,
    On,
    Verify,
}

static GUARD_FAST_MODE: LazyLock<GuardFastMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_RUC_GUARD_FAST").as_deref() {
            Ok("off") => GuardFastMode::Off,
            Ok("verify") => GuardFastMode::Verify,
            _ => GuardFastMode::On,
        },
    );

/// `CLOSURE_RS_RUC_CLEAN_SKIP=off`: every run of the pass traverses the program, also one that
/// follows a run that changed nothing (`RemoveUnusedCode::try_skip_clean_run`); `=verify`: a run
/// that would be skipped runs and must change nothing.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CleanSkip {
    Off,
    On,
    Verify,
}

static CLEAN_SKIP: LazyLock<CleanSkip> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_RUC_CLEAN_SKIP").as_deref() {
            Ok("off") => CleanSkip::Off,
            Ok("verify") => CleanSkip::Verify,
            _ => CleanSkip::On,
        },
    );

/// `CLOSURE_RS_RUC_STAGED=off`: disables staged property-gated branch summaries for top-level
/// functions (such as module IIFEs) that have `required_pinned_props`; `=verify`: asserts that
/// every committed staged summary matches its flat `LeafFunctionSummary` and that every completed
/// staged replay leaves all summary effects applied.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum StagedMode {
    Off,
    On,
    Verify,
}

pub(super) static STAGED_MODE: LazyLock<StagedMode> =
    LazyLock::new(|| match std::env::var("CLOSURE_RS_RUC_STAGED").as_deref() {
        Ok("off") => StagedMode::Off,
        Ok("verify") => StagedMode::Verify,
        _ => StagedMode::On,
    });

const MAX_STAGED_GATES: usize = 8_192;
const MAX_STAGED_GATE_PROPS: usize = 1_024;
const MAX_STAGED_REQ_BUF: usize = 65_536;
const STAGED_OUTER_MARK_BIT: u16 = 0x8000;
const STAGED_OUTER_IDX_MASK: u16 = 0x7FFF;
const WAITER_STAGED_BIT: u64 = 1u64 << 63;

/// The most functions changed since a run that changed nothing that the next run verifies
/// instead of traversing the program (`RemoveUnusedCode::try_skip_clean_run`).
const MAX_CLEAN_SKIP_FUNCTIONS: usize = 1_024;

/// Rust-only (performance divergence): the key of the point in the compiler's change timeline
/// where the last run that changed nothing ended (no pass of Java's uses it).
const CLEAN_RUN_TIMELINE: &str = "RemoveUnusedCode (Rust-only): clean run";

const NO_LEAF: u32 = u32::MAX;
pub(super) const PROP_EXTERN_BIT: u32 = 1 << 31;

/// Rust-only (performance divergence): interned `"prototype"` string for 2-instruction pointer
/// equality in `is_dot_prototype` / `is_name_dot_prototype` / `removable_is_prototype_assignment`.
pub(super) static PROTOTYPE_JS_STR: LazyLock<JsString> =
    LazyLock::new(|| RhinoStringPool::add_or_get("prototype"));

/// Bit flags for each entry in [`LeafFunctionSummary::outer_vars`].
pub(super) const OUTER_MARK_NOT_REMOVABLE: u8 = 1;
pub(super) const OUTER_REQUIRES_NON_REMOVABLE: u8 = 2;
/// Indicates that this summary contains `outerObj.prop = rhs` (not `.prototype`) assuming
/// `outerObj` does NOT hold a function/class literal (`!has_function_or_class_literal_value`),
/// so `prop` was pinned unconditionally instead of gated as a removable static property.
pub(super) const OUTER_REQUIRES_NO_FN_CLASS: u8 = 4;
/// This outer variable was marked non-removable unconditionally (outside any
/// `OUTER_REQUIRES_NON_REMOVABLE` continuation and outside any property-gated branch).
/// Retained on committed summaries so enclosing summaries know which nested marks are
/// unconditional; any entry carrying `OUTER_UNCOND_MARK` clears `OUTER_REQUIRES_NON_REMOVABLE`,
/// preventing self-deadlocking lazy-init/accumulator closures (`if (!x) x = {}; return x;`).
pub(super) const OUTER_UNCOND_MARK: u8 = 8;
/// This summary unconditionally performs an operation (`x instanceof V`, `V.p = ...`, `V[k] = ...`)
/// that sets `requires_local_literal_value_for_removal = true` on `V`, so an enclosing scope's
/// local `V` with a non-local value (`var V = ns.V`) immediately triggers non-removable.
pub(super) const OUTER_REQUIRES_LOCAL_LITERAL: u8 = 16;
pub(super) const OUTER_META_MASK: u8 = OUTER_UNCOND_MARK | OUTER_REQUIRES_LOCAL_LITERAL;

/// Bit layout for each `(expr_node, tag)` entry in [`LeafFunctionSummary::flag_checks`].
pub(super) const FLAG_CHECK_RESULT_BIT: u8 = 1;
pub(super) const FLAG_CHECK_LOCAL_VALUE: u8 = 2;
pub(super) const MAX_FLAG_CHECKS: usize = 32;

/// Rust-only (performance divergence): deduplicated semantic summary of an unchanged function
/// subtree for `RemoveUnusedCode`. Holds the outer-scope variable references (in first-seen
/// order, with `OUTER_*` flags), interned non-extern property IDs
/// (`RemoveUnusedCodeCache::prop_universe`), polyfill preconditions, exact flag checks, and
/// nested function stamps.
#[derive(Clone)]
pub(super) struct LeafFunctionSummary {
    stamp: DeepFunctionStamp,
    /// Rust-only (performance divergence): whether traversing this function queried any tracked
    /// in-place flag (`SIDE_EFFECT_FLAGS` / `JSDOC_INFO` via `may_have_side_effects` or
    /// `evaluates_to_local_value` on a `NEW`). When `false`, in-place flag updates such as
    /// `PureFunctionIdentifier` setting `SIDE_EFFECT_FLAGS` cannot change this summary, so only
    /// structural edits invalidate it.
    reads_flags: bool,
    /// Rust-only (performance divergence): `true` when the number of distinct flag checks
    /// exceeded `MAX_FLAG_CHECKS` so any flag-stamp mismatch must invalidate the summary.
    flag_checks_overflow: bool,
    /// Exact `(expr_node, kind | result)` flag queries recorded for this function; when only
    /// in-place flags changed (`stamp.structural_eq(now)`), re-checking these avoids invalidating
    /// summaries whose queried decisions did not change.
    flag_checks: Box<[(NodeId, u8)]>,
    /// 128-bit 3-hash Bloom mask of `GETPROP`/`OPTCHAIN_GETPROP`/`STRING_KEY` names inside this
    /// subtree, pruning AST walks on accessor summary updates.
    prop_access_mask: u128,
    parent: Option<NodeId>,
    /// Whether the function has a non-empty name node (`!first_child.get_string_ref().is_empty()`);
    /// when `false` and `stamp.structural_eq(now)`, `name_value_used` is guaranteed `false`,
    /// avoiding AST child/parent/string lookups on every anonymous function cache hit.
    has_name: bool,
    /// Whether the function has a name and its value is used where it stands
    /// (`NodeUtil::is_expression_result_used`), which depends on its ancestors.
    name_value_used: bool,
    /// Whether the function's name is its first outer var (`outer_vars[0]`) and the traversal
    /// marked that var as having a non-local value (`setHasNonLocalOrNonLiteralValue`), as it
    /// does for a function declaration directly in a script.
    name_non_local: bool,
    /// Whether any entry in `outer_vars` has `OUTER_REQUIRES_NON_REMOVABLE`.
    has_req_non_removable_outer: bool,
    /// Whether any entry in `outer_vars` has `OUTER_REQUIRES_NO_FN_CLASS`.
    has_req_no_fn_class_outer: bool,
    /// `true` when built by parallel prefill (so `required_used_polyfills` may conservatively be a
    /// superset of serial traversal for guarded or iterator polyfill accesses).
    polyfill_conservative: bool,
    /// `true` when `staged` carries partial `StagedFallbacks` (unsummarized small nested functions
    /// traversed lazily when their branch fires), so fast/full/nested hits must not bypass it.
    has_fallback_fns: bool,
    flags: u16,
    /// Prefix length of `pinned_props[..direct_pinned_len]` that are pinned unconditionally
    /// whenever this function is entered (not gated on `required_pinned_props` or outer-var
    /// continuations), allowing enclosing `StagedSummary`s to emit them at `entry_gate`.
    pub(super) direct_pinned_len: u32,
    polyfill_mask: u128,
    required_used_polyfills: u128,
    /// Bitmask of all `polyfill_universe` keys present in `polyfill_ref_nodes`.
    polyfill_replay_bits: u128,
    /// Bitmask of `polyfill_universe` keys for which `polyfill_ref_nodes` already holds a complete
    /// unguarded witness (no duplicate witnesses needed for those bits).
    polyfill_ref_bits: u128,
    /// Rust-only (performance divergence): `(node, bit)` polyfill reference sites replayed on
    /// summary hit so functions (including giant module IIFEs) that touch polyfills can still be
    /// summarized and hit across rounds regardless of polyfill-marking order.
    polyfill_ref_nodes: Box<[(NodeId, u128)]>,
    outer_vars: Box<[(NodeId, u8)]>,
    pinned_props: Box<[u32]>,
    required_pinned_props: Box<[u32]>,
    /// Rust-only (performance divergence): optional property-gated branch summary for top-level
    /// functions with non-empty `required_pinned_props` (such as module IIFEs), allowing
    /// unconditional and already-pinned prototype/property branches to fire incrementally across
    /// mutually-recursive modules without re-traversing the AST.
    staged: Option<Box<StagedSummary>>,
    /// Rust-only (performance divergence): optional direct removable property sites for unstaged
    /// leaves with non-empty `required_pinned_props` and no prop-gated locals, enabling both
    /// enclosing `StagedSummary`s to absorb nested constructor sites and fixpoint dead-prop
    /// finalization without re-traversing the AST.
    leaf_dead_props: Option<Box<LeafDeadProps>>,
}

/// Rust-only (performance divergence): AST removable kind for a dead-property site recorded in
/// [`LeafDeadProps`] or [`StagedDeadProps`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DeadPropKind {
    Assign,
    AnonProtoAssign,
    ClassOrProtoProp,
    ObjDefProp,
    IncOrDec,
}

#[derive(Clone, Copy)]
pub(super) struct DeadPropSite {
    pub(super) prop_id: u32,
    pub(super) parent_branch: u16,
    pub(super) kind: DeadPropKind,
    pub(super) node: NodeId,
}

#[derive(Clone)]
pub(super) struct LeafDeadProps {
    pub(super) sites: Box<[(u32, DeadPropKind, NodeId)]>,
    pub(super) unsafe_props: Box<[u32]>,
}

#[derive(Clone)]
pub(super) struct StagedDeadProps {
    pub(super) sites: Box<[DeadPropSite]>,
    pub(super) unsafe_props: Box<[u32]>,
    pub(super) require_pinned: Box<[u32]>,
    pub(super) require_outers: Box<[u16]>,
    pub(super) require_polyfills: u128,
}

/// Rust-only (performance divergence): compact CSR slice descriptors for one property-gated branch
/// of a [`StagedSummary`]. Branch `0` is always the unconditional root gate (`req_len == 0`).
#[derive(Clone, Copy)]
pub(super) struct StagedBranchMeta {
    req_start: u32,
    pin_start: u32,
    pin_len: u32,
    outer_start: u32,
    poly_start: u32,
    req_len: u16,
    outer_len: u16,
    poly_len: u16,
}

/// Rust-only (performance divergence): small unsummarized nested functions deferred onto a
/// [`StagedSummary`] so a giant wrapper function (e.g. a 500KB module IIFE) does not fall back to
/// a full serial traversal just because 1..32 small inner functions have removable locals or
/// unsupported syntax.
#[derive(Clone)]
pub(super) struct StagedFallbacks {
    pub(super) branch_fns: Box<[(u16, NodeId)]>,
    /// `(branch_idx, decl_name_node, has_function_literal)` for locals of the enclosing function
    /// referenced by a fallback nested function firing on `branch_idx`.
    pub(super) local_decls: Box<[(u16, NodeId, bool)]>,
}

/// Rust-only (performance divergence): compact flat-CSR staged branch execution plan attached to a
/// top-level [`LeafFunctionSummary`].
#[derive(Clone)]
pub(super) struct StagedSummary {
    pub(super) branches: Box<[StagedBranchMeta]>,
    pub(super) req_props: Box<[u32]>,
    pub(super) pinned_props: Box<[u32]>,
    /// Packed `(index & 0x7FFF) | (mark ? 0x8000 : 0)` indices into `LeafFunctionSummary::outer_vars`.
    pub(super) outer_var_indices: Box<[u16]>,
    pub(super) polyfill_ref_nodes: Box<[(NodeId, u128)]>,
    /// Parallel to `branches`, allocated only when `LeafFunctionSummary::required_used_polyfills != 0`.
    pub(super) branch_req_polyfills: Option<Box<[u128]>>,
    /// Present only on partial summaries (`has_fallback_fns == true`) built by parallel prefill.
    pub(super) fallbacks: Option<Box<StagedFallbacks>>,
    /// Present when parallel prefill recorded exact dead-property removable sites for fixpoint
    /// finalization without re-traversing the enclosing wrapper AST.
    pub(super) dead_props: Option<Box<StagedDeadProps>>,
}

impl StagedSummary {
    #[inline]
    fn branch_req_props(&self, branch_idx: usize) -> &[u32] {
        let m = &self.branches[branch_idx];
        let s = m.req_start as usize;
        &self.req_props[s..s + m.req_len as usize]
    }

    #[inline]
    fn branch_pinned_props(&self, branch_idx: usize) -> &[u32] {
        let m = &self.branches[branch_idx];
        let s = m.pin_start as usize;
        &self.pinned_props[s..s + m.pin_len as usize]
    }

    #[inline]
    fn branch_outer_vars(&self, branch_idx: usize) -> &[u16] {
        let m = &self.branches[branch_idx];
        let s = m.outer_start as usize;
        &self.outer_var_indices[s..s + m.outer_len as usize]
    }

    #[inline]
    fn branch_polyfill_refs(&self, branch_idx: usize) -> &[(NodeId, u128)] {
        let m = &self.branches[branch_idx];
        let s = m.poly_start as usize;
        &self.polyfill_ref_nodes[s..s + m.poly_len as usize]
    }

    #[inline]
    fn branch_req_polyfills(&self, branch_idx: usize) -> u128 {
        self.branch_req_polyfills
            .as_ref()
            .map_or(0, |arr| arr[branch_idx])
    }
}

/// Minimum source-length (in characters) of a top-level function to record a [`StagedSummary`];
/// small top-level functions rarely have cross-module property cycles and hit directly once
/// their few `required_pinned_props` are pinned.
pub(super) const MIN_STAGED_FN_CHARS: i32 = 12_000;
pub(super) const STAGED_OUTER_IDX_MASK_PUB: u16 = STAGED_OUTER_IDX_MASK;

/// Rust-only (performance divergence): records property-gated branch effects for an outermost
/// [`LeafRecorder`] (`outer == NO_LEAF`) or parallel module-IIFE worker using flat event buffers
/// (zero per-gate heap allocations). Gate `0` is always the unconditional root gate (`[]`).
pub(super) struct StagedRecorder<V: Copy + Eq = VarId> {
    /// Gate spans `(start, len)` into `gate_req_buf`. Gate `0` is `(0, 0)`.
    pub(super) gate_spans: Vec<(u32, u16)>,
    pub(super) gate_req_buf: Vec<u32>,
    single_prop_gates: LookupMap<u32, u32>,
    multi_prop_gates: LookupMap<Box<[u32]>, u32>,
    merge_scratch: Vec<u32>,
    pub(super) pinned_events: Vec<(u32, u32)>,
    pub(super) outer_events: Vec<(u32, V, u8)>,
    pub(super) poly_events: Vec<(u32, NodeId, u128)>,
    pub(super) req_poly_events: Vec<(u32, u128)>,
    pub(super) fallback_events: Vec<(u32, NodeId)>,
    pub(super) dead_prop_events: Vec<(u32, u32, DeadPropKind, NodeId)>,
}

impl<V: Copy + Eq> StagedRecorder<V> {
    pub(super) fn new() -> Self {
        Self {
            gate_spans: vec![(0, 0)],
            gate_req_buf: Vec::new(),
            single_prop_gates: LookupMap::default(),
            multi_prop_gates: LookupMap::default(),
            merge_scratch: Vec::new(),
            pinned_events: Vec::new(),
            outer_events: Vec::new(),
            poly_events: Vec::new(),
            req_poly_events: Vec::new(),
            fallback_events: Vec::new(),
            dead_prop_events: Vec::new(),
        }
    }

    pub(super) fn clear(&mut self) {
        self.gate_spans.clear();
        self.gate_spans.push((0, 0));
        self.gate_req_buf.clear();
        self.single_prop_gates.clear();
        self.multi_prop_gates.clear();
        self.merge_scratch.clear();
        self.pinned_events.clear();
        self.outer_events.clear();
        self.poly_events.clear();
        self.req_poly_events.clear();
        self.fallback_events.clear();
        self.dead_prop_events.clear();
    }

    #[inline]
    pub(super) fn record_fallback_fn(&mut self, gate: u32, fn_node: NodeId) {
        self.fallback_events.push((gate, fn_node));
    }

    #[inline]
    pub(super) fn record_dead_prop(
        &mut self,
        gate: u32,
        prop_id: u32,
        kind: DeadPropKind,
        node: NodeId,
    ) {
        self.dead_prop_events.push((gate, prop_id, kind, node));
    }

    #[inline]
    pub(super) fn gate_req(&self, gate: u32) -> &[u32] {
        let (start, len) = self.gate_spans[gate as usize];
        let s = start as usize;
        &self.gate_req_buf[s..s + len as usize]
    }

    fn intern_merged_scratch(&mut self) -> Option<u32> {
        let len = self.merge_scratch.len();
        if len == 0 {
            return Some(0);
        }
        if len == 1 {
            let p = self.merge_scratch[0];
            return self.union_prop(0, p);
        }
        if len > MAX_STAGED_GATE_PROPS {
            return None;
        }
        if let Some(&found) = self.multi_prop_gates.get(self.merge_scratch.as_slice()) {
            return Some(found);
        }
        if self.gate_spans.len() >= MAX_STAGED_GATES
            || self.gate_req_buf.len() + len > MAX_STAGED_REQ_BUF
        {
            return None;
        }
        let start = u32::try_from(self.gate_req_buf.len()).ok()?;
        let len_u16 = u16::try_from(len).ok()?;
        let new_id = self.gate_spans.len() as u32;
        self.gate_req_buf.extend_from_slice(&self.merge_scratch);
        self.gate_spans.push((start, len_u16));
        let key: Box<[u32]> = self.merge_scratch.as_slice().into();
        self.multi_prop_gates.insert(key, new_id);
        Some(new_id)
    }

    /// Returns `None` if gate or property-set caps are exceeded (caller aborts staged recording).
    pub(super) fn union_prop(&mut self, gate: u32, prop_id: u32) -> Option<u32> {
        if gate == 0 {
            if let Some(&existing) = self.single_prop_gates.get(&prop_id) {
                return Some(existing);
            }
            if self.gate_spans.len() >= MAX_STAGED_GATES
                || self.gate_req_buf.len() >= MAX_STAGED_REQ_BUF
            {
                return None;
            }
            let start = u32::try_from(self.gate_req_buf.len()).ok()?;
            let new_id = self.gate_spans.len() as u32;
            self.gate_req_buf.push(prop_id);
            self.gate_spans.push((start, 1));
            self.single_prop_gates.insert(prop_id, new_id);
            return Some(new_id);
        }
        let (start, len) = self.gate_spans[gate as usize];
        let s = start as usize;
        let existing = &self.gate_req_buf[s..s + len as usize];
        let pos = match existing.binary_search(&prop_id) {
            Ok(_) => return Some(gate),
            Err(pos) => pos,
        };
        if existing.len() >= MAX_STAGED_GATE_PROPS {
            return None;
        }
        self.merge_scratch.clear();
        self.merge_scratch.reserve(existing.len() + 1);
        self.merge_scratch.extend_from_slice(&existing[..pos]);
        self.merge_scratch.push(prop_id);
        self.merge_scratch.extend_from_slice(&existing[pos..]);
        self.intern_merged_scratch()
    }

    pub(super) fn union_prop_slice(&mut self, gate: u32, props: &[u32]) -> Option<u32> {
        if props.is_empty() {
            return Some(gate);
        }
        if props.len() == 1 {
            return self.union_prop(gate, props[0]);
        }
        let (start, len) = self.gate_spans[gate as usize];
        let s = start as usize;
        let existing_len = len as usize;
        self.merge_scratch.clear();
        self.merge_scratch.reserve(existing_len + props.len());
        self.merge_scratch
            .extend_from_slice(&self.gate_req_buf[s..s + existing_len]);
        self.merge_scratch.extend_from_slice(props);
        self.merge_scratch.sort_unstable();
        self.merge_scratch.dedup();
        if self.merge_scratch.len() == existing_len {
            return Some(gate);
        }
        self.intern_merged_scratch()
    }

    pub(super) fn union_gates(&mut self, g1: u32, g2: u32) -> Option<u32> {
        if g1 == 0 {
            return Some(g2);
        }
        if g2 == 0 || g1 == g2 {
            return Some(g1);
        }
        let (s1_start, s1_len) = self.gate_spans[g1 as usize];
        let (s2_start, s2_len) = self.gate_spans[g2 as usize];
        if s2_len == 1 {
            let p = self.gate_req_buf[s2_start as usize];
            return self.union_prop(g1, p);
        }
        if s1_len == 1 {
            let p = self.gate_req_buf[s1_start as usize];
            return self.union_prop(g2, p);
        }
        let s1 = &self.gate_req_buf[s1_start as usize..s1_start as usize + s1_len as usize];
        let s2 = &self.gate_req_buf[s2_start as usize..s2_start as usize + s2_len as usize];
        self.merge_scratch.clear();
        self.merge_scratch.reserve(s1.len() + s2.len());
        let (mut i, mut j) = (0, 0);
        while i < s1.len() && j < s2.len() {
            if s1[i] < s2[j] {
                self.merge_scratch.push(s1[i]);
                i += 1;
            } else if s2[j] < s1[i] {
                self.merge_scratch.push(s2[j]);
                j += 1;
            } else {
                self.merge_scratch.push(s1[i]);
                i += 1;
                j += 1;
            }
            if self.merge_scratch.len() > MAX_STAGED_GATE_PROPS {
                return None;
            }
        }
        while i < s1.len() {
            self.merge_scratch.push(s1[i]);
            i += 1;
            if self.merge_scratch.len() > MAX_STAGED_GATE_PROPS {
                return None;
            }
        }
        while j < s2.len() {
            self.merge_scratch.push(s2[j]);
            j += 1;
            if self.merge_scratch.len() > MAX_STAGED_GATE_PROPS {
                return None;
            }
        }
        if self.merge_scratch.len() == s1.len() {
            return Some(g1);
        }
        if self.merge_scratch.len() == s2.len() {
            return Some(g2);
        }
        self.intern_merged_scratch()
    }

    #[inline]
    pub(super) fn record_pinned(&mut self, gate: u32, prop_id: u32) {
        let entry = (gate, prop_id);
        if self.pinned_events.last() != Some(&entry) {
            self.pinned_events.push(entry);
        }
    }

    #[inline]
    pub(super) fn record_outer_var(&mut self, gate: u32, var: V, mark_flag: u8) {
        if let Some(last) = self.outer_events.last_mut()
            && last.0 == gate
            && last.1 == var
        {
            last.2 |= mark_flag;
            return;
        }
        self.outer_events.push((gate, var, mark_flag));
    }

    #[inline]
    pub(super) fn record_polyfill_ref(&mut self, gate: u32, node: NodeId, bit: u128) -> bool {
        if self.poly_events.len() >= MAX_LEAF_POLYFILL_REFS * 16 {
            return false;
        }
        let entry = (gate, node, bit);
        if self.poly_events.last() != Some(&entry) {
            self.poly_events.push(entry);
        }
        true
    }

    #[inline]
    pub(super) fn record_required_polyfill(&mut self, gate: u32, bit: u128) {
        if let Some(last) = self.req_poly_events.last_mut()
            && last.0 == gate
        {
            last.1 |= bit;
            return;
        }
        self.req_poly_events.push((gate, bit));
    }
}

struct ActiveStagedReplay {
    function: NodeId,
    parent_scope: ScopeId,
    summary: Arc<LeafFunctionSummary>,
    resolved_outer: Option<Arc<ResolvedOuter>>,
    fallback_outer: Box<[VarId]>,
    remaining_branches: u32,
    polyfills_at_start: usize,
    marked_any_polyfill: bool,
    active: bool,
    /// `EventOrder::seen_function_values` when the function was reached.
    seen_function_values: u32,
    /// Lazily created `fbody_scope` for partial staged summaries with `StagedFallbacks`.
    fbody_scope: Option<ScopeId>,
}

/// Rust-only (performance divergence): cached resolution of a [`LeafFunctionSummary`]'s
/// `outer_vars` for a specific ancestor scope chain (`chain_id`), avoiding per-hit string hashing
/// and scope-chain walks across runs when `SyntacticScopeCache` reuses the enclosing scopes.
struct ResolvedOuter {
    parent_scope: ScopeId,
    chain_id: u32,
    /// Generation of `RemoveUnusedCodeCache::global_scope_gen` when this resolution was cached.
    global_scope_gen: u32,
    has_global_var: bool,
    vars: Box<[(VarId, NodeId, u8, i32)]>,
}

struct SummarySlot {
    summary: Arc<LeafFunctionSummary>,
    resolved: Option<Arc<ResolvedOuter>>,
    /// Epoch from `RemoveUnusedCodeCache::stamp_valid_epoch` when this summary's `stamp` was
    /// last verified current (`0` means invalidated/unverified, must query `recorded_deep_stamp`).
    validated_epoch: u32,
}

impl SummarySlot {
    #[inline]
    fn new(summary: Arc<LeafFunctionSummary>, validated_epoch: u32) -> Self {
        Self {
            summary,
            resolved: None,
            validated_epoch,
        }
    }
}

/// Rust-only (performance divergence): compiler-owned cache of [`LeafFunctionSummary`] entries
/// shared across repeated `RemoveUnusedCode` rounds within one compilation.
#[derive(Default)]
pub(crate) struct RemoveUnusedCodeCache {
    accessor_summary: Option<Arc<AccessorSummary>>,
    extern_properties: Option<Arc<IndexSet<JsString>>>,
    polyfill_universe: IndexSet<JsString>,
    /// Bitmask of `polyfill_universe` keys that have an `Iterator.prototype.*` polyfill entry
    /// (whose `is_disjoint_from_iterator` check depends on receiver color).
    iterator_polyfill_bits: u128,
    /// Bitmask of `polyfill_universe` keys that have a `Global` polyfill entry (matching `NAME`
    /// nodes, as opposed to property-only `StaticProperty`/`PrototypeProperty` polyfills).
    global_polyfill_bits: u128,
    prop_universe: IndexSet<JsString>,
    /// Rust-only (performance divergence): persistent lookup from property name to dense
    /// `prop_universe` ID (or `PROP_EXTERN_BIT` when the property is in `extern_properties`),
    /// avoiding repeated `extern_properties` + `prop_universe` probes across rounds.
    prop_lookup: LookupMap<JsString, u32>,
    summaries: LookupMap<NodeId, SummarySlot>,
    /// Functions whose summaries were dropped due to an accessor-summary change and should be
    /// re-prefilled incrementally without resetting `prefill_mark` to a full-AST scan.
    accessor_dropped: Vec<NodeId>,
    /// Large functions committed on Run 0 without a `StagedSummary` (because `run_count == 0`)
    /// that have non-empty `required_pinned_props`, queued for parallel staged prefill on Run 1.
    unstaged_big_fns: Vec<NodeId>,
    /// Large functions (`>= 16 KB`) whose parallel prefill simulation failed at `(stamp, flags)`
    /// with `build_staged == true`, avoiding futile re-simulation on unchanged subtrees across
    /// later rounds.
    failed_big_prefill: LookupMap<NodeId, (DeepFunctionStamp, u16)>,
    /// Top-level functions (`>= 4 KB`) whose serial `LeafRecorder` aborted at `(stamp, flags)`
    /// without any AST mutation inside them, so subsequent runs leave `active_leaf = NO_LEAF`
    /// (avoiding throwaway `StagedRecorder` allocations and unlocking `fast_hit` + staged replay
    /// for all nested functions inside them).
    aborted_leaf_fns: LookupMap<NodeId, (DeepFunctionStamp, u16)>,
    /// Names of live global `RealVarInfo`s that held a function/class literal value at the end of
    /// the previous run, used by parallel prefill to avoid emitting `OUTER_REQUIRES_NO_FN_CLASS`
    /// for static-property assignments on global constructors/classes.
    prev_fn_class_globals: LookupSet<JsString>,
    prev_fn_class_populated: bool,
    /// Interned ancestor `ScopeId` chains for cross-run `ResolvedOuter` validation.
    scope_chain_universe: IndexSet<Box<[ScopeId]>>,
    /// Global scope `ScopeId`, its declared `VarId`s, their live-VarId bitset, and a monotonic
    /// generation incremented whenever the global scope's declared `VarId`s change so cross-run
    /// `ResolvedOuter` entries validate against the exact generation they were cached in.
    last_global_scope: Option<ScopeId>,
    last_global_vars: Vec<VarId>,
    last_global_vars_live: Vec<u64>,
    global_scope_gen: u32,
    /// The guarded polyfill usages of unchanged functions (`collect_guarded_usages`).
    guarded_polyfill_usages: crate::polyfill_usage_finder::GuardedPolyfillUsageCache,
    /// Rust-only (performance divergence): what the last run left when it changed nothing.
    clean_run: Option<CleanRun>,
    /// Rust-only (performance divergence): the sizes the last run's arenas reached.
    run_sizes: Option<RunSizes>,
    /// Rust-only (performance divergence): flags and change mark at the last parallel leaf
    /// prefill, so later runs inspect only functions changed since the mark in O(changed).
    prefill_flags: Option<u16>,
    prefill_mark: Option<ChangeMark>,
    /// Rust-only (performance divergence): change mark and epoch for incremental invalidation of
    /// `SummarySlot::validated_epoch`, eliminating per-hit `recorded_deep_stamp` hash lookups on
    /// unchanged functions across rounds.
    stamp_sync_mark: Option<ChangeMark>,
    stamp_valid_epoch: u32,
    /// Rust-only (performance divergence): number of completed `RemoveUnusedCode` rounds in this
    /// compilation (`0` on Run 1), so eager `StagedRecorder` tracking skips Run 1 (where almost
    /// every module IIFE is mutated by dead-code removal) and runs on Run 2+.
    run_count: u32,
    /// Rust-only (performance divergence): cached per-script and whole-root getter/setter
    /// accessor scan results for `GatherGetterAndSetterProperties`.
    pub(crate) getter_setter_cache: crate::gather_getter_and_setter_properties::GetterSetterCache,
}

/// Rust-only (performance divergence): how large the arenas of a run of the pass grew, so that
/// the next run (the pass runs about ten times on the same program) reserves that room instead
/// of growing them by doubling from empty, which copies each arena each time. Only capacity
/// depends on it.
#[derive(Clone, Copy)]
struct RunSizes {
    removables: usize,
    var_infos: usize,
    var_info_order: usize,
    leaf_recorders: usize,
    covered: usize,
}

impl RunSizes {
    /// For the first run, from the size of the program: a little more than the first run on the
    /// benchmark bundles needed per node outside the externs.
    fn first_run(compiler: &AbstractCompiler) -> Self {
        let nodes = compiler.estimated_program_nodes();
        Self {
            removables: nodes / 11,
            var_infos: nodes / 18,
            var_info_order: nodes / 18,
            leaf_recorders: nodes / 56,
            covered: 0,
        }
    }

    fn of(pass: &RemoveUnusedCode) -> Self {
        Self {
            removables: pass.removables.len(),
            var_infos: pass.var_infos.len(),
            var_info_order: pass.var_info_map.order.len(),
            leaf_recorders: pass.leaf_recorders.len(),
            covered: pass.covered.len(),
        }
    }

    fn reserve_in(self, pass: &mut RemoveUnusedCode) {
        /// An eighth more than the last run (a run that needs a few more entries than the last
        /// would otherwise copy the full arena once). An empty vector too small is made anew
        /// rather than grown (growing copies the whole old block, though nothing in it is kept).
        fn reserve<T>(v: &mut Vec<T>, len: usize) {
            let len = len + len / 8;
            if v.is_empty() && v.capacity() < len {
                *v = Vec::with_capacity(len);
            } else {
                v.reserve_exact(len.saturating_sub(v.len()));
            }
        }
        reserve(&mut pass.removables, self.removables);
        reserve(&mut pass.var_infos, self.var_infos);
        reserve(&mut pass.var_info_map.order, self.var_info_order);
        reserve(&mut pass.leaf_recorders, self.leaf_recorders);
        reserve(&mut pass.covered, self.covered);
    }
}

/// Rust-only (performance divergence): what a run of the pass that changed nothing leaves for the
/// next run (`RemoveUnusedCode::try_skip_clean_run`).
struct CleanRun {
    /// The point in the changes of the tree when the run ended.
    mark: ChangeMark,
    /// `RemoveUnusedCode::flags_bits` of the run.
    flags: u16,
    accessor_summary: Option<Arc<AccessorSummary>>,
    extern_properties: Arc<IndexSet<JsString>>,
    /// The property names pinned when the run ended.
    pinned: LookupSet<JsString>,
    /// The functions whose summary the run replayed or made, with that summary: what each of
    /// them contributed to the run.
    covered: LookupMap<NodeId, Arc<LeafFunctionSummary>>,
}

impl RemoveUnusedCodeCache {
    fn sync_environment(
        &mut self,
        ast: &Ast,
        accessor_summary: Option<&Arc<AccessorSummary>>,
        extern_properties: &Arc<IndexSet<JsString>>,
    ) {
        let accessor_same = match (&self.accessor_summary, accessor_summary) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b) || a == b,
            (None, None) => true,
            _ => false,
        };
        let externs_same = self
            .extern_properties
            .as_ref()
            .is_some_and(|e| Arc::ptr_eq(e, extern_properties));
        if !externs_same {
            self.summaries.clear();
            self.prop_universe.clear();
            self.prop_lookup.clear();
            self.accessor_dropped.clear();
            self.unstaged_big_fns.clear();
            self.failed_big_prefill.clear();
            self.aborted_leaf_fns.clear();
            self.prev_fn_class_globals.clear();
            self.prev_fn_class_populated = false;
            self.prefill_mark = None;
            self.stamp_sync_mark = None;
        } else if !accessor_same {
            self.failed_big_prefill.clear();
            self.aborted_leaf_fns.clear();
            if self.drop_summaries_reading_changed_accessors(ast, accessor_summary) {
                self.accessor_dropped.clear();
                self.unstaged_big_fns.clear();
                self.prefill_mark = None;
                self.stamp_sync_mark = None;
            }
        }
        self.accessor_summary = accessor_summary.cloned();
        self.extern_properties = Some(Arc::clone(extern_properties));
    }

    /// Rust-only (performance divergence): a function's analysis reads the accessor summary only
    /// for the names of the GETPROP, OPTCHAIN_GETPROP and STRING_KEY nodes in its subtree
    /// (`considerForAccessorSideEffects`, `AstAnalyzer#getPropertyKind`); a summary stays valid
    /// under a new accessor summary unless such a name changed its kind (Java analyzes every
    /// function again). A function that changed since its summary fails the stamp check.
    /// Returns `true` if all summaries were cleared (requiring a full prefill reset), or `false`
    /// if only matching summaries were dropped and queued in `accessor_dropped` (preserving
    /// `prefill_mark`).
    /// `CLOSURE_RS_RUC_ACCESSOR_KEY=off` drops every summary when the accessor summary changes.
    fn drop_summaries_reading_changed_accessors(
        &mut self,
        ast: &Ast,
        accessor_summary: Option<&Arc<AccessorSummary>>,
    ) -> bool {
        let changed = match (&self.accessor_summary, accessor_summary) {
            (Some(old), Some(new)) if *ACCESSOR_KEYED_SUMMARIES => old.changed_names(new),
            _ => None,
        };
        let Some(changed) = changed else {
            self.summaries.clear();
            self.prop_universe.clear();
            self.prop_lookup.clear();
            return true;
        };
        if changed.is_empty() {
            return false;
        }
        let mut changed_bits: Vec<u128> = Vec::with_capacity(changed.len());
        let mut changed_union = 0u128;
        for name in &changed {
            let b = prop_access_bloom_bits(name);
            changed_bits.push(b);
            changed_union |= b;
        }
        let mut candidates: Vec<NodeId> = Vec::new();
        self.summaries.retain(|&function, slot| {
            let m = slot.summary.prop_access_mask;
            if (m & changed_union) != 0 && changed_bits.iter().any(|&b| (m & b) == b) {
                candidates.push(function);
            }
            true
        });
        let mut pending = Vec::new();
        let mut to_drop: Vec<NodeId> = Vec::new();
        for function in candidates {
            pending.clear();
            pending.push(function);
            let mut hit = false;
            while let Some(n) = pending.pop() {
                let tok = n.get_token(ast);
                if matches!(
                    tok,
                    Token::GETPROP | Token::OPTCHAIN_GETPROP | Token::STRING_KEY
                ) {
                    let s = n.get_string_ref(ast);
                    let b = prop_access_bloom_bits(s);
                    if (changed_union & b) == b && changed.contains(s) {
                        hit = true;
                        break;
                    }
                } else if tok == Token::FUNCTION
                    && n != function
                    && let Some(sub) = self.summaries.get(&n)
                {
                    let sm = sub.summary.prop_access_mask;
                    if (sm & changed_union) == 0 || !changed_bits.iter().any(|&b| (sm & b) == b) {
                        continue;
                    }
                }
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    if c.has_children(ast)
                        || matches!(
                            c.get_token(ast),
                            Token::GETPROP | Token::OPTCHAIN_GETPROP | Token::STRING_KEY
                        )
                    {
                        pending.push(c);
                    }
                    child = c.get_next(ast);
                }
            }
            if hit {
                to_drop.push(function);
            }
        }
        for function in to_drop {
            self.summaries.remove(&function);
            self.accessor_dropped.push(function);
        }
        false
    }

    #[inline]
    fn intern_prop(&mut self, prop: JsString) -> u32 {
        if let Some(&id) = self.prop_lookup.get(&prop)
            && id != PROP_EXTERN_BIT
        {
            return id;
        }
        if let Some(i) = self.prop_universe.get_index_of(&prop) {
            let id = i as u32;
            self.prop_lookup.insert(prop, id);
            id
        } else {
            let (i, _) = self.prop_universe.insert_full(prop.clone());
            let id = i as u32;
            self.prop_lookup.insert(prop, id);
            id
        }
    }

    fn polyfill_bit(&mut self, key: &JsString) -> Option<u128> {
        let idx = if let Some(i) = self.polyfill_universe.get_index_of(key) {
            i
        } else {
            let (i, _) = self.polyfill_universe.insert_full(key.clone());
            i
        };
        if idx < 128 { Some(1u128 << idx) } else { None }
    }
}

struct LeafRecorder {
    function: NodeId,
    /// Rust-only (performance divergence): the recorder of the function around this one that
    /// was active when this one started (`NO_LEAF` for none). It keeps recording while this
    /// function is traversed: what happens in this function happens in its subtree too.
    outer: u32,
    /// Rust-only (performance divergence): outermost ancestor recorder index (`rec_idx` itself when
    /// `outer == NO_LEAF`), giving O(1) access to the top-level [`StagedRecorder`].
    top_leaf: u32,
    staged: Option<Box<StagedRecorder>>,
    parent: Option<NodeId>,
    has_name: bool,
    name_value_used: bool,
    name_non_local: bool,
    start_stamp: DeepFunctionStamp,
    reads_flags: bool,
    flag_checks_overflow: bool,
    flag_checks: Vec<(NodeId, u8)>,
    prop_access_mask: u128,
    fparam_depth: i32,
    polyfill_mask: u128,
    required_used_polyfills: u128,
    polyfill_replay_bits: u128,
    polyfill_ref_bits: u128,
    polyfill_ref_nodes: Vec<(NodeId, u128)>,
    marked_any_polyfill: bool,
    aborted: bool,
    last_outer_var: Option<VarId>,
    outer_vars: Vec<(VarId, NodeId, u8, u16)>,
    outer_vars_map: LookupMap<VarId, u32>,
    /// Rust-only (performance divergence): interned `RemoveUnusedCodeCache::prop_universe` IDs so
    /// summary replay and recording never clone `JsString` property names.
    pinned_props: Vec<u32>,
    /// Property IDs unconditionally pinned directly during this function's own body traversal
    /// (outside continuations and nested functions); excluded from `required_pinned_props` at
    /// commit time so self-pinning functions (`this.x = []; this.x.push(1)`) hit immediately.
    direct_pinned_props: Vec<u32>,
    required_pinned_props: Vec<u32>,
    local_var_infos: Vec<VarInfoId>,
    /// Rust-only (performance divergence): how many polyfills were registered (`polyfill_infos`)
    /// when the recording started, for `CleanRun::covered`.
    polyfills_at_start: usize,
}

pub(super) const MAX_LEAF_OUTER_VARS: usize = 2_048;
pub(super) const MAX_LEAF_POLYFILL_REFS: usize = 128;

impl LeafRecorder {
    #[inline]
    fn record_flag_check(&mut self, node: NodeId, tag: u8) {
        self.reads_flags = true;
        if self.flag_checks_overflow {
            return;
        }
        for &(existing, existing_tag) in &self.flag_checks {
            if existing == node && existing_tag == tag {
                return;
            }
        }
        if self.flag_checks.len() >= MAX_FLAG_CHECKS {
            self.flag_checks_overflow = true;
            self.flag_checks.clear();
        } else {
            self.flag_checks.push((node, tag));
        }
    }

    /// Rust-only: for `CLOSURE_RS_RUC_CACHE=verify`, why this recording would not become a
    /// summary (the checks of `commit_leaf_summaries`).
    fn verify_failure(
        &self,
        pass: &RemoveUnusedCode,
        compiler: &mut AbstractCompiler,
    ) -> Option<&'static str> {
        if self.aborted {
            return Some("its recording ended");
        }
        let now_stamp = SyntacticScopeCache::deep_function_stamp(compiler, self.function);
        if if self.reads_flags {
            now_stamp != self.start_stamp
        } else {
            !now_stamp.structural_eq(self.start_stamp)
        } {
            return Some("the function changed");
        }
        if !self
            .local_var_infos
            .iter()
            .all(|&vi| !pass.var_info_is_removable(vi) || pass.is_benign_unused_param(compiler, vi))
            || (pass.remove_globals
                && RemoveUnusedCode::trailing_parameter_is_empty_pattern(compiler, self.function))
        {
            return Some("a local var is removable");
        }
        if !self
            .required_pinned_props
            .iter()
            .all(|&prop_id| pass.pinned_prop_ids[prop_id as usize])
        {
            return Some("a required property is not pinned");
        }
        if !self.outer_vars.iter().all(|&(var, _, flags, _)| {
            (flags & OUTER_REQUIRES_NON_REMOVABLE) == 0
                || pass.var_is_definitely_non_removable(compiler, var)
        }) {
            return Some("a required outer var is removable");
        }
        None
    }

    fn clear_buffers(&mut self) {
        self.aborted = true;
        self.staged = None;
        self.flag_checks = Vec::new();
        self.polyfill_replay_bits = 0;
        self.polyfill_ref_bits = 0;
        self.polyfill_ref_nodes = Vec::new();
        self.marked_any_polyfill = false;
        self.outer_vars = Vec::new();
        self.outer_vars_map = LookupMap::default();
        self.pinned_props = Vec::new();
        self.direct_pinned_props = Vec::new();
        self.required_pinned_props = Vec::new();
        self.local_var_infos = Vec::new();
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
        if !self.polyfill_ref_nodes.iter().any(|&(n, _)| n == node) {
            if self.polyfill_ref_nodes.len() >= MAX_LEAF_POLYFILL_REFS {
                return false;
            }
            self.polyfill_ref_nodes.push((node, bit));
        }
        self.polyfill_replay_bits |= bit;
        if is_complete_unguarded {
            self.polyfill_ref_bits |= bit;
        }
        true
    }

    /// Returns `None` if the outer-var cap is exceeded (caller should abort), or `Some(idx)`
    /// with the entry's index in `self.outer_vars`.
    #[inline]
    fn record_outer_var(&mut self, var: VarId, node: NodeId, depth: i32) -> Option<usize> {
        let d = depth.clamp(0, u16::MAX as i32) as u16;
        self.last_outer_var = Some(var);
        if !self.outer_vars_map.is_empty() {
            if let Some(&idx) = self.outer_vars_map.get(&var) {
                return Some(idx as usize);
            }
            let idx = self.outer_vars.len();
            if idx >= MAX_LEAF_OUTER_VARS {
                return None;
            }
            self.outer_vars_map.insert(var, idx as u32);
            self.outer_vars.push((var, node, 0, d));
            return Some(idx);
        }
        for (idx, e) in self.outer_vars.iter().enumerate() {
            if e.0 == var {
                return Some(idx);
            }
        }
        let idx = self.outer_vars.len();
        if idx >= MAX_LEAF_OUTER_VARS {
            return None;
        }
        if idx == 16 {
            self.outer_vars_map.reserve(32);
            for (i, &(v, _, _, _)) in self.outer_vars.iter().enumerate() {
                self.outer_vars_map.insert(v, i as u32);
            }
            self.outer_vars_map.insert(var, idx as u32);
        }
        self.outer_vars.push((var, node, 0, d));
        Some(idx)
    }

    /// The entry of `var` in `outer_vars`, found through `outer_vars_map` when there is one.
    #[inline]
    fn outer_var_entry(&mut self, var: VarId) -> Option<&mut (VarId, NodeId, u8, u16)> {
        if self.outer_vars_map.is_empty() {
            self.outer_vars.iter_mut().find(|e| e.0 == var)
        } else {
            let index = *self.outer_vars_map.get(&var)? as usize;
            self.outer_vars.get_mut(index)
        }
    }

    #[inline]
    fn record_pinned(&mut self, prop_id: u32) {
        if self.pinned_props.last() != Some(&prop_id) {
            self.pinned_props.push(prop_id);
        }
    }

    #[inline]
    fn record_direct_pinned(&mut self, prop_id: u32) {
        if self.direct_pinned_props.last() != Some(&prop_id) {
            self.direct_pinned_props.push(prop_id);
        }
    }

    #[inline]
    fn record_required_pinned(&mut self, prop_id: u32) {
        if self.required_pinned_props.last() != Some(&prop_id) {
            self.required_pinned_props.push(prop_id);
        }
    }
}

/// Properties that are implicitly used as part of the JS language.
const IMPLICITLY_USED_PROPERTIES: [&str; 5] =
    ["length", "toString", "valueOf", "constructor", "prototype"];

const DOT_PROTOTYPE: &str = ".prototype";

/// Handle of a `Removable` in `RemoveUnusedCode::removables` (Java object identity).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
struct RemovableId(usize);

/// Handle of a `VarInfo` in `RemoveUnusedCode::var_infos` (Java object identity).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
struct VarInfoId(usize);

/// Cached `(scope, name_node, var, var_info, scope_depth)` entry for `traverse_name_node`'s MRU.
type NameLookupEntry = (ScopeId, NodeId, VarId, VarInfoId, i32);

/// Handle of a `PolyfillInfo` in `RemoveUnusedCode::polyfill_infos` (Java object identity).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
struct PolyfillInfoId(usize);

/// Real variables in first-visit order, as required by the removal worklist. Each pass
/// sees only a subset of the compiler's VarIds, so allocate lookup pages on first use.
#[derive(Default)]
struct VarInfoMap {
    pages: Vec<Option<Box<[usize; Self::PAGE_SIZE]>>>,
    order: Vec<(VarId, VarInfoId)>,
}

impl VarInfoMap {
    const PAGE_SIZE: usize = 256;

    #[inline]
    fn get(&self, var: VarId) -> Option<VarInfoId> {
        let index = var.index();
        let page = self.pages.get(index / Self::PAGE_SIZE)?.as_ref()?;
        let stored = page[index % Self::PAGE_SIZE];
        // Zero means absent; stored = id + 1 so VarInfoId(0) (CanonicalUnremovable) is stored as 1.
        (stored != 0).then(|| VarInfoId(stored - 1))
    }

    fn insert(&mut self, var: VarId, info: VarInfoId) {
        let index = var.index();
        let page_index = index / Self::PAGE_SIZE;
        if page_index >= self.pages.len() {
            self.pages.resize_with(page_index + 1, || None);
        }
        let page = self.pages[page_index].get_or_insert_with(|| Box::new([0; Self::PAGE_SIZE]));
        let slot = &mut page[index % Self::PAGE_SIZE];
        debug_assert_eq!(*slot, 0);
        debug_assert_ne!(info.0, 0);
        *slot = info.0 + 1;
        self.order.push((var, info));
    }

    /// Caches `CanonicalUnremovable` (`VarInfoId(0)`) for fast repeated lookup without appending
    /// to `self.order`.
    #[inline]
    fn insert_canonical(&mut self, var: VarId) {
        let index = var.index();
        let page_index = index / Self::PAGE_SIZE;
        if page_index >= self.pages.len() {
            self.pages.resize_with(page_index + 1, || None);
        }
        let page = self.pages[page_index].get_or_insert_with(|| Box::new([0; Self::PAGE_SIZE]));
        page[index % Self::PAGE_SIZE] = 1;
    }
}

/// Rust-only (performance divergence): a function whose cached `LeafFunctionSummary` was deferred
/// because some `required_pinned_props`, `required_used_polyfills`, or
/// `OUTER_REQUIRES_NON_REMOVABLE` preconditions were not yet satisfied when first reached.
struct DeferredFn {
    function: NodeId,
    parent_scope: ScopeId,
    leaf_owner: u32,
    top_gate: u32,
    cond_mask: u64,
    next_req_idx: u32,
    summary: Arc<LeafFunctionSummary>,
    resolved: Option<Arc<ResolvedOuter>>,
    active: bool,
    /// `EventOrder::seen_function_values` when the function was reached.
    seen_function_values: u32,
}

/// Rust-only (performance divergence): the order of a run, as far as its result depends on it.
///
/// Replaying a summary, or traversing a function later because its summary has to wait, moves the
/// events of a run. All of them lead to the same end state in any order but one: `v.p = value` can
/// be removed by itself only if a function or class was assigned to `v` before
/// (`removable_is_static_property`); otherwise it pins `p`. So a run compares the order of these
/// two events with the order in Java wherever they decide something:
///
/// - Everything a traversal does without going through the worklist happens in the order of the
///   source, and everything in the subtree of its root that does go through it, later. An event in
///   the traversal from a root `r` thus comes before every later event in the subtree of `r`, in
///   Java too (`RealVarInfo::events`, `RealVarInfo::function_value_root`).
/// - A function traversed after having waited misses the values assigned meanwhile (`waited`).
///
/// Where the order may differ the run starts again without summaries (`traverse_in_order`). Until
/// then it has read the tree only.
#[derive(Default)]
struct EventOrder {
    /// The root of the running traversal: the node of the continuation, or a function that has
    /// waited. None while a summary is replayed (in Java what it does lies in later traversals).
    root: Option<NodeId>,
    /// How many vars got their first function or class value so far.
    function_values: u32,
    /// The vars (by that count) that got it while the function traversed now was waiting.
    waited: Range<u32>,
    /// A summary was replayed or had to wait in this run.
    moved: bool,
    /// An assignment that pinned a property may come after a function value of its var in Java.
    pin_in_doubt: bool,
}

/// Whether `node` is `root` or lies in its subtree.
fn is_inside(ast: &Ast, node: NodeId, root: NodeId) -> bool {
    let mut current = Some(node);
    while let Some(n) = current {
        if n == root {
            return true;
        }
        current = n.get_parent(ast);
    }
    false
}

impl EventOrder {
    /// The count of function values that a function which has to wait now has seen.
    fn seen_function_values(&self) -> u32 {
        if self.waited.is_empty() {
            self.function_values
        } else {
            self.waited.start
        }
    }
}

/// The traversals that the events of a var lie in, for `EventOrder`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum VarEvents {
    None,
    /// All in the traversal from this root.
    From(NodeId),
    /// In several ones, or in the replay of a summary.
    Several,
}

#[derive(Clone, Copy)]
enum DeferredStatus {
    Ready,
    WaitProp(u32),
    WaitOther,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OuterReqStatus {
    Satisfied,
    WaitNonRemovable,
    FailedFnClass,
}

/// Rust-only (performance divergence): per-`ScopeId` replay table entry keyed directly by slot
/// index so BFS worklist switches between enclosing scopes never move or re-insert maps.
struct ReplayScopeSlot {
    chain_id: Option<u32>,
    vars: LookupMap<JsString, (VarId, VarInfoId, i32)>,
}

// port: RemoveUnusedCode
pub struct RemoveUnusedCode {
    ast_analyzer: AstAnalyzer,

    remove_local_vars: bool,
    remove_globals: bool,

    preserve_function_expression_names: bool,

    /// Used to hold continuations that need to be invoked.
    ///
    /// When we find a subtree of the AST that may not need to be traversed, we create a
    /// Continuation for it. If we later discover that we do need to traverse it, we add it to this
    /// worklist rather than traversing it immediately. If we invoked the traversal immediately, we
    /// could end up modifying a data structure in the traversal as we're iterating over it.
    worklist: VecDeque<Continuation>,

    var_info_map: VarInfoMap,
    reuse_var_classification: bool,

    pinned_property_names: LookupSet<JsString>,
    extern_properties: Arc<IndexSet<JsString>>,

    /// Stores Removable objects for each property name that is currently considered removable.
    removables_for_property_names: JavaHashMultimap<RemovableId>,

    /// Single value to use for all vars for which we cannot remove anything at all.
    canonical_unremovable_var_info: VarInfoId,

    /// Keep track of scopes that we've traversed.
    all_function_param_scopes: Vec<ScopeId>,

    /// Stores the names of all "leaf" properties that are polyfilled, to avoid unnecessary
    /// qualified name matching and searches for all the other properties. This includes global
    /// names such as "Promise" and "Map", static methods on global names such as "Array.from" and
    /// "Math.fround", and instance properties such as "String.prototype.repeat" and
    /// "Promise.prototype.finally".
    polyfills: JavaHashMultimap<PolyfillInfoId>,
    /// Rust-only (performance divergence): 64-bit Bloom mask of `key.hash_bits_u32()` bits currently
    /// in `polyfills`, skipping `JavaHashMultimap::contains_key` probes on almost every NAME and
    /// GETPROP node during traversal.
    polyfill_hash_mask: u64,

    guarded_usages: LookupSet<NodeId>,
    /// Scripts whose guards have yet to be consulted during a single optimizer run.
    pending_guard_scripts: Option<IndexSet<NodeId>>,
    /// Rust-only (performance divergence): the isolated functions of the scripts consulted so
    /// far that the guarded polyfill traversal left out (`PolyfillUsageFinder::traverse_only_guarded_cached`).
    deferred_guard_functions: IndexSet<NodeId>,
    /// Rust-only: with `CLOSURE_RS_RUC_CACHE=verify`, the guarded usages of each consulted script
    /// by a full traversal.
    verify_guarded_usages: IndexMap<NodeId, IndexSet<NodeId>>,

    // Java's `polyfillsFromTable` field is read only by the constructor, which hands it to the
    // finder.
    polyfill_usage_finder: PolyfillUsageFinder,

    scope_creator: SyntacticScopeCreator<'static>,

    remove_unused_prototype_properties: bool,
    remove_unused_this_properties: bool,
    remove_unused_object_define_properties_definitions: bool,
    remove_unused_polyfills: bool,
    assume_getters_are_pure: bool,
    disambiguate_properties: bool,

    // Allocated & cleaned up by process()
    removal_log: Option<Box<dyn LogFile>>,
    unremovable_log: Option<Box<dyn LogFile>>,

    /// Arena of the Java `Removable` objects.
    removables: Vec<Removable>,
    /// Arena of the Java `VarInfo` objects.
    var_infos: Vec<VarInfo>,
    /// Arena of the Java `PolyfillInfo` objects.
    polyfill_infos: Vec<PolyfillInfo>,

    /// Rust-only (performance divergence): active leaf-function summary recorder index
    /// (`NO_LEAF` when not inside a recorded leaf function or its local continuations).
    active_leaf: u32,
    leaf_recorders: Vec<LeafRecorder>,
    /// Rust-only: with `CLOSURE_RS_RUC_CACHE=verify`, the summaries a hit would have replayed in
    /// this run; each function is traversed instead and its new recording compared at commit.
    verify_expected: IndexMap<NodeId, Arc<LeafFunctionSummary>>,
    can_use_leaf_cache: bool,
    current_polyfill_mask: u128,
    removable_polyfill_mask: u128,
    polyfill_mask_overflow: bool,
    /// Dense pinned-property mirror indexed by `RemoveUnusedCodeCache::prop_universe` ID so
    /// leaf-summary cache hits check/replay pinned properties without string hashing.
    pinned_prop_ids: Vec<bool>,
    /// Rust-only (performance divergence): when `use_dense_props` is true, pending property
    /// removables and `is_exported(prop, false)` results are indexed directly by dense `prop_id`
    /// (`0 = unknown, 1 = not exported, 2 = exported`), eliminating `JavaHashMultimap<JsString>`
    /// hashing and `JsString::clone` in `mark_property_name_as_pinned*` and
    /// `consider_for_independent_removal`.
    use_dense_props: bool,
    is_process_once: bool,
    prop_exported: Vec<u8>,
    removables_by_prop_id: Vec<Pending<RemovableId>>,
    unpinned_prop_order: Vec<u32>,
    /// Current `RemoveUnusedCodeCache::stamp_valid_epoch` synced right before `drain_worklist`
    /// (`0` in verifier instances so they always check `recorded_deep_stamp`).
    valid_stamp_epoch: u32,
    /// Precomputed `self.reuse_var_classification && !self.unremovable_log.is_logging()`,
    /// eliminating virtual `LogFile::is_logging()` calls on every name/var lookup.
    can_cache_var_lookup: bool,
    /// Zero-clone 2-entry MRU cache for `traverse_name_node` (`(scope, name_node, var, var_info,
    /// depth)`), backed by `replay_scope_tables` for larger scopes.
    last_name_lookup: [Option<NameLookupEntry>; 2],
    /// Rust-only (performance divergence): whether this run may be skipped and may leave a
    /// `CleanRun` (a single run of the pass in the optimizer, `process_once`).
    clean_skip_context: bool,
    /// Rust-only (performance divergence): the functions whose summary this run replayed or made,
    /// with how many polyfills were registered (`polyfill_infos`) where the function was reached,
    /// for `CleanRun::covered`. Stores only `(NodeId, usize)` (zero `Arc::clone` / drop work on
    /// mutating runs); `leave_clean_run` clones the `Arc`s from `summaries` only when a run makes
    /// zero changes.
    covered: Vec<(NodeId, usize)>,
    /// Rust-only (performance divergence): per-`ScopeId` replay tables keyed directly by slot
    /// index with 1-entry MRU, eliminating `std::mem::take`/re-insert thrashing when the BFS
    /// worklist switches `parent_scope`.
    replay_scope_last: (Option<ScopeId>, usize),
    replay_scope_idx: LookupMap<ScopeId, usize>,
    replay_scope_tables: Vec<ReplayScopeSlot>,
    /// Rust-only (performance divergence): current run's global scope and live global `VarId`
    /// bitset for O(1) cross-run validation of cached [`ResolvedOuter`] entries.
    global_scope: Option<ScopeId>,
    global_chain_id: Option<u32>,
    global_scope_gen: u32,
    /// Rust-only (performance divergence): functions whose cached `LeafFunctionSummary` matches
    /// everything except some `required_pinned_props`, `required_used_polyfills`, or
    /// `OUTER_REQUIRES_NON_REMOVABLE` vars not yet satisfied when first reached; woken in O(1) via
    /// watched property triggers (`deferred_by_prop`) or drained after `worklist` empties.
    deferred_fns: Vec<DeferredFn>,
    deferred_active_count: usize,
    deferred_prop_bits: Vec<u64>,
    prop_waiters: LookupMap<u32, Pending<u64>>,
    ready_deferred: VecDeque<u32>,
    deferred_other: Vec<u32>,
    /// Rust-only (performance divergence): active property-gated staged replays for top-level
    /// functions whose `required_pinned_props` were not yet all pinned when first reached.
    staged_replays: Vec<ActiveStagedReplay>,
    staged_active_count: usize,
    ready_staged: VecDeque<u64>,
    staged_other: Vec<u64>,
    /// Nested functions already traversed via a partial `StagedSummary`'s `StagedFallbacks`, so a
    /// subsequent forced traversal of the enclosing wrapper skips them instead of duplicating edits.
    visited_fallback_fns: LookupSet<NodeId>,
    allow_visited_fallback: Option<NodeId>,
    /// Stores Removable objects that are always dead regardless of variable/property liveness.
    unconditional_removals: Vec<RemovableId>,
    force_no_defer: bool,
    force_record_staged: bool,
    /// Snapshot of `RemoveUnusedCodeCache::run_count` for the current pass invocation.
    cache_run_count: u32,
    /// Recorder currently executing its own direct body (outside nested functions, summary
    /// replays, and deferred worklist continuations), or `NO_LEAF`.
    direct_pin_leaf: u32,
    /// Current property gate index inside the active top-level [`StagedRecorder`] (`0` = root).
    active_top_gate: u32,
    /// Bitmask of active leaf recorder `fparam_depth`s currently inside an outer-var-required or
    /// property-gated continuation; recorders whose depth bit is set must not tag outer marks as
    /// `OUTER_UNCOND_MARK`.
    active_cond_mask: u64,
    order: EventOrder,
    /// This run goes without summaries, in Java's order (`traverse_in_order`).
    in_order: bool,
}

impl RemoveUnusedCode {
    // port: RemoveUnusedCode#RemoveUnusedCode
    fn new(builder: Builder<'_>) -> Self {
        let compiler = builder.compiler;
        let ast_analyzer = compiler.get_ast_analyzer();
        let scope_creator = SyntacticScopeCreator::new();
        let polyfills_from_table = Polyfills::from_jar_table();
        let polyfill_usage_finder = PolyfillUsageFinder::new(
            compiler,
            polyfills_from_table,
            builder.disambiguate_properties,
        );
        let mut this = Self {
            ast_analyzer,
            remove_local_vars: builder.remove_local_vars,
            remove_globals: builder.remove_globals,
            preserve_function_expression_names: builder.preserve_function_expression_names,
            worklist: VecDeque::new(),
            var_info_map: VarInfoMap::default(),
            reuse_var_classification: false,
            extern_properties: Arc::default(),
            pinned_property_names: IMPLICITLY_USED_PROPERTIES
                .iter()
                .map(|s| JsString::from(*s))
                .collect(),
            removables_for_property_names: JavaHashMultimap::create(),
            canonical_unremovable_var_info: VarInfoId(0),
            all_function_param_scopes: Vec::new(),
            polyfills: JavaHashMultimap::create(),
            polyfill_hash_mask: 0,
            guarded_usages: LookupSet::default(),
            pending_guard_scripts: None,
            deferred_guard_functions: IndexSet::default(),
            verify_guarded_usages: IndexMap::default(),
            polyfill_usage_finder,
            scope_creator,
            remove_unused_prototype_properties: builder.remove_unused_prototype_properties,
            remove_unused_this_properties: builder.remove_unused_this_properties,
            remove_unused_object_define_properties_definitions: builder
                .remove_unused_object_define_properties_definitions,
            remove_unused_polyfills: builder.remove_unused_polyfills,
            assume_getters_are_pure: builder.assume_getters_are_pure,
            disambiguate_properties: builder.disambiguate_properties,
            removal_log: None,
            unremovable_log: None,
            removables: Vec::new(),
            var_infos: Vec::new(),
            polyfill_infos: Vec::new(),
            active_leaf: NO_LEAF,
            leaf_recorders: Vec::new(),
            verify_expected: IndexMap::default(),
            can_use_leaf_cache: false,
            current_polyfill_mask: 0,
            removable_polyfill_mask: 0,
            polyfill_mask_overflow: false,
            pinned_prop_ids: Vec::new(),
            use_dense_props: false,
            is_process_once: false,
            prop_exported: Vec::new(),
            removables_by_prop_id: Vec::new(),
            unpinned_prop_order: Vec::new(),
            valid_stamp_epoch: 0,
            can_cache_var_lookup: false,
            last_name_lookup: [None, None],
            clean_skip_context: false,
            covered: Vec::new(),
            replay_scope_last: (None, 0),
            replay_scope_idx: LookupMap::default(),
            replay_scope_tables: Vec::new(),
            global_scope: None,
            global_chain_id: None,
            global_scope_gen: 0,
            deferred_fns: Vec::new(),
            deferred_active_count: 0,
            deferred_prop_bits: Vec::new(),
            prop_waiters: LookupMap::default(),
            ready_deferred: VecDeque::new(),
            deferred_other: Vec::new(),
            staged_replays: Vec::new(),
            staged_active_count: 0,
            ready_staged: VecDeque::new(),
            staged_other: Vec::new(),
            visited_fallback_fns: LookupSet::default(),
            allow_visited_fallback: None,
            unconditional_removals: Vec::new(),
            force_no_defer: false,
            force_record_staged: false,
            cache_run_count: 0,
            direct_pin_leaf: NO_LEAF,
            active_top_gate: 0,
            active_cond_mask: 0,
            order: EventOrder::default(),
            in_order: false,
        };
        // All Vars that are completely unremovable will share this VarInfo instance.
        this.canonical_unremovable_var_info = this.new_var_info(VarInfo::CanonicalUnremovable);
        this
    }

    // port: RemoveUnusedCode.Builder#Builder
    pub fn builder(compiler: &AbstractCompiler) -> Builder<'_> {
        Builder::new(compiler)
    }
}

// port: RemoveUnusedCode.Builder
pub struct Builder<'a> {
    compiler: &'a AbstractCompiler,

    remove_local_vars: bool,
    remove_globals: bool,
    preserve_function_expression_names: bool,
    remove_unused_prototype_properties: bool,
    remove_unused_this_properties: bool,
    remove_unused_object_define_properties_definitions: bool,
    remove_unused_polyfills: bool,
    assume_getters_are_pure: bool,
    disambiguate_properties: bool,
}

impl<'a> Builder<'a> {
    // port: RemoveUnusedCode.Builder#Builder
    pub fn new(compiler: &'a AbstractCompiler) -> Self {
        Self {
            compiler,
            remove_local_vars: false,
            remove_globals: false,
            preserve_function_expression_names: false,
            remove_unused_prototype_properties: false,
            remove_unused_this_properties: false,
            remove_unused_object_define_properties_definitions: false,
            remove_unused_polyfills: false,
            assume_getters_are_pure: false,
            disambiguate_properties: false,
        }
    }

    // port: RemoveUnusedCode.Builder#removeLocalVars
    pub fn remove_local_vars(mut self, value: bool) -> Self {
        self.remove_local_vars = value;
        self
    }

    // port: RemoveUnusedCode.Builder#removeGlobals
    pub fn remove_globals(mut self, value: bool) -> Self {
        self.remove_globals = value;
        self
    }

    // port: RemoveUnusedCode.Builder#preserveFunctionExpressionNames
    pub fn preserve_function_expression_names(mut self, value: bool) -> Self {
        self.preserve_function_expression_names = value;
        self
    }

    // port: RemoveUnusedCode.Builder#removeUnusedPrototypeProperties
    pub fn remove_unused_prototype_properties(mut self, value: bool) -> Self {
        self.remove_unused_prototype_properties = value;
        self
    }

    // port: RemoveUnusedCode.Builder#removeUnusedThisProperties
    pub fn remove_unused_this_properties(mut self, value: bool) -> Self {
        self.remove_unused_this_properties = value;
        self
    }

    // port: RemoveUnusedCode.Builder#removeUnusedObjectDefinePropertiesDefinitions
    pub fn remove_unused_object_define_properties_definitions(mut self, value: bool) -> Self {
        self.remove_unused_object_define_properties_definitions = value;
        self
    }

    // port: RemoveUnusedCode.Builder#removeUnusedPolyfills
    pub fn remove_unused_polyfills(mut self, value: bool) -> Self {
        self.remove_unused_polyfills = value;
        self
    }

    // port: RemoveUnusedCode.Builder#assumeGettersArePure
    pub fn assume_getters_are_pure(mut self, value: bool) -> Self {
        self.assume_getters_are_pure = value;
        self
    }

    // port: RemoveUnusedCode.Builder#disambiguateProperties
    pub fn disambiguate_properties(mut self, value: bool) -> Self {
        self.disambiguate_properties = value;
        self
    }

    // port: RemoveUnusedCode.Builder#build
    pub fn build(self) -> RemoveUnusedCode {
        RemoveUnusedCode::new(self)
    }
}

/// A Java `Supplier<String>` of `RemovalLogRecord`; it reads the AST when the log evaluates it.
type NameSupplier = Box<dyn Fn(&Ast) -> String>;

/// Supplies the string needed for an entry in the removal log.
// port: RemoveUnusedCode.RemovalLogRecord
struct RemovalLogRecord {
    kind: &'static str,
    name_supplier: NameSupplier,
    function_name_supplier: NameSupplier,
}

impl RemovalLogRecord {
    /// Returns a log entry string.
    ///
    /// Each entry is one tab-separated line of the form:
    ///
    /// ```text
    ///   KIND NAME [FUNCTION_NAME]
    /// ```
    // port: RemoveUnusedCode.RemovalLogRecord#get
    fn get(&self, ast: &Ast) -> String {
        [
            self.kind.to_string(),
            (self.name_supplier)(ast),
            (self.function_name_supplier)(ast),
        ]
        .join("\t")
    }

    // port: RemoveUnusedCode.RemovalLogRecord#RemovalLogRecord(String,Supplier,Supplier)
    fn new_with_function_name(
        kind: &'static str,
        name_supplier: NameSupplier,
        function_name_supplier: NameSupplier,
    ) -> Self {
        Self {
            kind,
            name_supplier,
            function_name_supplier,
        }
    }

    // port: RemoveUnusedCode.RemovalLogRecord#RemovalLogRecord(String,Supplier)
    fn new(kind: &'static str, name_supplier: NameSupplier) -> Self {
        // No function name
        Self::new_with_function_name(kind, name_supplier, Box::new(|_| String::new()))
    }

    // port: RemoveUnusedCode.RemovalLogRecord#forProperty
    fn for_property(prop_name: JsString) -> Self {
        Self::new("prop", Box::new(move |_| prop_name.to_string_lossy()))
    }

    // port: RemoveUnusedCode.RemovalLogRecord#forVar
    fn for_var(var_name: JsString) -> Self {
        Self::new("var", Box::new(move |_| var_name.to_string_lossy()))
    }

    // port: RemoveUnusedCode.RemovalLogRecord#forPolyfill
    fn for_polyfill(polyfill_name: String) -> Self {
        Self::new("poly", Box::new(move |_| polyfill_name.clone()))
    }

    /// Records removal of a named function parameter.
    // port: RemoveUnusedCode.RemovalLogRecord#forNamedArg
    fn for_named_arg(name_node: NodeId, arg_list: NodeId) -> Self {
        Self::new_with_function_name(
            "arg",
            Box::new(move |ast| name_node.get_string(ast).to_string_lossy()),
            Self::get_loggable_function_name_supplier(arg_list),
        )
    }

    /// Records removal of a destructuring function parameter.
    // port: RemoveUnusedCode.RemovalLogRecord#forDestructuringArg
    fn for_destructuring_arg(arg_list: NodeId) -> Self {
        Self::new_with_function_name(
            "arg",
            Box::new(|_| "<pattern>".to_string()),
            Self::get_loggable_function_name_supplier(arg_list),
        )
    }

    /// Records that a named parameter is marked as unused for possible removal by
    /// `OptimizeParameters`.
    // port: RemoveUnusedCode.RemovalLogRecord#forMarkingNamedArg
    fn for_marking_named_arg(name_node: NodeId, arg_list: NodeId) -> Self {
        Self::new_with_function_name(
            "argmark",
            Box::new(move |ast| name_node.get_string(ast).to_string_lossy()),
            Self::get_loggable_function_name_supplier(arg_list),
        )
    }

    /// Returns a supplier for the FUNCTION_NAME field of an argument removal log entry.
    ///
    /// If no good name can be found, then `"<anonymous>"` will be supplied.
    // port: RemoveUnusedCode.RemovalLogRecord#getLoggableFunctionNameSupplier
    fn get_loggable_function_name_supplier(arg_list: NodeId) -> NameSupplier {
        Box::new(move |ast| {
            let function_name =
                NodeUtil::get_nearest_function_name(ast, arg_list.get_parent(ast).unwrap());
            match function_name {
                None => "<anonymous>".to_string(),
                Some(function_name) => function_name.to_string_lossy(),
            }
        })
    }
}

impl CompilerPass for RemoveUnusedCode {
    fn process_once(
        mut self: Box<Self>,
        compiler: &mut AbstractCompiler,
        externs: NodeId,
        root: NodeId,
    ) {
        // Every SCRIPT child of ROOT starts with an empty guard context. In a normalized
        // tree the finder does no scope lookup, and the worklist only analyzes the AST.
        // All removals happen after the last lookup. A reusable pass keeps upstream's
        // accumulation of guarded nodes across calls to process.
        let single_run = compiler.get_life_cycle_stage()
            == crate::abstract_compiler::LifeCycleStage::NORMALIZED
            && !compiler.get_options().has_custom_passes()
            && compiler.get_coding_convention().property_tests_are_pure()
            && root.is_root(compiler)
            && root.children(compiler).all(|n| n.is_script(compiler));
        if single_run {
            self.pending_guard_scripts = Some(root.children(compiler).collect());
        }
        self.is_process_once = true;
        // A reused pass can have entries classified under an earlier convention.
        self.reuse_var_classification = self.var_info_map.order.is_empty()
            && compiler.get_coding_convention().export_tests_are_pure();
        // Rust-only (performance divergence): a run that provably changes nothing is skipped
        // (`try_skip_clean_run`).
        self.clean_skip_context = single_run
            && !self.in_order
            && *CLEAN_SKIP != CleanSkip::Off
            && *USE_LEAF_CACHE
            && compiler.get_coding_convention().export_tests_are_pure();
        if self.clean_skip_context {
            let skipped = self.try_skip_clean_run(compiler, root);
            if let Some(verified) = skipped {
                if *CLEAN_SKIP == CleanSkip::On {
                    return;
                }
                // `CLOSURE_RS_RUC_CLEAN_SKIP=verify`: the run must change nothing.
                let mark = SyntacticScopeCache::change_mark(compiler);
                let stamp = compiler.get_change_tracker_ref().get_change_stamp();
                self.process(compiler, externs, root);
                let changed = SyntacticScopeCache::nodes_changed_since(compiler, &mark, false).zip(
                    SyntacticScopeCache::nodes_changed_since(compiler, &mark, true),
                );
                let reported = compiler.get_change_tracker_ref().get_change_stamp() - stamp;
                assert!(
                    reported == 0
                        && changed
                            .as_ref()
                            .is_some_and(|(nodes, flags)| nodes.is_empty() && flags.is_empty()),
                    "RemoveUnusedCode: a run skipped as changing nothing changed the tree\n\
                     skipped after verifying {:?}\nthe run reported {reported} changes, changed \
                     nodes {:?}",
                    verified
                        .iter()
                        .map(|f| f.to_string(compiler))
                        .collect::<Vec<_>>(),
                    changed.map(|(nodes, flags)| (
                        nodes
                            .iter()
                            .map(|n| n.to_string(compiler))
                            .collect::<Vec<_>>(),
                        flags
                            .iter()
                            .map(|n| n.to_string(compiler))
                            .collect::<Vec<_>>()
                    ))
                );
                return;
            }
        }
        self.process(compiler, externs, root);
    }

    /// Traverses the root, removing all unused variables. Multiple traversals may occur to ensure
    /// all unused variables are removed.
    // port: RemoveUnusedCode#process
    fn process(&mut self, compiler: &mut AbstractCompiler, _externs: NodeId, root: NodeId) {
        check_state!(compiler.get_life_cycle_stage().is_normalized());
        check_not_null!(compiler.get_accessor_summary());
        let extern_properties = compiler
            .get_extern_property_set_js()
            .expect("compiler.getExternProperties() is null");
        // Keep the previous set pinned when a caller reuses this pass with different externs.
        if !Arc::ptr_eq(&self.extern_properties, extern_properties) {
            for prop in self.extern_properties.iter() {
                self.pinned_property_names.insert(prop.clone());
            }
            self.extern_properties = Arc::clone(extern_properties);
        }

        let removal_log_file =
            compiler.create_or_reopen_indexed_log("RemoveUnusedCode", "removals.log", &[]);
        let keep_log_file =
            compiler.create_or_reopen_indexed_log("RemoveUnusedCode", "unremovable.log", &[]);
        self.removal_log = Some(removal_log_file); // avoid passing the log file through a bunch of methods
        self.unremovable_log = Some(keep_log_file);
        self.traverse_and_remove_unused_references(compiler, root);
        // try-with-resources closes the resources in reverse order, then `finally` clears both
        if let Some(mut keep_log_file) = self.unremovable_log.take() {
            keep_log_file.close();
        }
        if let Some(mut removal_log_file) = self.removal_log.take() {
            removal_log_file.close();
        }
    }
}

impl RemoveUnusedCode {
    /// Traverses a node recursively. Call this once per pass.
    // port: RemoveUnusedCode#traverseAndRemoveUnusedReferences
    fn traverse_and_remove_unused_references(
        &mut self,
        compiler: &mut AbstractCompiler,
        root: NodeId,
    ) {
        // Create scope from parent of root node, which also has externs as a child, so we'll
        // have extern definitions in scope.
        let root_parent = root.get_parent(compiler).unwrap();
        let scope = self.scope_creator.create_scope(compiler, root_parent, None);
        if !scope.has_slot(compiler, NodeUtil::JSC_PROPERTY_NAME_FN) {
            // TODO(b/70730762): Passes that add references to this should ensure it is declared.
            // NOTE: null input makes this an extern var.
            scope.declare(
                compiler,
                NodeUtil::JSC_PROPERTY_NAME_FN,
                /* no declaration node */ None,
                /* no input */ None,
            );
        }

        if self.pending_guard_scripts.is_none() {
            self.collect_guarded_usages(compiler, root);
        }

        self.can_cache_var_lookup =
            self.reuse_var_classification && !self.unremovable_log.as_ref().unwrap().is_logging();
        self.order = EventOrder::default();
        self.can_use_leaf_cache = *USE_LEAF_CACHE
            && !self.in_order
            // A reused pass keeps what earlier runs pinned, so it could not start again.
            && self.is_process_once
            // The summaries report the changes in another order than Java.
            && !compiler.get_change_tracker_ref().change_times_are_shown()
            && compiler.get_coding_convention().export_tests_are_pure()
            && !self.removal_log.as_ref().unwrap().is_logging()
            && !self.unremovable_log.as_ref().unwrap().is_logging();
        self.use_dense_props = self.is_process_once
            && self.can_use_leaf_cache
            && self.tracks_removable_properties()
            && *DENSE_PROPS;
        self.pinned_prop_ids.clear();
        self.prop_exported.clear();
        self.removables_by_prop_id.clear();
        self.unpinned_prop_order.clear();
        self.valid_stamp_epoch = 0;
        self.last_name_lookup = [None, None];
        if self.can_use_leaf_cache {
            let accessor = compiler.get_accessor_summary().cloned();
            compiler.remove_unused_code_cache.sync_environment(
                &compiler.ast,
                accessor.as_ref(),
                &self.extern_properties,
            );
            let prop_universe = &compiler.remove_unused_code_cache.prop_universe;
            let prop_len = prop_universe.len();
            self.pinned_prop_ids.resize(prop_len, false);
            if self.use_dense_props {
                self.prop_exported.resize(prop_len, 0);
                self.removables_by_prop_id
                    .resize_with(prop_len, || Pending::Empty);
            }
            if self.pinned_property_names.len() == IMPLICITLY_USED_PROPERTIES.len() {
                for prop in IMPLICITLY_USED_PROPERTIES {
                    if let Some(idx) = prop_universe.get_index_of(&JsString::from(prop)) {
                        self.pinned_prop_ids[idx] = true;
                    }
                }
            } else {
                for (idx, prop) in prop_universe.iter().enumerate() {
                    if self.pinned_property_names.contains(prop) {
                        self.pinned_prop_ids[idx] = true;
                    }
                }
            }
        }
        self.active_leaf = NO_LEAF;
        self.leaf_recorders.clear();
        self.replay_scope_last = (None, 0);
        self.replay_scope_idx.clear();
        self.replay_scope_tables.clear();
        self.global_scope = Some(scope);
        self.global_chain_id = None;
        self.global_scope_gen = 0;
        if self.can_use_leaf_cache {
            self.sync_global_scope_state(compiler, scope);
            self.global_chain_id = self.intern_scope_chain(compiler, scope);
        }
        if self.can_cache_var_lookup {
            self.replay_scope_slot(compiler, scope);
        }
        self.deferred_fns.clear();
        self.deferred_active_count = 0;
        self.deferred_prop_bits.clear();
        self.prop_waiters.clear();
        self.ready_deferred.clear();
        self.deferred_other.clear();
        self.staged_replays.clear();
        self.staged_active_count = 0;
        self.ready_staged.clear();
        self.staged_other.clear();
        self.visited_fallback_fns.clear();
        self.allow_visited_fallback = None;
        self.force_no_defer = false;
        self.force_record_staged = false;
        self.cache_run_count = compiler.remove_unused_code_cache.run_count;
        self.active_top_gate = 0;
        self.active_cond_mask = 0;
        let sizes = match compiler.remove_unused_code_cache.run_sizes {
            Some(sizes) => sizes,
            None => RunSizes::first_run(compiler),
        };
        sizes.reserve_in(self);
        self.current_polyfill_mask = 0;
        self.removable_polyfill_mask = 0;
        self.polyfill_mask_overflow = false;

        self.prefill_leaf_summaries_parallel(compiler, root);
        if self.can_use_leaf_cache {
            // Sync deep stamps once before read-only worklist traversal so summary hits read
            // `validated_epoch` without invoking `record_changes` or `recorded_deep_stamp`.
            SyntacticScopeCache::deep_function_stamp(compiler, root);
            self.valid_stamp_epoch = Self::sync_summary_stamps(compiler);
            // Parallel prefill may have grown `prop_universe`; keep dense mirrors sized to match.
            let new_len = compiler.remove_unused_code_cache.prop_universe.len();
            if self.pinned_prop_ids.len() < new_len {
                let old_len = self.pinned_prop_ids.len();
                self.pinned_prop_ids.resize(new_len, false);
                if self.use_dense_props {
                    self.prop_exported.resize(new_len, 0);
                    self.removables_by_prop_id
                        .resize_with(new_len, || Pending::Empty);
                }
                let prop_universe = &compiler.remove_unused_code_cache.prop_universe;
                for idx in old_len..new_len {
                    if self.pinned_property_names.contains(&prop_universe[idx]) {
                        self.pinned_prop_ids[idx] = true;
                    }
                }
            }
        }

        self.worklist.push_back(Continuation::new(root, scope));
        self.drain_worklist(compiler);
        if self.order_in_doubt(compiler) {
            self.traverse_in_order(compiler, root);
            return;
        }

        // Rust-only (performance divergence): whether this run changes the tree, for `CleanRun`.
        let before_removals =
            (self.clean_skip_context && self.can_use_leaf_cache && !self.polyfill_mask_overflow)
                .then(|| {
                    (
                        SyntacticScopeCache::change_rounds(compiler),
                        compiler.get_change_tracker_ref().get_change_stamp(),
                    )
                });
        self.remove_unreferenced_vars_and_polyfills(compiler);
        self.remove_independently_removable_properties(compiler);
        self.remove_unconditional_removals(compiler);
        for index in 0..self.all_function_param_scopes.len() {
            self.remove_unreferenced_function_args(compiler, self.all_function_param_scopes[index]);
        }
        compiler.remove_unused_code_cache.run_sizes = Some(RunSizes::of(self));
        let is_clean = before_removals.is_some_and(|before| {
            before
                == (
                    SyntacticScopeCache::change_rounds(compiler),
                    compiler.get_change_tracker_ref().get_change_stamp(),
                )
        });
        if self.can_use_leaf_cache && !self.polyfill_mask_overflow {
            SyntacticScopeCache::deep_function_stamp(compiler, root);
            let commit_epoch = Self::sync_summary_stamps(compiler);
            self.commit_leaf_summaries(compiler, is_clean, commit_epoch);
        }
        if self.is_process_once && self.remove_unused_this_properties {
            let set = &mut compiler.remove_unused_code_cache.prev_fn_class_globals;
            set.clear();
            for vi in &self.var_infos {
                if let VarInfo::Real(real) = vi
                    && real.scope_depth == 0
                    && !real.is_entirely_removable
                    && real.has_function_or_class_literal_value
                {
                    set.insert(real.var_name.clone());
                }
            }
            compiler.remove_unused_code_cache.prev_fn_class_populated = true;
        }
        compiler.remove_unused_code_cache.run_count = compiler
            .remove_unused_code_cache
            .run_count
            .saturating_add(1);
        if is_clean {
            self.leave_clean_run(compiler);
        } else if !self.is_process_once {
            self.sync_pinned_property_names_from_ids(&compiler.remove_unused_code_cache);
        }
    }

    // port: RemoveUnusedCode#removeUnconditionalRemovals
    fn remove_unconditional_removals(&mut self, compiler: &mut AbstractCompiler) {
        for removable in std::mem::take(&mut self.unconditional_removals) {
            self.removable_remove(compiler, removable);
        }
    }

    fn sync_pinned_property_names_from_ids(&mut self, cache: &RemoveUnusedCodeCache) {
        if !self.use_dense_props {
            return;
        }
        for (idx, &pinned) in self.pinned_prop_ids.iter().enumerate() {
            if pinned {
                let prop = &cache.prop_universe[idx];
                if !self.pinned_property_names.contains(prop) {
                    self.pinned_property_names.insert(prop.clone());
                }
            }
        }
    }

    /// Rust-only (performance divergence): incrementally invalidates `SummarySlot::validated_epoch`
    /// for only the functions whose subtree changed structurally (or in flags, when `reads_flags`
    /// is true) since `stamp_sync_mark`, so unchanged summaries skip `recorded_deep_stamp` on hits.
    pub(super) fn sync_summary_stamps(compiler: &mut AbstractCompiler) -> u32 {
        let now_mark = SyntacticScopeCache::change_mark(compiler);
        if let Some(prev_mark) = compiler.remove_unused_code_cache.stamp_sync_mark
            && prev_mark.rounds == now_mark.rounds
            && compiler.remove_unused_code_cache.stamp_valid_epoch != 0
        {
            return compiler.remove_unused_code_cache.stamp_valid_epoch;
        }
        let prev_mark = compiler.remove_unused_code_cache.stamp_sync_mark;
        if let Some(mark) = prev_mark
            && compiler.remove_unused_code_cache.stamp_valid_epoch != 0
            && let (Some(sn), Some(fn_nodes)) = (
                SyntacticScopeCache::nodes_changed_since(compiler, &mark, false),
                SyntacticScopeCache::nodes_changed_since(compiler, &mark, true),
            )
        {
            let ast = &compiler.ast;
            let summaries = &mut compiler.remove_unused_code_cache.summaries;
            let mut seen_struct: LookupSet<NodeId> = LookupSet::default();
            for n in sn {
                let mut cur = Some(n);
                while let Some(c) = cur {
                    if c.is_function(ast) {
                        if !seen_struct.insert(c) {
                            break;
                        }
                        if let Some(slot) = summaries.get_mut(&c) {
                            slot.validated_epoch = 0;
                        }
                    }
                    cur = c.get_parent(ast);
                }
            }
            let mut seen_flags: LookupSet<NodeId> = LookupSet::default();
            for n in fn_nodes {
                let mut cur = Some(n);
                while let Some(c) = cur {
                    if c.is_function(ast) {
                        if seen_struct.contains(&c) || !seen_flags.insert(c) {
                            break;
                        }
                        if let Some(slot) = summaries.get_mut(&c)
                            && slot.summary.reads_flags
                        {
                            slot.validated_epoch = 0;
                        }
                    }
                    cur = c.get_parent(ast);
                }
            }
            compiler.remove_unused_code_cache.stamp_sync_mark = Some(now_mark);
            return compiler.remove_unused_code_cache.stamp_valid_epoch;
        }
        let next_epoch = compiler
            .remove_unused_code_cache
            .stamp_valid_epoch
            .wrapping_add(1)
            .max(1);
        compiler.remove_unused_code_cache.stamp_valid_epoch = next_epoch;
        compiler.remove_unused_code_cache.stamp_sync_mark = Some(now_mark);
        next_epoch
    }

    #[inline]
    pub(super) fn use_polyfill_summary_refs(&self) -> bool {
        *POLYFILL_SUMMARY_REFS
    }

    /// Rust-only (performance divergence): compares the current run's global scope vars against
    /// the previous run and maintains `global_scope_gen` + `last_global_vars_live` so cached
    /// cross-run [`ResolvedOuter`] entries validate in O(1) against the exact generation they were
    /// created in (never trusting a stale `VarId` from an earlier generation even after a
    /// subsequent unchanged run).
    fn sync_global_scope_state(&mut self, compiler: &mut AbstractCompiler, global_scope: ScopeId) {
        let same_scope = compiler.remove_unused_code_cache.last_global_scope == Some(global_scope);
        let unchanged = same_scope && compiler.remove_unused_code_cache.global_scope_gen != 0 && {
            let arena = crate::scope::ScopeArena::read(compiler);
            let vars = &arena.scopes[global_scope.index()].abstract_scope.vars;
            let prev = &compiler.remove_unused_code_cache.last_global_vars;
            vars.len() == prev.len() && vars.values().copied().eq(prev.iter().copied())
        };
        if unchanged {
            self.global_scope_gen = compiler.remove_unused_code_cache.global_scope_gen;
            return;
        }
        let mut current: Vec<VarId> = Vec::new();
        let mut max_idx = 0usize;
        {
            let arena = crate::scope::ScopeArena::read(compiler);
            let vars = &arena.scopes[global_scope.index()].abstract_scope.vars;
            current.reserve(vars.len());
            for &var in vars.values() {
                current.push(var);
                let idx = var.index();
                if idx > max_idx {
                    max_idx = idx;
                }
            }
        }
        let mut live = Vec::new();
        if !current.is_empty() {
            live.resize(max_idx / 64 + 1, 0);
            for &var in &current {
                let idx = var.index();
                live[idx / 64] |= 1u64 << (idx & 63);
            }
        }
        let next_gen = compiler
            .remove_unused_code_cache
            .global_scope_gen
            .wrapping_add(1)
            .max(1);
        compiler.remove_unused_code_cache.global_scope_gen = next_gen;
        compiler.remove_unused_code_cache.last_global_scope = Some(global_scope);
        compiler.remove_unused_code_cache.last_global_vars = current;
        compiler.remove_unused_code_cache.last_global_vars_live = live;
        self.global_scope_gen = next_gen;
    }

    #[inline]
    fn is_global_var_live(compiler: &AbstractCompiler, var: VarId) -> bool {
        let idx = var.index();
        compiler
            .remove_unused_code_cache
            .last_global_vars_live
            .get(idx / 64)
            .is_some_and(|&word| (word & (1u64 << (idx & 63))) != 0)
    }

    /// Rust-only (performance divergence): checks whether `var` is definitely non-removable
    /// without mutating `var_info_map` (used for side-effect-free precondition / defer checks).
    #[inline]
    fn var_is_definitely_non_removable(&self, compiler: &AbstractCompiler, var: VarId) -> bool {
        if var.is_extern(compiler) || var.is_arguments(compiler) {
            return true;
        }
        if let Some(vi) = self.var_info_map.get(var) {
            return !self.var_info_is_removable(vi);
        }
        let is_global = var.is_global(compiler);
        if (!self.remove_globals && is_global) || (!self.remove_local_vars && !is_global) {
            return true;
        }
        compiler
            .get_coding_convention()
            .is_exported(&var.get_name(compiler), !is_global)
    }

    /// Rust-only (performance divergence): re-evaluates recorded `(expr_node, tag)` flag checks
    /// on an unchanged-structure subtree.
    pub(super) fn flag_checks_hold(
        &self,
        compiler: &mut AbstractCompiler,
        checks: &[(NodeId, u8)],
    ) -> bool {
        for &(node, tag) in checks {
            let expected = (tag & FLAG_CHECK_RESULT_BIT) != 0;
            let actual = if (tag & FLAG_CHECK_LOCAL_VALUE) != 0 {
                NodeUtil::evaluates_to_local_value(&compiler.ast, node)
            } else if node.is_call(&compiler.ast)
                && let Some(info) = node.get_jsdoc_info_ref(&compiler.ast)
                && info.is_pure_or_break_my_code()
            {
                false
            } else {
                self.ast_analyzer.may_have_side_effects(compiler, node)
            };
            if actual != expected {
                return false;
            }
        }
        true
    }

    /// Rust-only (performance divergence): returns the slot index in `self.replay_scope_tables`
    /// for `parent_scope`, computing and interning its immutable ancestor chain ID once per run.
    fn replay_scope_slot(
        &mut self,
        compiler: &mut AbstractCompiler,
        parent_scope: ScopeId,
    ) -> usize {
        if self.replay_scope_last.0 == Some(parent_scope) {
            return self.replay_scope_last.1;
        }
        if let Some(&slot) = self.replay_scope_idx.get(&parent_scope) {
            self.replay_scope_last = (Some(parent_scope), slot);
            return slot;
        }
        let chain_id = self.intern_scope_chain(compiler, parent_scope);
        let slot = self.replay_scope_tables.len();
        self.replay_scope_tables.push(ReplayScopeSlot {
            chain_id,
            vars: LookupMap::default(),
        });
        self.replay_scope_idx.insert(parent_scope, slot);
        self.replay_scope_last = (Some(parent_scope), slot);
        slot
    }

    fn intern_scope_chain(
        &self,
        compiler: &mut AbstractCompiler,
        parent_scope: ScopeId,
    ) -> Option<u32> {
        let global = self.global_scope?;
        let mut chain: Vec<ScopeId> = Vec::with_capacity(8);
        {
            let mirror = &compiler.scope_mirror.scopes;
            let mut cur = Some(parent_scope);
            while let Some(s) = cur {
                let meta = &mirror[s.index()];
                chain.push(s);
                if meta.parent.is_none() {
                    if s != global {
                        return None;
                    }
                    break;
                }
                if !meta.kept || chain.len() > 128 {
                    return None;
                }
                cur = meta.parent;
            }
        }
        if chain.is_empty() {
            return None;
        }
        let universe = &mut compiler.remove_unused_code_cache.scope_chain_universe;
        let idx = if let Some(i) = universe.get_index_of(chain.as_slice()) {
            i
        } else {
            let (i, _) = universe.insert_full(chain.into_boxed_slice());
            i
        };
        u32::try_from(idx).ok()
    }

    #[inline]
    fn activate_deferred_leaf_owner(&mut self, leaf_owner: u32) {
        let mut r = leaf_owner;
        while r != NO_LEAF {
            let (overflow, mask) = (self.polyfill_mask_overflow, self.current_polyfill_mask);
            let outer = self.leaf_recorders[r as usize].outer;
            if !self.leaf_recorders[r as usize].aborted {
                let func = self.leaf_recorders[r as usize].function;
                let rec_mask = self.leaf_recorders[r as usize].polyfill_mask;
                let polyfill_independent = self
                    .verify_expected
                    .get(&func)
                    .is_some_and(|s| s.polyfill_mask == u128::MAX);
                if overflow || (!polyfill_independent && rec_mask != mask) {
                    self.abort_single_recorder(r);
                } else {
                    self.leaf_recorders[r as usize].last_outer_var = None;
                }
            }
            r = outer;
        }
        self.active_leaf = self.live_leaf(leaf_owner);
    }

    #[inline]
    fn pack_staged_waiter(replay_id: u32, branch_idx: u16, next_req_offset: u16) -> u64 {
        WAITER_STAGED_BIT
            | (((replay_id as u64) & 0x7FFF_FFFF) << 32)
            | ((branch_idx as u64) << 16)
            | (next_req_offset as u64)
    }

    #[inline]
    fn unpack_staged_waiter(packed: u64) -> (u32, u16, u16) {
        let replay_id = ((packed >> 32) & 0x7FFF_FFFF) as u32;
        let branch_idx = ((packed >> 16) & 0xFFFF) as u16;
        let next_req_offset = (packed & 0xFFFF) as u16;
        (replay_id, branch_idx, next_req_offset)
    }

    /// Returns the index of the outermost active `LeafRecorder` if it is live and has an active
    /// `StagedRecorder`.
    #[inline]
    fn active_top_staged(&self) -> Option<u32> {
        if self.active_leaf == NO_LEAF {
            return None;
        }
        let top = self.leaf_recorders[self.active_leaf as usize].top_leaf;
        let rec = &self.leaf_recorders[top as usize];
        (!rec.aborted && rec.staged.is_some()).then_some(top)
    }

    /// Same as [`Self::active_top_staged`], additionally requiring that `scope_depth` is local to
    /// that outermost recorded function (`scope_depth >= rec_top.fparam_depth`).
    #[inline]
    fn active_top_staged_if_local(&self, scope_depth: i32) -> Option<u32> {
        let top = self.active_top_staged()?;
        (scope_depth >= self.leaf_recorders[top as usize].fparam_depth).then_some(top)
    }

    #[inline]
    fn staged_union_prop(&mut self, top: u32, gate: u32, prop_id: u32) -> u32 {
        let rec = &mut self.leaf_recorders[top as usize];
        let Some(staged) = rec.staged.as_mut() else {
            return 0;
        };
        if let Some(next_gate) = staged.union_prop(gate, prop_id) {
            next_gate
        } else {
            rec.staged = None;
            0
        }
    }

    #[inline]
    fn staged_union_gates(&mut self, top: u32, g1: u32, g2: u32) -> u32 {
        if g1 == 0 {
            return g2;
        }
        if g2 == 0 || g1 == g2 {
            return g1;
        }
        let rec = &mut self.leaf_recorders[top as usize];
        let Some(staged) = rec.staged.as_mut() else {
            return 0;
        };
        if let Some(next_gate) = staged.union_gates(g1, g2) {
            next_gate
        } else {
            rec.staged = None;
            0
        }
    }

    #[inline]
    fn staged_union_prop_slice(&mut self, top: u32, gate: u32, props: &[u32]) -> u32 {
        let rec = &mut self.leaf_recorders[top as usize];
        let Some(staged) = rec.staged.as_mut() else {
            return 0;
        };
        if let Some(next_gate) = staged.union_prop_slice(gate, props) {
            next_gate
        } else {
            rec.staged = None;
            0
        }
    }

    #[inline]
    fn stamp_removable_top_gate(&mut self, removable: RemovableId, gate: u32) {
        match &mut self.removables[removable.0].continuations {
            Pending::Empty => {}
            Pending::One(c) => c.top_gate = gate,
            Pending::Many(cs) => {
                for c in cs {
                    c.top_gate = gate;
                }
            }
        }
    }

    #[inline]
    fn active_recorders_mask(&self, min_depth_exclusive: i32) -> u64 {
        let mut mask = 0u64;
        let mut r = self.active_leaf;
        while r != NO_LEAF {
            let rec = &self.leaf_recorders[r as usize];
            if !rec.aborted && rec.fparam_depth > min_depth_exclusive {
                mask |= if rec.fparam_depth < 63 {
                    1u64 << rec.fparam_depth
                } else {
                    1u64 << 63
                };
            }
            r = rec.outer;
        }
        mask
    }

    #[inline]
    fn stamp_removable_cont_cond(&mut self, removable: RemovableId, cond_mask: u64) {
        if cond_mask == 0 {
            return;
        }
        match &mut self.removables[removable.0].continuations {
            Pending::Empty => {}
            Pending::One(c) => {
                c.cond_mask |= cond_mask;
            }
            Pending::Many(cs) => {
                for c in cs {
                    c.cond_mask |= cond_mask;
                }
            }
        }
    }

    #[inline]
    fn watch_prop_waiter(&mut self, prop_id: u32, waiter: u64) {
        let word = (prop_id as usize) / 64;
        if word >= self.deferred_prop_bits.len() {
            self.deferred_prop_bits.resize(word + 1, 0);
        }
        self.deferred_prop_bits[word] |= 1u64 << (prop_id & 63);
        self.prop_waiters.entry(prop_id).or_default().push(waiter);
    }

    #[inline]
    fn watch_deferred_prop(&mut self, prop_id: u32, def_id: u32) {
        self.watch_prop_waiter(prop_id, def_id as u64);
    }

    #[inline]
    fn watch_staged_prop(
        &mut self,
        prop_id: u32,
        replay_id: u32,
        branch_idx: u16,
        next_req_offset: u16,
    ) {
        self.watch_prop_waiter(
            prop_id,
            Self::pack_staged_waiter(replay_id, branch_idx, next_req_offset),
        );
    }

    #[inline]
    fn wake_deferred_for_prop(&mut self, prop_id: u32) {
        let idx = prop_id as usize;
        let word = idx / 64;
        let bit = 1u64 << (idx & 63);
        if self
            .deferred_prop_bits
            .get(word)
            .is_some_and(|&w| (w & bit) != 0)
        {
            self.deferred_prop_bits[word] &= !bit;
            if let Some(waiting) = self.prop_waiters.remove(&prop_id) {
                for &waiter in waiting.as_slice() {
                    if (waiter & WAITER_STAGED_BIT) != 0 {
                        self.ready_staged.push_back(waiter);
                    } else {
                        self.ready_deferred.push_back(waiter as u32);
                    }
                }
            }
        }
    }

    fn check_deferred_ready(
        &mut self,
        compiler: &mut AbstractCompiler,
        def_id: usize,
    ) -> DeferredStatus {
        let (parent_scope, has_req_outer, req_poly_blocked) = {
            let d = &mut self.deferred_fns[def_id];
            let summary = &d.summary;
            let can_stage = (d.leaf_owner == NO_LEAF || summary.has_fallback_fns)
                && summary.staged.is_some()
                && *STAGED_MODE != StagedMode::Off
                && !*VERIFY_GUARD_CACHE
                && *parallel_leaf::PARALLEL_PREFILL_MODE
                    != parallel_leaf::ParallelPrefillMode::Verify;
            if !can_stage {
                let props = &summary.required_pinned_props;
                let mut idx = d.next_req_idx as usize;
                while idx < props.len() {
                    let prop_id = props[idx];
                    if !self.pinned_prop_ids[prop_id as usize] {
                        d.next_req_idx = idx as u32;
                        return DeferredStatus::WaitProp(prop_id);
                    }
                    idx += 1;
                }
                d.next_req_idx = idx as u32;
            }
            let req_poly_blocked = ((self.removable_polyfill_mask
                & summary.required_used_polyfills)
                & !summary.polyfill_replay_bits)
                != 0;
            (
                d.parent_scope,
                summary.has_req_non_removable_outer
                    || (summary.has_req_no_fn_class_outer && self.remove_unused_this_properties),
                req_poly_blocked,
            )
        };
        if req_poly_blocked {
            return DeferredStatus::WaitOther;
        }
        if has_req_outer {
            let summary = Arc::clone(&self.deferred_fns[def_id].summary);
            let resolved = self.deferred_fns[def_id].resolved.clone();
            match self.req_non_removable_outer_satisfied(
                compiler,
                &summary,
                resolved.as_deref(),
                parent_scope,
            ) {
                OuterReqStatus::Satisfied | OuterReqStatus::FailedFnClass => {}
                OuterReqStatus::WaitNonRemovable => return DeferredStatus::WaitOther,
            }
        }
        DeferredStatus::Ready
    }

    /// Rust-only (performance divergence): begins property-gated staged replay for a top-level
    /// function whose `StagedSummary` is cached and whose polyfill/outer preconditions already
    /// hold, firing root (`branch 0`) immediately and registering O(1) property watches for
    /// conditional branches.
    fn start_staged_replay(
        &mut self,
        compiler: &mut AbstractCompiler,
        function: NodeId,
        parent_scope: ScopeId,
        summary: Arc<LeafFunctionSummary>,
        cached_resolved: Option<Arc<ResolvedOuter>>,
    ) {
        let mut resolved_outer: Option<Arc<ResolvedOuter>> = None;
        let mut fallback_outer: Box<[VarId]> = Box::new([]);
        if !summary.outer_vars.is_empty() {
            let scope_slot = self.replay_scope_slot(compiler, parent_scope);
            let chain_id = self.replay_scope_tables[scope_slot].chain_id;
            if let Some(res) = cached_resolved
                .filter(|res| self.resolved_outer_valid(compiler, res, parent_scope, chain_id))
            {
                resolved_outer = Some(res);
            } else {
                let mut can_cache = chain_id.is_some();
                let mut has_global_var = false;
                let mut new_resolved = Vec::with_capacity(summary.outer_vars.len());
                let mut fallback_vars = Vec::with_capacity(summary.outer_vars.len());
                for &(name_node, outer_flags) in &summary.outer_vars {
                    let (var, depth) = if let Some(&(var, _, depth)) = self.replay_scope_tables
                        [scope_slot]
                        .vars
                        .get(name_node.get_string_ref(&compiler.ast))
                    {
                        (var, depth)
                    } else {
                        let var = self.get_var_for_name_node(compiler, name_node, parent_scope);
                        let depth = var.get_scope(compiler).get_depth(compiler);
                        (var, depth)
                    };
                    fallback_vars.push(var);
                    if can_cache {
                        if var.is_implicit(compiler) {
                            can_cache = false;
                        } else {
                            if Some(var.get_scope(compiler)) == self.global_scope {
                                has_global_var = true;
                            }
                            new_resolved.push((var, name_node, outer_flags, depth));
                        }
                    }
                }
                if can_cache && let Some(cid) = chain_id {
                    let arc = Arc::new(ResolvedOuter {
                        parent_scope,
                        chain_id: cid,
                        global_scope_gen: self.global_scope_gen,
                        has_global_var,
                        vars: new_resolved.into_boxed_slice(),
                    });
                    if let Some(slot) = compiler
                        .remove_unused_code_cache
                        .summaries
                        .get_mut(&function)
                    {
                        slot.resolved = Some(Arc::clone(&arc));
                    }
                    resolved_outer = Some(arc);
                } else {
                    fallback_outer = fallback_vars.into_boxed_slice();
                }
            }
        }
        if summary.has_req_no_fn_class_outer && self.remove_unused_this_properties {
            if let Some(res) = resolved_outer.as_deref() {
                for &(var, _, outer_flags, _) in &res.vars {
                    if (outer_flags & OUTER_REQUIRES_NO_FN_CLASS) != 0
                        && let Some(vi) = self.var_info_map.get(var)
                    {
                        self.note_replayed_no_fn_class_outer(vi);
                    }
                }
            } else {
                for (&(_, outer_flags), &var) in
                    summary.outer_vars.iter().zip(fallback_outer.iter())
                {
                    if (outer_flags & OUTER_REQUIRES_NO_FN_CLASS) != 0
                        && let Some(vi) = self.var_info_map.get(var)
                    {
                        self.note_replayed_no_fn_class_outer(vi);
                    }
                }
            }
        }
        let num_branches = summary.staged.as_deref().unwrap().branches.len();
        let replay_id = self.staged_replays.len() as u32;
        self.staged_replays.push(ActiveStagedReplay {
            function,
            parent_scope,
            summary: Arc::clone(&summary),
            resolved_outer,
            fallback_outer,
            remaining_branches: num_branches as u32,
            polyfills_at_start: self.polyfill_infos.len(),
            marked_any_polyfill: false,
            active: true,
            seen_function_values: self.order.seen_function_values(),
            fbody_scope: None,
        });
        self.order.moved = true;
        self.staged_active_count += 1;

        // Fire unconditional root gate (branch 0) immediately.
        if !self.try_fire_staged_branch(compiler, replay_id, 0) {
            self.staged_other
                .push(Self::pack_staged_waiter(replay_id, 0, 0));
        }

        // Register watches or enqueue already-ready conditional branches (`1..num_branches`).
        let staged = summary.staged.as_deref().unwrap();
        for branch_idx in 1..num_branches {
            let req = staged.branch_req_props(branch_idx);
            let mut blocked = None;
            for (k, &prop_id) in req.iter().enumerate() {
                if !self.pinned_prop_ids[prop_id as usize] {
                    blocked = Some((prop_id, (k + 1) as u16));
                    break;
                }
            }
            if let Some((prop_id, next_offset)) = blocked {
                self.watch_staged_prop(prop_id, replay_id, branch_idx as u16, next_offset);
            } else {
                self.ready_staged.push_back(Self::pack_staged_waiter(
                    replay_id,
                    branch_idx as u16,
                    req.len() as u16,
                ));
            }
        }
    }

    /// Fires `branch_idx` of `replay_id` if its polyfill preconditions hold; returns `false` if
    /// it still waits on a removable polyfill (caller puts it into `staged_other`).
    fn try_fire_staged_branch(
        &mut self,
        compiler: &mut AbstractCompiler,
        replay_id: u32,
        branch_idx: usize,
    ) -> bool {
        let r_idx = replay_id as usize;
        if !self.staged_replays[r_idx].active {
            return true;
        }
        let summary = Arc::clone(&self.staged_replays[r_idx].summary);
        let staged = summary.staged.as_deref().unwrap();

        let poly_refs = staged.branch_polyfill_refs(branch_idx);
        if self.removable_polyfill_mask != 0 && !poly_refs.is_empty() {
            let saved_leaf = std::mem::replace(&mut self.active_leaf, NO_LEAF);
            for &(ref_node, bit) in poly_refs {
                if (self.removable_polyfill_mask & bit) != 0 {
                    let key_owned = ref_node.get_string(&compiler.ast);
                    for info in self.polyfills.get(&key_owned) {
                        if self.polyfill_infos[info.0].is_removable {
                            self.polyfill_info_consider_possible_reference(
                                compiler, info, ref_node,
                            );
                            if !self.polyfill_infos[info.0].is_removable {
                                self.staged_replays[r_idx].marked_any_polyfill = true;
                            }
                        }
                    }
                }
            }
            self.active_leaf = saved_leaf;
        }
        let req_poly = staged.branch_req_polyfills(branch_idx);
        if (self.removable_polyfill_mask & req_poly) != 0 {
            return false;
        }

        let outer_indices = staged.branch_outer_vars(branch_idx);
        let apply_name_non_local = branch_idx == 0 && summary.name_non_local;
        if !outer_indices.is_empty() || apply_name_non_local {
            let saved_leaf = std::mem::replace(&mut self.active_leaf, NO_LEAF);
            if let Some(res) = self.staged_replays[r_idx].resolved_outer.clone() {
                for &encoded in outer_indices {
                    let idx = (encoded & STAGED_OUTER_IDX_MASK) as usize;
                    let mark = (encoded & STAGED_OUTER_MARK_BIT) != 0;
                    let var = res.vars[idx].0;
                    let var_info = if self.reuse_var_classification
                        && let Some(vi) = self.var_info_map.get(var)
                    {
                        vi
                    } else {
                        self.traverse_var(compiler, var)
                    };
                    if mark && self.var_info_is_removable(var_info) {
                        self.var_info_set_is_explicitly_not_removable(compiler, var_info, |_| {
                            String::new()
                        });
                    }
                }
                if apply_name_non_local {
                    let var = res.vars[0].0;
                    let var_info = if self.reuse_var_classification
                        && let Some(vi) = self.var_info_map.get(var)
                    {
                        vi
                    } else {
                        self.traverse_var(compiler, var)
                    };
                    self.var_info_set_has_non_local_or_non_literal_value(var_info);
                }
            } else {
                for &encoded in outer_indices {
                    let idx = (encoded & STAGED_OUTER_IDX_MASK) as usize;
                    let mark = (encoded & STAGED_OUTER_MARK_BIT) != 0;
                    let var = self.staged_replays[r_idx].fallback_outer[idx];
                    let var_info = if self.reuse_var_classification
                        && let Some(vi) = self.var_info_map.get(var)
                    {
                        vi
                    } else {
                        self.traverse_var(compiler, var)
                    };
                    if mark && self.var_info_is_removable(var_info) {
                        self.var_info_set_is_explicitly_not_removable(compiler, var_info, |_| {
                            String::new()
                        });
                    }
                }
                if apply_name_non_local {
                    let var = self.staged_replays[r_idx].fallback_outer[0];
                    let var_info = if self.reuse_var_classification
                        && let Some(vi) = self.var_info_map.get(var)
                    {
                        vi
                    } else {
                        self.traverse_var(compiler, var)
                    };
                    self.var_info_set_has_non_local_or_non_literal_value(var_info);
                }
            }
            self.active_leaf = saved_leaf;
        }

        if self.tracks_removable_properties() {
            for &prop_id in staged.branch_pinned_props(branch_idx) {
                if !self.pinned_prop_ids[prop_id as usize] {
                    self.mark_property_name_as_pinned_by_id(compiler, prop_id);
                }
            }
        }

        if let Some(fb) = staged.fallbacks.as_deref()
            && fb.branch_fns.iter().any(|&(b, _)| b as usize == branch_idx)
        {
            let fbody_scope = if let Some(sc) = self.staged_replays[r_idx].fbody_scope {
                sc
            } else {
                let function = self.staged_replays[r_idx].function;
                let parent_scope = self.staged_replays[r_idx].parent_scope;
                let fparam_scope =
                    self.scope_creator
                        .create_scope(compiler, function, Some(parent_scope));
                let body = NodeUtil::get_function_body(compiler, function);
                let fbody_scope =
                    self.scope_creator
                        .create_scope(compiler, body, Some(fparam_scope));
                self.staged_replays[r_idx].fbody_scope = Some(fbody_scope);
                fbody_scope
            };
            let prev_leaf = std::mem::replace(&mut self.active_leaf, NO_LEAF);
            for &(b, decl_name, set_fn_class) in &fb.local_decls {
                if b as usize == branch_idx {
                    let var = self.get_var_for_name_node(compiler, decl_name, fbody_scope);
                    let vi = self.traverse_var(compiler, var);
                    self.var_info_set_is_explicitly_not_removable(compiler, vi, |_| String::new());
                    if set_fn_class && let VarInfo::Real(real) = &mut self.var_infos[vi.0] {
                        real.has_function_or_class_literal_value = true;
                    }
                }
            }
            self.active_leaf = prev_leaf;
            for &(b, fb_fn) in &fb.branch_fns {
                if b as usize == branch_idx && self.visited_fallback_fns.insert(fb_fn) {
                    let prev_leaf = std::mem::replace(&mut self.active_leaf, NO_LEAF);
                    let prev_gate = std::mem::replace(&mut self.active_top_gate, 0);
                    let prev_allow = self.allow_visited_fallback.replace(fb_fn);
                    let prev_no_defer = std::mem::replace(&mut self.force_no_defer, true);
                    self.traverse_function(compiler, fb_fn, fbody_scope);
                    self.force_no_defer = prev_no_defer;
                    self.allow_visited_fallback = prev_allow;
                    self.active_leaf = prev_leaf;
                    self.active_top_gate = prev_gate;
                }
            }
        }

        self.staged_replays[r_idx].remaining_branches -= 1;
        true
    }

    fn process_ready_staged_branch(&mut self, compiler: &mut AbstractCompiler, packed: u64) {
        let (replay_id, branch_idx, next_req_offset) = Self::unpack_staged_waiter(packed);
        let r_idx = replay_id as usize;
        if !self.staged_replays[r_idx].active {
            return;
        }
        let next_watch = {
            let staged = self.staged_replays[r_idx]
                .summary
                .staged
                .as_deref()
                .unwrap();
            let req = staged.branch_req_props(branch_idx as usize);
            let mut found = None;
            for (k, &prop_id) in req.iter().enumerate().skip(next_req_offset as usize) {
                if !self.pinned_prop_ids[prop_id as usize] {
                    found = Some((prop_id, (k + 1) as u16));
                    break;
                }
            }
            found
        };
        if let Some((prop_id, next_off)) = next_watch {
            self.watch_staged_prop(prop_id, replay_id, branch_idx, next_off);
        } else if !self.try_fire_staged_branch(compiler, replay_id, branch_idx as usize) {
            self.staged_other
                .push(Self::pack_staged_waiter(replay_id, branch_idx, 0));
        }
    }

    fn finalize_completed_staged_replays(&mut self, compiler: &AbstractCompiler) {
        if self.staged_active_count == 0 {
            return;
        }
        let verify = *STAGED_MODE == StagedMode::Verify;
        for r in &mut self.staged_replays {
            if !r.active || r.remaining_branches != 0 {
                continue;
            }
            let all_req_pinned = r
                .summary
                .required_pinned_props
                .iter()
                .all(|&prop_id| self.pinned_prop_ids[prop_id as usize]);
            if !all_req_pinned {
                continue;
            }
            if verify {
                for &prop_id in &r.summary.pinned_props {
                    assert!(
                        self.pinned_prop_ids[prop_id as usize],
                        "CLOSURE_RS_RUC_STAGED=verify: completed staged replay missed pinned prop {} for {}",
                        prop_id,
                        r.function.to_string(compiler)
                    );
                }
                assert_eq!(
                    self.removable_polyfill_mask & r.summary.required_used_polyfills,
                    0,
                    "CLOSURE_RS_RUC_STAGED=verify: completed staged replay left required polyfill removable for {}",
                    r.function.to_string(compiler)
                );
                if let Some(res) = r.resolved_outer.as_deref() {
                    for &(var, _, flags, _) in &res.vars {
                        if (flags & OUTER_MARK_NOT_REMOVABLE) != 0 {
                            let vi = self.var_info_map.get(var).expect(
                                "CLOSURE_RS_RUC_STAGED=verify: outer var missing from var_info_map",
                            );
                            assert!(
                                !matches!(&self.var_infos[vi.0], VarInfo::Real(real) if real.is_entirely_removable),
                                "CLOSURE_RS_RUC_STAGED=verify: outer var remained removable for {}",
                                r.function.to_string(compiler)
                            );
                        }
                    }
                }
            }
            r.active = false;
            self.staged_active_count -= 1;
            if self.clean_skip_context && !r.marked_any_polyfill && !r.summary.has_fallback_fns {
                self.covered.push((r.function, r.polyfills_at_start));
            }
        }
    }

    fn emit_dead_prop_site(
        &mut self,
        compiler: &AbstractCompiler,
        prop_id: u32,
        kind: DeadPropKind,
        node: NodeId,
    ) {
        let ast: &Ast = compiler;
        let removable = match kind {
            DeadPropKind::Assign => {
                let lhs = node.get_first_child(ast).unwrap();
                let mut builder = RemovableBuilder::new();
                builder.property_name_node = Some(lhs);
                let obj = lhs.get_first_child(ast).unwrap();
                if obj.is_this(ast) {
                    builder.is_this_dot_property_reference = true;
                } else if is_dot_prototype(ast, obj) {
                    builder.is_prototype_dot_property_reference = true;
                }
                self.new_removable(Removable::new(
                    Some(lhs),
                    builder,
                    RemovableKind::Assign {
                        kind: Kind::NAMED_PROPERTY,
                        assign_node: node,
                        var_info: None,
                    },
                ))
            }
            DeadPropKind::AnonProtoAssign => {
                let lhs = node.get_first_child(ast).unwrap();
                let mut builder = RemovableBuilder::new();
                builder.property_name_node = Some(lhs);
                builder.is_prototype_dot_property_reference = true;
                self.new_removable(Removable::new(
                    None,
                    builder,
                    RemovableKind::AnonymousPrototypeNamedPropertyAssign { assign_node: node },
                ))
            }
            DeadPropKind::ClassOrProtoProp => {
                let mut builder = RemovableBuilder::new();
                builder.property_name_node = Some(node);
                self.new_removable(Removable::new(
                    None,
                    builder,
                    RemovableKind::ClassOrPrototypeNamedProperty {
                        property_node: node,
                    },
                ))
            }
            DeadPropKind::ObjDefProp => {
                let mut builder = RemovableBuilder::new();
                builder.property_name_node = Some(node);
                self.new_removable(Removable::new(
                    None,
                    builder,
                    RemovableKind::ObjectDefinePropertiesDefinition {
                        property_node: node,
                    },
                ))
            }
            DeadPropKind::IncOrDec => {
                let arg = node.get_only_child(ast);
                let mut builder = RemovableBuilder::new();
                builder.property_name_node = Some(arg);
                builder.is_this_dot_property_reference = true;
                self.new_removable(Removable::new(
                    None,
                    builder,
                    RemovableKind::IncOrDecOp {
                        inc_or_dec_node: node,
                        to_preserve: None,
                    },
                ))
            }
        };
        let idx = prop_id as usize;
        if self.removables_by_prop_id[idx].is_empty() {
            self.unpinned_prop_order.push(prop_id);
        }
        self.removables_by_prop_id[idx].push(removable);
    }

    fn can_finalize_deferred_dead_props(
        &mut self,
        compiler: &mut AbstractCompiler,
        def_idx: usize,
    ) -> bool {
        if !self.use_dense_props {
            return false;
        }
        let d = &self.deferred_fns[def_idx];
        if d.leaf_owner != NO_LEAF {
            return false;
        }
        let s = &d.summary;
        let Some(ldp) = s.leaf_dead_props.as_deref() else {
            return false;
        };
        if s.name_non_local
            || !s.polyfill_ref_nodes.is_empty()
            || (self.removable_polyfill_mask & s.required_used_polyfills) != 0
            || !s
                .pinned_props
                .iter()
                .all(|&p| self.pinned_prop_ids[p as usize])
        {
            return false;
        }
        if s.required_pinned_props
            .iter()
            .any(|&p| !self.pinned_prop_ids[p as usize] && ldp.unsafe_props.contains(&p))
        {
            return false;
        }
        if !s.outer_vars.is_empty() {
            let s_arc = Arc::clone(s);
            let res = d.resolved.clone();
            let ps = d.parent_scope;
            let scope_slot = self.replay_scope_slot(compiler, ps);
            let chain_id = self.replay_scope_tables[scope_slot].chain_id;
            if let Some(res) = res.as_deref()
                && self.resolved_outer_valid(compiler, res, ps, chain_id)
            {
                for &(var, _, flags, _) in &res.vars {
                    if (flags & OUTER_REQUIRES_NO_FN_CLASS) != 0
                        && self.remove_unused_this_properties
                        && let Some(vi) = self.var_info_map.get(var)
                        && self.var_info_has_function_or_class_literal_value(vi)
                    {
                        return false;
                    }
                    if (flags & (OUTER_MARK_NOT_REMOVABLE | OUTER_REQUIRES_NON_REMOVABLE)) != 0
                        && !self.var_is_definitely_non_removable(compiler, var)
                    {
                        return false;
                    }
                }
            } else {
                for &(nn, flags) in &s_arc.outer_vars {
                    let var = if let Some(&(v, _, _)) = self.replay_scope_tables[scope_slot]
                        .vars
                        .get(nn.get_string_ref(&compiler.ast))
                    {
                        v
                    } else if let Some(v) = ps.get_var_of_node(compiler, nn) {
                        v
                    } else {
                        return false;
                    };
                    if (flags & OUTER_REQUIRES_NO_FN_CLASS) != 0
                        && self.remove_unused_this_properties
                        && let Some(vi) = self.var_info_map.get(var)
                        && self.var_info_has_function_or_class_literal_value(vi)
                    {
                        return false;
                    }
                    if (flags & (OUTER_MARK_NOT_REMOVABLE | OUTER_REQUIRES_NON_REMOVABLE)) != 0
                        && !self.var_is_definitely_non_removable(compiler, var)
                    {
                        return false;
                    }
                }
            }
        }
        true
    }

    fn can_finalize_staged_dead_props(&self, compiler: &AbstractCompiler, r_idx: usize) -> bool {
        if !self.use_dense_props {
            return false;
        }
        let r = &self.staged_replays[r_idx];
        let s = &r.summary;
        let Some(staged) = s.staged.as_deref() else {
            return false;
        };
        let Some(dp) = staged.dead_props.as_deref() else {
            return false;
        };
        if (self.removable_polyfill_mask & (s.required_used_polyfills | dp.require_polyfills)) != 0
        {
            return false;
        }
        for &prop_id in &s.required_pinned_props {
            if !self.pinned_prop_ids[prop_id as usize] && dp.unsafe_props.contains(&prop_id) {
                return false;
            }
        }
        if !dp
            .require_pinned
            .iter()
            .all(|&p| self.pinned_prop_ids[p as usize])
        {
            return false;
        }
        if !dp.require_outers.is_empty() {
            if let Some(res) = r.resolved_outer.as_deref() {
                for &idx in &dp.require_outers {
                    let var = res.vars[idx as usize].0;
                    if !self.var_is_definitely_non_removable(compiler, var) {
                        return false;
                    }
                }
            } else {
                for &idx in &dp.require_outers {
                    let var = r.fallback_outer[idx as usize];
                    if !self.var_is_definitely_non_removable(compiler, var) {
                        return false;
                    }
                }
            }
        }
        true
    }

    /// Traverses a function that had to wait since `seen_function_values` (`EventOrder`).
    fn traverse_waited_function(
        &mut self,
        compiler: &mut AbstractCompiler,
        function: NodeId,
        parent_scope: ScopeId,
        seen_function_values: u32,
    ) {
        let root = self.order.root.replace(function);
        let waited = std::mem::replace(
            &mut self.order.waited,
            seen_function_values..self.order.function_values,
        );
        self.traverse_function(compiler, function, parent_scope);
        self.order.root = root;
        self.order.waited = waited;
    }

    fn flush_deferred_before_polyfill(&mut self, compiler: &mut AbstractCompiler) {
        if self.staged_active_count > 0 {
            self.finalize_completed_staged_replays(compiler);
            let n_staged = self.staged_replays.len();
            for r_idx in 0..n_staged {
                if !self.staged_replays[r_idx].active {
                    continue;
                }
                let function = self.staged_replays[r_idx].function;
                let parent_scope = self.staged_replays[r_idx].parent_scope;
                let seen = self.staged_replays[r_idx].seen_function_values;
                self.staged_replays[r_idx].active = false;
                self.staged_active_count -= 1;
                self.active_leaf = NO_LEAF;
                self.active_top_gate = 0;
                self.force_no_defer = true;
                self.traverse_waited_function(compiler, function, parent_scope, seen);
                self.force_no_defer = false;
                self.clear_last_outer_vars();
                self.active_leaf = NO_LEAF;
            }
        }
        if self.deferred_active_count == 0 {
            return;
        }
        let n_def = self.deferred_fns.len();
        for def_id in 0..n_def {
            let seen = self.deferred_fns[def_id].seen_function_values;
            let (
                active,
                function,
                parent_scope,
                leaf_owner,
                top_gate,
                cond_mask,
                polyfill_independent,
            ) = {
                let d = &self.deferred_fns[def_id];
                let s = &d.summary;
                (
                    d.active,
                    d.function,
                    d.parent_scope,
                    d.leaf_owner,
                    d.top_gate,
                    d.cond_mask,
                    s.polyfill_mask == u128::MAX
                        && s.required_used_polyfills == 0
                        && s.polyfill_replay_bits == 0,
                )
            };
            if !active {
                continue;
            }
            if !polyfill_independent {
                self.deferred_fns[def_id].active = false;
                self.deferred_active_count -= 1;
                self.activate_deferred_leaf_owner(leaf_owner);
                self.active_top_gate = if self.active_leaf != NO_LEAF {
                    top_gate
                } else {
                    0
                };
                self.active_cond_mask = if self.active_leaf != NO_LEAF {
                    cond_mask
                } else {
                    0
                };
                self.force_no_defer = true;
                self.traverse_waited_function(compiler, function, parent_scope, seen);
                self.force_no_defer = false;
                self.clear_last_outer_vars();
                self.active_leaf = NO_LEAF;
                self.active_top_gate = 0;
                self.active_cond_mask = 0;
            }
        }
        self.active_leaf = NO_LEAF;
        self.active_top_gate = 0;
    }

    /// Applies the continuations of the worklist until it is empty.
    fn drain_worklist(&mut self, compiler: &mut AbstractCompiler) {
        let mut force_def_cursor = 0usize;
        loop {
            self.drain_worklist_only(compiler);

            // 1. Drain staged branches and deferred functions woken in O(1) by newly pinned props.
            if !self.ready_staged.is_empty() || !self.ready_deferred.is_empty() {
                while let Some(packed) = self.ready_staged.pop_front() {
                    self.process_ready_staged_branch(compiler, packed);
                }
                while let Some(def_id) = self.ready_deferred.pop_front() {
                    let def_idx = def_id as usize;
                    if !self.deferred_fns[def_idx].active {
                        continue;
                    }
                    match self.check_deferred_ready(compiler, def_idx) {
                        DeferredStatus::Ready => {
                            let (function, parent_scope, leaf_owner, top_gate, cond_mask, seen) = {
                                let d = &mut self.deferred_fns[def_idx];
                                d.active = false;
                                (
                                    d.function,
                                    d.parent_scope,
                                    d.leaf_owner,
                                    d.top_gate,
                                    d.cond_mask,
                                    d.seen_function_values,
                                )
                            };
                            self.deferred_active_count -= 1;
                            self.activate_deferred_leaf_owner(leaf_owner);
                            self.active_top_gate = if self.active_leaf != NO_LEAF {
                                top_gate
                            } else {
                                0
                            };
                            self.active_cond_mask = if self.active_leaf != NO_LEAF {
                                cond_mask
                            } else {
                                0
                            };
                            self.traverse_waited_function(compiler, function, parent_scope, seen);
                            self.clear_last_outer_vars();
                            self.active_leaf = NO_LEAF;
                            self.active_top_gate = 0;
                            self.active_cond_mask = 0;
                        }
                        DeferredStatus::WaitProp(prop_id) => {
                            self.watch_deferred_prop(prop_id, def_id);
                        }
                        DeferredStatus::WaitOther => {
                            self.deferred_other.push(def_id);
                        }
                    }
                }
                if !self.worklist.is_empty()
                    || !self.ready_staged.is_empty()
                    || !self.ready_deferred.is_empty()
                {
                    continue;
                }
            }

            if self.deferred_active_count == 0 && self.staged_active_count == 0 {
                break;
            }

            // 2. Re-check staged branches and deferred functions waiting on polyfills or outer vars.
            if !self.staged_other.is_empty() || !self.deferred_other.is_empty() {
                let mut made_progress = false;
                if !self.staged_other.is_empty() {
                    let other = std::mem::take(&mut self.staged_other);
                    for packed in other {
                        let (replay_id, branch_idx, _) = Self::unpack_staged_waiter(packed);
                        if !self.staged_replays[replay_id as usize].active {
                            continue;
                        }
                        if self.try_fire_staged_branch(compiler, replay_id, branch_idx as usize) {
                            made_progress = true;
                        } else {
                            self.staged_other.push(packed);
                        }
                    }
                }
                if !self.deferred_other.is_empty() {
                    let other = std::mem::take(&mut self.deferred_other);
                    for def_id in other {
                        let def_idx = def_id as usize;
                        if !self.deferred_fns[def_idx].active {
                            continue;
                        }
                        match self.check_deferred_ready(compiler, def_idx) {
                            DeferredStatus::Ready => {
                                made_progress = true;
                                let (function, parent_scope, leaf_owner, top_gate, cond_mask, seen) = {
                                    let d = &mut self.deferred_fns[def_idx];
                                    d.active = false;
                                    (
                                        d.function,
                                        d.parent_scope,
                                        d.leaf_owner,
                                        d.top_gate,
                                        d.cond_mask,
                                        d.seen_function_values,
                                    )
                                };
                                self.deferred_active_count -= 1;
                                self.activate_deferred_leaf_owner(leaf_owner);
                                self.active_top_gate = if self.active_leaf != NO_LEAF {
                                    top_gate
                                } else {
                                    0
                                };
                                self.active_cond_mask = if self.active_leaf != NO_LEAF {
                                    cond_mask
                                } else {
                                    0
                                };
                                self.traverse_waited_function(
                                    compiler,
                                    function,
                                    parent_scope,
                                    seen,
                                );
                                self.clear_last_outer_vars();
                                self.active_leaf = NO_LEAF;
                                self.active_top_gate = 0;
                                self.active_cond_mask = 0;
                            }
                            DeferredStatus::WaitProp(prop_id) => {
                                self.watch_deferred_prop(prop_id, def_id);
                            }
                            DeferredStatus::WaitOther => {
                                self.deferred_other.push(def_id);
                            }
                        }
                    }
                }
                if made_progress
                    || !self.worklist.is_empty()
                    || !self.ready_staged.is_empty()
                    || !self.ready_deferred.is_empty()
                {
                    continue;
                }
            }

            // 3. Finalize staged replays whose branches all fired and all required_pinned_props
            //    are now pinned (zero AST traversal needed).
            self.finalize_completed_staged_replays(compiler);

            if self.deferred_active_count == 0 && self.staged_active_count == 0 {
                break;
            }

            // 4. Dead-property / residual-cycle fallback: force remaining non-staged deferred
            //    functions first (usually tiny prefilled functions) using an O(N) cursor, and
            //    only if none remain force the smallest active staged replay, yielding back as
            //    soon as new work is produced so forcing one small function can cascade-wake
            //    giant module IIFEs via staged branches.
            let mut forced_any = false;
            if self.deferred_active_count > 0 {
                let n_def = self.deferred_fns.len();
                while force_def_cursor < n_def {
                    let def_id = force_def_cursor;
                    force_def_cursor += 1;
                    if !self.deferred_fns[def_id].active {
                        continue;
                    }
                    if self.can_finalize_deferred_dead_props(compiler, def_id) {
                        continue;
                    }
                    let (
                        function,
                        parent_scope,
                        leaf_owner,
                        top_gate,
                        cond_mask,
                        seen,
                        summary,
                        resolved,
                    ) = {
                        let d = &mut self.deferred_fns[def_id];
                        d.active = false;
                        (
                            d.function,
                            d.parent_scope,
                            d.leaf_owner,
                            d.top_gate,
                            d.cond_mask,
                            d.seen_function_values,
                            Arc::clone(&d.summary),
                            d.resolved.clone(),
                        )
                    };
                    self.deferred_active_count -= 1;
                    // If a nested big wrapper was deferred under an enclosing `LeafRecorder` and
                    // deadlocked (so forcing it serially would traverse the whole wrapper anyway),
                    // abort the enclosing recorder and switch to its cached `StagedSummary` when
                    // preconditions hold.
                    let can_switch_staged = leaf_owner != NO_LEAF
                        && summary.staged.is_some()
                        && *STAGED_MODE != StagedMode::Off
                        && !*VERIFY_GUARD_CACHE
                        && *parallel_leaf::PARALLEL_PREFILL_MODE
                            != parallel_leaf::ParallelPrefillMode::Verify
                        && ((self.removable_polyfill_mask & summary.required_used_polyfills)
                            & !summary.polyfill_replay_bits)
                            == 0
                        && ((!summary.has_req_non_removable_outer
                            && !summary.has_req_no_fn_class_outer)
                            || self.req_non_removable_outer_satisfied(
                                compiler,
                                &summary,
                                resolved.as_deref(),
                                parent_scope,
                            ) == OuterReqStatus::Satisfied);
                    if can_switch_staged {
                        self.activate_deferred_leaf_owner(leaf_owner);
                        self.abort_active_leaf();
                        self.active_top_gate = 0;
                        self.active_cond_mask = 0;
                        self.start_staged_replay(
                            compiler,
                            function,
                            parent_scope,
                            summary,
                            resolved,
                        );
                        self.clear_last_outer_vars();
                    } else {
                        self.activate_deferred_leaf_owner(leaf_owner);
                        self.active_top_gate = if self.active_leaf != NO_LEAF {
                            top_gate
                        } else {
                            0
                        };
                        self.active_cond_mask = if self.active_leaf != NO_LEAF {
                            cond_mask
                        } else {
                            0
                        };
                        self.force_no_defer = true;
                        self.force_record_staged = leaf_owner == NO_LEAF
                            && function.get_length(compiler) >= MIN_STAGED_FN_CHARS;
                        self.traverse_waited_function(compiler, function, parent_scope, seen);
                        self.force_no_defer = false;
                        self.force_record_staged = false;
                        self.clear_last_outer_vars();
                        self.active_leaf = NO_LEAF;
                        self.active_top_gate = 0;
                        self.active_cond_mask = 0;
                    }
                    forced_any = true;
                    if !self.worklist.is_empty()
                        || !self.ready_staged.is_empty()
                        || !self.ready_deferred.is_empty()
                    {
                        break;
                    }
                }
                if forced_any {
                    continue;
                }
            }
            if self.staged_active_count > 0 {
                let mut best: Option<(usize, i32)> = None;
                for (r_idx, r) in self.staged_replays.iter().enumerate() {
                    if !r.active || self.can_finalize_staged_dead_props(compiler, r_idx) {
                        continue;
                    }
                    let len = r.function.get_length(compiler);
                    if best.is_none_or(|(_, best_len)| len < best_len) {
                        best = Some((r_idx, len));
                    }
                }
                if let Some((r_idx, _)) = best {
                    let function = self.staged_replays[r_idx].function;
                    let parent_scope = self.staged_replays[r_idx].parent_scope;
                    let seen = self.staged_replays[r_idx].seen_function_values;
                    self.staged_replays[r_idx].active = false;
                    self.staged_active_count -= 1;
                    self.active_leaf = NO_LEAF;
                    self.active_top_gate = 0;
                    self.force_no_defer = true;
                    self.traverse_waited_function(compiler, function, parent_scope, seen);
                    self.force_no_defer = false;
                    self.clear_last_outer_vars();
                    self.active_leaf = NO_LEAF;
                    forced_any = true;
                }
            }
            if !forced_any {
                // Fixpoint reached: verify ALL remaining active staged replays and deferred
                // functions are STILL eligible before finalizing any of them (forcing a later item
                // during the cursor scan can change eligibility of an earlier skipped item).
                let mut need_reloop = false;
                if self.staged_active_count > 0 {
                    for r_idx in 0..self.staged_replays.len() {
                        if self.staged_replays[r_idx].active
                            && !self.can_finalize_staged_dead_props(compiler, r_idx)
                        {
                            need_reloop = true;
                            break;
                        }
                    }
                }
                if !need_reloop && self.deferred_active_count > 0 {
                    for def_id in 0..self.deferred_fns.len() {
                        if self.deferred_fns[def_id].active
                            && !self.can_finalize_deferred_dead_props(compiler, def_id)
                        {
                            force_def_cursor = force_def_cursor.min(def_id);
                            need_reloop = true;
                            break;
                        }
                    }
                }
                if need_reloop {
                    continue;
                }
                if self.staged_active_count > 0 {
                    let n_staged = self.staged_replays.len();
                    for r_idx in 0..n_staged {
                        if !self.staged_replays[r_idx].active {
                            continue;
                        }
                        self.staged_replays[r_idx].active = false;
                        self.staged_active_count -= 1;
                        let summary = Arc::clone(&self.staged_replays[r_idx].summary);
                        let staged = summary.staged.as_deref().unwrap();
                        let dp = staged.dead_props.as_deref().unwrap();
                        for site in &dp.sites {
                            if !self.pinned_prop_ids[site.prop_id as usize]
                                && staged
                                    .branch_req_props(site.parent_branch as usize)
                                    .iter()
                                    .all(|&p| self.pinned_prop_ids[p as usize])
                            {
                                self.emit_dead_prop_site(
                                    compiler,
                                    site.prop_id,
                                    site.kind,
                                    site.node,
                                );
                            }
                        }
                    }
                }
                if self.deferred_active_count > 0 {
                    let n_def = self.deferred_fns.len();
                    for def_id in 0..n_def {
                        if !self.deferred_fns[def_id].active {
                            continue;
                        }
                        self.deferred_fns[def_id].active = false;
                        self.deferred_active_count -= 1;
                        let summary = Arc::clone(&self.deferred_fns[def_id].summary);
                        let ldp = summary.leaf_dead_props.as_deref().unwrap();
                        for &(prop_id, kind, node) in &ldp.sites {
                            if !self.pinned_prop_ids[prop_id as usize] {
                                self.emit_dead_prop_site(compiler, prop_id, kind, node);
                            }
                        }
                    }
                }
                break;
            }
        }
        self.active_leaf = NO_LEAF;
        self.active_top_gate = 0;
    }

    #[inline]
    fn resolved_outer_valid(
        &self,
        compiler: &AbstractCompiler,
        res: &ResolvedOuter,
        parent_scope: ScopeId,
        chain_id: Option<u32>,
    ) -> bool {
        res.parent_scope == parent_scope
            && Some(res.chain_id) == chain_id
            && (!res.has_global_var
                || (self.global_scope_gen != 0 && res.global_scope_gen == self.global_scope_gen)
                || res.vars.iter().all(|&(v, _, _, _)| {
                    Some(v.get_scope(compiler)) != self.global_scope
                        || Self::is_global_var_live(compiler, v)
                }))
    }

    #[inline]
    fn note_replayed_no_fn_class_outer(&mut self, var_info: VarInfoId) {
        if self.remove_unused_this_properties
            && let VarInfo::Real(real) = &mut self.var_infos[var_info.0]
        {
            real.events = VarEvents::Several;
            real.kept_prop_assigns = VarEvents::Several;
            real.pinned_by_prop_assign = true;
        }
    }

    fn req_non_removable_outer_satisfied(
        &mut self,
        compiler: &mut AbstractCompiler,
        summary: &LeafFunctionSummary,
        cached_resolved: Option<&ResolvedOuter>,
        parent_scope: ScopeId,
    ) -> OuterReqStatus {
        let check_no_fn = summary.has_req_no_fn_class_outer && self.remove_unused_this_properties;
        let scope_slot = self.replay_scope_slot(compiler, parent_scope);
        let chain_id = self.replay_scope_tables[scope_slot].chain_id;
        let mut wait = false;
        if let Some(res) = cached_resolved
            && self.resolved_outer_valid(compiler, res, parent_scope, chain_id)
        {
            for &(var, _, flags, _) in &res.vars {
                if check_no_fn
                    && (flags & OUTER_REQUIRES_NO_FN_CLASS) != 0
                    && let Some(vi) = self.var_info_map.get(var)
                    && self.var_info_has_function_or_class_literal_value(vi)
                {
                    return OuterReqStatus::FailedFnClass;
                }
                if (flags & OUTER_REQUIRES_NON_REMOVABLE) != 0
                    && !self.var_is_definitely_non_removable(compiler, var)
                {
                    wait = true;
                }
            }
            return if wait {
                OuterReqStatus::WaitNonRemovable
            } else {
                OuterReqStatus::Satisfied
            };
        }
        for &(name_node, flags) in &summary.outer_vars {
            if (flags & (OUTER_REQUIRES_NON_REMOVABLE | OUTER_REQUIRES_NO_FN_CLASS)) != 0 {
                let var = if let Some(&(var, _, _)) = self.replay_scope_tables[scope_slot]
                    .vars
                    .get(name_node.get_string_ref(&compiler.ast))
                {
                    var
                } else {
                    let Some(var) = parent_scope.get_var_of_node(compiler, name_node) else {
                        return OuterReqStatus::WaitNonRemovable;
                    };
                    var
                };
                if check_no_fn
                    && (flags & OUTER_REQUIRES_NO_FN_CLASS) != 0
                    && let Some(vi) = self.var_info_map.get(var)
                    && self.var_info_has_function_or_class_literal_value(vi)
                {
                    return OuterReqStatus::FailedFnClass;
                }
                if (flags & OUTER_REQUIRES_NON_REMOVABLE) != 0
                    && !self.var_is_definitely_non_removable(compiler, var)
                {
                    wait = true;
                }
            }
        }
        if wait {
            OuterReqStatus::WaitNonRemovable
        } else {
            OuterReqStatus::Satisfied
        }
    }

    fn drain_worklist_only(&mut self, compiler: &mut AbstractCompiler) {
        while let Some(continuation) = self.worklist.pop_front() {
            let prev_leaf = self.active_leaf;
            let prev_top_gate = self.active_top_gate;
            let prev_cond_mask = self.active_cond_mask;
            // The continuation lies in the subtree of its owner and of the functions around it.
            let mut r = continuation.leaf_owner;
            while r != NO_LEAF {
                let (overflow, mask) = (self.polyfill_mask_overflow, self.current_polyfill_mask);
                let outer = self.leaf_recorders[r as usize].outer;
                if !self.leaf_recorders[r as usize].aborted {
                    let func = self.leaf_recorders[r as usize].function;
                    let rec_mask = self.leaf_recorders[r as usize].polyfill_mask;
                    let polyfill_independent = self
                        .verify_expected
                        .get(&func)
                        .is_some_and(|s| s.polyfill_mask == u128::MAX);
                    if overflow || (!polyfill_independent && rec_mask != mask) {
                        self.abort_single_recorder(r);
                    } else {
                        self.leaf_recorders[r as usize].last_outer_var = None;
                    }
                }
                r = outer;
            }
            self.active_leaf = self.live_leaf(continuation.leaf_owner);
            self.active_top_gate = if self.active_leaf != NO_LEAF {
                continuation.top_gate
            } else {
                0
            };
            self.active_cond_mask = if self.active_leaf != NO_LEAF {
                continuation.cond_mask
            } else {
                0
            };
            self.order.root = Some(continuation.node);
            self.continuation_apply(compiler, continuation);
            self.order.root = None;
            self.clear_last_outer_vars();
            self.active_leaf = prev_leaf;
            self.active_top_gate = prev_top_gate;
            self.active_cond_mask = prev_cond_mask;
        }
        self.active_leaf = NO_LEAF;
        self.active_top_gate = 0;
        self.active_cond_mask = 0;
    }

    /// Rust-only (performance divergence): keeps what this run, which changed nothing, leaves
    /// for the next one (`try_skip_clean_run`).
    fn leave_clean_run(&mut self, compiler: &mut AbstractCompiler) {
        self.sync_pinned_property_names_from_ids(&compiler.remove_unused_code_cache);
        // A function reached before the last polyfill was registered is left out: a reference to
        // a polyfill counts only once the polyfill is registered, so what a change in it can move
        // in the order of the run could matter.
        let registered = self.polyfill_infos.len();
        let summaries = &compiler.remove_unused_code_cache.summaries;
        let covered = std::mem::take(&mut self.covered)
            .into_iter()
            .filter(|&(_, polyfills)| polyfills == registered)
            .filter_map(|(function, _)| {
                summaries
                    .get(&function)
                    .map(|slot| (function, Arc::clone(&slot.summary)))
            })
            .collect();
        let clean = CleanRun {
            mark: SyntacticScopeCache::change_mark(compiler),
            flags: self.flags_bits(),
            accessor_summary: compiler.get_accessor_summary().cloned(),
            extern_properties: Arc::clone(&self.extern_properties),
            pinned: std::mem::take(&mut self.pinned_property_names),
            covered,
        };
        compiler.remove_unused_code_cache.clean_run = Some(clean);
        compiler
            .get_change_tracker()
            .get_changed_scope_nodes_for_pass(CLEAN_RUN_TIMELINE);
    }

    /// Rust-only (performance divergence): whether this run can be skipped because it would
    /// change nothing, with the functions verified for that (Java traverses the program again).
    ///
    /// The previous run of the pass changed nothing (`CleanRun`): every var it found removable had
    /// only removals that change nothing, every property assignment it could remove was pinned,
    /// every polyfill was used. What a run removes is a function of the tree and of the
    /// environment it reads: the options (`flags_bits`), the accessor summary and the extern
    /// property names, kept and compared here, the coding convention, which does not change, and
    /// the summaries, which give the same end state as a traversal. The vars a run marks, the
    /// properties it pins and the removables it keeps at its end do not depend on the order of its
    /// steps (summaries reorder them already), with two exceptions. A reference to a polyfill
    /// counts only once the polyfill is registered. And `v.p = ...` can be removed by itself only
    /// if a function or class was assigned to `v` earlier in the run
    /// (`removable_is_static_property`). The previous run had Java's order there (`EventOrder`; one
    /// that started again for it leaves no `CleanRun`), and a changed function cannot move the two
    /// against each other: it makes no summary if it assigns a function or class to a var around
    /// it, and it requires `p` to be pinned if it holds a `v.p = ...` that can be removed at the
    /// end of the previous run. So this run changes nothing if every change the tree took since
    /// (`SyntacticScopeCache::nodes_changed_since`, which misses no structural change and no
    /// in-place change of the flags a run reads) lies in functions, and the innermost function
    /// around each change whose contribution to the previous run was a summary (replayed or made
    /// then, `CleanRun::covered`, which leaves out the functions reached before the last polyfill
    /// was registered) contributes the same now: traversed and recorded again, it must make a
    /// summary that passes the checks of `commit_leaf_summaries` (no local var removable, nothing
    /// that ends a recording) and has the same outer vars with the same marks, the same pinned
    /// properties, and the same name flags and parent (`verify_contribution`). It must contribute
    /// that whatever the rest of the run does (`contributes_unconditionally`): it is recorded with
    /// everything pinned and marked that was at the end of the previous run, and what it
    /// contributes only because of that may support itself. In `this.p = q.p`, `x = [x]` or a
    /// method `m` that calls `q.m` the only read left of a property or var can be the one in the
    /// value of a removable assignment to it, also across functions, and Java then removes the
    /// assignment. Everything outside these functions is the same tree, traversed from the same
    /// state up to them, all polyfills registered by then, and the run then ends in the end state
    /// of the previous one. A change at the top level of a script, in the externs, to the scripts
    /// themselves, or in a function without such a summary around it makes the run go ahead. A
    /// skipped run makes no change, reports none and records nothing but the `CleanRun` it keeps.
    fn try_skip_clean_run(
        &mut self,
        compiler: &mut AbstractCompiler,
        root: NodeId,
    ) -> Option<Vec<NodeId>> {
        let mut clean = compiler.remove_unused_code_cache.clean_run.take()?;
        let extern_properties = compiler.get_extern_property_set_js()?;
        let accessor_same = match (&clean.accessor_summary, compiler.get_accessor_summary()) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b) || a == b,
            (None, None) => true,
            _ => false,
        };
        if clean.flags != self.flags_bits()
            || !Arc::ptr_eq(&clean.extern_properties, extern_properties)
            || !accessor_same
        {
            return None;
        }
        // The changes reported since are some of those made since: when one of them is in a
        // script's top level or there are too many, the run goes ahead without listing them all.
        let reported = compiler
            .get_change_tracker()
            .get_changed_scope_nodes_for_pass(CLEAN_RUN_TIMELINE)?;
        if reported.len() > MAX_CLEAN_SKIP_FUNCTIONS
            || reported.iter().any(|n| !n.is_function(compiler))
        {
            return None;
        }
        let changed = Self::functions_changed_since(compiler, root, &clean.mark)?;
        let mut verified: IndexSet<NodeId> = IndexSet::default();
        for function in changed {
            let mut node = Some(function);
            let mut covering = None;
            while let Some(n) = node {
                if clean.covered.contains_key(&n) {
                    covering = Some(n);
                    break;
                }
                node = n.get_parent(compiler);
            }
            let cov = covering?;
            verified.insert(cov);
        }
        if !verified.is_empty() {
            let flags = self.flags_bits();
            for &function in &verified {
                let old = clean.covered.get(&function).unwrap();
                if old.flags != flags
                    || old.parent != function.get_parent(compiler)
                    || old.name_value_used != Self::function_name_value_used(compiler, function)
                {
                    return None;
                }
            }
            SyntacticScopeCache::deep_function_stamp(compiler, root);
            let mut parallel_candidates: Vec<NodeId> = Vec::new();
            let mut serial_fallback: Vec<NodeId> = Vec::new();
            for &function in &verified {
                let old = clean.covered.get(&function).unwrap();
                let now_stamp = compiler.syntactic_scope_cache.recorded_deep_stamp(function);
                let stamp_unchanged = if !old.reads_flags {
                    old.stamp.structural_eq(now_stamp)
                } else if old.stamp == now_stamp {
                    true
                } else {
                    old.stamp.structural_eq(now_stamp)
                        && !old.flag_checks_overflow
                        && self.flag_checks_hold(compiler, &old.flag_checks)
                };
                if stamp_unchanged {
                    continue;
                }
                let old = Arc::clone(old);
                if !self.contributes_unconditionally(compiler, root, function, &old) {
                    return None;
                }
                let mut cur = function.get_parent(compiler);
                let mut has_verified_ancestor = false;
                while let Some(p) = cur {
                    if p == root {
                        break;
                    }
                    if verified.contains(&p) {
                        has_verified_ancestor = true;
                        break;
                    }
                    cur = p.get_parent(compiler);
                }
                if has_verified_ancestor {
                    serial_fallback.push(function);
                } else {
                    parallel_candidates.push(function);
                }
            }
            if !parallel_candidates.is_empty() {
                let more_fallback = self.verify_clean_contributions_parallel(
                    compiler,
                    root,
                    &mut clean,
                    &parallel_candidates,
                )?;
                serial_fallback.extend(more_fallback);
            }
            if !serial_fallback.is_empty() {
                let mut verifier = self.verifier(compiler, std::mem::take(&mut clean.pinned));
                for &function in &serial_fallback {
                    let old = Arc::clone(clean.covered.get(&function).unwrap());
                    if !verifier.verify_contribution(compiler, root, function, &old) {
                        return None;
                    }
                }
                clean.pinned = std::mem::take(&mut verifier.pinned_property_names);
            }
            // The contribution of each verified function is the same as a whole, not that of
            // each function in it: those are verified with the function around them from now on.
            for &function in &verified {
                let mut pending: Vec<NodeId> = function.children(compiler).collect();
                while let Some(n) = pending.pop() {
                    if n.is_function(compiler) {
                        clean.covered.remove(&n);
                    }
                    pending.extend(n.children(compiler));
                }
            }
        }
        clean.mark = SyntacticScopeCache::change_mark(compiler);
        compiler.remove_unused_code_cache.clean_run = Some(clean);
        Some(verified.into_iter().collect())
    }

    /// Rust-only (performance divergence): whether a run finds everything that `summary` says of
    /// `function` as soon as it traverses the function, whatever else it has pinned or marked then:
    /// the function requires no pinned property, and each var it requires not to be removable
    /// (`OUTER_REQUIRES_NON_REMOVABLE`) is never removable (a fresh pass knows only those). An
    /// independently removable assignment, class member, prototype property or definition of
    /// `Object.defineProperties`, in the function or in one nested in it, makes it require its
    /// property, unless the function's own body pins that anyway; an assignment to an outer var or
    /// to a property of one makes it require the var.
    fn contributes_unconditionally(
        &mut self,
        compiler: &mut AbstractCompiler,
        root: NodeId,
        function: NodeId,
        summary: &LeafFunctionSummary,
    ) -> bool {
        if !summary.required_pinned_props.is_empty() {
            return false;
        }
        if !summary.has_req_non_removable_outer && !summary.has_req_no_fn_class_outer {
            return true;
        }
        let Some(scope) = self.scope_for_function(compiler, root, function) else {
            return false;
        };
        summary.outer_vars.iter().all(|&(node, flags)| {
            (flags & OUTER_REQUIRES_NON_REMOVABLE) == 0
                || scope
                    .get_var_of_node(compiler, node)
                    .is_some_and(|var| self.var_is_definitely_non_removable(compiler, var))
        })
    }

    /// Rust-only (performance divergence): the functions whose change scope changed structurally
    /// or in its flags since `mark`, or None when a change lies elsewhere (the top level of a
    /// script, the externs, the scripts), the changes cannot be listed, or there are more than
    /// `MAX_CLEAN_SKIP_FUNCTIONS`. A node no longer in the tree is passed over: its removal
    /// changed its former parent, which is listed too.
    fn functions_changed_since(
        compiler: &mut AbstractCompiler,
        root: NodeId,
        mark: &ChangeMark,
    ) -> Option<IndexSet<NodeId>> {
        let root_parent = root.get_parent(compiler)?;
        let mut functions: IndexSet<NodeId> = IndexSet::default();
        for flags in [false, true] {
            let nodes = SyntacticScopeCache::nodes_changed_since(compiler, mark, flags)?;
            for n in nodes {
                let mut change_root = None;
                let mut current = n;
                // The child of the tree's root that `n` lies in, None when `n` is not in the tree.
                let top = loop {
                    if change_root.is_none()
                        && (current.is_function(compiler) || current.is_script(compiler))
                    {
                        change_root = Some(current);
                    }
                    match current.get_parent(compiler) {
                        Some(parent) if parent == root_parent => break Some(current),
                        Some(parent) => current = parent,
                        None => break None,
                    }
                };
                match top {
                    None if n == root_parent => return None,
                    None => continue,
                    // The externs.
                    Some(top) if top != root => return None,
                    Some(_) => {}
                }
                let change_root = change_root.filter(|r| r.is_function(compiler))?;
                functions.insert(change_root);
                if functions.len() > MAX_CLEAN_SKIP_FUNCTIONS {
                    return None;
                }
            }
        }
        Some(functions)
    }

    /// Rust-only (performance divergence): a fresh pass with this one's options that records the
    /// summaries of single functions for `verify_contribution`, with `pinned` pinned.
    fn verifier(&self, compiler: &AbstractCompiler, pinned: LookupSet<JsString>) -> Self {
        let mut verifier = Builder::new(compiler)
            .remove_local_vars(self.remove_local_vars)
            .remove_globals(self.remove_globals)
            .preserve_function_expression_names(self.preserve_function_expression_names)
            .remove_unused_prototype_properties(self.remove_unused_prototype_properties)
            .remove_unused_this_properties(self.remove_unused_this_properties)
            .remove_unused_object_define_properties_definitions(
                self.remove_unused_object_define_properties_definitions,
            )
            .remove_unused_polyfills(self.remove_unused_polyfills)
            .assume_getters_are_pure(self.assume_getters_are_pure)
            .disambiguate_properties(self.disambiguate_properties)
            .build();
        verifier.extern_properties = Arc::clone(
            compiler
                .get_extern_property_set_js()
                .expect("compiler.getExternProperties() is null"),
        );
        verifier.removal_log = Some(crate::diagnostic::log_file::create_no_op());
        verifier.unremovable_log = Some(crate::diagnostic::log_file::create_no_op());
        verifier.reuse_var_classification = self.reuse_var_classification;
        verifier.can_cache_var_lookup = self.reuse_var_classification;
        verifier.can_use_leaf_cache = true;
        let prop_universe = &compiler.remove_unused_code_cache.prop_universe;
        verifier.pinned_prop_ids = vec![false; prop_universe.len()];
        for (idx, prop) in prop_universe.iter().enumerate() {
            if pinned.contains(prop) {
                verifier.pinned_prop_ids[idx] = true;
            }
        }
        verifier.pinned_property_names = pinned;
        verifier
    }

    /// Rust-only (performance divergence): whether `function`, traversed and recorded again in
    /// the scope a run gives it, contributes to the end state of a run what `old` contributed to
    /// the previous run (see `try_skip_clean_run`). What the recording reads outside the
    /// function: the scopes around it (made as a run makes them, `scope_for_function`), the vars
    /// of outer names (their classification depends on the var alone; an outer var that would
    /// get a removable or a non-local value ends the recording), the pinned properties (here
    /// those pinned at the end of the previous run: an independently removable assignment to a
    /// property pinned only later in a run is kept there too, once the property is pinned, and
    /// one to a property that was not pinned at the end ends the recording), the accessor summary
    /// and the extern properties (compared by `try_skip_clean_run`), the summaries of nested
    /// functions (each replayed only where it holds, as in a run), and the registered polyfills.
    /// No polyfill is registered here: every polyfill was used at the end of the previous run,
    /// and the functions reached before its last polyfill was registered are not covered, so a
    /// polyfill use in `function` neither keeps nor frees one (one it adds is used anyway, one it
    /// drops was used before `function` was reached, or `old` would not have been recorded).
    /// `old` contributes unconditionally (`contributes_unconditionally`), and so must `function`:
    /// it requires no pinned property, the functions nested in it included, and the outer vars it
    /// requires not to be removable are those of `old`.
    fn verify_contribution(
        &mut self,
        compiler: &mut AbstractCompiler,
        root: NodeId,
        function: NodeId,
        old: &LeafFunctionSummary,
    ) -> bool {
        if old.flags != self.flags_bits()
            || old.parent != function.get_parent(compiler)
            || old.name_value_used != Self::function_name_value_used(compiler, function)
        {
            return false;
        }
        let Some(parent_scope) = self.scope_for_function(compiler, root, function) else {
            return false;
        };
        SyntacticScopeCache::deep_function_stamp(compiler, function);
        let first = self.leaf_recorders.len();
        self.order.root = Some(function);
        self.traverse_function(compiler, function, parent_scope);
        self.order.root = None;
        self.drain_worklist(compiler);
        // What a nested function requires is in its own recorder.
        Self::propagate_required_pinned_props(&mut self.leaf_recorders);
        Self::propagate_outer_reqs(&mut self.leaf_recorders);
        let Some(rec) = self.leaf_recorders.get(first) else {
            // A hit: the kept summary holds for the function as it is now.
            let Some(now) = compiler
                .remove_unused_code_cache
                .summaries
                .get(&function)
                .map(|slot| Arc::clone(&slot.summary))
            else {
                return false;
            };
            return Self::same_contribution(compiler, parent_scope, old, &now);
        };
        if rec.function != function || rec.aborted || rec.verify_failure(self, compiler).is_some() {
            return false;
        }
        let mut outer: IndexSet<(VarId, u8)> = IndexSet::default();
        for &(var, _, mut flags, _) in &rec.outer_vars {
            if (flags & OUTER_UNCOND_MARK) != 0 {
                flags &= !OUTER_REQUIRES_NON_REMOVABLE;
            }
            outer.insert((var, flags & !OUTER_META_MASK));
        }
        let pinned: IndexSet<u32> = rec.pinned_props.iter().copied().collect();
        let old_pinned: IndexSet<u32> = old.pinned_props.iter().copied().collect();
        if rec.name_non_local != old.name_non_local
            || pinned != old_pinned
            || !rec.required_pinned_props.is_empty()
        {
            return false;
        }
        let first_var = rec.outer_vars.first().map(|e| e.0);
        let name_non_local = rec.name_non_local;
        Self::same_outer_vars(
            compiler,
            parent_scope,
            old,
            &outer,
            first_var,
            name_non_local,
        )
    }

    /// Rust-only: whether the summaries `old`, which requires no pinned property, and `now` of a
    /// function have the same outer vars (resolved where the function is) and pinned properties and
    /// `now` requires none either.
    fn same_contribution(
        compiler: &mut AbstractCompiler,
        parent_scope: ScopeId,
        old: &LeafFunctionSummary,
        now: &LeafFunctionSummary,
    ) -> bool {
        let set = |ids: &[u32]| ids.iter().copied().collect::<IndexSet<u32>>();
        if now.name_non_local != old.name_non_local
            || set(&now.pinned_props) != set(&old.pinned_props)
            || !now.required_pinned_props.is_empty()
        {
            return false;
        }
        let mut outer: IndexSet<(VarId, u8)> = IndexSet::default();
        for &(node, flags) in &now.outer_vars {
            let Some(var) = parent_scope.get_var_of_node(compiler, node) else {
                return false;
            };
            outer.insert((var, flags & !OUTER_META_MASK));
        }
        let first_var = match now.outer_vars.first() {
            Some(&(node, _)) => parent_scope.get_var_of_node(compiler, node),
            None => None,
        };
        Self::same_outer_vars(
            compiler,
            parent_scope,
            old,
            &outer,
            first_var,
            now.name_non_local,
        )
    }

    /// Rust-only: whether the outer vars of `old`, resolved in `parent_scope`, are `outer` (vars
    /// with normalized `OUTER_*` flags), with the same first var when the function's name is
    /// marked as having a non-local value.
    fn same_outer_vars(
        compiler: &mut AbstractCompiler,
        parent_scope: ScopeId,
        old: &LeafFunctionSummary,
        outer: &IndexSet<(VarId, u8)>,
        first_var: Option<VarId>,
        name_non_local: bool,
    ) -> bool {
        if old.outer_vars.len() != outer.len() {
            return false;
        }
        for (index, &(node, flags)) in old.outer_vars.iter().enumerate() {
            let Some(var) = parent_scope.get_var_of_node(compiler, node) else {
                return false;
            };
            if !outer.contains(&(var, flags & !OUTER_META_MASK))
                || (name_non_local && index == 0 && first_var != Some(var))
            {
                return false;
            }
        }
        true
    }

    /// Rust-only (performance divergence): the scope a run hands `traverse_function` for
    /// `function`: the scopes the traversal makes on the way down from the root to it
    /// (`traverse_node`, `traverse_function`, `traverse_class*`, `traverse_*for`), made again (the
    /// syntactic scope cache hands out the kept ones). None for a function in the externs, in the
    /// heritage of a class (whose scope depends on the class) or in a static block of a class.
    fn scope_for_function(
        &mut self,
        compiler: &mut AbstractCompiler,
        root: NodeId,
        function: NodeId,
    ) -> Option<ScopeId> {
        let root_parent = root.get_parent(compiler)?;
        let mut path = Vec::new();
        let mut node = function.get_parent(compiler);
        while let Some(n) = node {
            if n == root_parent {
                break;
            }
            path.push(n);
            node = n.get_parent(compiler);
        }
        if node.is_none() || path.last() != Some(&root) {
            return None;
        }
        let mut scope = self.scope_creator.create_scope(compiler, root_parent, None);
        if !scope.has_slot(compiler, NodeUtil::JSC_PROPERTY_NAME_FN) {
            // As `traverse_and_remove_unused_references` does.
            scope.declare(compiler, NodeUtil::JSC_PROPERTY_NAME_FN, None, None);
        }
        for index in (0..path.len()).rev() {
            let n = path[index];
            let child = if index == 0 {
                function
            } else {
                path[index - 1]
            };
            match n.get_token(compiler) {
                Token::FUNCTION => {
                    let fparam_scope = self.scope_creator.create_scope(compiler, n, Some(scope));
                    let body = n.get_last_child(compiler)?;
                    scope = if child == body {
                        self.scope_creator
                            .create_scope(compiler, body, Some(fparam_scope))
                    } else {
                        fparam_scope
                    };
                }
                Token::SWITCH_BODY | Token::BLOCK => {
                    let parent = n.get_parent(compiler)?;
                    if parent.is_function(compiler) {
                        // The body: its scope is made with the function's.
                    } else if parent.is_class_members(compiler) {
                        return None;
                    } else if NodeUtil::creates_block_scope(compiler, n) {
                        scope = self.scope_creator.create_scope(compiler, n, Some(scope));
                    }
                }
                Token::MODULE_BODY => {
                    scope = self.scope_creator.create_scope(compiler, n, Some(scope));
                }
                Token::CLASS => {
                    if Some(child) != n.get_last_child(compiler) {
                        return None;
                    }
                    scope = self.scope_creator.create_scope(compiler, n, Some(scope));
                }
                Token::FOR | Token::FOR_IN | Token::FOR_OF | Token::FOR_AWAIT_OF => {
                    scope = self.scope_creator.create_scope(compiler, n, Some(scope));
                }
                _ => {}
            }
        }
        Some(scope)
    }

    #[inline]
    fn tracks_removable_properties(&self) -> bool {
        self.remove_unused_prototype_properties
            || self.remove_unused_this_properties
            || self.remove_unused_object_define_properties_definitions
    }

    fn flags_bits(&self) -> u16 {
        u16::from(self.remove_local_vars)
            | (u16::from(self.remove_globals) << 1)
            | (u16::from(self.preserve_function_expression_names) << 2)
            | (u16::from(self.remove_unused_prototype_properties) << 3)
            | (u16::from(self.remove_unused_this_properties) << 4)
            | (u16::from(self.remove_unused_object_define_properties_definitions) << 5)
            | (u16::from(self.remove_unused_polyfills) << 6)
            | (u16::from(self.assume_getters_are_pure) << 7)
            | (u16::from(self.disambiguate_properties) << 8)
    }

    /// Whether `function` has a name and its value is used where it stands (the condition under
    /// which `traverseFunction` marks the name's var as having a non-local value).
    fn function_name_value_used(compiler: &AbstractCompiler, function: NodeId) -> bool {
        Self::function_name_value_used_ast(compiler, function)
    }

    fn function_name_value_used_ast(ast: &Ast, function: NodeId) -> bool {
        !function
            .get_first_child(ast)
            .unwrap()
            .get_string_ref(ast)
            .is_empty()
            && NodeUtil::is_expression_result_used(ast, function)
    }

    /// Rust-only (performance divergence): `setHasNonLocalOrNonLiteralValue` on the var of the name
    /// of the function whose recording is active, when that var lies outside the function (a
    /// function declaration directly in a script, whose result counts as used) and is its first
    /// outer var. Instead of ending the recording, the summary notes it and a hit replays it right
    /// after that var (`traverse_function`). Returns whether it applied the flag.
    fn record_function_name_non_local(
        &mut self,
        compiler: &AbstractCompiler,
        var_info: VarInfoId,
        name_node: NodeId,
    ) -> bool {
        if self.active_leaf == NO_LEAF {
            return false;
        }
        let rec = &self.leaf_recorders[self.active_leaf as usize];
        if rec.aborted || rec.outer_vars.len() != 1 || rec.outer_vars[0].1 != name_node {
            return false;
        }
        let (var_id, scope_depth) = match &self.var_infos[var_info.0] {
            VarInfo::Real(real) => (real.var_id, real.scope_depth),
            VarInfo::CanonicalUnremovable => {
                let Some(v) = rec.last_outer_var else {
                    return false;
                };
                (v, v.get_scope(compiler).get_depth(compiler))
            }
        };
        if scope_depth >= rec.fparam_depth || rec.outer_vars[0].0 != var_id {
            return false;
        }
        // The functions around it hold the var's scope (it declares the name of this function).
        let mut r = rec.outer;
        while r != NO_LEAF {
            let outer = &self.leaf_recorders[r as usize];
            if !outer.aborted && scope_depth < outer.fparam_depth {
                return false;
            }
            r = outer.outer;
        }
        let rec = &mut self.leaf_recorders[self.active_leaf as usize];
        rec.name_non_local = true;
        if let VarInfo::Real(real) = &mut self.var_infos[var_info.0] {
            real.has_non_local_or_non_literal_value = true;
        }
        true
    }

    /// Rust-only (performance divergence): `leaf` or, when it was aborted, the first recorder
    /// around it that still records (`NO_LEAF` for none).
    #[inline]
    fn live_leaf(&self, mut leaf: u32) -> u32 {
        while leaf != NO_LEAF && self.leaf_recorders[leaf as usize].aborted {
            leaf = self.leaf_recorders[leaf as usize].outer;
        }
        leaf
    }

    /// Ends the recording of the active function and of every function around it.
    #[inline]
    fn abort_active_leaf(&mut self) {
        let mut r = self.active_leaf;
        while r != NO_LEAF {
            let rec = &mut self.leaf_recorders[r as usize];
            if !rec.aborted {
                rec.clear_buffers();
            }
            r = rec.outer;
        }
        self.active_leaf = NO_LEAF;
    }

    /// Aborts a single recorder while preserving any `required_pinned_props` it recorded by
    /// flushing them to its nearest live enclosing recorder.
    #[inline]
    fn abort_single_recorder(&mut self, idx: u32) {
        let rec = &mut self.leaf_recorders[idx as usize];
        if rec.aborted {
            return;
        }
        let req = std::mem::take(&mut rec.required_pinned_props);
        let mut outer_reqs: Vec<(VarId, NodeId, u16)> = Vec::new();
        for &(var, node, flags, vdepth) in &rec.outer_vars {
            if (flags & OUTER_REQUIRES_NON_REMOVABLE) != 0 {
                outer_reqs.push((var, node, vdepth));
            }
        }
        let outer = rec.outer;
        rec.clear_buffers();
        if !req.is_empty() || !outer_reqs.is_empty() {
            let live_outer = self.live_leaf(outer);
            if live_outer != NO_LEAF {
                let outer_rec = &mut self.leaf_recorders[live_outer as usize];
                for prop_id in req {
                    outer_rec.record_required_pinned(prop_id);
                }
                let mut overflow = false;
                for (var, node, vdepth) in outer_reqs {
                    if (vdepth as i32) < outer_rec.fparam_depth {
                        if let Some(i) = outer_rec.record_outer_var(var, node, vdepth as i32) {
                            outer_rec.outer_vars[i].2 |= OUTER_REQUIRES_NON_REMOVABLE;
                        } else {
                            overflow = true;
                            break;
                        }
                    }
                }
                if overflow {
                    self.abort_single_recorder(live_outer);
                }
            }
        }
    }

    /// Rust-only (performance divergence): ends the recordings of the active functions that a
    /// var declared at scope depth `depth` lies outside of; the functions around them keep
    /// recording.
    fn abort_leaves_inside(&mut self, depth: i32) {
        let mut r = self.active_leaf;
        while r != NO_LEAF {
            let outer = self.leaf_recorders[r as usize].outer;
            if !self.leaf_recorders[r as usize].aborted
                && depth < self.leaf_recorders[r as usize].fparam_depth
            {
                self.abort_single_recorder(r);
            }
            r = outer;
        }
        self.active_leaf = self.live_leaf(self.active_leaf);
    }

    /// Forgets the last outer var of every active recorder.
    #[inline]
    fn clear_last_outer_vars(&mut self) {
        let mut r = self.active_leaf;
        while r != NO_LEAF {
            let rec = &mut self.leaf_recorders[r as usize];
            rec.last_outer_var = None;
            r = rec.outer;
        }
    }

    /// Rust-only (performance divergence): records a `GETPROP`/`OPTCHAIN_GETPROP`/`STRING_KEY`
    /// property name hash bit into every active `LeafRecorder`'s `prop_access_mask` so accessor
    /// summary invalidation skips non-matching serially-recorded functions in O(1).
    #[inline]
    fn note_prop_access_in_leaves(&mut self, prop_name: &JsString) {
        if self.active_leaf == NO_LEAF {
            return;
        }
        let bit = prop_access_bloom_bits(prop_name);
        let mut r = self.active_leaf;
        while r != NO_LEAF {
            let rec = &mut self.leaf_recorders[r as usize];
            if !rec.aborted {
                rec.prop_access_mask |= bit;
            }
            r = rec.outer;
        }
    }

    /// Rust-only (performance divergence): records a reference to the outer `var` (named by
    /// `node`) in every active recorder that `var` lies outside of; for the others it is local.
    fn record_outer_var_in_leaves(
        &mut self,
        compiler: &AbstractCompiler,
        var: VarId,
        node: NodeId,
    ) {
        if self.active_leaf == NO_LEAF {
            return;
        }
        let depth = var.get_scope(compiler).get_depth(compiler);
        let is_arguments = var.is_arguments(compiler);
        let _ = self.record_outer_var_in_leaves_known(var, depth, is_arguments, node, 0);
    }

    /// Rust-only (performance divergence): fused outer-var recorder used by `traverse_function`
    /// summary replay and `record_outer_var_in_leaves`. Applies `outer_flags`
    /// (`OUTER_REQUIRES_NON_REMOVABLE | OUTER_MARK_NOT_REMOVABLE`) in a single walk over active
    /// recorders and returns `Some(depth)` if any active recorder considers `var` outer and
    /// `OUTER_MARK_NOT_REMOVABLE` is set (so the caller only suspends below `depth` if `var_info`
    /// is actually still removable).
    #[inline]
    fn record_outer_var_in_leaves_known(
        &mut self,
        var: VarId,
        depth: i32,
        is_arguments: bool,
        node: NodeId,
        outer_flags: u8,
    ) -> Option<i32> {
        if self.active_leaf == NO_LEAF {
            return None;
        }
        let top_gate = self.active_top_gate;
        let cond_mask = self.active_cond_mask;
        let mark_flag = outer_flags & OUTER_MARK_NOT_REMOVABLE;
        let mut req_recorded = false;
        let mut suspend_depth = None;
        let mut r = self.active_leaf;
        while r != NO_LEAF {
            let outer = self.leaf_recorders[r as usize].outer;
            let rec = &mut self.leaf_recorders[r as usize];
            if !rec.aborted {
                if depth < rec.fparam_depth {
                    if is_arguments {
                        self.abort_single_recorder(r);
                    } else if let Some(idx) = rec.record_outer_var(var, node, depth) {
                        let mut applied = if req_recorded {
                            outer_flags & !(OUTER_REQUIRES_NON_REMOVABLE | OUTER_META_MASK)
                        } else {
                            outer_flags & !OUTER_META_MASK
                        };
                        if (outer_flags & OUTER_REQUIRES_NON_REMOVABLE) != 0 {
                            req_recorded = true;
                        }
                        if rec.fparam_depth < 63 && (cond_mask & (1u64 << rec.fparam_depth)) == 0 {
                            applied |= outer_flags & OUTER_META_MASK;
                        }
                        if applied != 0 {
                            rec.outer_vars[idx].2 |= applied;
                        }
                        if let Some(staged) = rec.staged.as_mut() {
                            staged.record_outer_var(top_gate, var, mark_flag);
                        }
                        if mark_flag != 0 {
                            suspend_depth = Some(depth);
                        }
                    } else {
                        self.abort_single_recorder(r);
                    }
                } else {
                    rec.last_outer_var = None;
                }
            }
            r = outer;
        }
        self.active_leaf = self.live_leaf(self.active_leaf);
        suspend_depth
    }

    /// Rust-only (performance divergence): records that the active recorders queried a tracked
    /// in-place flag on `node` with outcome/kind `tag`.
    #[inline]
    fn note_flag_check(&mut self, node: NodeId, tag: u8) {
        let mut r = self.active_leaf;
        while r != NO_LEAF {
            let rec = &mut self.leaf_recorders[r as usize];
            if !rec.aborted {
                rec.record_flag_check(node, tag);
            }
            r = rec.outer;
        }
    }

    /// Rust-only (performance divergence): `required_used_polyfills |= bit` in every active
    /// recorder, or the end of every recording for a polyfill without a bit.
    fn record_required_polyfill(&mut self, bit: Option<u128>) {
        let Some(bit) = bit else {
            self.abort_active_leaf();
            return;
        };
        let top_gate = self.active_top_gate;
        let mut r = self.active_leaf;
        while r != NO_LEAF {
            let rec = &mut self.leaf_recorders[r as usize];
            if !rec.aborted {
                rec.required_used_polyfills |= bit;
                if let Some(staged) = rec.staged.as_mut() {
                    staged.record_required_polyfill(top_gate, bit);
                }
            }
            r = rec.outer;
        }
    }

    #[inline]
    fn any_active_leaf_missing_polyfill_witness(&self, bit: u128) -> bool {
        let mut r = self.active_leaf;
        while r != NO_LEAF {
            let rec = &self.leaf_recorders[r as usize];
            if !rec.aborted && (rec.polyfill_ref_bits & bit) == 0 {
                return true;
            }
            r = rec.outer;
        }
        false
    }

    fn record_polyfill_witness_in_leaves(
        &mut self,
        node: NodeId,
        bit: u128,
        is_complete_unguarded: bool,
        marked_now: bool,
    ) {
        let top_gate = self.active_top_gate;
        let mut r = self.active_leaf;
        while r != NO_LEAF {
            let outer = self.leaf_recorders[r as usize].outer;
            if !self.leaf_recorders[r as usize].aborted {
                if marked_now {
                    self.leaf_recorders[r as usize].marked_any_polyfill = true;
                }
                if !self.leaf_recorders[r as usize].record_polyfill_ref(
                    node,
                    bit,
                    is_complete_unguarded,
                ) {
                    self.abort_single_recorder(r);
                } else if let Some(staged) = self.leaf_recorders[r as usize].staged.as_mut()
                    && !staged.record_polyfill_ref(top_gate, node, bit)
                {
                    self.leaf_recorders[r as usize].staged = None;
                }
            }
            r = outer;
        }
        self.active_leaf = self.live_leaf(self.active_leaf);
    }

    fn is_benign_unused_param(&self, compiler: &AbstractCompiler, var_info: VarInfoId) -> bool {
        let VarInfo::Real(real) = &self.var_infos[var_info.0] else {
            return false;
        };
        if !real.removables.as_slice().is_empty() {
            return false;
        }
        let Some(name_node) = real.var_id.get_name_node(compiler) else {
            return false;
        };
        let Some(parent) = name_node.get_parent(compiler) else {
            return false;
        };
        let param_node = if parent.is_param_list(compiler) {
            name_node
        } else if (parent.is_default_value(compiler) || parent.is_rest(compiler))
            && parent
                .get_parent(compiler)
                .is_some_and(|gp| gp.is_param_list(compiler))
        {
            parent
        } else {
            return false;
        };
        if !self.remove_globals {
            return true;
        }
        param_node.is_unused_parameter(compiler) && param_node.get_next(compiler).is_some()
    }

    fn commit_leaf_summaries(
        &mut self,
        compiler: &mut AbstractCompiler,
        record_covered: bool,
        commit_epoch: u32,
    ) {
        let flags = self.flags_bits();
        let mut recorders = std::mem::take(&mut self.leaf_recorders);
        Self::propagate_required_pinned_props(&mut recorders);
        Self::propagate_outer_reqs(&mut recorders);
        let mut dedup: IndexSet<u32> = IndexSet::default();
        let mut expected = std::mem::take(&mut self.verify_expected);
        for rec in recorders {
            let function = rec.function;
            let verify = expected.swap_remove(&function);
            if let Some(expected) = &verify
                && let Some(why) = rec.verify_failure(self, compiler)
            {
                panic!(
                    "RemoveUnusedCode: the summary of {} is stale: {why}\n{:?}",
                    function.to_string(compiler),
                    expected.outer_vars
                );
            }
            if rec.aborted {
                // Rust-only (performance divergence): a function whose recording aborted mid-run
                // only because a `this.prop = ...` property wasn't pinned yet may still have a
                // valid precomputed/cached summary whose `required_pinned_props` are all pinned
                // by the end of the run, covering it for `CleanRun`.
                // The recorder did not see which polyfills the function was the first to use after
                // the recording ended, so the summary must refer to none.
                if record_covered
                    && let Some(slot) = compiler.remove_unused_code_cache.summaries.get(&function)
                    && {
                        let existing = &slot.summary;
                        existing.flags == flags
                            && (self.current_polyfill_mask & !existing.polyfill_mask) == 0
                            && existing.required_used_polyfills == 0
                            && existing.polyfill_replay_bits == 0
                            && existing.parent == rec.parent
                            && existing.name_value_used == rec.name_value_used
                            && {
                                let now_stamp =
                                    compiler.syntactic_scope_cache.recorded_deep_stamp(function);
                                if existing.reads_flags {
                                    existing.stamp == now_stamp
                                } else {
                                    existing.stamp.structural_eq(now_stamp)
                                }
                            }
                            && existing
                                .required_pinned_props
                                .iter()
                                .all(|&prop_id| self.pinned_prop_ids[prop_id as usize])
                    }
                {
                    self.covered.push((function, rec.polyfills_at_start));
                } else if rec.outer == NO_LEAF
                    && !rec.marked_any_polyfill
                    && function.get_length(compiler) >= 4_000
                {
                    let now_stamp = compiler.syntactic_scope_cache.recorded_deep_stamp(function);
                    if now_stamp == rec.start_stamp {
                        compiler
                            .remove_unused_code_cache
                            .aborted_leaf_fns
                            .insert(function, (now_stamp, flags));
                    }
                }
                continue;
            }
            let now_stamp = compiler
                .syntactic_scope_cache
                .recorded_deep_stamp(rec.function);
            if if rec.reads_flags {
                now_stamp != rec.start_stamp
            } else {
                !now_stamp.structural_eq(rec.start_stamp)
            } {
                continue;
            }
            let all_locals_stable = rec.local_var_infos.iter().all(|&vi| {
                !self.var_info_is_removable(vi) || self.is_benign_unused_param(compiler, vi)
            }) && (!self.remove_globals
                || !Self::trailing_parameter_is_empty_pattern(compiler, rec.function));
            if !all_locals_stable {
                continue;
            }
            if !rec
                .required_pinned_props
                .iter()
                .all(|&prop_id| self.pinned_prop_ids[prop_id as usize])
            {
                continue;
            }
            if !rec.outer_vars.iter().all(|&(var, _, flags, _)| {
                (flags & OUTER_REQUIRES_NON_REMOVABLE) == 0
                    || self.var_is_definitely_non_removable(compiler, var)
            }) {
                continue;
            }
            dedup.clear();
            for prop_id in rec.required_pinned_props {
                dedup.insert(prop_id);
            }
            let required_pinned_props: Box<[u32]> = dedup.iter().copied().collect();
            // Any property remaining in `required_pinned_props` is guaranteed already pinned
            // whenever this summary hits, so keeping it in `pinned_props` is redundant and would
            // diverge between direct traversal and nested summary replay/prefill.
            let req_len = dedup.len();
            for &prop_id in &rec.direct_pinned_props {
                dedup.insert(prop_id);
            }
            let direct_pinned_len = (dedup.len() - req_len) as u32;
            for prop_id in rec.pinned_props {
                dedup.insert(prop_id);
            }
            let pinned_props: Box<[u32]> = dedup.drain(req_len..).collect();
            let polyfill_mask = if verify
                .as_ref()
                .is_some_and(|e| e.polyfill_mask == u128::MAX)
                && (verify
                    .as_ref()
                    .is_some_and(|e| e.required_used_polyfills == rec.required_used_polyfills)
                    || rec.required_used_polyfills == 0)
            {
                u128::MAX
            } else {
                rec.polyfill_mask
            };
            let can_cover = record_covered && !rec.marked_any_polyfill;
            let outer_vars: Box<[(NodeId, u8)]> = rec
                .outer_vars
                .iter()
                .map(|&(_, node, mut f, _)| {
                    if (f & OUTER_UNCOND_MARK) != 0 {
                        f &= !OUTER_REQUIRES_NON_REMOVABLE;
                    }
                    (node, f)
                })
                .collect();
            let existing_same = compiler
                .remove_unused_code_cache
                .summaries
                .get(&function)
                .filter(|slot| {
                    slot.summary.stamp == rec.start_stamp
                        && slot.summary.flags == flags
                        && !slot.summary.has_fallback_fns
                        && slot.summary.outer_vars == outer_vars
                });
            let staged = if !required_pinned_props.is_empty()
                && let Some(sr) = rec.staged.as_deref()
            {
                Self::build_staged_summary(sr, &rec.outer_vars, &rec.outer_vars_map)
            } else if !required_pinned_props.is_empty()
                && let Some(existing) = existing_same
                && existing.summary.staged.is_some()
            {
                // Preserve an already-built `StagedSummary` when a forced fallback re-traversed
                // this unchanged function without re-recording staged gates.
                existing.summary.staged.clone()
            } else {
                None
            };
            let leaf_dead_props = if staged.is_none()
                && !required_pinned_props.is_empty()
                && let Some(existing) = existing_same
            {
                existing.summary.leaf_dead_props.clone()
            } else {
                None
            };
            if self.cache_run_count == 0
                && rec.outer == NO_LEAF
                && staged.is_none()
                && !required_pinned_props.is_empty()
                && function.get_length(compiler) >= MIN_STAGED_FN_CHARS
            {
                compiler
                    .remove_unused_code_cache
                    .unstaged_big_fns
                    .push(function);
            }
            let has_req_non_removable_outer = outer_vars
                .iter()
                .any(|&(_, f)| (f & OUTER_REQUIRES_NON_REMOVABLE) != 0);
            let has_req_no_fn_class_outer = outer_vars
                .iter()
                .any(|&(_, f)| (f & OUTER_REQUIRES_NO_FN_CLASS) != 0);
            if *VERIFY_GUARD_CACHE {
                let mut actual_mask = 0u128;
                let mut stack = vec![function];
                while let Some(n) = stack.pop() {
                    if matches!(
                        n.get_token(&compiler.ast),
                        Token::GETPROP | Token::OPTCHAIN_GETPROP | Token::STRING_KEY
                    ) {
                        actual_mask |= prop_access_bloom_bits(n.get_string_ref(&compiler.ast));
                    }
                    let mut c = n.get_first_child(&compiler.ast);
                    while let Some(ch) = c {
                        stack.push(ch);
                        c = ch.get_next(&compiler.ast);
                    }
                }
                assert_eq!(
                    actual_mask & !rec.prop_access_mask,
                    0,
                    "RemoveUnusedCode: prop_access_mask missed property access in {}",
                    function.to_string(compiler)
                );
            }
            let summary = LeafFunctionSummary {
                stamp: rec.start_stamp,
                reads_flags: rec.reads_flags,
                flag_checks_overflow: rec.flag_checks_overflow,
                flag_checks: rec.flag_checks.into_boxed_slice(),
                prop_access_mask: rec.prop_access_mask,
                parent: rec.parent,
                has_name: rec.has_name,
                name_value_used: rec.name_value_used,
                name_non_local: rec.name_non_local,
                has_req_non_removable_outer,
                has_req_no_fn_class_outer,
                polyfill_conservative: false,
                has_fallback_fns: false,
                flags,
                direct_pinned_len,
                polyfill_mask,
                required_used_polyfills: rec.required_used_polyfills,
                polyfill_replay_bits: rec.polyfill_replay_bits,
                polyfill_ref_bits: rec.polyfill_ref_bits,
                polyfill_ref_nodes: rec.polyfill_ref_nodes.into_boxed_slice(),
                outer_vars,
                pinned_props,
                required_pinned_props,
                staged,
                leaf_dead_props,
            };
            if *STAGED_MODE == StagedMode::Verify
                && let Some(staged) = summary.staged.as_deref()
            {
                Self::verify_staged_summary(compiler, function, &summary, staged);
            }
            if let Some(expected) = verify {
                Self::verify_same_summary(compiler, function, &expected, &summary);
            }
            let summary = Arc::new(summary);
            if can_cover {
                self.covered.push((function, rec.polyfills_at_start));
            }
            compiler
                .remove_unused_code_cache
                .aborted_leaf_fns
                .remove(&function);
            if let Some(slot) = compiler
                .remove_unused_code_cache
                .summaries
                .get_mut(&function)
            {
                if slot.resolved.is_some() && slot.summary.outer_vars != summary.outer_vars {
                    slot.resolved = None;
                }
                slot.summary = summary;
                slot.validated_epoch = commit_epoch;
            } else {
                compiler
                    .remove_unused_code_cache
                    .summaries
                    .insert(function, SummarySlot::new(summary, commit_epoch));
            }
        }
    }

    /// Rust-only (performance divergence): bottom-up propagation of `required_pinned_props`: each
    /// recorder strips properties that its own body unconditionally pins (`direct_pinned_props`)
    /// before propagating remaining requirements to its nearest live enclosing recorder. Since
    /// `rec.outer < idx`, reverse order visits every nested recorder before its enclosing
    /// recorders.
    fn propagate_required_pinned_props(recorders: &mut [LeafRecorder]) {
        let mut direct_set: LookupSet<u32> = LookupSet::default();
        for idx in (0..recorders.len()).rev() {
            if recorders[idx].aborted || recorders[idx].required_pinned_props.is_empty() {
                continue;
            }
            if !recorders[idx].direct_pinned_props.is_empty() {
                if recorders[idx].direct_pinned_props.len() <= 16 {
                    let (req, direct) = {
                        let rec = &mut recorders[idx];
                        (&mut rec.required_pinned_props, &rec.direct_pinned_props)
                    };
                    req.retain(|prop_id| !direct.contains(prop_id));
                } else {
                    direct_set.clear();
                    for &id in &recorders[idx].direct_pinned_props {
                        direct_set.insert(id);
                    }
                    recorders[idx]
                        .required_pinned_props
                        .retain(|prop_id| !direct_set.contains(prop_id));
                }
            }
            let mut outer = recorders[idx].outer;
            while outer != NO_LEAF && recorders[outer as usize].aborted {
                outer = recorders[outer as usize].outer;
            }
            if outer != NO_LEAF && !recorders[idx].required_pinned_props.is_empty() {
                let req = recorders[idx].required_pinned_props.clone();
                let outer_rec = &mut recorders[outer as usize];
                for prop_id in req {
                    outer_rec.record_required_pinned(prop_id);
                }
            }
        }
    }

    fn propagate_outer_reqs(recorders: &mut [LeafRecorder]) {
        for idx in (0..recorders.len()).rev() {
            if recorders[idx].aborted || recorders[idx].outer_vars.is_empty() {
                continue;
            }
            let mut to_prop: Vec<(VarId, NodeId, u16)> = Vec::new();
            for &mut (var, node, ref mut flags, vdepth) in &mut recorders[idx].outer_vars {
                if (*flags & OUTER_UNCOND_MARK) != 0 {
                    *flags &= !OUTER_REQUIRES_NON_REMOVABLE;
                }
                if (*flags & OUTER_REQUIRES_NON_REMOVABLE) != 0 {
                    to_prop.push((var, node, vdepth));
                }
            }
            if to_prop.is_empty() {
                continue;
            }
            let mut outer = recorders[idx].outer;
            while outer != NO_LEAF && recorders[outer as usize].aborted {
                outer = recorders[outer as usize].outer;
            }
            if outer != NO_LEAF {
                let outer_rec = &mut recorders[outer as usize];
                for (var, node, vdepth) in to_prop {
                    if (vdepth as i32) < outer_rec.fparam_depth {
                        if let Some(i) = outer_rec.record_outer_var(var, node, vdepth as i32) {
                            outer_rec.outer_vars[i].2 |= OUTER_REQUIRES_NON_REMOVABLE;
                        } else {
                            outer_rec.clear_buffers();
                            break;
                        }
                    }
                }
            }
        }
    }

    fn build_staged_summary(
        sr: &StagedRecorder<VarId>,
        outer_vars: &[(VarId, NodeId, u8, u16)],
        outer_vars_map: &LookupMap<VarId, u32>,
    ) -> Option<Box<StagedSummary>> {
        Self::build_staged_summary_generic(
            sr,
            |var| {
                let idx = if !outer_vars_map.is_empty() {
                    *outer_vars_map.get(&var)? as usize
                } else {
                    outer_vars.iter().position(|e| e.0 == var)?
                };
                (idx <= STAGED_OUTER_IDX_MASK as usize).then_some(idx as u16)
            },
            outer_vars.len(),
            &[],
            false,
            &[],
            &[],
            &[],
            0,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn build_staged_summary_generic<V: Copy + Eq>(
        sr: &StagedRecorder<V>,
        mut lookup_outer: impl FnMut(V) -> Option<u16>,
        outer_len: usize,
        fallback_local_decls: &[(u32, NodeId, bool)],
        dead_props_enabled: bool,
        unsafe_dead_props: &[u32],
        dead_req_pinned: &[u32],
        dead_req_outers: &[u16],
        dead_req_polyfills: u128,
    ) -> Option<Box<StagedSummary>> {
        let num_gates = sr.gate_spans.len();
        if num_gates == 0 {
            return None;
        }

        // O(N) counting-bucket grouping of flat event logs by gate index.
        let mut pin_offsets = vec![0u32; num_gates + 1];
        for &(g, _) in &sr.pinned_events {
            pin_offsets[g as usize + 1] += 1;
        }
        for i in 1..=num_gates {
            pin_offsets[i] += pin_offsets[i - 1];
        }
        let mut pin_cursor = pin_offsets[..num_gates].to_vec();
        let mut pin_buckets = vec![0u32; sr.pinned_events.len()];
        for &(g, prop_id) in &sr.pinned_events {
            let dst = &mut pin_cursor[g as usize];
            pin_buckets[*dst as usize] = prop_id;
            *dst += 1;
        }

        let mut outer_offsets = if sr.outer_events.is_empty() {
            Vec::new()
        } else {
            let mut off = vec![0u32; num_gates + 1];
            for &(g, _, _) in &sr.outer_events {
                off[g as usize + 1] += 1;
            }
            for i in 1..=num_gates {
                off[i] += off[i - 1];
            }
            off
        };
        let mut outer_buckets: Vec<(V, u8)> = Vec::new();
        if !sr.outer_events.is_empty() {
            let mut cur = outer_offsets[..num_gates].to_vec();
            outer_buckets.resize(sr.outer_events.len(), (sr.outer_events[0].1, 0));
            for &(g, var, flag) in &sr.outer_events {
                let dst = &mut cur[g as usize];
                outer_buckets[*dst as usize] = (var, flag);
                *dst += 1;
            }
        }

        let mut poly_offsets = if sr.poly_events.is_empty() {
            Vec::new()
        } else {
            let mut off = vec![0u32; num_gates + 1];
            for &(g, _, _) in &sr.poly_events {
                off[g as usize + 1] += 1;
            }
            for i in 1..=num_gates {
                off[i] += off[i - 1];
            }
            off
        };
        let mut poly_buckets: Vec<(NodeId, u128)> = Vec::new();
        if !sr.poly_events.is_empty() {
            let mut cur = poly_offsets[..num_gates].to_vec();
            poly_buckets.resize(sr.poly_events.len(), (sr.poly_events[0].1, 0));
            for &(g, node, bit) in &sr.poly_events {
                let dst = &mut cur[g as usize];
                poly_buckets[*dst as usize] = (node, bit);
                *dst += 1;
            }
        }

        let mut gate_req_poly = if sr.req_poly_events.is_empty() {
            Vec::new()
        } else {
            let mut v = vec![0u128; num_gates];
            for &(g, bit) in &sr.req_poly_events {
                v[g as usize] |= bit;
            }
            v
        };
        let mut fallback_branch_fns: Vec<(u16, NodeId)> = Vec::new();
        for &(g, fn_node) in &sr.fallback_events {
            if g == 0 {
                fallback_branch_fns.push((0, fn_node));
            }
        }
        let mut fallback_branch_locals: Vec<(u16, NodeId, bool)> = Vec::new();
        for &(g, decl_name, set_fn_class) in fallback_local_decls {
            if g == 0 {
                fallback_branch_locals.push((0, decl_name, set_fn_class));
            }
        }

        let mut branches: Vec<StagedBranchMeta> = Vec::with_capacity(num_gates.min(64));
        let mut req_props: Vec<u32> = Vec::new();
        let mut pinned_props: Vec<u32> = Vec::new();
        let mut outer_var_indices: Vec<u16> = Vec::new();
        let mut polyfill_ref_nodes: Vec<(NodeId, u128)> = Vec::new();
        let mut branch_req_polyfills: Vec<u128> = Vec::new();
        let mut any_req_poly = false;

        // Gate 0 (unconditional root).
        let root_pins = &pin_buckets[pin_offsets[0] as usize..pin_offsets[1] as usize];
        let mut root_pinned_set: LookupSet<u32> = LookupSet::with_capacity(root_pins.len());
        let root_pin_start = pinned_props.len() as u32;
        for &prop_id in root_pins {
            if root_pinned_set.insert(prop_id) {
                pinned_props.push(prop_id);
            }
        }
        let root_pin_len = (pinned_props.len() as u32) - root_pin_start;

        // 0 = absent in root, 1 = present without mark, 2 = present with OUTER_MARK_NOT_REMOVABLE.
        let mut root_outer_state = vec![0u8; outer_len];
        let root_outer_start = outer_var_indices.len() as u32;
        if !outer_offsets.is_empty() {
            let mut root_outer_order: Vec<u16> = Vec::new();
            for &(var, flags) in
                &outer_buckets[outer_offsets[0] as usize..outer_offsets[1] as usize]
            {
                let idx = lookup_outer(var)?;
                let mark = (flags & OUTER_MARK_NOT_REMOVABLE) != 0;
                let state = &mut root_outer_state[idx as usize];
                if *state == 0 {
                    root_outer_order.push(idx);
                }
                let next_state = if mark { 2 } else { 1 };
                if next_state > *state {
                    *state = next_state;
                }
            }
            for idx in root_outer_order {
                let encoded = if root_outer_state[idx as usize] == 2 {
                    idx | STAGED_OUTER_MARK_BIT
                } else {
                    idx
                };
                outer_var_indices.push(encoded);
            }
        }
        let root_outer_len =
            u16::try_from(outer_var_indices.len() - root_outer_start as usize).ok()?;

        let root_poly_start = polyfill_ref_nodes.len() as u32;
        if !poly_offsets.is_empty() {
            for &(node, bit) in &poly_buckets[poly_offsets[0] as usize..poly_offsets[1] as usize] {
                if !polyfill_ref_nodes[root_poly_start as usize..]
                    .iter()
                    .any(|&(n, _)| n == node)
                {
                    polyfill_ref_nodes.push((node, bit));
                }
            }
        }
        let root_poly_len =
            u16::try_from(polyfill_ref_nodes.len() - root_poly_start as usize).ok()?;

        let root_req_poly = gate_req_poly.first().copied().unwrap_or(0);
        if root_req_poly != 0 {
            any_req_poly = true;
        }
        branch_req_polyfills.push(root_req_poly);
        branches.push(StagedBranchMeta {
            req_start: 0,
            pin_start: root_pin_start,
            pin_len: root_pin_len,
            outer_start: root_outer_start,
            poly_start: root_poly_start,
            req_len: 0,
            outer_len: root_outer_len,
            poly_len: root_poly_len,
        });

        let mut gate_has_dead = if dead_props_enabled && !sr.dead_prop_events.is_empty() {
            let mut v = vec![false; num_gates];
            for &(g, _, _, _) in &sr.dead_prop_events {
                v[g as usize] = true;
            }
            v
        } else {
            Vec::new()
        };
        let mut gate_to_branch = if dead_props_enabled && !sr.dead_prop_events.is_empty() {
            vec![0u16; num_gates]
        } else {
            Vec::new()
        };
        let mut branch_pin_dedup: LookupSet<u32> = LookupSet::default();
        let mut branch_outer_dedup: Vec<(u16, bool)> = Vec::new();
        for g in 1..num_gates {
            let g_req = sr.gate_req(g as u32);
            let g_pins = &pin_buckets[pin_offsets[g] as usize..pin_offsets[g + 1] as usize];
            let g_req_poly = gate_req_poly.get(g).copied().unwrap_or(0) & !root_req_poly;
            let has_outer = !outer_offsets.is_empty() && outer_offsets[g] < outer_offsets[g + 1];
            let has_poly = !poly_offsets.is_empty() && poly_offsets[g] < poly_offsets[g + 1];
            let has_fb = !sr.fallback_events.is_empty()
                && sr.fallback_events.iter().any(|&(fg, _)| fg as usize == g);
            let has_dead = gate_has_dead.get(g).copied().unwrap_or(false);
            if g_pins.is_empty()
                && !has_outer
                && !has_poly
                && g_req_poly == 0
                && !has_fb
                && !has_dead
            {
                continue;
            }

            let pin_start = pinned_props.len() as u32;
            if !g_pins.is_empty() {
                if g_pins.len() <= 8 {
                    for &prop_id in g_pins {
                        if !root_pinned_set.contains(&prop_id)
                            && g_req.binary_search(&prop_id).is_err()
                            && !pinned_props[pin_start as usize..].contains(&prop_id)
                        {
                            pinned_props.push(prop_id);
                        }
                    }
                } else {
                    branch_pin_dedup.clear();
                    for &prop_id in g_pins {
                        if !root_pinned_set.contains(&prop_id)
                            && g_req.binary_search(&prop_id).is_err()
                            && branch_pin_dedup.insert(prop_id)
                        {
                            pinned_props.push(prop_id);
                        }
                    }
                }
            }
            let pin_len = (pinned_props.len() as u32) - pin_start;

            let outer_start = outer_var_indices.len() as u32;
            if has_outer {
                branch_outer_dedup.clear();
                for &(var, flags) in
                    &outer_buckets[outer_offsets[g] as usize..outer_offsets[g + 1] as usize]
                {
                    let idx = lookup_outer(var)?;
                    let mark = (flags & OUTER_MARK_NOT_REMOVABLE) != 0;
                    if let Some(entry) = branch_outer_dedup.iter_mut().find(|e| e.0 == idx) {
                        entry.1 |= mark;
                    } else {
                        branch_outer_dedup.push((idx, mark));
                    }
                }
                for &(idx, mark) in &branch_outer_dedup {
                    let root_s = root_outer_state[idx as usize];
                    if root_s == 2 || (!mark && root_s == 1) {
                        continue;
                    }
                    let encoded = if mark {
                        idx | STAGED_OUTER_MARK_BIT
                    } else {
                        idx
                    };
                    outer_var_indices.push(encoded);
                }
            }
            let outer_len = u16::try_from(outer_var_indices.len() - outer_start as usize).ok()?;

            let poly_start = polyfill_ref_nodes.len() as u32;
            if has_poly {
                for &(node, bit) in
                    &poly_buckets[poly_offsets[g] as usize..poly_offsets[g + 1] as usize]
                {
                    if !polyfill_ref_nodes[poly_start as usize..]
                        .iter()
                        .any(|&(n, _)| n == node)
                    {
                        polyfill_ref_nodes.push((node, bit));
                    }
                }
            }
            let poly_len = u16::try_from(polyfill_ref_nodes.len() - poly_start as usize).ok()?;

            if pin_len == 0
                && outer_len == 0
                && poly_len == 0
                && g_req_poly == 0
                && !has_fb
                && !has_dead
            {
                continue;
            }
            if branches.len() >= u16::MAX as usize {
                return None;
            }
            let b_idx = branches.len() as u16;
            if has_dead {
                gate_to_branch[g] = b_idx;
            }
            if has_fb {
                for &(fg, fn_node) in &sr.fallback_events {
                    if fg as usize == g {
                        fallback_branch_fns.push((b_idx, fn_node));
                    }
                }
                for &(lg, decl_name, set_fn_class) in fallback_local_decls {
                    if lg as usize == g {
                        fallback_branch_locals.push((b_idx, decl_name, set_fn_class));
                    }
                }
            }
            let req_start = req_props.len() as u32;
            let req_len = u16::try_from(g_req.len()).ok()?;
            req_props.extend_from_slice(g_req);
            if g_req_poly != 0 {
                any_req_poly = true;
            }
            branch_req_polyfills.push(g_req_poly);
            branches.push(StagedBranchMeta {
                req_start,
                pin_start,
                pin_len,
                outer_start,
                poly_start,
                req_len,
                outer_len,
                poly_len,
            });
        }
        let _ = (
            &mut outer_offsets,
            &mut poly_offsets,
            &mut gate_req_poly,
            &mut gate_has_dead,
        );

        let fallbacks = (!fallback_branch_fns.is_empty()).then(|| {
            Box::new(StagedFallbacks {
                branch_fns: fallback_branch_fns.into_boxed_slice(),
                local_decls: fallback_branch_locals.into_boxed_slice(),
            })
        });
        let dead_props = dead_props_enabled.then(|| {
            let sites: Box<[DeadPropSite]> = sr
                .dead_prop_events
                .iter()
                .map(|&(g, prop_id, kind, node)| DeadPropSite {
                    prop_id,
                    parent_branch: if g == 0 {
                        0
                    } else {
                        gate_to_branch[g as usize]
                    },
                    kind,
                    node,
                })
                .collect();
            Box::new(StagedDeadProps {
                sites,
                unsafe_props: unsafe_dead_props.into(),
                require_pinned: dead_req_pinned.into(),
                require_outers: dead_req_outers.into(),
                require_polyfills: dead_req_polyfills,
            })
        });

        Some(Box::new(StagedSummary {
            branches: branches.into_boxed_slice(),
            req_props: req_props.into_boxed_slice(),
            pinned_props: pinned_props.into_boxed_slice(),
            outer_var_indices: outer_var_indices.into_boxed_slice(),
            polyfill_ref_nodes: polyfill_ref_nodes.into_boxed_slice(),
            branch_req_polyfills: any_req_poly.then(|| branch_req_polyfills.into_boxed_slice()),
            fallbacks,
            dead_props,
        }))
    }

    pub(super) fn verify_staged_summary(
        compiler: &AbstractCompiler,
        function: NodeId,
        summary: &LeafFunctionSummary,
        staged: &StagedSummary,
    ) {
        let all_pinned: LookupSet<u32> = staged.pinned_props.iter().copied().collect();
        for &prop_id in &summary.pinned_props {
            assert!(
                all_pinned.contains(&prop_id),
                "CLOSURE_RS_RUC_STAGED=verify: staged summary missing pinned prop {} for {}",
                prop_id,
                function.to_string(compiler)
            );
        }
        let req_allowed: LookupSet<u32> = summary
            .required_pinned_props
            .iter()
            .copied()
            .chain(staged.pinned_props.iter().copied())
            .collect();
        for &prop_id in &staged.req_props {
            assert!(
                req_allowed.contains(&prop_id),
                "CLOSURE_RS_RUC_STAGED=verify: staged req_prop {} not in required/root for {}",
                prop_id,
                function.to_string(compiler)
            );
        }
        let mut marked_outer = vec![false; summary.outer_vars.len()];
        let mut seen_outer = vec![false; summary.outer_vars.len()];
        for &encoded in &staged.outer_var_indices {
            let idx = (encoded & STAGED_OUTER_IDX_MASK) as usize;
            seen_outer[idx] = true;
            if (encoded & STAGED_OUTER_MARK_BIT) != 0 {
                marked_outer[idx] = true;
            }
        }
        for (idx, &(_, flags)) in summary.outer_vars.iter().enumerate() {
            assert!(
                seen_outer[idx],
                "CLOSURE_RS_RUC_STAGED=verify: outer var {} missing from staged summary of {}",
                idx,
                function.to_string(compiler)
            );
            if (flags & OUTER_MARK_NOT_REMOVABLE) != 0 {
                assert!(
                    marked_outer[idx],
                    "CLOSURE_RS_RUC_STAGED=verify: marked outer var {} missing mark in staged summary of {}",
                    idx,
                    function.to_string(compiler)
                );
            }
        }
    }

    /// Rust-only: `CLOSURE_RS_RUC_CACHE=verify`, the summary a hit would have replayed against
    /// the one recorded now by traversing the function. The order of the outer vars may differ
    /// (a nested summary replays the vars of its continuations where the function is reached).
    /// A polyfill the kept summary relied on that is not registered where the function is
    /// reached now (an earlier run removed it) leaves no mark in the new recording: a reference
    /// to its name is an ordinary reference then, as it is for a replay.
    fn verify_same_summary(
        compiler: &AbstractCompiler,
        function: NodeId,
        expected: &LeafFunctionSummary,
        fresh: &LeafFunctionSummary,
    ) {
        let set = |ids: &[u32]| ids.iter().copied().collect::<IndexSet<u32>>();
        let expected_poly = (expected.required_used_polyfills | expected.polyfill_replay_bits)
            & fresh.polyfill_mask;
        let fresh_poly = fresh.required_used_polyfills | fresh.polyfill_replay_bits;
        let poly_match = if expected.polyfill_conservative {
            // Parallel prefill cannot evaluate `is_disjoint_from_iterator` or full guard
            // flow for every polyfill reference, so its `required_used_polyfills` may
            // conservatively be a superset of `fresh`.
            (fresh_poly & !expected_poly) == 0
        } else {
            expected_poly == fresh_poly
        };
        let outer_match = expected.outer_vars.len() == fresh.outer_vars.len() && {
            let mut fresh_map: LookupMap<&JsString, u8> =
                LookupMap::with_capacity(fresh.outer_vars.len());
            for &(node, flags) in &fresh.outer_vars {
                fresh_map.insert(node.get_string_ref(compiler), flags);
            }
            fresh_map.len() == fresh.outer_vars.len()
                && expected.outer_vars.iter().all(|&(node, exp_f)| {
                    let Some(&fresh_f) = fresh_map.get(node.get_string_ref(compiler)) else {
                        return false;
                    };
                    let exact_bits = OUTER_MARK_NOT_REMOVABLE | OUTER_REQUIRES_NO_FN_CLASS;
                    if (exp_f & exact_bits) != (fresh_f & exact_bits) {
                        return false;
                    }
                    let exp_req = (exp_f & OUTER_REQUIRES_NON_REMOVABLE) != 0;
                    let fresh_req = (fresh_f & OUTER_REQUIRES_NON_REMOVABLE) != 0;
                    // `expected` may conservatively retain `OUTER_REQUIRES_NON_REMOVABLE` when a
                    // nested summary hid that a local var of `function` unconditionally triggered
                    // `OUTER_UNCOND_MARK` in the fresh non-cached recording, never the reverse.
                    exp_req == fresh_req || (exp_req && (fresh_f & OUTER_UNCOND_MARK) != 0)
                })
        };
        let same = expected.parent == fresh.parent
            && expected.name_value_used == fresh.name_value_used
            && expected.name_non_local == fresh.name_non_local
            && (!expected.name_non_local
                || (expected.outer_vars[0].0 == fresh.outer_vars[0].0
                    && (expected.outer_vars[0].1 & !OUTER_META_MASK)
                        == (fresh.outer_vars[0].1 & !OUTER_META_MASK)))
            && expected.flags == fresh.flags
            && (fresh.polyfill_mask & !expected.polyfill_mask) == 0
            && poly_match
            && outer_match
            && set(&expected.pinned_props) == set(&fresh.pinned_props)
            && set(&expected.required_pinned_props) == set(&fresh.required_pinned_props);
        assert!(
            same,
            "RemoveUnusedCode: the summary of {} differs from a new recording\nkept outer {:?} pinned {:?} required {:?} parent {:?} name ({}, {}) flags {:#x} polyfills {:#x} of {:#x}\nnew  outer {:?} pinned {:?} required {:?} parent {:?} name ({}, {}) flags {:#x} polyfills {:#x} of {:#x}",
            function.to_string(compiler),
            expected.outer_vars,
            expected.pinned_props,
            expected.required_pinned_props,
            expected.parent,
            expected.name_value_used,
            expected.name_non_local,
            expected.flags,
            expected.required_used_polyfills,
            expected.polyfill_mask,
            fresh.outer_vars,
            fresh.pinned_props,
            fresh.required_pinned_props,
            fresh.parent,
            fresh.name_value_used,
            fresh.name_non_local,
            fresh.flags,
            fresh.required_used_polyfills,
            fresh.polyfill_mask
        );
    }

    /// Rust-only (performance divergence): whether `removeUnreferencedFunctionArgs` could delete
    /// the last parameter of `function` whatever its vars: an empty destructuring pattern (under a
    /// default value or rest). A hit on a summary skips `removeUnreferencedFunctionArgs`, which
    /// changes nothing for a function whose parameter vars are not removable (or are marked
    /// unused and followed by another parameter): it stops at the last parameter (a default
    /// value with side effects, a pattern with children or a var it may not remove), and marks
    /// no parameter. Getting the var of a parameter there has no effect on the pass any more.
    fn trailing_parameter_is_empty_pattern(ast: &Ast, function: NodeId) -> bool {
        let Some(mut param) = NodeUtil::get_function_parameters(ast, function).get_last_child(ast)
        else {
            return false;
        };
        if param.is_default_value(ast) {
            param = param.get_first_child(ast).unwrap();
        }
        if param.is_rest(ast) {
            param = param.get_first_child(ast).unwrap();
        }
        param.is_destructuring_pattern(ast) && !param.has_children(ast)
    }

    fn collect_guarded_usages(&mut self, compiler: &mut AbstractCompiler, root: NodeId) {
        self.collect_guarded_usages_deferring(compiler, root, false);
    }

    /// `collect_guarded_usages`; with `defer`, the isolated functions without kept usages are left
    /// out until a usage in them is asked about (`is_guarded_polyfill_use`).
    fn collect_guarded_usages_deferring(
        &mut self,
        compiler: &mut AbstractCompiler,
        root: NodeId,
        defer: bool,
    ) {
        if !*USE_LEAF_CACHE {
            self.polyfill_usage_finder
                .traverse_only_guarded(compiler, root, &mut |_, usage| {
                    // port: RemoveUnusedCode#storePolyfill
                    self.guarded_usages.insert(usage.node());
                });
            return;
        }
        // Rust-only (performance divergence): the pass runs many times, and most functions do
        // not change between two runs.
        let mut found = Vec::new();
        self.polyfill_usage_finder.traverse_only_guarded_cached(
            compiler,
            root,
            |compiler| &mut compiler.remove_unused_code_cache.guarded_polyfill_usages,
            defer.then_some(&mut self.deferred_guard_functions),
            &mut |_, usage| found.push(usage.node()),
        );
        if *VERIFY_GUARD_CACHE && !defer {
            let mut expected = Vec::new();
            self.polyfill_usage_finder
                .traverse_only_guarded(compiler, root, &mut |_, usage| {
                    expected.push(usage.node());
                });
            assert!(
                found == expected,
                "guarded polyfill usages from the cache differ from a full traversal"
            );
        }
        // port: RemoveUnusedCode#storePolyfill
        for node in found {
            self.guarded_usages.insert(node);
        }
    }

    /// Rust-only (performance divergence): O(depth) conservative screener matching
    /// `GuardedCallback` + `PolyfillUsageFinder` in a normalized AST. Returns `false` only when
    /// `n` cannot possibly be intrinsically guarded (`Context::safe == false`) and no ancestor
    /// conditional (`AND`/`OR`/`COALESCE`/`HOOK`/`IF`/`OPTCHAIN_*`) or preceding abrupt `IF`
    /// statement in an ancestor `BLOCK`/`SCRIPT` can register a guard for `n`'s name/property,
    /// avoiding full-script / giant-IIFE `PolyfillUsageFinder` traversals for unguarded polyfill
    /// references.
    fn can_node_be_guarded_polyfill_use(
        compiler: &AbstractCompiler,
        script: NodeId,
        n: NodeId,
    ) -> bool {
        Self::can_node_be_guarded_polyfill_use_ast(
            &compiler.ast,
            compiler.get_coding_convention(),
            Some(script),
            n,
            usize::MAX,
        )
    }

    /// Rust-only (performance divergence): pure `&Ast` version of
    /// [`Self::can_node_be_guarded_polyfill_use`] usable both during traversal and from
    /// `parallel_leaf` worker threads. When `script` is `None`, walks up to the enclosing `SCRIPT`.
    /// `max_block_sibs` caps preceding-sibling scans in enclosing `BLOCK`/`SCRIPT` nodes
    /// (conservatively returning `true` when exceeded so leaf witness recording stays O(1) inside
    /// giant module IIFEs).
    pub(super) fn can_node_be_guarded_polyfill_use_ast(
        ast: &Ast,
        cc: &dyn crate::coding_convention::CodingConvention,
        script: Option<NodeId>,
        n: NodeId,
        max_block_sibs: usize,
    ) -> bool {
        let target = n.get_string_ref(ast);
        if target.as_units().contains(&u16::from(b'.')) {
            return true;
        }
        if let Some(p) = n.get_parent(ast)
            && matches!(
                p.get_token(ast),
                Token::TYPEOF | Token::NOT | Token::EQ | Token::NE | Token::SHEQ | Token::SHNE
            )
        {
            return true;
        }
        let mut path_buf = [n; 48];
        let mut path_len = 0usize;
        let mut cur = Some(n);
        let mut reached_script = false;
        while let Some(node) = cur {
            if path_len == path_buf.len() {
                return true;
            }
            path_buf[path_len] = node;
            path_len += 1;
            if Some(node) == script || (script.is_none() && node.is_script(ast)) {
                reached_script = true;
                break;
            }
            cur = node.get_parent(ast);
        }
        if !reached_script {
            return true;
        }
        let path = &mut path_buf[..path_len];
        path.reverse();

        let mut safe = false;
        for win in path.windows(2) {
            let parent = win[0];
            let child = win[1];
            let first = parent.get_first_child(ast) == Some(child);
            safe = match parent.get_token(ast) {
                Token::CAST => safe,
                Token::COMMA => {
                    if parent.get_last_child(ast) == Some(child) {
                        safe
                    } else {
                        true
                    }
                }
                Token::AND | Token::HOOK => {
                    if first {
                        true
                    } else {
                        safe
                    }
                }
                Token::OR | Token::COALESCE => {
                    if first {
                        false
                    } else {
                        safe
                    }
                }
                Token::IF | Token::INSTANCEOF | Token::ASSIGN => first,
                Token::TYPEOF | Token::NOT | Token::EQ | Token::NE | Token::SHEQ | Token::SHNE => {
                    true
                }
                Token::CALL => {
                    !first
                        && (cc.is_property_test_function(ast, parent)
                            || parent.get_first_child(ast).is_some_and(|callee| {
                                callee.is_name(ast) && {
                                    let s = callee.get_string_ref(ast);
                                    s == "String" || s == "Boolean"
                                }
                            }))
                }
                Token::ROOT => false,
                Token::OPTCHAIN_CALL | Token::OPTCHAIN_GETELEM | Token::OPTCHAIN_GETPROP => {
                    first && parent.is_optional_chain_start(ast)
                }
                _ => false,
            };
        }
        if safe {
            return true;
        }

        fn subtree_may_register_guard(ast: &Ast, root: NodeId, target: &JsString) -> bool {
            let mut stack = [root; 32];
            let mut sp = 1usize;
            while sp > 0 {
                sp -= 1;
                let node = stack[sp];
                match node.get_token(ast) {
                    Token::NAME => {
                        let s = node.get_string_ref(ast);
                        if s == target || s.as_units().contains(&u16::from(b'.')) {
                            return true;
                        }
                    }
                    Token::GETPROP | Token::OPTCHAIN_GETPROP
                        if node.get_string_ref(ast) == target =>
                    {
                        return true;
                    }
                    _ => {}
                }
                let mut ch = node.get_first_child(ast);
                while let Some(c) = ch {
                    if sp == stack.len() {
                        return true;
                    }
                    stack[sp] = c;
                    sp += 1;
                    ch = c.get_next(ast);
                }
            }
            false
        }

        fn if_has_direct_abrupt(ast: &Ast, if_node: NodeId) -> bool {
            let Some(cond) = if_node.get_first_child(ast) else {
                return false;
            };
            let mut branch = cond.get_next(ast);
            while let Some(b) = branch {
                let tok = b.get_token(ast);
                if tok == Token::RETURN || tok == Token::THROW {
                    return true;
                }
                if tok == Token::BLOCK {
                    let mut st = b.get_first_child(ast);
                    while let Some(s) = st {
                        let st_tok = s.get_token(ast);
                        if st_tok == Token::RETURN || st_tok == Token::THROW {
                            return true;
                        }
                        st = s.get_next(ast);
                    }
                }
                branch = b.get_next(ast);
            }
            false
        }

        for win in path.windows(2) {
            let parent = win[0];
            let child = win[1];
            match parent.get_token(ast) {
                Token::AND
                | Token::OR
                | Token::COALESCE
                | Token::HOOK
                | Token::IF
                | Token::OPTCHAIN_CALL
                | Token::OPTCHAIN_GETELEM
                | Token::OPTCHAIN_GETPROP => {
                    if let Some(first) = parent.get_first_child(ast)
                        && first != child
                        && subtree_may_register_guard(ast, first, target)
                    {
                        return true;
                    }
                }
                Token::BLOCK | Token::SCRIPT => {
                    let mut sib = child.get_previous(ast);
                    let mut steps = 0usize;
                    while let Some(s) = sib {
                        if steps >= max_block_sibs {
                            return true;
                        }
                        steps += 1;
                        if s.is_if(ast)
                            && if_has_direct_abrupt(ast, s)
                            && let Some(cond) = s.get_first_child(ast)
                            && subtree_may_register_guard(ast, cond, target)
                        {
                            return true;
                        }
                        sib = s.get_previous(ast);
                    }
                }
                _ => {}
            }
        }
        false
    }

    fn is_guarded_polyfill_use(&mut self, compiler: &mut AbstractCompiler, n: NodeId) -> bool {
        let guard_fast = *GUARD_FAST_MODE;
        let mut fast_screened_unguarded = false;
        if guard_fast != GuardFastMode::Off
            && self.pending_guard_scripts.is_some()
            && let Some(script) = NodeUtil::get_enclosing_script(compiler, n)
            && !Self::can_node_be_guarded_polyfill_use(compiler, script, n)
        {
            if guard_fast == GuardFastMode::On {
                return false;
            }
            fast_screened_unguarded = true;
        }
        let defer = *DEFER_GUARDED_FUNCTIONS;
        if let Some(pending) = &mut self.pending_guard_scripts
            && !pending.is_empty()
            && let Some(script) = NodeUtil::get_enclosing_script(compiler, n)
            && pending.swap_remove(&script)
        {
            self.collect_guarded_usages_deferring(compiler, script, defer);
            if defer && *VERIFY_GUARD_CACHE {
                let mut expected = IndexSet::default();
                self.polyfill_usage_finder.traverse_only_guarded(
                    compiler,
                    script,
                    &mut |_, usage| {
                        expected.insert(usage.node());
                    },
                );
                self.verify_guarded_usages.insert(script, expected);
            }
        }
        // Rust-only (performance divergence): a left-out function holding `n` is traversed now,
        // outermost first (the functions in it were not reached).
        while !self.deferred_guard_functions.is_empty() {
            let mut outermost = None;
            let mut node = Some(n);
            while let Some(current) = node {
                if self.deferred_guard_functions.contains(&current) {
                    outermost = Some(current);
                }
                node = current.get_parent(compiler);
            }
            let Some(function) = outermost else {
                break;
            };
            self.deferred_guard_functions.swap_remove(&function);
            self.collect_guarded_usages_deferring(compiler, function, true);
        }
        let guarded = self.guarded_usages.contains(&n);
        if fast_screened_unguarded {
            assert!(
                !guarded,
                "CLOSURE_RS_RUC_GUARD_FAST=verify: screener missed guarded polyfill usage {}",
                n.to_string(compiler)
            );
        }
        if let Some(script) = NodeUtil::get_enclosing_script(compiler, n)
            && let Some(expected) = self.verify_guarded_usages.get(&script)
        {
            assert!(
                guarded == expected.contains(&n),
                "guarded polyfill usages with left-out functions differ from a full traversal"
            );
        }
        guarded
    }

    // port: RemoveUnusedCode#removeIndependentlyRemovableProperties
    fn remove_independently_removable_properties(&mut self, compiler: &mut AbstractCompiler) {
        if self.use_dense_props {
            let order = std::mem::take(&mut self.unpinned_prop_order);
            for prop_id in order {
                let idx = prop_id as usize;
                if self.pinned_prop_ids[idx] || self.removables_by_prop_id[idx].is_empty() {
                    continue;
                }
                let rems = std::mem::take(&mut self.removables_by_prop_id[idx]);
                for &removable in rems.as_slice() {
                    self.removable_remove(compiler, removable);
                }
            }
            return;
        }
        for prop_name in self.removables_for_property_names.key_set() {
            let record = RemovalLogRecord::for_property(prop_name.clone());
            self.removal_log
                .as_mut()
                .unwrap()
                .log(&mut || record.get(compiler));
            for removable in self.removables_for_property_names.get(&prop_name) {
                self.removable_remove(compiler, removable);
            }
        }
    }

    /// Traverses everything in the current scope and marks variables that are referenced.
    ///
    /// During traversal, we identify subtrees that will only be referenced if their enclosing
    /// variables are referenced. Instead of traversing those subtrees, we create a continuation
    /// for them, and traverse them lazily.
    // port: RemoveUnusedCode#traverseNode
    fn traverse_node(&mut self, compiler: &mut AbstractCompiler, n: NodeId, scope: ScopeId) {
        let r#type = n.get_token(compiler);
        match r#type {
            Token::CATCH => self.traverse_catch(compiler, n, scope),
            Token::FUNCTION => {
                {
                    // If this function is a removable var, then create a continuation
                    // for it instead of traversing immediately.
                    if NodeUtil::is_function_declaration(compiler, n) {
                        let var_info = self.traverse_name_node(
                            compiler,
                            n.get_first_child(compiler).unwrap(),
                            scope,
                        );
                        let function_declaration = RemovableBuilder::new()
                            .add_continuation(Continuation::new(n, scope))
                            .build_function_declaration(self, compiler, n);
                        self.var_info_add_removable(compiler, var_info, function_declaration);
                        if n.get_parent(compiler).unwrap().is_export(compiler) {
                            self.var_info_set_is_explicitly_not_removable(
                                compiler,
                                var_info,
                                |_| "exported class".to_string(),
                            );
                        }
                    } else {
                        self.traverse_function(compiler, n, scope);
                    }
                }
            }
            Token::ASSIGN => self.traverse_assign(compiler, n, scope),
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
            | Token::ASSIGN_MOD => self.traverse_compound_assign(compiler, n, scope),
            Token::INC | Token::DEC => self.traverse_increment_or_decrement_op(compiler, n, scope),
            Token::CALL | Token::OPTCHAIN_CALL => self.traverse_call(compiler, n, scope),
            Token::SWITCH_BODY | Token::BLOCK => {
                // This case if for if there are let and const variables in block scopes.
                // Otherwise other variables will be hoisted up into the global scope and already
                // be handled.
                let child_scope = if NodeUtil::creates_block_scope(compiler, n) {
                    self.scope_creator.create_scope(compiler, n, Some(scope))
                } else {
                    scope
                };
                self.traverse_children(compiler, n, child_scope)
            }
            Token::MODULE_BODY => {
                self.abort_active_leaf();
                let module_scope = self.scope_creator.create_scope(compiler, n, Some(scope));
                self.traverse_children(compiler, n, module_scope)
            }
            Token::CLASS => self.traverse_class(compiler, n, scope),
            Token::CLASS_MEMBERS => self.traverse_class_members(compiler, n, scope),
            Token::ARRAY_PATTERN | Token::PARAM_LIST => {
                self.traverse_indirect_assignment_list(compiler, n, scope)
            }
            Token::OBJECT_PATTERN => self.traverse_object_pattern(compiler, n, scope),
            Token::OBJECTLIT => self.traverse_object_literal(compiler, n, scope),
            Token::FOR => self.traverse_vanilla_for(compiler, n, scope),
            Token::FOR_IN | Token::FOR_OF | Token::FOR_AWAIT_OF => {
                self.traverse_enhanced_for(compiler, n, scope)
            }
            Token::LET | Token::CONST | Token::VAR => {
                // for-loop cases are handled by custom traversal methods.
                check_state!(NodeUtil::is_statement(compiler, n));
                self.traverse_declaration_statement(compiler, n, scope);
            }
            Token::INSTANCEOF => self.traverse_instanceof(compiler, n, scope),
            Token::NAME => {
                // The only cases that should reach this point are parameter declarations and
                // references to names. The name node does not have children in these cases.
                check_state!(!n.has_children(compiler));
                let parent = n.get_parent(compiler).unwrap();
                // the parameter declaration is not a read of the name
                if !parent.is_param_list(compiler) {
                    // var|let|const name;
                    // are handled at a higher level.
                    check_state!(!NodeUtil::is_name_declaration(compiler, Some(parent)));
                    // function name() {}
                    // class name() {}
                    // handled at a higher level
                    check_state!(
                        !((parent.is_function(compiler) || parent.is_class(compiler))
                            && parent.get_first_child(compiler) == Some(n))
                    );
                    if parent.is_in(compiler) && n.is_private_identifier(compiler) {
                        // In `#x in o`, `#x` is a NAME node representing a private property (not
                        // a variable in `scope`); pin the property name so the declaration of
                        // `#x` is kept, and skip variable lookup.
                        self.mark_property_name_as_pinned_node(compiler, n);
                        return;
                    }
                    let var_info = self.traverse_name_node(compiler, n, scope);
                    if self.active_leaf != NO_LEAF || self.var_info_is_removable(var_info) {
                        self.var_info_set_is_explicitly_not_removable(compiler, var_info, |ast| {
                            format!("reference found: {}", n.get_location(ast))
                        });
                    }
                }
            }
            Token::GETPROP | Token::OPTCHAIN_GETPROP => {
                self.traverse_normal_or_opt_chain_get_prop(compiler, n, scope)
            }
            _ => self.traverse_children(compiler, n, scope),
        }
    }

    // port: RemoveUnusedCode#traverseInstanceof
    fn traverse_instanceof(
        &mut self,
        compiler: &mut AbstractCompiler,
        instanceof_node: NodeId,
        scope: ScopeId,
    ) {
        check_argument!(
            instanceof_node.is_instance_of(compiler),
            "%s",
            instanceof_node.to_string(compiler)
        );
        let lhs = instanceof_node.get_first_child(compiler).unwrap();
        let rhs = lhs.get_next(compiler).unwrap();
        self.traverse_node(compiler, lhs, scope);
        if rhs.is_name(compiler) {
            let var_info = self.traverse_name_node(compiler, rhs, scope);
            let builder = RemovableBuilder::new();
            let removable = builder.build_instanceof_name(self, compiler, instanceof_node);
            self.var_info_add_removable(compiler, var_info, removable);
        } else {
            self.traverse_node(compiler, rhs, scope);
        }
    }

    /// Traverse `expr.prop` or `expr?.prop`.
    ///
    /// Note that this method is called only for RHS nodes. Property references that are being
    /// assigned to are handled by the logic traversing their parent (e.g. ASSIGN) node.
    ///
    /// The primary purpose of this method is to make sure the property reference is correctly
    /// recorded.
    // port: RemoveUnusedCode#traverseNormalOrOptChainGetProp
    fn traverse_normal_or_opt_chain_get_prop(
        &mut self,
        compiler: &mut AbstractCompiler,
        get_prop: NodeId,
        scope: ScopeId,
    ) {
        check_state!(
            NodeUtil::is_normal_or_opt_chain_get_prop(compiler, get_prop),
            "%s",
            get_prop.to_string(compiler)
        );
        let object_node = get_prop.get_first_child(compiler).unwrap();
        let prop_ref = get_prop.get_string_ref(compiler);
        if self.active_leaf != NO_LEAF {
            self.note_prop_access_in_leaves(prop_ref);
        }
        if self.polyfill_hash_mask & (1u64 << (prop_ref.hash_bits_u32() & 63)) != 0
            && self.polyfills.contains_key(prop_ref)
        {
            let mut any_removable = false;
            for info in self.polyfills.get(prop_ref) {
                if self.polyfill_infos[info.0].is_removable {
                    any_removable = true;
                    self.polyfill_info_consider_possible_reference(compiler, info, get_prop);
                }
            }
            if !any_removable && self.active_leaf != NO_LEAF {
                let key = get_prop.get_string(compiler);
                let mut any_could_match = false;
                let mut all_could_match = true;
                for info in self.polyfills.get(&key) {
                    let matches = match &self.polyfill_infos[info.0].kind {
                        PolyfillInfoKind::Global | PolyfillInfoKind::StaticProperty { .. } => true,
                        PolyfillInfoKind::PrototypeProperty {
                            polyfill_owner_name,
                        } => {
                            !(self.disambiguate_properties
                                && self.polyfill_usage_finder.is_disjoint_from_iterator(
                                    compiler,
                                    get_prop,
                                    Some(polyfill_owner_name),
                                ))
                        }
                    };
                    if matches {
                        any_could_match = true;
                    } else {
                        all_could_match = false;
                    }
                }
                if any_could_match {
                    let bit = compiler.remove_unused_code_cache.polyfill_bit(&key);
                    self.record_required_polyfill(bit);
                    if self.use_polyfill_summary_refs()
                        && all_could_match
                        && let Some(bit) = bit
                        && self.any_active_leaf_missing_polyfill_witness(bit)
                        && !Self::can_node_be_guarded_polyfill_use_ast(
                            &compiler.ast,
                            compiler.get_coding_convention(),
                            None,
                            get_prop,
                            2048,
                        )
                    {
                        self.record_polyfill_witness_in_leaves(get_prop, bit, true, false);
                    }
                }
            }
        }

        // Rust-only (performance divergence): when `object_node` is neither `this` nor
        // `*.prototype`, both the result-used/accessor branch and the final fallback branch perform
        // the exact same `mark_property_name_as_pinned_node` + `traverse_node(object_node)`, so
        // skip `is_expression_result_used` and `consider_for_accessor_side_effects`.
        let obj_tok = object_node.get_token(compiler);
        if obj_tok != Token::THIS
            && !((obj_tok == Token::GETPROP || obj_tok == Token::OPTCHAIN_GETPROP)
                && object_node.get_string_ref(compiler) == &*PROTOTYPE_JS_STR)
        {
            self.mark_property_name_as_pinned_node(compiler, get_prop);
            self.traverse_node(compiler, object_node, scope);
            return;
        }

        if NodeUtil::is_expression_result_used(compiler, get_prop)
            || self.consider_for_accessor_side_effects(
                compiler,
                get_prop,
                PropertyAccessKind::GETTER_ONLY,
            )
        {
            // must record as reference to the property and continue traversal.
            self.mark_property_name_as_pinned_node(compiler, get_prop);
            if obj_tok != Token::THIS {
                self.traverse_node(compiler, object_node, scope);
            }
        } else if obj_tok == Token::THIS {
            // This is probably the declaration of a class field in a constructor.
            // /** @private {number} */
            // this.propName;
            // We don't want to consider this a real usage that should prevent removal.
            let builder = RemovableBuilder::new().set_is_this_dot_property_reference(true);
            let removable = builder.build_unused_read_reference(self, compiler, get_prop, get_prop);
            self.consider_for_independent_removal(compiler, removable);
        } else if is_dot_prototype(compiler, object_node) {
            if self.active_leaf != NO_LEAF {
                self.note_prop_access_in_leaves(&PROTOTYPE_JS_STR);
            }
            // (objExpression).prototype.propName;
            let mut builder = RemovableBuilder::new().set_is_prototype_dot_property_reference(true);
            let obj_expression = object_node.get_first_child(compiler).unwrap();
            if obj_expression.is_name(compiler) {
                // name.prototype.propName;
                let var_info = self.traverse_name_node(compiler, obj_expression, scope);
                let removable =
                    builder.build_unused_read_reference(self, compiler, get_prop, get_prop);
                self.var_info_add_removable(compiler, var_info, removable);
            } else {
                // (objExpression).prototype.propName;
                if self.may_have_side_effects(compiler, obj_expression) {
                    self.traverse_node(compiler, obj_expression, scope);
                } else {
                    builder = builder.add_continuation(Continuation::new(obj_expression, scope));
                }
                let removable =
                    builder.build_unused_read_reference(self, compiler, get_prop, get_prop);
                self.consider_for_independent_removal(compiler, removable);
            }
        } else {
            // TODO(bradfordcsmith): add removal of `varName.propName;`
            self.mark_property_name_as_pinned_node(compiler, get_prop);
            self.traverse_node(compiler, object_node, scope);
        }
    }

    // TODO(b/137380742): Combine with `traverseCompoundAssign`.
    // port: RemoveUnusedCode#traverseIncrementOrDecrementOp
    fn traverse_increment_or_decrement_op(
        &mut self,
        compiler: &mut AbstractCompiler,
        inc_or_dec_op: NodeId,
        scope: ScopeId,
    ) {
        check_argument!(
            inc_or_dec_op.is_inc(compiler) || inc_or_dec_op.is_dec(compiler),
            "%s",
            inc_or_dec_op.to_string(compiler)
        );
        let arg = inc_or_dec_op.get_only_child(compiler);
        if NodeUtil::is_expression_result_used(compiler, inc_or_dec_op) {
            // If expression result is used, then this expression is definitely not removable.
            self.traverse_node(compiler, arg, scope);
        } else if arg.is_get_prop(compiler) {
            if self.active_leaf != NO_LEAF {
                self.note_prop_access_in_leaves(arg.get_string_ref(&compiler.ast));
            }
            let get_prop_obj = arg.get_first_child(compiler).unwrap();

            if self.consider_for_accessor_side_effects(
                compiler,
                arg,
                PropertyAccessKind::GETTER_AND_SETTER,
            ) {
                self.traverse_node(compiler, get_prop_obj, scope); // Don't re-traverse the GETPROP as a read.
            } else if get_prop_obj.is_this(compiler) {
                // this.propName++
                let builder = RemovableBuilder::new().set_is_this_dot_property_reference(true);
                let removable =
                    builder.build_inc_or_dep_op(self, compiler, inc_or_dec_op, arg, None);
                self.consider_for_independent_removal(compiler, removable);
            } else if is_dot_prototype(compiler, get_prop_obj) {
                if self.active_leaf != NO_LEAF {
                    self.note_prop_access_in_leaves(&PROTOTYPE_JS_STR);
                }
                // someExpression.prototype.propName++
                let expr_obj = get_prop_obj.get_first_child(compiler).unwrap();
                let mut builder =
                    RemovableBuilder::new().set_is_prototype_dot_property_reference(true);
                if expr_obj.is_name(compiler) {
                    // varName.prototype.propName++
                    let var_info = self.traverse_name_node(compiler, expr_obj, scope);
                    let removable =
                        builder.build_inc_or_dep_op(self, compiler, inc_or_dec_op, arg, None);
                    self.var_info_add_removable(compiler, var_info, removable);
                } else {
                    // (someExpression).prototype.propName++
                    let mut to_preserve = None;
                    if self.may_have_side_effects(compiler, expr_obj) {
                        to_preserve = Some(expr_obj);
                        self.traverse_node(compiler, expr_obj, scope);
                    } else {
                        builder = builder.add_continuation(Continuation::new(expr_obj, scope));
                    }
                    let removable = builder.build_inc_or_dep_op(
                        self,
                        compiler,
                        inc_or_dec_op,
                        arg,
                        to_preserve,
                    );
                    self.consider_for_independent_removal(compiler, removable);
                }
            } else {
                // someExpression.propName++ is not removable except in the cases covered above
                self.traverse_node(compiler, arg, scope);
            }
        } else {
            // TODO(bradfordcsmith): varName++ should be removable if varName is otherwise unused
            self.traverse_node(compiler, arg, scope);
        }
    }

    // TODO(b/137380742): Combine with `traverseIncrementOrDecrement`.
    // port: RemoveUnusedCode#traverseCompoundAssign
    fn traverse_compound_assign(
        &mut self,
        compiler: &mut AbstractCompiler,
        compound_assign_node: NodeId,
        scope: ScopeId,
    ) {
        // We'll allow removal of compound assignment to a `this` property as long as the result
        // of the assignment is unused.
        // e.g. `this.prop += 3;`

        // NOTE: Some history here, as there were questions about "why is 'this' special".  The
        // "remove unused properties" is not a general property removal algorithm.  It only
        // removes unreferenced properties that are part of class definitions.  "SomeClass.prop +=
        // 3" and "SomeClass.prototype.prop += 3" could so be candidates but they aren't
        // considered here.

        let target_node = compound_assign_node.get_first_child(compiler).unwrap();
        let value_node = compound_assign_node.get_last_child(compiler).unwrap();
        if target_node.is_get_prop(compiler) {
            if self.active_leaf != NO_LEAF {
                self.note_prop_access_in_leaves(target_node.get_string_ref(&compiler.ast));
            }
            if self.consider_for_accessor_side_effects(
                compiler,
                target_node,
                PropertyAccessKind::GETTER_AND_SETTER,
            ) {
                let target_obj = target_node.get_first_child(compiler).unwrap();
                self.traverse_node(compiler, target_obj, scope); // Don't re-traverse the GETPROP as a read.
                self.traverse_node(compiler, value_node, scope);
            } else if target_node
                .get_first_child(compiler)
                .unwrap()
                .is_this(compiler)
                && !NodeUtil::is_expression_result_used(compiler, compound_assign_node)
            {
                let mut builder = RemovableBuilder::new().set_is_this_dot_property_reference(true);
                builder =
                    self.traverse_removable_assign_value(compiler, value_node, builder, scope);
                let removable = builder.build_named_property_assign(
                    self,
                    compiler,
                    compound_assign_node,
                    target_node,
                );
                self.consider_for_independent_removal(compiler, removable);
            } else {
                self.traverse_node(compiler, target_node, scope);
                self.traverse_node(compiler, value_node, scope);
            }
        } else {
            self.traverse_node(compiler, target_node, scope);
            self.traverse_node(compiler, value_node, scope);
        }
    }

    // port: RemoveUnusedCode#traverseNameNode
    fn traverse_name_node(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        scope: ScopeId,
    ) -> VarInfoId {
        // Rust-only: the name is read in place, copied only for a polyfill
        // (performance divergence).
        let name_ref = n.get_string_ref(compiler);
        if self.polyfill_hash_mask & (1u64 << (name_ref.hash_bits_u32() & 63)) != 0
            && self.polyfills.contains_key(name_ref)
        {
            let name = n.get_string(compiler);
            let mut any_removable = false;
            for info in self.polyfills.get(&name) {
                if self.polyfill_infos[info.0].is_removable {
                    any_removable = true;
                    self.polyfill_info_consider_possible_reference(compiler, info, n);
                }
            }
            if !any_removable && self.active_leaf != NO_LEAF {
                let mut any_global = false;
                let mut all_global = true;
                for id in self.polyfills.get(&name) {
                    if matches!(self.polyfill_infos[id.0].kind, PolyfillInfoKind::Global) {
                        any_global = true;
                    } else {
                        all_global = false;
                    }
                }
                if any_global {
                    let bit = compiler.remove_unused_code_cache.polyfill_bit(&name);
                    self.record_required_polyfill(bit);
                    if self.use_polyfill_summary_refs()
                        && all_global
                        && let Some(bit) = bit
                        && self.any_active_leaf_missing_polyfill_witness(bit)
                        && !Self::can_node_be_guarded_polyfill_use_ast(
                            &compiler.ast,
                            compiler.get_coding_convention(),
                            None,
                            n,
                            2048,
                        )
                    {
                        self.record_polyfill_witness_in_leaves(n, bit, true, false);
                    }
                }
            }
        }

        // Rust-only (performance divergence): zero-clone 2-entry MRU cache backed by per-scope
        // `replay_scope_tables` avoids repeated scope-chain walks, `get_var_info`, and `JsString`
        // refcount churn during serial traversal of large functions and global scope.
        if self.can_cache_var_lookup {
            let name_ref = n.get_string_ref(&compiler.ast);
            if let Some((cached_scope, cached_node, cached_var, cached_vi, cached_depth)) =
                self.last_name_lookup[0]
                && cached_scope == scope
                && cached_node.get_string_ref(&compiler.ast) == name_ref
            {
                if self.active_leaf != NO_LEAF {
                    let _ = self.record_outer_var_in_leaves_known(
                        cached_var,
                        cached_depth,
                        false,
                        n,
                        0,
                    );
                }
                return cached_vi;
            }
            if let Some((cached_scope, cached_node, cached_var, cached_vi, cached_depth)) =
                self.last_name_lookup[1]
                && cached_scope == scope
                && cached_node.get_string_ref(&compiler.ast) == name_ref
            {
                self.last_name_lookup.swap(0, 1);
                if self.active_leaf != NO_LEAF {
                    let _ = self.record_outer_var_in_leaves_known(
                        cached_var,
                        cached_depth,
                        false,
                        n,
                        0,
                    );
                }
                return cached_vi;
            }
            let scope_slot = if self.replay_scope_last.0 == Some(scope) {
                Some(self.replay_scope_last.1)
            } else if let Some(&s_idx) = self.replay_scope_idx.get(&scope) {
                self.replay_scope_last = (Some(scope), s_idx);
                Some(s_idx)
            } else {
                None
            };
            if let Some(s_idx) = scope_slot
                && let Some(&(var, var_info, depth)) =
                    self.replay_scope_tables[s_idx].vars.get(name_ref)
            {
                self.last_name_lookup[1] = self.last_name_lookup[0];
                self.last_name_lookup[0] = Some((scope, n, var, var_info, depth));
                if self.active_leaf != NO_LEAF {
                    let _ = self.record_outer_var_in_leaves_known(var, depth, false, n, 0);
                }
                return var_info;
            }
            let var = self.get_var_for_name_node(compiler, n, scope);
            let var_info = self.traverse_var(compiler, var);
            let is_arg = var.is_arguments(compiler);
            let depth = var.get_scope(compiler).get_depth(compiler);
            if !is_arg && !var.is_implicit(compiler) {
                self.last_name_lookup[1] = self.last_name_lookup[0];
                self.last_name_lookup[0] = Some((scope, n, var, var_info, depth));
                if let Some(s_idx) = scope_slot {
                    self.replay_scope_tables[s_idx]
                        .vars
                        .insert(n.get_string(&compiler.ast), (var, var_info, depth));
                }
            }
            if self.active_leaf != NO_LEAF {
                let _ = self.record_outer_var_in_leaves_known(var, depth, is_arg, n, 0);
            }
            return var_info;
        }

        let var = self.get_var_for_name_node(compiler, n, scope);
        let var_info = self.traverse_var(compiler, var);
        self.record_outer_var_in_leaves(compiler, var, n);
        var_info
    }

    // port: RemoveUnusedCode#traverseCall
    fn traverse_call(
        &mut self,
        compiler: &mut AbstractCompiler,
        call_node: NodeId,
        scope: ScopeId,
    ) {
        let callee = call_node.get_first_child(compiler).unwrap();
        let first_arg = callee.get_next(compiler);
        let callee_tok = callee.get_token(compiler);

        if let Some(property_name_node) = first_arg
            && property_name_node.is_string_lit(compiler)
            && compiler
                .get_coding_convention()
                .is_property_rename_function(compiler, callee)
        {
            self.mark_property_name_as_pinned_node(compiler, property_name_node);
            self.traverse_children(compiler, call_node, scope);
        } else if callee_tok == Token::GETPROP
            && callee.get_string_ref(compiler).as_units().len() == 16
            && NodeUtil::is_object_define_properties_definition(compiler, call_node)
        {
            // TODO(bradfordcsmith): Should also handle Object.create() and
            // Object.defineProperty().
            self.traverse_object_define_properties_call(compiler, call_node, scope);
        } else if is_jscomp_create_data_property_call(compiler, callee, call_node) {
            self.traverse_jscomp_create_data_property_call(compiler, call_node, scope);
        } else if self.remove_unused_polyfills && is_jscomp_polyfill(compiler, callee) {
            self.abort_active_leaf();
            if self.deferred_active_count > 0 || self.staged_active_count > 0 {
                self.flush_deferred_before_polyfill(compiler);
            }
            let first_arg = first_arg.unwrap();
            let mut polyfill_name = first_arg.get_string(compiler).to_string_lossy();
            if callee
                .get_string(compiler)
                .ends_with("polyfillTypedArrayMethod")
            {
                polyfill_name = format!("TypedArray.prototype.{polyfill_name}");
            }
            let info = self.create_polyfill_info(compiler, call_node, scope, &polyfill_name);
            let key = self.polyfill_infos[info.0].key.clone();
            if self.can_use_leaf_cache && !self.polyfill_mask_overflow {
                if let Some(bit) = compiler.remove_unused_code_cache.polyfill_bit(&key) {
                    self.current_polyfill_mask |= bit;
                    self.removable_polyfill_mask |= bit;
                    if matches!(
                        &self.polyfill_infos[info.0].kind,
                        PolyfillInfoKind::PrototypeProperty { polyfill_owner_name }
                            if polyfill_owner_name == "Iterator"
                    ) {
                        compiler.remove_unused_code_cache.iterator_polyfill_bits |= bit;
                    } else if matches!(&self.polyfill_infos[info.0].kind, PolyfillInfoKind::Global)
                    {
                        compiler.remove_unused_code_cache.global_polyfill_bits |= bit;
                    }
                } else {
                    self.polyfill_mask_overflow = true;
                }
            }
            self.polyfill_hash_mask |= 1u64 << (key.hash_bits_u32() & 63);
            self.polyfills.put(key, info);
            // Only traverse the callee (to mark it as used).  The arguments may be traversed
            // later.
            self.traverse_node(compiler, callee, scope);
        } else if ((callee_tok == Token::GETPROP
            && callee.get_string_ref(compiler).as_units().len() == 9)
            || (callee_tok == Token::NAME
                && callee.get_string_ref(compiler).as_units().len() == 14))
            && first_arg.is_some_and(|a| a.is_name(compiler))
            && call_node.has_two_children(compiler)
            && NodeUtil::is_goog_weak_usage_call(compiler, call_node)
        {
            // goog.weakUsage() should have exactly one argument, and it should be either a name
            // or a qualified name (this is checked in ProcessClosurePrimitives.java).
            //
            // If it is a qualified name, then we do not attempt to remove it at this time (see
            // condition above). We rely on CollapseProperties to turn qualified names into simple
            // names where possible.

            // Mark this call as removable if the var is not otherwise referenced.
            let var_info = self.traverse_name_node(
                compiler,
                call_node.get_second_child(compiler).unwrap(),
                scope,
            );
            let builder = RemovableBuilder::new();
            let removable = builder.build_weak_usage_call(self, compiler, call_node);
            self.var_info_add_removable(compiler, var_info, removable);

            // We need to traverse the goog.weakUsage function itself (to mark it as used, in case
            // our usage of it is not removed).
            self.traverse_node(
                compiler,
                call_node.get_first_child(compiler).unwrap(),
                scope,
            );
        } else {
            let parent = call_node.get_parent(compiler).unwrap();
            let mut class_var_name: Option<JsString> = None;
            let mut class_defining_call = false;

            // A call that is a statement unto itself or the left side of a comma expression might
            // be a call to a known method for doing class setup
            // e.g. $jscomp.inherits(Class, BaseClass) or goog.addSingletonGetter(Class)
            // Such methods never have meaningful return values, so we won't look for them in
            // other contexts
            if parent.is_expr_result(compiler)
                || (parent.is_comma(compiler)
                    && parent.get_first_child(compiler) == Some(call_node))
            {
                let subclass_relationship = compiler
                    .get_coding_convention()
                    .get_classes_defined_by_call(compiler, call_node);
                if let Some(subclass_relationship) = subclass_relationship {
                    // e.g. goog.inherits(DerivedClass, BaseClass);
                    // NOTE: DerivedClass and BaseClass must be QNames. Otherwise
                    // getClassesDefinedByCall() will return null.
                    class_var_name = Some(subclass_relationship.subclass_name);
                    class_defining_call = true;
                } else {
                    // Look for calls to addSingletonGetter calls.
                    class_var_name = compiler
                        .get_coding_convention()
                        .get_singleton_getter_class_name(compiler, call_node);
                }
            }

            let mut class_var: Option<VarId> = None;
            if let Some(class_var_name) = &class_var_name
                && NodeUtil::is_valid_simple_name(class_var_name)
            {
                class_var = Some(check_not_null!(
                    scope.get_var(compiler, class_var_name.clone()),
                    "%s",
                    class_var_name
                ));
            }

            match class_var {
                Some(class_var) if class_var.is_global(compiler) => {
                    let mut builder = RemovableBuilder::new();
                    let mut child = call_node.get_first_child(compiler);
                    while let Some(c) = child {
                        builder = builder.add_continuation(Continuation::new(c, scope));
                        child = c.get_next(compiler);
                    }
                    let var_info = self.traverse_var(compiler, class_var);
                    let removable = builder.build_class_setup_call_with_class_defining_call(
                        self,
                        compiler,
                        call_node,
                        class_defining_call,
                    );
                    self.var_info_add_removable(compiler, var_info, removable);
                }
                _ => {
                    // The call we are traversing does not modify a class definition,
                    // or the class is not specified with a simple variable name,
                    // or the variable name is not global.
                    // TODO(bradfordcsmith): It would be more correct to check whether the class
                    // name references a known constructor and expand to allow QNames.
                    self.traverse_children(compiler, call_node, scope);
                }
            }
        }
    }

    /// Traverses `$jscomp.createDataProperty(targetObject, key, value)`.
    ///
    /// When the call result is unused and `key`/`value` are not spreads,
    /// `$jscomp.createDataProperty` only defines an own data property on `targetObject`. The call
    /// is therefore safe to remove if `targetObject` is either an unreferenced local variable
    /// (enforced by `ClassSetupCall#preventsRemovalOfVariableWithNonLocalValueOrPrototype`) or a
    /// fresh object literal that cannot escape, as long as side effects in `targetObject`, `key`,
    /// and `value` are preserved.
    // port: RemoveUnusedCode#traverseJscompCreateDataPropertyCall
    fn traverse_jscomp_create_data_property_call(
        &mut self,
        compiler: &mut AbstractCompiler,
        call_node: NodeId,
        scope: ScopeId,
    ) {
        let callee = call_node.get_first_child(compiler).unwrap();
        let target_object = callee.get_next(compiler).unwrap();
        let key = target_object.get_next(compiler).unwrap();
        let value = key.get_next(compiler).unwrap();

        if !NodeUtil::is_expression_result_used(compiler, call_node)
            && (target_object.is_name(compiler) || target_object.is_object_lit(compiler))
            && !key.is_spread(compiler)
            && !value.is_spread(compiler)
        {
            let mut builder = RemovableBuilder::new();
            if target_object.is_name(compiler) {
                let var_info = self.traverse_name_node(compiler, target_object, scope);
                builder = builder.add_continuation(Continuation::new(callee, scope));
                for arg in [key, value] {
                    if self.may_have_side_effects(compiler, arg) {
                        self.traverse_node(compiler, arg, scope);
                    } else {
                        builder = builder.add_continuation(Continuation::new(arg, scope));
                    }
                }
                let removable = builder.build_class_setup_call(self, compiler, call_node);
                self.var_info_add_removable(compiler, var_info, removable);
            } else {
                // InlineVariables may inline `var obj = {};` into
                // `$jscomp.createDataProperty({}, k, v)`. Since the call's return value is unused,
                // the freshly created object literal cannot escape and the call is dead aside from
                // any side effects in its arguments.
                self.abort_active_leaf();
                for arg in [target_object, key, value] {
                    if self.may_have_side_effects(compiler, arg) {
                        self.traverse_node(compiler, arg, scope);
                    }
                }
                let removable = builder.build_class_setup_call(self, compiler, call_node);
                self.unconditional_removals.push(removable);
            }
        } else {
            self.traverse_children(compiler, call_node, scope);
        }
    }

    /// Traverse `Object.defineProperties(someObject, propertyDefinitions);`.
    // port: RemoveUnusedCode#traverseObjectDefinePropertiesCall
    fn traverse_object_define_properties_call(
        &mut self,
        compiler: &mut AbstractCompiler,
        call_node: NodeId,
        scope: ScopeId,
    ) {
        // First child is Object.defineProperties or some equivalent of it.
        let callee = call_node.get_first_child(compiler).unwrap();
        let target_object = call_node.get_second_child(compiler).unwrap();
        let property_definitions = target_object.get_next(compiler).unwrap();

        if (target_object.is_name(compiler) || is_name_dot_prototype(compiler, target_object))
            && !NodeUtil::is_expression_result_used(compiler, call_node)
        {
            // NOTE: Object.defineProperties() returns its first argument, so if its return value
            // is used that counts as a use of the targetObject.
            let name_node = if target_object.is_name(compiler) {
                target_object
            } else {
                if self.active_leaf != NO_LEAF {
                    self.note_prop_access_in_leaves(&PROTOTYPE_JS_STR);
                }
                target_object.get_first_child(compiler).unwrap()
            };
            let var_info = self.traverse_name_node(compiler, name_node, scope);
            let mut builder = RemovableBuilder::new();
            // TODO(bradfordcsmith): Is it really necessary to traverse the callee
            // (aka. Object.defineProperties)?
            builder = builder.add_continuation(Continuation::new(callee, scope));
            if self.may_have_side_effects(compiler, property_definitions) {
                self.traverse_node(compiler, property_definitions, scope);
            } else {
                builder = builder.add_continuation(Continuation::new(property_definitions, scope));
            }
            let removable = builder.build_class_setup_call(self, compiler, call_node);
            self.var_info_add_removable(compiler, var_info, removable);
        } else {
            // TODO(bradfordcsmith): Is it really necessary to traverse the callee
            // (aka. Object.defineProperties)?
            self.traverse_node(compiler, callee, scope);
            self.traverse_node(compiler, target_object, scope);
            self.traverse_node(compiler, property_definitions, scope);
        }
    }

    /// Traverse the object literal passed as the second argument to
    /// `Object.defineProperties()`.
    // port: RemoveUnusedCode#traverseObjectDefinePropertiesLiteral
    fn traverse_object_define_properties_literal(
        &mut self,
        compiler: &mut AbstractCompiler,
        property_definitions: NodeId,
        scope: ScopeId,
    ) {
        let mut property = property_definitions.get_first_child(compiler);
        while let Some(p) = property {
            if p.is_quoted_string_key(compiler) {
                if self.active_leaf != NO_LEAF {
                    self.note_prop_access_in_leaves(p.get_string_ref(&compiler.ast));
                }
                // Quoted property name counts as a reference to the property and protects it from
                // removal.
                self.mark_property_name_as_pinned_node(compiler, p);
                self.traverse_node(compiler, p.get_only_child(compiler), scope);
            } else if p.is_string_key(compiler) {
                if self.active_leaf != NO_LEAF {
                    self.note_prop_access_in_leaves(p.get_string_ref(&compiler.ast));
                }
                let definition = p.get_only_child(compiler);
                if self.may_have_side_effects(compiler, definition) {
                    self.traverse_node(compiler, definition, scope);
                } else {
                    let removable = RemovableBuilder::new()
                        .add_continuation(Continuation::new(definition, scope))
                        .build_object_define_properties_definition(self, compiler, p);
                    self.consider_for_independent_removal(compiler, removable);
                }
            } else {
                // TODO(bradfordcsmith): Maybe report error for anything other than a computed
                // property, since getters, setters, and methods don't make much sense in this
                // context.
                self.traverse_node(compiler, p, scope);
            }
            property = p.get_next(compiler);
        }
    }

    // port: RemoveUnusedCode#getVarForNameNode
    fn get_var_for_name_node(
        &mut self,
        compiler: &mut AbstractCompiler,
        name_node: NodeId,
        scope: ScopeId,
    ) -> VarId {
        check_not_null!(
            scope.get_var_of_node(compiler, name_node),
            "%s",
            name_node.to_string(compiler)
        )
    }
}

/// Checks whether this is a recognizable call to $jscomp.createDataProperty(obj, key, value).
// port: RemoveUnusedCode#isJscompCreateDataPropertyCall
#[inline]
fn is_jscomp_create_data_property_call(ast: &Ast, callee: NodeId, call_node: NodeId) -> bool {
    match callee.get_token(ast) {
        Token::NAME => {
            // Need to work correctly after CollapseProperties.
            let name = callee.get_string_ref(ast);
            name.as_units().len() == 26
                && name == "$jscomp$createDataProperty"
                && call_node.is_call(ast)
                && call_node.has_x_children(ast, 4)
        }
        Token::GETPROP => {
            // Need to work correctly without CollapseProperties.
            let property_name = callee.get_string_ref(ast);
            property_name.as_units().len() == 18
                && property_name == "createDataProperty"
                && callee
                    .get_first_child(ast)
                    .is_some_and(|r| r.is_name(ast) && r.get_string_ref(ast) == "$jscomp")
                && call_node.is_call(ast)
                && call_node.has_x_children(ast, 4)
        }
        _ => false,
    }
}

/// Checks whether this is a recognizable call to $jscomp.polyfill.
// port: RemoveUnusedCode#isJscompPolyfill
#[inline]
fn is_jscomp_polyfill(ast: &Ast, n: NodeId) -> bool {
    // Reject calls whose first argument is not a `STRINGLIT` using hot `NodeLinks` alone before
    // indexing cold `ast.strings` (95%+ of calls have non-stringlit first args).
    let Some(first_arg) = n.get_next(ast) else {
        return false;
    };
    if !first_arg.is_string_lit(ast) {
        return false;
    }
    match n.get_token(ast) {
        Token::NAME => {
            // Need to work correctly after CollapseProperties.
            let name = n.get_string_ref(ast);
            let units = name.as_units();
            matches!(units.len(), 13 | 16 | 32)
                && units[0] == u16::from(b'$')
                && (name == "$jscomp$polyfill"
                    || name == "$jscomp$patch"
                    || name == "$jscomp$polyfillTypedArrayMethod")
        }
        Token::GETPROP => {
            // Need to work correctly without CollapseProperties.
            let property_name = n.get_string_ref(ast);
            let units = property_name.as_units();
            matches!(units.len(), 5 | 8 | 24)
                && units[0] == u16::from(b'p')
                && (property_name == "polyfill"
                    || property_name == "patch"
                    || property_name == "polyfillTypedArrayMethod")
                && n.get_first_child(ast).unwrap().is_name(ast)
                && n.get_first_child(ast).unwrap().get_string_ref(ast) == "$jscomp"
        }
        _ => false,
    }
}

/// True for `someExpression.prototype`.
// port: RemoveUnusedCode#isDotPrototype
#[inline]
fn is_dot_prototype(ast: &Ast, n: NodeId) -> bool {
    NodeUtil::is_normal_or_opt_chain_get_prop(ast, n) && n.get_string_ref(ast) == &*PROTOTYPE_JS_STR
}

// ---------------------------------------------------------------------------------------------
// Continuation
// ---------------------------------------------------------------------------------------------

/// Our progress in a traversal can be expressed completely as the current node and scope. The
/// continuation lets us save that information so that we can continue the traversal later.
// port: RemoveUnusedCode.Continuation
#[derive(Copy, Clone, Debug)]
struct Continuation {
    node: NodeId,
    scope: ScopeId,
    leaf_owner: u32,
    top_gate: u32,
    cond_mask: u64,
}

/// Most deferred values and most variables have at most one continuation or removable.
#[derive(Default)]
enum Pending<T> {
    #[default]
    Empty,
    One(T),
    Many(Vec<T>),
}

impl<T: Copy> Pending<T> {
    #[inline]
    fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }

    fn push(&mut self, value: T) {
        match self {
            Self::Empty => *self = Self::One(value),
            Self::One(first) => *self = Self::Many(vec![*first, value]),
            Self::Many(values) => values.push(value),
        }
    }

    fn as_slice(&self) -> &[T] {
        match self {
            Self::Empty => &[],
            Self::One(first) => std::slice::from_ref(first),
            Self::Many(values) => values,
        }
    }
}

impl Continuation {
    // port: RemoveUnusedCode.Continuation#Continuation
    fn new(node: NodeId, scope: ScopeId) -> Self {
        Self {
            node,
            scope,
            leaf_owner: NO_LEAF,
            top_gate: 0,
            cond_mask: 0,
        }
    }
}

impl RemoveUnusedCode {
    // port: RemoveUnusedCode.Continuation#apply
    fn continuation_apply(&mut self, compiler: &mut AbstractCompiler, continuation: Continuation) {
        let Continuation { node, scope, .. } = continuation;
        if node.is_function(compiler) {
            // Calling traverseNode here would create infinite recursion for a function
            // declaration
            self.traverse_function(compiler, node, scope);
        } else {
            self.traverse_node(compiler, node, scope);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Guava HashMultimap<String, V> over java.util.HashMap (Java iteration order)
// ---------------------------------------------------------------------------------------------

// The java.util.HashMap table behind JavaHashMultimap (hashing, resizing, bins), ported from
// OpenJDK (GPL-2.0 with the Classpath exception), is in its own file.
#[path = "remove_unused_code_jdk.rs"]
mod jdk;

/// Guava's `HashMultimap<String, V>`: keys iterate in the order of the backing
/// `java.util.HashMap` table (simulated bucket by bucket), values of a key in insertion order
/// (Java's per-key `HashSet` of identity-hashed objects has no fixed order).
struct JavaHashMultimap<V: Copy + Eq> {
    /// The `HashMap` table: each bin lists its keys in `next` order.
    table: Vec<Vec<JsString>>,
    /// `HashMap.threshold`.
    threshold: usize,
    /// The value collections, looked up by key (lookup only; order comes from `table`).
    values: LookupMap<JsString, Vec<V>>,
}

impl<V: Copy + Eq> JavaHashMultimap<V> {
    // port: HashMultimap#create
    fn create() -> Self {
        Self {
            table: Vec::new(),
            threshold: 0,
            values: LookupMap::default(),
        }
    }

    // port: HashMultimap#put
    fn put(&mut self, key: JsString, value: V) {
        if let Some(values) = self.values.get_mut(&key) {
            if !values.contains(&value) {
                values.push(value);
            }
            return;
        }
        self.values.insert(key.clone(), vec![value]);
        self.put_key(key);
    }

    // port: HashMultimap#containsKey
    #[inline]
    fn contains_key(&self, key: &JsString) -> bool {
        self.values.contains_key(key)
    }

    // port: HashMultimap#get
    fn get(&self, key: &JsString) -> Vec<V> {
        self.values.get(key).cloned().unwrap_or_default()
    }

    // port: HashMultimap#removeAll
    fn remove_all(&mut self, key: &JsString) -> Vec<V> {
        match self.values.remove(key) {
            None => Vec::new(),
            Some(values) => {
                self.remove_node(key);
                values
            }
        }
    }

    // port: HashMultimap#keySet
    fn key_set(&self) -> Vec<JsString> {
        self.table.iter().flatten().cloned().collect()
    }

    // port: HashMultimap#values
    fn values(&self) -> Vec<(JsString, V)> {
        let mut out = Vec::new();
        for key in self.table.iter().flatten() {
            for value in self.values.get(key).unwrap() {
                out.push((key.clone(), *value));
            }
        }
        out
    }

    /// `Iterator#remove` on `values()`: removes the value, and the key once it has none left.
    // port: AbstractMapBasedMultimap.Itr#remove
    fn remove_value(&mut self, key: &JsString, value: V) {
        let values = self.values.get_mut(key).unwrap();
        values.retain(|v| *v != value);
        if values.is_empty() {
            self.remove_all(key);
        }
    }
}

impl RemoveUnusedCode {
    // port: RemoveUnusedCode#traverseObjectLiteral
    fn traverse_object_literal(
        &mut self,
        compiler: &mut AbstractCompiler,
        object_literal: NodeId,
        scope: ScopeId,
    ) {
        check_argument!(
            object_literal.is_object_lit(compiler),
            "%s",
            object_literal.to_string(compiler)
        );
        // Is this an object literal that is assigned directly to a 'prototype' property?
        if is_assignment_to_prototype(compiler, object_literal.get_parent(compiler).unwrap()) {
            self.traverse_prototype_literal(compiler, object_literal, scope);
        } else if is_object_define_properties_second_argument(compiler, object_literal) {
            // TODO(bradfordcsmith): Consider restricting special handling of the properties
            // literal to cases where the target object is a known class, prototype, or this.
            self.traverse_object_define_properties_literal(compiler, object_literal, scope);
        } else {
            self.traverse_non_prototype_object_literal(compiler, object_literal, scope);
        }
    }

    // port: RemoveUnusedCode#traverseNonPrototypeObjectLiteral
    fn traverse_non_prototype_object_literal(
        &mut self,
        compiler: &mut AbstractCompiler,
        object_literal: NodeId,
        scope: ScopeId,
    ) {
        let mut property_node = object_literal.get_first_child(compiler);
        while let Some(p) = property_node {
            if p.is_string_key(compiler) {
                if self.active_leaf != NO_LEAF {
                    self.note_prop_access_in_leaves(p.get_string_ref(&compiler.ast));
                }
                // A property name in an object literal counts as a reference,
                // because of some reflection patterns.
                // Note that we are intentionally treating both quoted and unquoted keys as
                // references.
                self.mark_property_name_as_pinned_node(compiler, p);
                self.traverse_node(compiler, p.get_first_child(compiler).unwrap(), scope);
            } else {
                self.traverse_node(compiler, p, scope);
            }
            property_node = p.get_next(compiler);
        }
    }

    // port: RemoveUnusedCode#traversePrototypeLiteral
    fn traverse_prototype_literal(
        &mut self,
        compiler: &mut AbstractCompiler,
        object_literal: NodeId,
        scope: ScopeId,
    ) {
        let mut property_node = object_literal.get_first_child(compiler);
        while let Some(p) = property_node {
            if self.active_leaf != NO_LEAF && p.is_string_key(compiler) {
                self.note_prop_access_in_leaves(p.get_string_ref(&compiler.ast));
            }
            if p.is_computed_prop(compiler) || p.is_quoted_string_key(compiler) {
                self.traverse_children(compiler, p, scope);
            } else {
                let value_node = p.get_only_child(compiler);
                if self.may_have_side_effects(compiler, value_node) {
                    // TODO(bradfordcsmith): Ideally we should preserve the side-effect without
                    // keeping the property itself alive.
                    self.traverse_node(compiler, value_node, scope);
                } else {
                    // If we've come this far, we already know we're keeping the prototype literal
                    // itself, but we may be able to remove unreferenced properties in it.
                    let removable = RemovableBuilder::new()
                        .add_continuation(Continuation::new(value_node, scope))
                        .build_class_or_prototype_named_property(self, compiler, p);
                    self.consider_for_independent_removal(compiler, removable);
                }
            }
            property_node = p.get_next(compiler);
        }
    }

    // port: RemoveUnusedCode#traverseCatch
    fn traverse_catch(
        &mut self,
        compiler: &mut AbstractCompiler,
        catch_node: NodeId,
        scope: ScopeId,
    ) {
        let exception_name_node = catch_node.get_first_child(compiler).unwrap();
        let block = exception_name_node.get_next(compiler).unwrap();
        if exception_name_node.is_name(compiler) {
            // exceptionNameNode can be an empty node if not using a binding in 2019.
            let exception_var_info = self.traverse_name_node(compiler, exception_name_node, scope);
            self.var_info_set_is_explicitly_not_removable(compiler, exception_var_info, |_| {
                "catch variable".to_string()
            });
        } else {
            self.traverse_node(compiler, exception_name_node, scope);
        }
        self.traverse_node(compiler, block, scope);
    }

    // port: RemoveUnusedCode#traverseEnhancedFor
    fn traverse_enhanced_for(
        &mut self,
        compiler: &mut AbstractCompiler,
        enhanced_for: NodeId,
        scope: ScopeId,
    ) {
        let for_scope = self
            .scope_creator
            .create_scope(compiler, enhanced_for, Some(scope));
        // for (iterationTarget in|of collection) body;
        let iteration_target = enhanced_for.get_first_child(compiler).unwrap();
        let collection = iteration_target.get_next(compiler).unwrap();
        let body = collection.get_next(compiler).unwrap();
        if iteration_target.is_name(compiler) {
            // using previously-declared loop variable. e.g.
            // `for (varName of collection) {}`
            let var_info = self.traverse_name_node(compiler, iteration_target, for_scope);
            self.var_info_set_is_explicitly_not_removable(compiler, var_info, |_| {
                "for-of or for-in loop variable".to_string()
            });
        } else if NodeUtil::is_name_declaration(compiler, Some(iteration_target)) {
            // loop has const/var/let declaration
            let decl_node = iteration_target.get_only_child(compiler);
            if decl_node.is_destructuring_lhs(compiler) {
                // e.g.
                // `for (const [a, b] of pairList) {}`
                // destructuring is handled at a lower level
                // Note that destructuring assignments are always considered to set an unknown
                // value equivalent to what we set for the var name case above and below.
                // It isn't necessary to set the variable names as not removable, though, because
                // the thing that isn't removable is the destructuring pattern itself, which we
                // never remove.
                // TODO(bradfordcsmith): The need to explain all the above shows this should be
                // reworked.
                self.traverse_node(compiler, decl_node, for_scope);
            } else {
                // e.g.
                // `for (const varName of collection) {}`
                check_state!(decl_node.is_name(compiler));
                check_state!(!decl_node.has_children(compiler));
                // We can never remove the loop variable of a for-in or for-of loop, because it's
                // essential to loop syntax.
                let var_info = self.traverse_name_node(compiler, decl_node, for_scope);
                self.var_info_set_is_explicitly_not_removable(compiler, var_info, |_| {
                    "for-of or for-in loop variable".to_string()
                });
            }
        } else {
            // using some general LHS value e.g.
            // `for ([a, b] of collection) {}` destructuring with existing vars
            // `for (a.x of collection) {}` using a property as the loop var
            // TODO(bradfordcsmith): This should be considered a write if it's a property
            // reference.
            self.traverse_node(compiler, iteration_target, for_scope);
        }
        self.traverse_node(compiler, collection, for_scope);
        self.traverse_node(compiler, body, for_scope);
    }

    // port: RemoveUnusedCode#traverseVanillaFor
    fn traverse_vanilla_for(
        &mut self,
        compiler: &mut AbstractCompiler,
        for_node: NodeId,
        scope: ScopeId,
    ) {
        let for_scope = self
            .scope_creator
            .create_scope(compiler, for_node, Some(scope));
        let initialization = for_node.get_first_child(compiler).unwrap();
        let condition = initialization.get_next(compiler).unwrap();
        let update = condition.get_next(compiler).unwrap();
        let block = update.get_next(compiler).unwrap();
        if NodeUtil::is_name_declaration(compiler, Some(initialization)) {
            self.traverse_vanilla_for_name_declarations(compiler, initialization, for_scope);
        } else {
            self.traverse_node(compiler, initialization, for_scope);
        }
        self.traverse_node(compiler, condition, for_scope);
        self.traverse_node(compiler, update, for_scope);
        self.traverse_node(compiler, block, for_scope);
    }

    // port: RemoveUnusedCode#traverseVanillaForNameDeclarations
    fn traverse_vanilla_for_name_declarations(
        &mut self,
        compiler: &mut AbstractCompiler,
        name_declaration: NodeId,
        scope: ScopeId,
    ) {
        let mut child = name_declaration.get_first_child(compiler);
        while let Some(c) = child {
            if !c.is_name(compiler) {
                // TODO(bradfordcsmith): Customize handling of destructuring
                self.traverse_node(compiler, c, scope);
            } else {
                let name_node = c;
                let value_node: Option<NodeId> = c.get_first_child(compiler);
                let var_info = self.traverse_name_node(compiler, name_node, scope);
                match value_node {
                    None => {
                        let removable = RemovableBuilder::new()
                            .build_vanilla_for_name_declaration(self, compiler, name_node);
                        self.var_info_add_removable(compiler, var_info, removable);
                    }
                    Some(value_node) if self.may_have_side_effects(compiler, value_node) => {
                        // TODO(bradfordcsmith): Actually allow for removing the variable while
                        // keeping the valueNode for its side-effects.
                        self.var_info_set_is_explicitly_not_removable(compiler, var_info, |_| {
                            "for-loop variable initialization has side-effects".to_string()
                        });
                        self.traverse_node(compiler, value_node, scope);
                    }
                    Some(value_node) => {
                        let vanilla_for_name_declaration = RemovableBuilder::new()
                            .add_continuation(Continuation::new(value_node, scope))
                            .build_vanilla_for_name_declaration(self, compiler, name_node);
                        self.var_info_add_removable(
                            compiler,
                            var_info,
                            vanilla_for_name_declaration,
                        );
                    }
                }
            }
            child = c.get_next(compiler);
        }
    }

    // port: RemoveUnusedCode#traverseDeclarationStatement
    fn traverse_declaration_statement(
        &mut self,
        compiler: &mut AbstractCompiler,
        declaration_statement: NodeId,
        scope: ScopeId,
    ) {
        // Normalization should ensure that declaration statements always have just one child.
        let name_node = declaration_statement.get_only_child(compiler);
        if !name_node.is_name(compiler) {
            // Destructuring declarations are handled elsewhere.
            self.traverse_node(compiler, name_node, scope);
        } else {
            let value_node = name_node.get_first_child(compiler);
            let var_info = self.traverse_name_node(compiler, name_node, scope);
            let mut builder = RemovableBuilder::new();
            match value_node {
                None => {
                    let removable = builder.build_name_declaration_statement(
                        self,
                        compiler,
                        declaration_statement,
                    );
                    self.var_info_add_removable(compiler, var_info, removable);
                }
                Some(value_node) => {
                    if self.may_have_side_effects(compiler, value_node) {
                        self.traverse_node(compiler, value_node, scope);
                    } else {
                        builder = builder.add_continuation(Continuation::new(value_node, scope));
                    }
                    let removable = builder.build_name_declaration_statement(
                        self,
                        compiler,
                        declaration_statement,
                    );
                    self.var_info_add_removable(compiler, var_info, removable);
                }
            }
        }
    }

    // port: RemoveUnusedCode#traverseAssign
    fn traverse_assign(
        &mut self,
        compiler: &mut AbstractCompiler,
        assign_node: NodeId,
        scope: ScopeId,
    ) {
        check_state!(NodeUtil::is_assignment_op(compiler, assign_node));

        let lhs = assign_node.get_first_child(compiler).unwrap();
        let value_node = assign_node.get_last_child(compiler).unwrap();
        if lhs.is_name(compiler) {
            // varName = something
            let var_info = self.traverse_name_node(compiler, lhs, scope);
            let mut builder = RemovableBuilder::new();
            builder = self.traverse_removable_assign_value(compiler, value_node, builder, scope);
            let removable = builder.build_variable_assign(self, compiler, assign_node, var_info);
            self.var_info_add_removable(compiler, var_info, removable);
        } else if lhs.is_get_elem(compiler) {
            let get_elem_obj = lhs.get_first_child(compiler).unwrap();
            let get_elem_key = lhs.get_last_child(compiler).unwrap();
            let var_name_node = if get_elem_obj.is_name(compiler) {
                Some(get_elem_obj)
            } else if is_name_dot_prototype(compiler, get_elem_obj) {
                if self.active_leaf != NO_LEAF {
                    self.note_prop_access_in_leaves(&PROTOTYPE_JS_STR);
                }
                get_elem_obj.get_first_child(compiler)
            } else {
                None
            };

            if let Some(var_name_node) = var_name_node {
                // varName[someExpression] = someValue
                // OR
                // varName.prototype[someExpression] = someValue
                let var_info = self.traverse_name_node(compiler, var_name_node, scope);
                let mut builder = RemovableBuilder::new();
                if self.may_have_side_effects(compiler, get_elem_key) {
                    self.traverse_node(compiler, get_elem_key, scope);
                } else {
                    builder = builder.add_continuation(Continuation::new(get_elem_key, scope));
                }
                builder =
                    self.traverse_removable_assign_value(compiler, value_node, builder, scope);
                let removable = builder.build_computed_property_assign(
                    self,
                    compiler,
                    assign_node,
                    get_elem_key,
                    var_info,
                );
                self.var_info_add_removable(compiler, var_info, removable);
            } else {
                self.traverse_node(compiler, get_elem_obj, scope);
                self.traverse_node(compiler, get_elem_key, scope);
                self.traverse_node(compiler, value_node, scope);
            }
        } else if lhs.is_get_prop(compiler) {
            let get_prop_lhs = lhs.get_first_child(compiler).unwrap();
            // Assignments `Foo.prototype.bar = function() {`
            let is_dot_prototype_lhs = is_dot_prototype(compiler, get_prop_lhs);
            if self.active_leaf != NO_LEAF {
                self.note_prop_access_in_leaves(lhs.get_string_ref(&compiler.ast));
                if is_dot_prototype_lhs {
                    self.note_prop_access_in_leaves(&PROTOTYPE_JS_STR);
                }
            }
            let is_prototype_method_def = is_dot_prototype_lhs && value_node.is_function(compiler);

            if !is_prototype_method_def
                && self.consider_for_accessor_side_effects(
                    compiler,
                    lhs,
                    PropertyAccessKind::SETTER_ONLY,
                )
            {
                // And the possible side-effects mean we can't do any removal. We don't use the
                // `AstAnalyzer` because we only want to consider side-effect from the assignment,
                // not the entire l-value subtree.
                // Assume prototype method assignments never trigger setters, matching ES class
                // semantics
                self.traverse_node(compiler, get_prop_lhs, scope); // Don't re-traverse the GETPROP as a read.
                self.traverse_node(compiler, value_node, scope);
            } else if get_prop_lhs.is_name(compiler) {
                // varName.propertyName = someValue
                let var_info = self.traverse_name_node(compiler, get_prop_lhs, scope);
                let mut builder = RemovableBuilder::new();
                builder =
                    self.traverse_removable_assign_value(compiler, value_node, builder, scope);
                let removable = builder.build_named_property_assign_with_var_info(
                    self,
                    compiler,
                    assign_node,
                    lhs,
                    Some(var_info),
                );
                self.var_info_add_removable(compiler, var_info, removable);
            } else if is_dot_prototype_lhs {
                // objExpression.prototype.propertyName = someValue
                let obj_expression = get_prop_lhs.get_first_child(compiler).unwrap();
                let mut builder =
                    RemovableBuilder::new().set_is_prototype_dot_property_reference(true);
                builder =
                    self.traverse_removable_assign_value(compiler, value_node, builder, scope);
                if obj_expression.is_name(compiler) {
                    // varName.prototype.propertyName = someValue
                    let var_info = self.traverse_name_node(
                        compiler,
                        get_prop_lhs.get_first_child(compiler).unwrap(),
                        scope,
                    );
                    let removable = builder.build_named_property_assign_with_var_info(
                        self,
                        compiler,
                        assign_node,
                        lhs,
                        Some(var_info),
                    );
                    self.var_info_add_removable(compiler, var_info, removable);
                } else {
                    // (someExpression).prototype.propertyName = someValue
                    if self.may_have_side_effects(compiler, obj_expression) {
                        self.traverse_node(compiler, obj_expression, scope);
                    } else {
                        builder =
                            builder.add_continuation(Continuation::new(obj_expression, scope));
                    }
                    let removable = builder.build_anonymous_prototype_named_property_assign(
                        self,
                        compiler,
                        assign_node,
                        lhs,
                    );
                    self.consider_for_independent_removal(compiler, removable);
                }
            } else if get_prop_lhs.is_this(compiler) {
                // this.propertyName = someValue
                let mut builder = RemovableBuilder::new().set_is_this_dot_property_reference(true);
                builder =
                    self.traverse_removable_assign_value(compiler, value_node, builder, scope);
                let removable =
                    builder.build_named_property_assign(self, compiler, assign_node, lhs);
                self.consider_for_independent_removal(compiler, removable);
            } else {
                self.traverse_node(compiler, lhs, scope);
                self.traverse_node(compiler, value_node, scope);
            }
        } else {
            // no other cases are removable
            self.traverse_node(compiler, lhs, scope);
            self.traverse_node(compiler, value_node, scope);
        }
    }

    /// Takes the builder and returns it (Java mutates the builder it is passed).
    // port: RemoveUnusedCode#traverseRemovableAssignValue
    fn traverse_removable_assign_value(
        &mut self,
        compiler: &mut AbstractCompiler,
        value_node: NodeId,
        builder: RemovableBuilder,
        scope: ScopeId,
    ) -> RemovableBuilder {
        if self.may_have_side_effects(compiler, value_node)
            || NodeUtil::is_expression_result_used(
                compiler,
                value_node.get_parent(compiler).unwrap(),
            )
        {
            self.traverse_node(compiler, value_node, scope);
            builder
        } else {
            builder.add_continuation(Continuation::new(value_node, scope))
        }
    }

    // port: RemoveUnusedCode#traverseObjectPattern
    fn traverse_object_pattern(
        &mut self,
        compiler: &mut AbstractCompiler,
        pattern: NodeId,
        scope: ScopeId,
    ) {
        check_state!(
            pattern.is_object_pattern(compiler),
            "%s",
            pattern.to_string(compiler)
        );

        let mut elem = pattern.get_first_child(compiler);
        while let Some(e) = elem {
            match e.get_token(compiler) {
                Token::COMPUTED_PROP => {
                    let target = e.get_second_child(compiler).unwrap();
                    self.traverse_indirect_assignment(compiler, e, target, scope)
                }
                Token::STRING_KEY => {
                    if self.active_leaf != NO_LEAF {
                        self.note_prop_access_in_leaves(e.get_string_ref(&compiler.ast));
                    }
                    if !e.is_quoted_string_key(compiler) {
                        self.mark_property_name_as_pinned_node(compiler, e);
                    }
                    let target = e.get_only_child(compiler);
                    self.traverse_indirect_assignment(compiler, e, target, scope);
                }
                Token::ITER_REST | Token::OBJECT_REST => {
                    // Recall that the rest target can be any l-value expression
                    let target = e.get_only_child(compiler);
                    self.traverse_indirect_assignment(compiler, e, target, scope)
                }
                _ => panic!(
                    "Unexpected child of {}: {}",
                    pattern.get_token(compiler),
                    e.to_string_tree(compiler)
                ),
            }
            elem = e.get_next(compiler);
        }
    }

    // port: RemoveUnusedCode#traverseIndirectAssignmentList
    fn traverse_indirect_assignment_list(
        &mut self,
        compiler: &mut AbstractCompiler,
        list: NodeId,
        scope: ScopeId,
    ) {
        check_state!(
            list.is_array_pattern(compiler) || list.is_param_list(compiler),
            "%s",
            list.to_string(compiler)
        );

        let mut elem = list.get_first_child(compiler);
        while let Some(e) = elem {
            match e.get_token(compiler) {
                Token::EMPTY => {}
                Token::ARRAY_PATTERN
                | Token::DEFAULT_VALUE
                | Token::GETELEM
                | Token::GETPROP
                | Token::NAME
                | Token::OBJECT_PATTERN => self.traverse_indirect_assignment(compiler, e, e, scope),
                Token::ITER_REST | Token::OBJECT_REST => {
                    let target = e.get_only_child(compiler);
                    self.traverse_indirect_assignment(compiler, e, target, scope)
                }
                _ => panic!(
                    "Unexpected child of {}: {}",
                    list.get_token(compiler),
                    e.to_string_tree(compiler)
                ),
            }
            elem = e.get_next(compiler);
        }
    }

    /// Traverse an AST structure representing an assignment operation for which the target and
    /// value are far apart.
    ///
    /// Examples include destructurings and function parameters.
    ///
    /// `root`: The root of the assignment subtree. `target`: The l-value expression being
    /// assigned to.
    // port: RemoveUnusedCode#traverseIndirectAssignment
    fn traverse_indirect_assignment(
        &mut self,
        compiler: &mut AbstractCompiler,
        root: NodeId,
        target: NodeId,
        scope: ScopeId,
    ) {
        let mut target = target;
        let root_parent = root.get_parent(compiler).unwrap();
        check_argument!(
            root_parent.is_destructuring_pattern(compiler) || root_parent.is_param_list(compiler),
            "%s",
            root_parent.to_string(compiler)
        );

        // Flatten out the case where the target is a default value. We always have to consider
        // it.
        if target.is_default_value(compiler) {
            target = target.get_first_child(compiler).unwrap();
        }

        if target.is_get_prop(compiler) {
            if self.active_leaf != NO_LEAF {
                self.note_prop_access_in_leaves(target.get_string_ref(&compiler.ast));
                if is_name_dot_prototype(compiler, target) {
                    self.note_prop_access_in_leaves(&PROTOTYPE_JS_STR);
                }
            }
            self.consider_for_accessor_side_effects(
                compiler,
                target,
                PropertyAccessKind::SETTER_ONLY,
            );
        }

        let builder = RemovableBuilder::new().add_continuation(Continuation::new(root, scope));

        if self.may_have_side_effects(compiler, root) {
            // If anywhere in the assignment subtree has side-effects, it means that even if the
            // target is removable the subtree is not.
            self.traverse_node(compiler, root, scope);
            // TODO(bradfordcsmith): Preserve side effects without preventing removal of variables
            // and properties. We could probably do this by subbing in an empty object pattern.
        } else if target.is_name(compiler) {
            let var_info = self.traverse_name_node(compiler, target, scope);
            let removable = builder.build_indirect_assign(self, compiler, root, target);
            self.var_info_add_removable(compiler, var_info, removable);
        } else if is_name_dot_prototype(compiler, target) || is_this_dot_property(compiler, target)
        {
            let removable = builder.build_indirect_assign(self, compiler, root, target);
            self.consider_for_independent_removal(compiler, removable);
        } else {
            // TODO(bradfordcsmith): Handle property assignments also
            // e.g. `({a: foo.bar, b: foo.baz}) = {a: 1, b: 2}`
            self.traverse_node(compiler, root, scope);
        }
    }

    // port: RemoveUnusedCode#traverseChildren
    fn traverse_children(&mut self, compiler: &mut AbstractCompiler, n: NodeId, scope: ScopeId) {
        let mut c = n.get_first_child(compiler);
        while let Some(child) = c {
            // Rust-only (performance divergence): skip strictly childless literal/atom leaves
            // that have no variable, property, polyfill, or scope effects in `traverse_node`.
            if !matches!(
                child.get_token(compiler),
                Token::NUMBER
                    | Token::STRINGLIT
                    | Token::THIS
                    | Token::TRUE
                    | Token::FALSE
                    | Token::NULL
                    | Token::EMPTY
                    | Token::BIGINT
                    | Token::REGEXP
                    | Token::BREAK
                    | Token::CONTINUE
                    | Token::DEBUGGER
                    | Token::SUPER
                    | Token::NEW_TARGET
            ) {
                self.traverse_node(compiler, child, scope);
            }
            c = child.get_next(compiler);
        }
    }

    /// Handle a class that is not the RHS child of an assignment or a variable declaration
    /// initializer.
    // port: RemoveUnusedCode#traverseClass
    fn traverse_class(
        &mut self,
        compiler: &mut AbstractCompiler,
        class_node: NodeId,
        scope: ScopeId,
    ) {
        check_argument!(class_node.is_class(compiler));
        if NodeUtil::is_class_declaration(compiler, class_node) {
            self.traverse_class_declaration(compiler, class_node, scope);
        } else {
            self.traverse_class_expression(compiler, class_node, scope);
        }
    }

    // port: RemoveUnusedCode#traverseClassDeclaration
    fn traverse_class_declaration(
        &mut self,
        compiler: &mut AbstractCompiler,
        class_node: NodeId,
        scope: ScopeId,
    ) {
        check_argument!(class_node.is_class(compiler));
        let class_name_node = class_node.get_first_child(compiler).unwrap();
        let base_class_expression = class_name_node.get_next(compiler).unwrap();
        let class_body_node = base_class_expression.get_next(compiler).unwrap();
        let class_scope = self
            .scope_creator
            .create_scope(compiler, class_node, Some(scope));

        let var_info = self.traverse_name_node(compiler, class_name_node, scope);
        if class_node.get_parent(compiler).unwrap().is_export(compiler) {
            self.abort_active_leaf();
            // Cannot remove an exported class.
            self.var_info_set_is_explicitly_not_removable(compiler, var_info, |_| {
                "exported class".to_string()
            });
            self.traverse_node(compiler, base_class_expression, scope);
            // Use traverseChildren() here, because we should not consider any properties on the
            // exported class to be removable.
            self.traverse_children(compiler, class_body_node, class_scope);
        } else if self.may_have_side_effects(compiler, base_class_expression) {
            // TODO(bradfordcsmith): implement removal without losing side-effects for this case
            self.var_info_set_is_explicitly_not_removable(compiler, var_info, |_| {
                "base class expression has side-effects".to_string()
            });
            self.traverse_node(compiler, base_class_expression, scope);
            self.traverse_class_members(compiler, class_body_node, class_scope);
        } else if self.may_have_side_effects(compiler, class_body_node) {
            self.var_info_set_is_explicitly_not_removable(compiler, var_info, |_| {
                "class body has side-effects".to_string()
            });
            self.traverse_node(compiler, base_class_expression, scope);
            self.traverse_class_members(compiler, class_body_node, class_scope);
        } else {
            let builder = RemovableBuilder::new()
                .add_continuation(Continuation::new(base_class_expression, class_scope))
                .add_continuation(Continuation::new(class_body_node, class_scope));
            let removable = builder.build_class_declaration(self, compiler, class_node);
            self.var_info_add_removable(compiler, var_info, removable);
        }
    }

    // port: RemoveUnusedCode#traverseClassExpression
    fn traverse_class_expression(
        &mut self,
        compiler: &mut AbstractCompiler,
        class_node: NodeId,
        scope: ScopeId,
    ) {
        check_argument!(class_node.is_class(compiler));
        let class_name_node = class_node.get_first_child(compiler).unwrap();
        let base_class_expression = class_name_node.get_next(compiler).unwrap();
        let class_body_node = base_class_expression.get_next(compiler).unwrap();
        let class_scope = self
            .scope_creator
            .create_scope(compiler, class_node, Some(scope));

        if class_name_node.is_name(compiler) {
            // We may be able to remove the name node if nothing ends up referring to it.
            let var_info = self.traverse_name_node(compiler, class_name_node, class_scope);
            // The class is non-local, because it is accessible by unknown code outside
            // of the scope where InnerName is defined.
            // e.g. `use(class InnerName {})`
            self.var_info_set_has_non_local_or_non_literal_value(var_info);
            let removable =
                RemovableBuilder::new().build_named_class_expression(self, compiler, class_node);
            self.var_info_add_removable(compiler, var_info, removable);
        }
        // If we're traversing the class expression, we've already decided we cannot remove it.
        self.traverse_node(compiler, base_class_expression, scope);
        self.traverse_class_members(compiler, class_body_node, class_scope);
    }

    // port: RemoveUnusedCode#traverseClassMembers
    fn traverse_class_members(
        &mut self,
        compiler: &mut AbstractCompiler,
        node: NodeId,
        scope: ScopeId,
    ) {
        check_argument!(
            node.is_class_members(compiler),
            "%s",
            node.to_string(compiler)
        );
        if !self.remove_unused_prototype_properties {
            self.traverse_children(compiler, node, scope);
            return;
        }

        let mut member = node.get_first_child(compiler);
        while let Some(m) = member {
            match m.get_token(compiler) {
                Token::GETTER_DEF | Token::SETTER_DEF | Token::MEMBER_FUNCTION_DEF => {
                    // If we get as far as traversing the members of a class, we've already decided
                    // that we cannot remove the class itself, so just consider individual members
                    // for removal.
                    let removable = RemovableBuilder::new()
                        .add_continuation(Continuation::new(m, scope))
                        .build_class_or_prototype_named_property(self, compiler, m);
                    self.consider_for_independent_removal(compiler, removable)
                }
                Token::MEMBER_FIELD_DEF => {
                    // TODO(bradfordcsmith): currently if the RHS of a field has side effects, we
                    // do not remove any part of the field. The proper behavior of class C { x =
                    // alert(); } would be to remove x, leaving class C { constructor() { alert();
                    // } } but currently we aren't removing anything.
                    if !m.has_children(compiler)
                        || !self
                            .may_have_side_effects(compiler, m.get_first_child(compiler).unwrap())
                    {
                        let removable = RemovableBuilder::new()
                            .add_continuation(Continuation::new(m, scope))
                            .build_class_or_prototype_named_property(self, compiler, m);
                        self.consider_for_independent_removal(compiler, removable);
                    }
                    // TODO: b/354704593 - remove the entire class when it is not referenced
                    if m.has_children(compiler) {
                        self.traverse_children(compiler, m, scope);
                    }
                }
                Token::COMPUTED_PROP | Token::COMPUTED_FIELD_DEF => {
                    self.traverse_children(compiler, m, scope)
                }
                Token::BLOCK => {
                    let block_scope = self.scope_creator.create_scope(compiler, m, Some(scope));
                    self.traverse_children(compiler, m, block_scope)
                }
                _ => panic!(
                    "Unexpected child of CLASS_MEMBERS: {}",
                    m.to_string_tree(compiler)
                ),
            }
            member = m.get_next(compiler);
        }
    }
}

// port: RemoveUnusedCode#isObjectDefinePropertiesSecondArgument
fn is_object_define_properties_second_argument(ast: &Ast, n: NodeId) -> bool {
    let parent = n.get_parent(ast).unwrap();
    NodeUtil::is_object_define_properties_definition(ast, parent)
        && parent.get_last_child(ast) == Some(n)
}

// port: RemoveUnusedCode#isAssignmentToPrototype
fn is_assignment_to_prototype(ast: &Ast, n: NodeId) -> bool {
    n.is_assign(ast) && is_dot_prototype(ast, n.get_first_child(ast).unwrap())
}

// port: RemoveUnusedCode#isNameDotPrototype
#[inline]
/// Rust-only (performance divergence): 128-bit 3-hash Bloom signature for a property name, used by
/// `LeafFunctionSummary::prop_access_mask` to reject unrelated summaries in O(1) when the
/// `AccessorSummary` updates between optimization rounds.
pub(super) fn prop_access_bloom_bits(name: &JsString) -> u128 {
    let h1 = name.hash_bits_u32();
    let h2 = h1.wrapping_mul(0x9E37_79B9).rotate_right(16);
    let h3 = h2.wrapping_mul(0x85EB_CA6B).rotate_right(13);
    (1u128 << (h1 & 127)) | (1u128 << (h2 & 127)) | (1u128 << (h3 & 127))
}

#[inline]
fn is_name_dot_prototype(ast: &Ast, n: NodeId) -> bool {
    n.is_get_prop(ast)
        && n.get_first_child(ast).unwrap().is_name(ast)
        && n.get_string_ref(ast) == &*PROTOTYPE_JS_STR
}

impl RemoveUnusedCode {
    /// Traverses a function
    ///
    /// ES6 scopes of a function include the parameter scope and the body scope of the function.
    ///
    /// Note that CATCH blocks also create a new scope, but only for the catch variable.
    /// Declarations within the block actually belong to the enclosing scope. Because we don't
    /// remove catch variables, there's no need to treat CATCH blocks differently like we do
    /// functions.
    // port: RemoveUnusedCode#traverseFunction
    fn traverse_function(
        &mut self,
        compiler: &mut AbstractCompiler,
        function: NodeId,
        parent_scope: ScopeId,
    ) {
        check_state!(
            function.has_x_children(compiler, 3),
            "%s",
            function.to_string(compiler)
        );
        check_state!(
            function.is_function(compiler),
            "%s",
            function.to_string(compiler)
        );
        if !self.visited_fallback_fns.is_empty()
            && self.visited_fallback_fns.contains(&function)
            && self.allow_visited_fallback != Some(function)
        {
            self.abort_active_leaf();
            return;
        }

        // Rust-only (performance divergence): replay deduplicated semantic summary for unchanged
        // function subtrees across repeated optimization rounds. On a hit inside an active outer
        // recorder, absorb this summary bottom-up so enclosing functions with nested callbacks
        // can also cache on the next round; on a miss, abort any outer recorder so this function
        // can record cleanly on its own.
        let can_defer = !std::mem::replace(&mut self.force_no_defer, false);
        let mut defer_entry = None;
        let mut hit_marked_polyfill = false;
        let mut hit_pair: Option<(Arc<LeafFunctionSummary>, Option<Arc<ResolvedOuter>>)> = None;
        if self.can_use_leaf_cache && !self.polyfill_mask_overflow {
            let flags = self.flags_bits();
            let mut need_flag_recheck: Option<(Arc<LeafFunctionSummary>, DeepFunctionStamp)> = None;
            let mut candidate: Option<(Arc<LeafFunctionSummary>, Option<Arc<ResolvedOuter>>)> =
                None;
            // Single `summaries.get(&function)` lookup serving both the zero-Arc-clone fast hit
            // path (`active_leaf == NO_LEAF`) and the full summary-hit/deferral path.
            let mut fast_hit_done = false;
            let mut fast_to_mark = [VarInfoId(0); 8];
            let mut fast_to_mark_len = 0usize;
            let mut fast_to_no_fn_class = [VarInfoId(0); 8];
            let mut fast_to_no_fn_class_len = 0usize;
            let mut fast_name_non_local_vi: Option<VarInfoId> = None;
            let mut fast_to_pin = [0u32; 32];
            let mut fast_to_pin_len = 0usize;
            if let Some(slot) = compiler.remove_unused_code_cache.summaries.get(&function) {
                let summary = &slot.summary;
                let poly_ok_for_candidate = self.use_polyfill_summary_refs()
                    || (self.removable_polyfill_mask & summary.required_used_polyfills) == 0;
                if summary.flags == flags
                    && (self.current_polyfill_mask & !summary.polyfill_mask) == 0
                    && poly_ok_for_candidate
                    && summary.parent == function.get_parent(&compiler.ast)
                    && (!summary.has_name
                        || summary.name_value_used
                            == Self::function_name_value_used_ast(&compiler.ast, function))
                {
                    let epoch_valid =
                        slot.validated_epoch != 0 && slot.validated_epoch == self.valid_stamp_epoch;
                    let mut stamp_matched = false;
                    if epoch_valid {
                        if *VERIFY_GUARD_CACHE {
                            let now_stamp =
                                compiler.syntactic_scope_cache.recorded_deep_stamp(function);
                            assert!(
                                summary.stamp.structural_eq(now_stamp)
                                    && (!summary.reads_flags || summary.stamp == now_stamp),
                                "RemoveUnusedCode: validated_epoch missed stamp change for {}",
                                function.to_string(compiler)
                            );
                        }
                        stamp_matched = true;
                    } else {
                        let now_stamp =
                            compiler.syntactic_scope_cache.recorded_deep_stamp(function);
                        if summary.stamp.structural_eq(now_stamp) {
                            if !summary.reads_flags || summary.stamp == now_stamp {
                                stamp_matched = true;
                            } else if !summary.flag_checks_overflow {
                                need_flag_recheck = Some((Arc::clone(summary), now_stamp));
                            }
                        }
                    }
                    if stamp_matched {
                        if self.active_leaf == NO_LEAF
                            && !summary.has_fallback_fns
                            && !*VERIFY_GUARD_CACHE
                            && *parallel_leaf::PARALLEL_PREFILL_MODE
                                != parallel_leaf::ParallelPrefillMode::Verify
                            && (self.removable_polyfill_mask
                                & (summary.required_used_polyfills | summary.polyfill_replay_bits))
                                == 0
                            && summary
                                .required_pinned_props
                                .iter()
                                .all(|&prop_id| self.pinned_prop_ids[prop_id as usize])
                        {
                            let mut outer_fast_ok = false;
                            if summary.outer_vars.is_empty() {
                                outer_fast_ok = true;
                            } else {
                                let scope_slot = if self.replay_scope_last.0 == Some(parent_scope) {
                                    Some(self.replay_scope_last.1)
                                } else if let Some(&s_idx) =
                                    self.replay_scope_idx.get(&parent_scope)
                                {
                                    self.replay_scope_last = (Some(parent_scope), s_idx);
                                    Some(s_idx)
                                } else {
                                    None
                                };
                                let fast_chain_id = if Some(parent_scope) == self.global_scope {
                                    self.global_chain_id
                                } else if let Some(s_idx) = scope_slot {
                                    self.replay_scope_tables[s_idx].chain_id
                                } else {
                                    None
                                };
                                let check_vi = |vi: VarInfoId,
                                                outer_flags: u8,
                                                index: usize,
                                                to_mark: &mut [VarInfoId; 8],
                                                to_mark_len: &mut usize,
                                                to_nfc: &mut [VarInfoId; 8],
                                                to_nfc_len: &mut usize,
                                                nnl: &mut Option<VarInfoId>|
                                 -> bool {
                                    if (outer_flags & OUTER_REQUIRES_NO_FN_CLASS) != 0
                                        && self.remove_unused_this_properties
                                    {
                                        if self.var_info_has_function_or_class_literal_value(vi)
                                            || *to_nfc_len >= to_nfc.len()
                                        {
                                            return false;
                                        }
                                        to_nfc[*to_nfc_len] = vi;
                                        *to_nfc_len += 1;
                                    }
                                    let is_rem = (outer_flags
                                        & (OUTER_MARK_NOT_REMOVABLE
                                            | OUTER_REQUIRES_NON_REMOVABLE))
                                        != 0
                                        && self.var_info_is_removable(vi);
                                    if is_rem {
                                        if (outer_flags & OUTER_REQUIRES_NON_REMOVABLE) != 0 {
                                            return false;
                                        }
                                        if (outer_flags & OUTER_MARK_NOT_REMOVABLE) != 0 {
                                            if *to_mark_len >= to_mark.len() {
                                                return false;
                                            }
                                            to_mark[*to_mark_len] = vi;
                                            *to_mark_len += 1;
                                        }
                                    }
                                    if index == 0 && summary.name_non_local {
                                        *nnl = Some(vi);
                                    }
                                    true
                                };
                                if self.reuse_var_classification
                                    && let Some(res) = slot.resolved.as_deref()
                                    && self.resolved_outer_valid(
                                        compiler,
                                        res,
                                        parent_scope,
                                        fast_chain_id,
                                    )
                                {
                                    outer_fast_ok = true;
                                    for (index, &(var, _, outer_flags, _)) in
                                        res.vars.iter().enumerate()
                                    {
                                        let Some(vi) = self.var_info_map.get(var) else {
                                            outer_fast_ok = false;
                                            break;
                                        };
                                        if !check_vi(
                                            vi,
                                            outer_flags,
                                            index,
                                            &mut fast_to_mark,
                                            &mut fast_to_mark_len,
                                            &mut fast_to_no_fn_class,
                                            &mut fast_to_no_fn_class_len,
                                            &mut fast_name_non_local_vi,
                                        ) {
                                            outer_fast_ok = false;
                                            break;
                                        }
                                    }
                                } else if (self.cache_run_count == 0
                                    || fast_chain_id.is_none()
                                    || summary.outer_vars.len() <= 2)
                                    && let Some(s_idx) = scope_slot
                                {
                                    let table = &self.replay_scope_tables[s_idx].vars;
                                    outer_fast_ok = true;
                                    for (index, &(name_node, outer_flags)) in
                                        summary.outer_vars.iter().enumerate()
                                    {
                                        let Some(&(_, vi, _)) =
                                            table.get(name_node.get_string_ref(&compiler.ast))
                                        else {
                                            outer_fast_ok = false;
                                            break;
                                        };
                                        if !check_vi(
                                            vi,
                                            outer_flags,
                                            index,
                                            &mut fast_to_mark,
                                            &mut fast_to_mark_len,
                                            &mut fast_to_no_fn_class,
                                            &mut fast_to_no_fn_class_len,
                                            &mut fast_name_non_local_vi,
                                        ) {
                                            outer_fast_ok = false;
                                            break;
                                        }
                                    }
                                }
                            }
                            if outer_fast_ok && self.tracks_removable_properties() {
                                for &prop_id in &summary.pinned_props {
                                    if !self.pinned_prop_ids[prop_id as usize] {
                                        if fast_to_pin_len < fast_to_pin.len() {
                                            fast_to_pin[fast_to_pin_len] = prop_id;
                                            fast_to_pin_len += 1;
                                        } else {
                                            outer_fast_ok = false;
                                            break;
                                        }
                                    }
                                }
                            }
                            if outer_fast_ok {
                                fast_hit_done = true;
                            }
                        }
                        if !fast_hit_done {
                            candidate = Some((Arc::clone(summary), slot.resolved.clone()));
                        }
                    }
                }
            }
            if fast_hit_done {
                self.order.moved = true;
                for &vi in &fast_to_mark[..fast_to_mark_len] {
                    if self.var_info_is_removable(vi) {
                        self.var_info_set_is_explicitly_not_removable(compiler, vi, |_| {
                            String::new()
                        });
                    }
                }
                for &vi in &fast_to_no_fn_class[..fast_to_no_fn_class_len] {
                    self.note_replayed_no_fn_class_outer(vi);
                }
                if let Some(vi) = fast_name_non_local_vi {
                    self.var_info_set_has_non_local_or_non_literal_value(vi);
                }
                for &prop_id in &fast_to_pin[..fast_to_pin_len] {
                    if !self.pinned_prop_ids[prop_id as usize] {
                        self.mark_property_name_as_pinned_by_id(compiler, prop_id);
                    }
                }
                if self.clean_skip_context {
                    self.covered.push((function, self.polyfill_infos.len()));
                }
                return;
            }
            if let Some((summary, now_stamp)) = need_flag_recheck {
                let holds = self.flag_checks_hold(compiler, &summary.flag_checks);
                drop(summary);
                if holds
                    && let Some(slot) = compiler
                        .remove_unused_code_cache
                        .summaries
                        .get_mut(&function)
                {
                    Arc::make_mut(&mut slot.summary).stamp = now_stamp;
                    if self.valid_stamp_epoch != 0 {
                        slot.validated_epoch = self.valid_stamp_epoch;
                    }
                    candidate = Some((Arc::clone(&slot.summary), slot.resolved.clone()));
                }
            }
            if let Some((summary, resolved)) = candidate {
                let req_poly_ok = ((self.removable_polyfill_mask
                    & summary.required_used_polyfills)
                    & !summary.polyfill_replay_bits)
                    == 0;
                let blocking = if req_poly_ok {
                    summary
                        .required_pinned_props
                        .iter()
                        .enumerate()
                        .find(|&(_, &prop_id)| !self.pinned_prop_ids[prop_id as usize])
                        .map(|(i, &p)| (i as u32, p))
                } else {
                    None
                };
                let req_pins_ok = req_poly_ok && blocking.is_none();
                let can_try_staged = can_defer
                    && (self.active_leaf == NO_LEAF || summary.has_fallback_fns)
                    && summary.staged.is_some()
                    && *STAGED_MODE != StagedMode::Off
                    && !*VERIFY_GUARD_CACHE
                    && *parallel_leaf::PARALLEL_PREFILL_MODE
                        != parallel_leaf::ParallelPrefillMode::Verify;
                // Only check `req_non_removable_outer_satisfied` when we can actually hit or
                // start staged replay now; when blocked on a prop without staged replay, defer
                // directly on that prop.
                let outer_status = if !req_poly_ok || (!req_pins_ok && !can_try_staged) {
                    OuterReqStatus::WaitNonRemovable
                } else if !summary.has_req_non_removable_outer && !summary.has_req_no_fn_class_outer
                {
                    OuterReqStatus::Satisfied
                } else {
                    self.req_non_removable_outer_satisfied(
                        compiler,
                        &summary,
                        resolved.as_deref(),
                        parent_scope,
                    )
                };
                let req_outer_only_ok = outer_status == OuterReqStatus::Satisfied;
                let req_outer_ok = req_pins_ok && req_outer_only_ok;
                if req_outer_ok && !summary.has_fallback_fns {
                    if *VERIFY_GUARD_CACHE
                        || *parallel_leaf::PARALLEL_PREFILL_MODE
                            == parallel_leaf::ParallelPrefillMode::Verify
                    {
                        if ((self.removable_polyfill_mask & summary.required_used_polyfills)
                            & !summary.polyfill_ref_bits)
                            == 0
                        {
                            self.verify_expected.insert(function, summary);
                        }
                    } else {
                        if (self.removable_polyfill_mask & summary.polyfill_replay_bits) != 0 {
                            let saved_leaf = std::mem::replace(&mut self.active_leaf, NO_LEAF);
                            for &(ref_node, bit) in &summary.polyfill_ref_nodes {
                                if (self.removable_polyfill_mask & bit) != 0 {
                                    let key_owned = ref_node.get_string(&compiler.ast);
                                    for info in self.polyfills.get(&key_owned) {
                                        if self.polyfill_infos[info.0].is_removable {
                                            self.polyfill_info_consider_possible_reference(
                                                compiler, info, ref_node,
                                            );
                                            if !self.polyfill_infos[info.0].is_removable {
                                                hit_marked_polyfill = true;
                                            }
                                        }
                                    }
                                }
                            }
                            self.active_leaf = saved_leaf;
                        }
                        if (self.removable_polyfill_mask & summary.required_used_polyfills) == 0 {
                            hit_pair = Some((summary, resolved));
                        }
                    }
                } else if can_try_staged && req_outer_only_ok {
                    if self.active_leaf != NO_LEAF {
                        self.abort_active_leaf();
                        self.active_top_gate = 0;
                        self.active_cond_mask = 0;
                    }
                    self.start_staged_replay(compiler, function, parent_scope, summary, resolved);
                    return;
                } else if can_defer
                    && outer_status != OuterReqStatus::FailedFnClass
                    && (!summary.has_fallback_fns || can_try_staged)
                    && (self.active_leaf == NO_LEAF || (*NESTED_LEAF_RECORDING && req_poly_ok))
                {
                    let (next_req_idx, blocking_prop) = if (self.active_leaf == NO_LEAF
                        || summary.has_fallback_fns)
                        && summary.staged.is_some()
                        && *STAGED_MODE != StagedMode::Off
                    {
                        (0, None)
                    } else if let Some((idx, prop_id)) = blocking {
                        (idx, Some(prop_id))
                    } else {
                        (summary.required_pinned_props.len() as u32, None)
                    };
                    defer_entry = Some((summary, resolved, next_req_idx, blocking_prop));
                }
            }
        }
        if let Some((summary, cached_resolved)) = hit_pair {
            self.order.moved = true;
            let order_root = self.order.root.take();
            let prev_direct_pin = std::mem::replace(&mut self.direct_pin_leaf, NO_LEAF);
            let prev_top_gate = self.active_top_gate;
            let prev_cond_mask = self.active_cond_mask;
            let mut entry_gate = prev_top_gate;
            let mut hit_gate = prev_top_gate;
            if let Some(top) = self.active_top_staged() {
                if summary.has_req_non_removable_outer
                    && self.leaf_recorders[top as usize].staged.is_some()
                {
                    let top_depth = self.leaf_recorders[top as usize].fparam_depth;
                    let scope_slot = self.replay_scope_slot(compiler, parent_scope);
                    let chain_id = self.replay_scope_tables[scope_slot].chain_id;
                    let resolved_hit = cached_resolved.as_ref().filter(|res| {
                        self.resolved_outer_valid(compiler, res, parent_scope, chain_id)
                    });
                    if let Some(res) = resolved_hit {
                        for &(var, _, outer_flags, depth) in &res.vars {
                            if (outer_flags & OUTER_REQUIRES_NON_REMOVABLE) != 0
                                && depth >= top_depth
                                && let Some(vi) = self.var_info_map.get(var)
                                && let VarInfo::Real(real) = &self.var_infos[vi.0]
                            {
                                let mg = real.marked_top_gate;
                                entry_gate = self.staged_union_gates(top, entry_gate, mg);
                            }
                        }
                    } else {
                        for &(name_node, outer_flags) in &summary.outer_vars {
                            if (outer_flags & OUTER_REQUIRES_NON_REMOVABLE) != 0 {
                                let (var, depth) = if let Some(&(var, _, depth)) = self
                                    .replay_scope_tables[scope_slot]
                                    .vars
                                    .get(name_node.get_string_ref(&compiler.ast))
                                {
                                    (var, depth)
                                } else {
                                    let var = self.get_var_for_name_node(
                                        compiler,
                                        name_node,
                                        parent_scope,
                                    );
                                    let depth = var.get_scope(compiler).get_depth(compiler);
                                    (var, depth)
                                };
                                if depth >= top_depth
                                    && let Some(vi) = self.var_info_map.get(var)
                                    && let VarInfo::Real(real) = &self.var_infos[vi.0]
                                {
                                    let mg = real.marked_top_gate;
                                    entry_gate = self.staged_union_gates(top, entry_gate, mg);
                                }
                            }
                        }
                    }
                }
                hit_gate = entry_gate;
                if !summary.required_pinned_props.is_empty() {
                    hit_gate =
                        self.staged_union_prop_slice(top, hit_gate, &summary.required_pinned_props);
                }
            }
            self.active_top_gate = hit_gate;
            // Every active recorder absorbs the summary: the function lies in each one's subtree.
            // `required_pinned_props` is recorded only on the innermost active recorder and
            // propagated bottom-up in `commit_leaf_summaries` after stripping `direct_pinned_props`.
            if self.active_leaf != NO_LEAF {
                let active_rec = &mut self.leaf_recorders[self.active_leaf as usize];
                if !active_rec.aborted {
                    for &prop_id in &summary.required_pinned_props {
                        active_rec.record_required_pinned(prop_id);
                    }
                }
            }
            let mut r = self.active_leaf;
            while r != NO_LEAF {
                let outer = self.leaf_recorders[r as usize].outer;
                let mut overflowed_polyfill_refs = false;
                {
                    let rec = &mut self.leaf_recorders[r as usize];
                    if !rec.aborted {
                        if hit_marked_polyfill {
                            rec.marked_any_polyfill = true;
                        }
                        rec.prop_access_mask |= summary.prop_access_mask;
                        if summary.reads_flags {
                            if summary.flag_checks_overflow {
                                rec.reads_flags = true;
                                rec.flag_checks_overflow = true;
                                rec.flag_checks.clear();
                            } else {
                                for &(node, tag) in &summary.flag_checks {
                                    rec.record_flag_check(node, tag);
                                }
                                rec.reads_flags = true;
                            }
                        }
                        rec.required_used_polyfills |= summary.required_used_polyfills;
                        for &(ref_node, bit) in &summary.polyfill_ref_nodes {
                            let complete = (summary.polyfill_ref_bits & bit) != 0;
                            if !rec.record_polyfill_ref(ref_node, bit, complete) {
                                overflowed_polyfill_refs = true;
                                break;
                            }
                        }
                        if !overflowed_polyfill_refs {
                            for &prop_id in &summary.pinned_props {
                                rec.record_pinned(prop_id);
                            }
                            if let Some(staged) = rec.staged.as_mut() {
                                if summary.required_used_polyfills != 0 {
                                    staged.record_required_polyfill(
                                        hit_gate,
                                        summary.required_used_polyfills,
                                    );
                                }
                                let mut staged_poly_ok = true;
                                for &(ref_node, bit) in &summary.polyfill_ref_nodes {
                                    if !staged.record_polyfill_ref(hit_gate, ref_node, bit) {
                                        staged_poly_ok = false;
                                        break;
                                    }
                                }
                                if !staged_poly_ok {
                                    rec.staged = None;
                                } else {
                                    let uncond_end = (summary.direct_pinned_len as usize)
                                        .min(summary.pinned_props.len());
                                    let uncond_gate = if summary.required_used_polyfills == 0 {
                                        entry_gate
                                    } else {
                                        hit_gate
                                    };
                                    for &prop_id in &summary.pinned_props[..uncond_end] {
                                        staged.record_pinned(uncond_gate, prop_id);
                                    }
                                    for &prop_id in &summary.pinned_props[uncond_end..] {
                                        staged.record_pinned(hit_gate, prop_id);
                                    }
                                }
                            }
                        }
                    }
                }
                if overflowed_polyfill_refs {
                    self.abort_single_recorder(r);
                }
                r = outer;
            }
            self.active_leaf = self.live_leaf(self.active_leaf);
            if !summary.outer_vars.is_empty() {
                let scope_slot = self.replay_scope_slot(compiler, parent_scope);
                let chain_id = self.replay_scope_tables[scope_slot].chain_id;
                let resolved_hit = cached_resolved
                    .as_ref()
                    .filter(|res| self.resolved_outer_valid(compiler, res, parent_scope, chain_id));
                if let Some(res) = resolved_hit {
                    for (index, &(var, name_node, outer_flags, depth)) in
                        res.vars.iter().enumerate()
                    {
                        let var_info = if self.reuse_var_classification
                            && let Some(vi) = self.var_info_map.get(var)
                        {
                            vi
                        } else {
                            self.traverse_var(compiler, var)
                        };
                        let suspend_depth = if self.active_leaf != NO_LEAF {
                            self.record_outer_var_in_leaves_known(
                                var,
                                depth,
                                false,
                                name_node,
                                outer_flags,
                            )
                        } else {
                            None
                        };
                        if (outer_flags & OUTER_MARK_NOT_REMOVABLE) != 0
                            && self.var_info_is_removable(var_info)
                        {
                            let saved_leaf = self.active_leaf;
                            let cond_for_mark = if self.active_leaf != NO_LEAF
                                && (outer_flags & OUTER_UNCOND_MARK) == 0
                            {
                                prev_cond_mask | self.active_recorders_mask(-1)
                            } else {
                                prev_cond_mask
                            };
                            if let Some(sdepth) = suspend_depth {
                                let mut r = self.active_leaf;
                                while r != NO_LEAF
                                    && (self.leaf_recorders[r as usize].aborted
                                        || sdepth < self.leaf_recorders[r as usize].fparam_depth)
                                {
                                    r = self.leaf_recorders[r as usize].outer;
                                }
                                self.active_leaf = r;
                            }
                            self.active_cond_mask = cond_for_mark;
                            self.var_info_set_is_explicitly_not_removable(
                                compiler,
                                var_info,
                                |_| String::new(),
                            );
                            self.active_cond_mask = prev_cond_mask;
                            self.active_leaf = self.live_leaf(saved_leaf);
                        }
                        if (outer_flags & OUTER_REQUIRES_NO_FN_CLASS) != 0 {
                            self.note_replayed_no_fn_class_outer(var_info);
                        }
                        if index == 0 && summary.name_non_local {
                            self.var_info_set_has_non_local_or_non_literal_value(var_info);
                        }
                    }
                } else {
                    // Skip caching `ResolvedOuter` on Run 0 (where initial dead-code removal
                    // invalidates almost all parent scopes before Run 1).
                    let mut can_cache = chain_id.is_some() && self.cache_run_count > 0;
                    let mut has_global_var = false;
                    let mut new_resolved = if can_cache {
                        Vec::with_capacity(summary.outer_vars.len())
                    } else {
                        Vec::new()
                    };
                    for (index, &(name_node, outer_flags)) in summary.outer_vars.iter().enumerate()
                    {
                        let (var, var_info, depth, is_arguments) = if let Some(&(var, vi, depth)) =
                            self.replay_scope_tables[scope_slot]
                                .vars
                                .get(name_node.get_string_ref(&compiler.ast))
                        {
                            (var, vi, depth, false)
                        } else {
                            let var = self.get_var_for_name_node(compiler, name_node, parent_scope);
                            let var_info = self.traverse_var(compiler, var);
                            let depth = var.get_scope(compiler).get_depth(compiler);
                            let is_arg = var.is_arguments(compiler);
                            if !var.is_implicit(compiler) && !is_arg {
                                let name_owned = name_node.get_string(&compiler.ast);
                                self.replay_scope_tables[scope_slot]
                                    .vars
                                    .insert(name_owned, (var, var_info, depth));
                            }
                            (var, var_info, depth, is_arg)
                        };
                        if can_cache {
                            if is_arguments || var.is_implicit(compiler) {
                                can_cache = false;
                            } else {
                                if depth == 0 && Some(var.get_scope(compiler)) == self.global_scope
                                {
                                    has_global_var = true;
                                }
                                new_resolved.push((var, name_node, outer_flags, depth));
                            }
                        }
                        let suspend_depth = if self.active_leaf != NO_LEAF {
                            self.record_outer_var_in_leaves_known(
                                var,
                                depth,
                                is_arguments,
                                name_node,
                                outer_flags,
                            )
                        } else {
                            None
                        };
                        if (outer_flags & OUTER_MARK_NOT_REMOVABLE) != 0
                            && self.var_info_is_removable(var_info)
                        {
                            let saved_leaf = self.active_leaf;
                            let cond_for_mark = if self.active_leaf != NO_LEAF
                                && (outer_flags & OUTER_UNCOND_MARK) == 0
                            {
                                prev_cond_mask | self.active_recorders_mask(-1)
                            } else {
                                prev_cond_mask
                            };
                            if let Some(sdepth) = suspend_depth {
                                let mut r = self.active_leaf;
                                while r != NO_LEAF
                                    && (self.leaf_recorders[r as usize].aborted
                                        || sdepth < self.leaf_recorders[r as usize].fparam_depth)
                                {
                                    r = self.leaf_recorders[r as usize].outer;
                                }
                                self.active_leaf = r;
                            }
                            self.active_cond_mask = cond_for_mark;
                            self.var_info_set_is_explicitly_not_removable(
                                compiler,
                                var_info,
                                |_| String::new(),
                            );
                            self.active_cond_mask = prev_cond_mask;
                            self.active_leaf = self.live_leaf(saved_leaf);
                        }
                        if (outer_flags & OUTER_REQUIRES_NO_FN_CLASS) != 0 {
                            self.note_replayed_no_fn_class_outer(var_info);
                        }
                        if index == 0 && summary.name_non_local {
                            // The flag is only ever set and is read when a removable is added to the
                            // var, which no event inside the function does (that would end the
                            // recording), so setting it after the var was marked not removable gives
                            // the same state.
                            self.var_info_set_has_non_local_or_non_literal_value(var_info);
                        }
                    }
                    if can_cache
                        && let Some(cid) = chain_id
                        && let Some(slot) = compiler
                            .remove_unused_code_cache
                            .summaries
                            .get_mut(&function)
                    {
                        slot.resolved = Some(Arc::new(ResolvedOuter {
                            parent_scope,
                            chain_id: cid,
                            global_scope_gen: self.global_scope_gen,
                            has_global_var,
                            vars: new_resolved.into_boxed_slice(),
                        }));
                    }
                }
            }
            if self.active_leaf != NO_LEAF {
                self.clear_last_outer_vars();
            }
            if self.tracks_removable_properties() {
                for &prop_id in &summary.pinned_props {
                    if !self.pinned_prop_ids[prop_id as usize] {
                        self.mark_property_name_as_pinned_by_id(compiler, prop_id);
                    }
                }
            }
            if self.clean_skip_context && !hit_marked_polyfill {
                self.covered.push((function, self.polyfill_infos.len()));
            }
            self.direct_pin_leaf = prev_direct_pin;
            self.active_top_gate = prev_top_gate;
            self.active_cond_mask = prev_cond_mask;
            self.order.root = order_root;
            return;
        }
        if hit_marked_polyfill {
            let mut r = self.active_leaf;
            while r != NO_LEAF {
                let rec = &mut self.leaf_recorders[r as usize];
                if !rec.aborted {
                    rec.marked_any_polyfill = true;
                }
                r = rec.outer;
            }
        }
        if let Some((summary, resolved, next_req_idx, blocking_prop)) = defer_entry {
            let def_id = self.deferred_fns.len() as u32;
            self.deferred_fns.push(DeferredFn {
                function,
                parent_scope,
                leaf_owner: self.active_leaf,
                top_gate: self.active_top_gate,
                cond_mask: self.active_cond_mask,
                next_req_idx,
                summary,
                resolved,
                active: true,
                seen_function_values: self.order.seen_function_values(),
            });
            self.order.moved = true;
            self.deferred_active_count += 1;
            if let Some(prop_id) = blocking_prop {
                self.watch_deferred_prop(prop_id, def_id);
            } else {
                self.deferred_other.push(def_id);
            }
            return;
        }
        // Rust-only (performance divergence): the recorders of the functions around this one go
        // on recording while it is traversed (`LeafRecorder::outer`), with this function among
        // the nested functions they depend on. Without its own summary, a hit on one of them
        // skips `removeUnreferencedFunctionArgs` for it too, which requires its last parameter
        // not to be an empty pattern (see `trailing_parameter_is_empty_pattern`).
        let outer_leaf = self.active_leaf;
        if outer_leaf != NO_LEAF
            && (!*NESTED_LEAF_RECORDING
                || !self.can_use_leaf_cache
                || self.polyfill_mask_overflow
                || (self.remove_globals
                    && Self::trailing_parameter_is_empty_pattern(compiler, function)))
        {
            self.abort_active_leaf();
        }

        let paramlist = NodeUtil::get_function_parameters(compiler, function);
        let body = function.get_last_child(compiler).unwrap();
        check_state!(
            body.get_next(compiler).is_none() && body.is_block(compiler),
            "%s",
            body.to_string(compiler)
        );

        // Checking the parameters
        let fparam_scope = self
            .scope_creator
            .create_scope(compiler, function, Some(parent_scope));

        // Checking the function body
        let fbody_scope = self
            .scope_creator
            .create_scope(compiler, body, Some(fparam_scope));
        if self.can_cache_var_lookup && function.get_length(compiler) >= 2_000 {
            self.replay_scope_slot(compiler, fbody_scope);
        }

        let name_node = function.get_first_child(compiler).unwrap();
        let has_name = !name_node.get_string_ref(compiler).is_empty();
        let prev_direct_pin = self.direct_pin_leaf;
        let prev_top_gate = self.active_top_gate;
        let prev_cond_mask = self.active_cond_mask;
        if self.can_use_leaf_cache && !self.polyfill_mask_overflow {
            let start_stamp = compiler.syntactic_scope_cache.recorded_deep_stamp(function);
            let outer = self.live_leaf(self.active_leaf);
            let skip_doomed_recorder = outer == NO_LEAF
                && !*VERIFY_GUARD_CACHE
                && *parallel_leaf::PARALLEL_PREFILL_MODE
                    != parallel_leaf::ParallelPrefillMode::Verify
                && !compiler
                    .remove_unused_code_cache
                    .aborted_leaf_fns
                    .is_empty()
                && compiler
                    .remove_unused_code_cache
                    .aborted_leaf_fns
                    .get(&function)
                    .is_some_and(|&(st, fl)| fl == self.flags_bits() && st == start_stamp);
            if skip_doomed_recorder {
                self.direct_pin_leaf = NO_LEAF;
                self.active_top_gate = 0;
                self.active_cond_mask = 0;
            } else {
                let rec_idx = self.leaf_recorders.len() as u32;
                let top_leaf = if outer == NO_LEAF {
                    rec_idx
                } else {
                    self.leaf_recorders[outer as usize].top_leaf
                };
                // Rust-only (performance divergence): skip eager `StagedRecorder` tracking on Run 1
                // (`cache_run_count == 0`, where almost every module IIFE is mutated by initial dead
                // code removal), then record on Run 2+ for large top-level functions (`>= 12 KB`) and
                // any deadlocked top-level function (`force_record_staged`) so stabilized IIFEs hit
                // staged replay immediately on the following run without paying an extra deadlock run.
                let staged = (outer == NO_LEAF
                    && self.tracks_removable_properties()
                    && match *STAGED_MODE {
                        StagedMode::Off => false,
                        StagedMode::On => {
                            self.force_record_staged
                                || (self.cache_run_count > 0
                                    && function.get_length(compiler) >= MIN_STAGED_FN_CHARS)
                        }
                        StagedMode::Verify => {
                            self.force_record_staged
                                || function.get_length(compiler) >= MIN_STAGED_FN_CHARS
                        }
                    })
                .then(|| Box::new(StagedRecorder::new()));
                self.leaf_recorders.push(LeafRecorder {
                    function,
                    outer,
                    top_leaf,
                    staged,
                    parent: function.get_parent(compiler),
                    has_name,
                    name_value_used: has_name
                        && NodeUtil::is_expression_result_used(compiler, function),
                    name_non_local: false,
                    start_stamp,
                    reads_flags: false,
                    flag_checks_overflow: false,
                    flag_checks: Vec::new(),
                    prop_access_mask: 0,
                    fparam_depth: fparam_scope.get_depth(compiler),
                    polyfill_mask: self.current_polyfill_mask,
                    required_used_polyfills: 0,
                    polyfill_replay_bits: 0,
                    polyfill_ref_bits: 0,
                    polyfill_ref_nodes: Vec::new(),
                    marked_any_polyfill: hit_marked_polyfill,
                    aborted: false,
                    last_outer_var: None,
                    outer_vars: Vec::new(),
                    outer_vars_map: LookupMap::default(),
                    pinned_props: Vec::new(),
                    direct_pinned_props: Vec::new(),
                    required_pinned_props: Vec::new(),
                    local_var_infos: Vec::new(),
                    polyfills_at_start: self.polyfill_infos.len(),
                });
                self.active_leaf = rec_idx;
                self.direct_pin_leaf = rec_idx;
                if outer == NO_LEAF {
                    self.active_top_gate = 0;
                    self.active_cond_mask = 0;
                } else {
                    let d = fparam_scope.get_depth(compiler);
                    if d < 63 {
                        self.active_cond_mask &= !(1u64 << d);
                    }
                }
            }
        } else {
            self.direct_pin_leaf = NO_LEAF;
        }

        if has_name {
            // var x = function funcName() {};
            // make sure funcName gets into the varInfoMap so it will be considered for removal.
            let var_info = self.traverse_name_node(compiler, name_node, fparam_scope);
            if NodeUtil::is_expression_result_used(compiler, function) {
                // var f = function g() {};
                // The f is an alias for g, so g escapes from the scope where it is defined.
                if !self.record_function_name_non_local(compiler, var_info, name_node) {
                    self.var_info_set_has_non_local_or_non_literal_value(var_info);
                }
            }
        }

        self.traverse_node(compiler, paramlist, fparam_scope);
        self.traverse_children(compiler, body, fbody_scope);
        self.direct_pin_leaf = prev_direct_pin;
        self.active_top_gate = prev_top_gate;
        self.active_cond_mask = prev_cond_mask;
        self.clear_last_outer_vars();
        self.active_leaf = self.live_leaf(outer_leaf);

        self.all_function_param_scopes.push(fparam_scope);
    }

    // port: RemoveUnusedCode#canRemoveParameters
    fn can_remove_parameters(&self, ast: &Ast, parameter_list: NodeId) -> bool {
        check_state!(parameter_list.is_param_list(ast));
        let function = parameter_list.get_parent(ast).unwrap();
        self.remove_globals && !NodeUtil::is_get_or_set_key(ast, function.get_parent(ast).unwrap())
    }

    /// Removes unreferenced arguments from a function declaration and when possible the
    /// function's callSites.
    // port: RemoveUnusedCode#removeUnreferencedFunctionArgs
    fn remove_unreferenced_function_args(
        &mut self,
        compiler: &mut AbstractCompiler,
        fparam_scope: ScopeId,
    ) {
        // Notice that removing unreferenced function args breaks
        // Function.prototype.length. In advanced mode, we don't really care
        // about this: we consider "length" the equivalent of reflecting on
        // the function's lexical source.
        //
        // Rather than create a new option for this, we assume that if the user
        // is removing globals, then it's OK to remove unused function args.
        //
        // See http://blickly.github.io/closure-compiler-issues/#253
        if !self.remove_globals {
            return;
        }

        let function = fparam_scope.get_root_node(compiler);
        check_state!(function.is_function(compiler));
        if NodeUtil::is_get_or_set_key(compiler, function.get_parent(compiler).unwrap()) {
            // The parameters object literal setters can not be removed.
            return;
        }

        let arg_list = NodeUtil::get_function_parameters(compiler, function);
        // Strip as many unreferenced args off the end of the function declaration as possible.
        self.maybe_remove_unused_trailing_parameters(compiler, arg_list, fparam_scope);

        // Mark any remaining unused parameters are unused to OptimizeParameters can try to remove
        // them.
        self.mark_unused_parameters(compiler, arg_list, fparam_scope);
    }

    #[inline]
    pub(super) fn grow_dense_prop_tables(&mut self, cache: &RemoveUnusedCodeCache) {
        let new_len = cache.prop_universe.len();
        let old_len = self.pinned_prop_ids.len();
        if old_len >= new_len {
            return;
        }
        self.pinned_prop_ids.resize(new_len, false);
        if self.use_dense_props {
            self.prop_exported.resize(new_len, 0);
            self.removables_by_prop_id
                .resize_with(new_len, || Pending::Empty);
        }
        for idx in old_len..new_len {
            if self
                .pinned_property_names
                .contains(&cache.prop_universe[idx])
            {
                self.pinned_prop_ids[idx] = true;
            }
        }
    }

    #[inline]
    fn resolve_prop_packed(&mut self, cache: &mut RemoveUnusedCodeCache, prop: &JsString) -> u32 {
        let packed = if let Some(&p) = cache.prop_lookup.get(prop) {
            p
        } else if self.extern_properties.contains(prop) {
            cache.prop_lookup.insert(prop.clone(), PROP_EXTERN_BIT);
            PROP_EXTERN_BIT
        } else {
            cache.intern_prop(prop.clone())
        };
        if packed != PROP_EXTERN_BIT && (packed as usize) >= self.pinned_prop_ids.len() {
            self.grow_dense_prop_tables(cache);
        }
        packed
    }

    #[inline]
    fn pin_dense_prop_id(&mut self, prop_id: u32) {
        if self.active_leaf != NO_LEAF {
            let top_gate = self.active_top_gate;
            let mut r = self.active_leaf;
            while r != NO_LEAF {
                let rec = &mut self.leaf_recorders[r as usize];
                if !rec.aborted {
                    rec.record_pinned(prop_id);
                    if r == self.direct_pin_leaf {
                        rec.record_direct_pinned(prop_id);
                    }
                    if let Some(staged) = rec.staged.as_mut() {
                        staged.record_pinned(top_gate, prop_id);
                    }
                }
                r = rec.outer;
            }
        }
        let idx = prop_id as usize;
        if self.pinned_prop_ids[idx] {
            return;
        }
        self.pinned_prop_ids[idx] = true;
        self.wake_deferred_for_prop(prop_id);
        if !self.removables_by_prop_id[idx].is_empty() {
            let saved_leaf = std::mem::replace(&mut self.active_leaf, NO_LEAF);
            let rems = std::mem::take(&mut self.removables_by_prop_id[idx]);
            for &removable in rems.as_slice() {
                self.removable_apply_continuations(removable);
            }
            self.active_leaf = saved_leaf;
        }
    }

    #[inline]
    fn intern_prop_and_sync(
        cache: &mut RemoveUnusedCodeCache,
        pinned_property_names: &LookupSet<JsString>,
        pinned_prop_ids: &mut Vec<bool>,
        prop: &JsString,
    ) -> u32 {
        if let Some(i) = cache.prop_universe.get_index_of(prop) {
            i as u32
        } else {
            let (i, _) = cache.prop_universe.insert_full(prop.clone());
            cache.prop_lookup.insert(prop.clone(), i as u32);
            pinned_prop_ids.push(pinned_property_names.contains(prop));
            debug_assert_eq!(pinned_prop_ids.len(), cache.prop_universe.len());
            i as u32
        }
    }

    #[inline]
    fn mark_property_name_as_pinned_node(&mut self, compiler: &mut AbstractCompiler, node: NodeId) {
        if !self.tracks_removable_properties() {
            return;
        }
        let property_name = node.get_string_ref(&compiler.ast);
        let cache = &mut compiler.remove_unused_code_cache;
        self.mark_property_name_as_pinned_inner(cache, property_name);
    }

    // port: RemoveUnusedCode#markPropertyNameAsPinned
    fn mark_property_name_as_pinned(
        &mut self,
        compiler: &mut AbstractCompiler,
        property_name: &JsString,
    ) {
        // Rust-only (performance divergence): when no property removal option is enabled,
        // `is_independently_removable` is always false and `removables_for_property_names` stays
        // empty, so tracking pinned property names has no observable effect.
        if !self.tracks_removable_properties() {
            return;
        }
        self.mark_property_name_as_pinned_inner(
            &mut compiler.remove_unused_code_cache,
            property_name,
        );
    }

    fn mark_property_name_as_pinned_inner(
        &mut self,
        cache: &mut RemoveUnusedCodeCache,
        property_name: &JsString,
    ) {
        if self.use_dense_props {
            let packed = self.resolve_prop_packed(cache, property_name);
            if packed == PROP_EXTERN_BIT {
                return;
            }
            self.pin_dense_prop_id(packed);
            return;
        }
        let mut is_extern_checked = None;
        let mut prop_id_known = None;
        if self.active_leaf != NO_LEAF {
            let is_extern = self.extern_properties.contains(property_name);
            is_extern_checked = Some(is_extern);
            if !is_extern {
                let prop_id = Self::intern_prop_and_sync(
                    cache,
                    &self.pinned_property_names,
                    &mut self.pinned_prop_ids,
                    property_name,
                );
                prop_id_known = Some(prop_id);
                let top_gate = self.active_top_gate;
                let mut r = self.active_leaf;
                while r != NO_LEAF {
                    let rec = &mut self.leaf_recorders[r as usize];
                    if !rec.aborted {
                        rec.record_pinned(prop_id);
                        if r == self.direct_pin_leaf {
                            rec.record_direct_pinned(prop_id);
                        }
                        if let Some(staged) = rec.staged.as_mut() {
                            staged.record_pinned(top_gate, prop_id);
                        }
                    }
                    r = rec.outer;
                }
            }
        }
        if self.pinned_property_names.contains(property_name) {
            return;
        }
        self.pinned_property_names.insert(property_name.clone());
        if !self.pinned_prop_ids.is_empty() {
            if let Some(id) = prop_id_known {
                self.pinned_prop_ids[id as usize] = true;
                self.wake_deferred_for_prop(id);
            } else if let Some(idx) = cache.prop_universe.get_index_of(property_name) {
                self.pinned_prop_ids[idx] = true;
                self.wake_deferred_for_prop(idx as u32);
            }
        }
        if !self.removables_for_property_names.values.is_empty() {
            let is_extern =
                is_extern_checked.unwrap_or_else(|| self.extern_properties.contains(property_name));
            if !is_extern {
                // Continue traversal of all values for this property and keep them.
                let saved_leaf = std::mem::replace(&mut self.active_leaf, NO_LEAF);
                for removable in self.removables_for_property_names.remove_all(property_name) {
                    self.removable_apply_continuations(removable);
                }
                self.active_leaf = saved_leaf;
            }
        }
    }

    /// Rust-only (performance divergence): O(1) pinned-property replay by interned
    /// `prop_universe` ID for `LeafFunctionSummary` cache hits (`active_leaf` already absorbed).
    #[inline]
    fn mark_property_name_as_pinned_by_id(&mut self, compiler: &AbstractCompiler, prop_id: u32) {
        let idx = prop_id as usize;
        if !self.tracks_removable_properties() || self.pinned_prop_ids[idx] {
            return;
        }
        self.pinned_prop_ids[idx] = true;
        self.wake_deferred_for_prop(prop_id);
        if self.use_dense_props {
            if !self.removables_by_prop_id[idx].is_empty() {
                let saved_leaf = std::mem::replace(&mut self.active_leaf, NO_LEAF);
                let rems = std::mem::take(&mut self.removables_by_prop_id[idx]);
                for &removable in rems.as_slice() {
                    self.removable_apply_continuations(removable);
                }
                self.active_leaf = saved_leaf;
            }
            return;
        }
        let property_name = &compiler.remove_unused_code_cache.prop_universe[idx];
        if self.pinned_property_names.contains(property_name) {
            return;
        }
        self.pinned_property_names.insert(property_name.clone());
        if !self.removables_for_property_names.values.is_empty()
            && !self.extern_properties.contains(property_name)
        {
            let saved_leaf = std::mem::replace(&mut self.active_leaf, NO_LEAF);
            for removable in self.removables_for_property_names.remove_all(property_name) {
                self.removable_apply_continuations(removable);
            }
            self.active_leaf = saved_leaf;
        }
    }

    /// Rust-only (performance divergence): when `remove_unused_this_properties` is enabled and
    /// `removable` is a direct `obj.prop = val` assignment (not `.prototype`) that was kept
    /// because `obj` does not hold a function/class literal, marks `OUTER_REQUIRES_NO_FN_CLASS`
    /// on `obj` in every active recorder where `obj` is an outer var (`depth < fparam_depth`),
    /// allowing `prop` to be recorded as pinned instead of conservatively required.
    fn record_outer_no_fn_class_for_named_prop(
        &mut self,
        compiler: &AbstractCompiler,
        removable: RemovableId,
    ) {
        if !self.remove_unused_this_properties
            || self.removable_is_prototype_dot_property_reference(removable)
            || self.removable_is_prototype_assignment(&compiler.ast, removable)
        {
            return;
        }
        let RemovableKind::Assign {
            kind: Kind::NAMED_PROPERTY,
            assign_node,
            var_info: Some(vi),
        } = self.removables[removable.0].kind
        else {
            return;
        };
        let Some(obj) = assign_node
            .get_first_child(&compiler.ast)
            .and_then(|lhs| lhs.get_first_child(&compiler.ast))
        else {
            return;
        };
        if !obj.is_name(&compiler.ast) {
            return;
        }
        match &self.var_infos[vi.0] {
            VarInfo::Real(real) => {
                let depth = real.scope_depth;
                let var_id = real.var_id;
                let mut r = self.active_leaf;
                while r != NO_LEAF {
                    let outer = self.leaf_recorders[r as usize].outer;
                    let rec = &mut self.leaf_recorders[r as usize];
                    if !rec.aborted && depth < rec.fparam_depth {
                        if let Some(entry) = rec.outer_var_entry(var_id) {
                            entry.2 |= OUTER_REQUIRES_NO_FN_CLASS;
                        } else {
                            self.abort_single_recorder(r);
                        }
                    }
                    r = outer;
                }
                self.active_leaf = self.live_leaf(self.active_leaf);
            }
            VarInfo::CanonicalUnremovable => {
                let obj_spelling = obj.get_string_ref(&compiler.ast);
                if compiler
                    .get_coding_convention()
                    .is_exported(obj_spelling, /* local= */ true)
                {
                    return;
                }
                let mut r = self.active_leaf;
                while r != NO_LEAF {
                    let outer = self.leaf_recorders[r as usize].outer;
                    let rec = &mut self.leaf_recorders[r as usize];
                    if !rec.aborted {
                        if let Some(entry) = rec
                            .outer_vars
                            .iter_mut()
                            .find(|e| e.1.get_string_ref(&compiler.ast) == obj_spelling)
                        {
                            entry.2 |= OUTER_REQUIRES_NO_FN_CLASS;
                        } else {
                            self.abort_single_recorder(r);
                        }
                    }
                    r = outer;
                }
                self.active_leaf = self.live_leaf(self.active_leaf);
            }
        }
    }

    #[inline]
    fn check_staged_static_fn_class_gate(&mut self, removable: RemovableId) {
        if self.remove_unused_this_properties
            && let Some(top) = self.active_top_staged()
            && let RemovableKind::Assign {
                kind: Kind::NAMED_PROPERTY,
                var_info: Some(vi),
                ..
            } = self.removables[removable.0].kind
            && let VarInfo::Real(real) = &self.var_infos[vi.0]
            && real.has_function_or_class_literal_value
            && real.scope_depth >= self.leaf_recorders[top as usize].fparam_depth
            && real.fn_class_top_gate != 0
            && real.fn_class_top_gate != self.active_top_gate
        {
            self.leaf_recorders[top as usize].staged = None;
        }
    }

    // port: RemoveUnusedCode#considerForIndependentRemoval
    fn consider_for_independent_removal(
        &mut self,
        compiler: &mut AbstractCompiler,
        removable: RemovableId,
    ) {
        if !self.tracks_removable_properties() {
            if self.active_leaf != NO_LEAF {
                self.stamp_removable_top_gate(removable, self.active_top_gate);
            }
            self.removable_apply_continuations(removable);
            return;
        }
        if self.removable_is_named_property(compiler, removable) {
            self.check_staged_static_fn_class_gate(removable);
            if self.use_dense_props {
                let packed = {
                    let property_name = Self::removable_property_name_ref(
                        &self.removables,
                        &compiler.ast,
                        removable,
                    );
                    if let Some(&p) = compiler
                        .remove_unused_code_cache
                        .prop_lookup
                        .get(property_name)
                    {
                        p
                    } else if self.extern_properties.contains(property_name) {
                        compiler
                            .remove_unused_code_cache
                            .prop_lookup
                            .insert(property_name.clone(), PROP_EXTERN_BIT);
                        PROP_EXTERN_BIT
                    } else {
                        compiler
                            .remove_unused_code_cache
                            .intern_prop(property_name.clone())
                    }
                };
                if packed == PROP_EXTERN_BIT {
                    if self.active_leaf != NO_LEAF {
                        self.stamp_removable_top_gate(removable, self.active_top_gate);
                    }
                    self.removable_apply_continuations(removable);
                    return;
                }
                let idx = packed as usize;
                if idx >= self.pinned_prop_ids.len() {
                    self.grow_dense_prop_tables(&compiler.remove_unused_code_cache);
                }
                let is_pinned = self.pinned_prop_ids[idx];
                let is_exported = match self.prop_exported[idx] {
                    1 => false,
                    2 => true,
                    _ => {
                        let property_name = &compiler.remove_unused_code_cache.prop_universe[idx];
                        let exp = compiler
                            .get_coding_convention()
                            .is_exported(property_name, /* local= */ false);
                        self.prop_exported[idx] = if exp { 2 } else { 1 };
                        exp
                    }
                };
                if is_pinned || is_exported {
                    let mut cont_gate = self.active_top_gate;
                    if self.active_leaf != NO_LEAF && !is_exported {
                        let is_indep = self.is_independently_removable(compiler, removable);
                        if is_indep {
                            let rec = &mut self.leaf_recorders[self.active_leaf as usize];
                            if !rec.aborted {
                                rec.record_required_pinned(packed);
                            }
                            let cm = self.active_recorders_mask(-1);
                            self.stamp_removable_cont_cond(removable, cm);
                            if let Some(top) = self.active_top_staged() {
                                cont_gate = self.staged_union_prop(top, cont_gate, packed);
                            }
                        } else {
                            self.note_kept_prop_assign(removable, false);
                            self.record_outer_no_fn_class_for_named_prop(compiler, removable);
                            let top_gate = self.active_top_gate;
                            let mut r = self.active_leaf;
                            while r != NO_LEAF {
                                let rec = &mut self.leaf_recorders[r as usize];
                                if !rec.aborted {
                                    rec.record_pinned(packed);
                                    if r == self.direct_pin_leaf {
                                        rec.record_direct_pinned(packed);
                                    }
                                    if let Some(staged) = rec.staged.as_mut() {
                                        staged.record_pinned(top_gate, packed);
                                    }
                                }
                                r = rec.outer;
                            }
                        }
                    }
                    if self.active_leaf != NO_LEAF {
                        self.stamp_removable_top_gate(removable, cont_gate);
                    }
                    self.removable_apply_continuations(removable);
                } else if self.is_independently_removable(compiler, removable) {
                    if self.active_leaf != NO_LEAF {
                        let rec = &mut self.leaf_recorders[self.active_leaf as usize];
                        if !rec.aborted {
                            rec.record_required_pinned(packed);
                        }
                        let cm = self.active_recorders_mask(-1);
                        self.stamp_removable_cont_cond(removable, cm);
                        let cont_gate = if let Some(top) = self.active_top_staged() {
                            self.staged_union_prop(top, self.active_top_gate, packed)
                        } else {
                            self.active_top_gate
                        };
                        self.stamp_removable_top_gate(removable, cont_gate);
                    }
                    if self.removables_by_prop_id[idx].is_empty() {
                        self.unpinned_prop_order.push(packed);
                    }
                    self.removables_by_prop_id[idx].push(removable);
                } else {
                    self.note_kept_prop_assign(removable, true);
                    if self.active_leaf != NO_LEAF {
                        self.record_outer_no_fn_class_for_named_prop(compiler, removable);
                        self.stamp_removable_top_gate(removable, self.active_top_gate);
                    }
                    self.removable_apply_continuations(removable);
                    self.pin_dense_prop_id(packed);
                }
                return;
            }
            let (is_pinned, is_extern, is_exported) = {
                let property_name =
                    Self::removable_property_name_ref(&self.removables, &compiler.ast, removable);
                (
                    self.pinned_property_names.contains(property_name),
                    self.extern_properties.contains(property_name),
                    compiler
                        .get_coding_convention()
                        .is_exported(property_name, /* local= */ false),
                )
            };

            if is_pinned || is_extern || is_exported {
                let mut cont_gate = self.active_top_gate;
                // Referenced or exported, so not removable.
                if self.active_leaf != NO_LEAF && !is_extern && !is_exported {
                    let is_indep = self.is_independently_removable(compiler, removable);
                    let property_name = Self::removable_property_name_ref(
                        &self.removables,
                        &compiler.ast,
                        removable,
                    );
                    let prop_id = Self::intern_prop_and_sync(
                        &mut compiler.remove_unused_code_cache,
                        &self.pinned_property_names,
                        &mut self.pinned_prop_ids,
                        property_name,
                    );
                    if is_indep {
                        let rec = &mut self.leaf_recorders[self.active_leaf as usize];
                        if !rec.aborted {
                            rec.record_required_pinned(prop_id);
                        }
                        let cm = self.active_recorders_mask(-1);
                        self.stamp_removable_cont_cond(removable, cm);
                        if let Some(top) = self.active_top_staged() {
                            cont_gate = self.staged_union_prop(top, cont_gate, prop_id);
                        }
                    } else {
                        self.note_kept_prop_assign(removable, false);
                        self.record_outer_no_fn_class_for_named_prop(compiler, removable);
                        let top_gate = self.active_top_gate;
                        let mut r = self.active_leaf;
                        while r != NO_LEAF {
                            let rec = &mut self.leaf_recorders[r as usize];
                            if !rec.aborted {
                                rec.record_pinned(prop_id);
                                if r == self.direct_pin_leaf {
                                    rec.record_direct_pinned(prop_id);
                                }
                                if let Some(staged) = rec.staged.as_mut() {
                                    staged.record_pinned(top_gate, prop_id);
                                }
                            }
                            r = rec.outer;
                        }
                    }
                }
                if self.active_leaf != NO_LEAF {
                    self.stamp_removable_top_gate(removable, cont_gate);
                }
                self.removable_apply_continuations(removable);
            } else if self.is_independently_removable(compiler, removable) {
                // Rust-only (performance divergence): instead of aborting active leaf recorders
                // when an independently removable property (e.g. `this.prop = ...`) isn't pinned
                // yet, record `prop_id` in `required_pinned_props`. If the property is pinned
                // later in this run, its continuation runs under `leaf_owner` and
                // `commit_leaf_summaries` commits the summary; if it stays unpinned (removed),
                // `commit_leaf_summaries` skips committing because `pinned_prop_ids[prop_id]` is
                // false.
                let property_name = self.removable_get_property_name(compiler, removable);
                if self.active_leaf != NO_LEAF {
                    let prop_id = Self::intern_prop_and_sync(
                        &mut compiler.remove_unused_code_cache,
                        &self.pinned_property_names,
                        &mut self.pinned_prop_ids,
                        &property_name,
                    );
                    let rec = &mut self.leaf_recorders[self.active_leaf as usize];
                    if !rec.aborted {
                        rec.record_required_pinned(prop_id);
                    }
                    let cm = self.active_recorders_mask(-1);
                    self.stamp_removable_cont_cond(removable, cm);
                    let cont_gate = if let Some(top) = self.active_top_staged() {
                        self.staged_union_prop(top, self.active_top_gate, prop_id)
                    } else {
                        self.active_top_gate
                    };
                    self.stamp_removable_top_gate(removable, cont_gate);
                }
                // Store for possible removal later.
                self.removables_for_property_names
                    .put(property_name, removable);
            } else {
                self.note_kept_prop_assign(removable, true);
                let property_name = self.removable_get_property_name(compiler, removable);
                if self.active_leaf != NO_LEAF {
                    self.record_outer_no_fn_class_for_named_prop(compiler, removable);
                    self.stamp_removable_top_gate(removable, self.active_top_gate);
                }
                self.removable_apply_continuations(removable);
                // This assignment counts as a reference, since we won't be removing it.
                // This is necessary in order to preserve getters and setters for the property.
                self.mark_property_name_as_pinned(compiler, &property_name);
            }
        } else {
            if self.active_leaf != NO_LEAF {
                self.stamp_removable_top_gate(removable, self.active_top_gate);
            }
            self.removable_apply_continuations(removable);
        }
    }

    /// Returns whether or not accessor side-effect are a possibility.
    // port: RemoveUnusedCode#considerForAccessorSideEffects
    fn consider_for_accessor_side_effects(
        &mut self,
        compiler: &mut AbstractCompiler,
        getprop: NodeId,
        usage: PropertyAccessKind,
    ) -> bool {
        // Other node types may make sense in the future.
        check_state!(
            NodeUtil::is_normal_or_opt_chain_get_prop(compiler, getprop),
            "%s",
            getprop.to_string(compiler)
        );
        let prop_name = getprop.get_string_ref(compiler);
        let recorded = compiler
            .get_accessor_summary()
            .expect("compiler.getAccessorSummary() is null")
            .get_kind(prop_name);
        if (recorded.has_getter() && usage.has_getter() && !self.assume_getters_are_pure)
            || (recorded.has_setter() && usage.has_setter())
        {
            self.mark_property_name_as_pinned_node(compiler, getprop);
            return true;
        }

        false
    }

    // port: RemoveUnusedCode#isIndependentlyRemovable
    fn is_independently_removable(
        &self,
        compiler: &AbstractCompiler,
        removable: RemovableId,
    ) -> bool {
        if self.removable_is_prototype_property(compiler, removable) {
            // `foo.prototype.prop = something;`
            // `class C { prop() {} }`
            self.remove_unused_prototype_properties
        } else if self.removable_is_object_define_properties_definition(removable) {
            // `Object.defineProperties({ prop: {...}});`
            self.remove_unused_object_define_properties_definitions
        } else if self.removable_is_this_dot_property_reference(compiler, removable) {
            // `this.prop = something;`
            self.remove_unused_this_properties
        } else if self.removable_is_static_property(compiler, removable) {
            // `class Foo { static prop() {} }`
            // `Foo.otherStaticProp = value;`
            // TODO(b/139319709): removeUnusedThisProperties has ended up covering more than it
            // was originally intended to cover for arbitrary reasons.
            self.remove_unused_this_properties
        } else {
            false
        }
    }

    /// Mark any remaining unused parameters as being unused so it can be used elsewhere.
    // port: RemoveUnusedCode#markUnusedParameters
    fn mark_unused_parameters(
        &mut self,
        compiler: &mut AbstractCompiler,
        param_list: NodeId,
        fparam_scope: ScopeId,
    ) {
        check_argument!(
            param_list.is_param_list(compiler),
            "%s",
            param_list.to_string(compiler)
        );

        let mut param = param_list.get_first_child(compiler);
        while let Some(p) = param {
            param = p.get_next(compiler);
            if p.is_unused_parameter(compiler) {
                // already marked
                continue;
            }

            let Some(param_name_node) = name_of_param(compiler, p) else {
                // destructuring pattern parameters don't have a name that applies to the whole
                // parameter
                // TODO(bradfordcsmith): We could mark this if we determined that all vars created
                // by the pattern are unused.
                continue;
            };

            let var_info = self.traverse_name_node(compiler, param_name_node, fparam_scope);
            if self.var_info_is_removable(var_info) {
                p.set_unused_parameter(compiler, true);
                compiler.report_change_to_enclosing_scope(param_list);
                let record = RemovalLogRecord::for_marking_named_arg(param_name_node, param_list);
                self.removal_log
                    .as_mut()
                    .unwrap()
                    .log(&mut || record.get(compiler));
            }
        }
    }

    /// Strip as many unreferenced args off the end of the function declaration as possible. We
    /// start from the end of the function declaration because removing parameters from the middle
    /// of the param list could mess up the interpretation of parameters being sent over by any
    /// function calls.
    // port: RemoveUnusedCode#maybeRemoveUnusedTrailingParameters
    fn maybe_remove_unused_trailing_parameters(
        &mut self,
        compiler: &mut AbstractCompiler,
        arg_list: NodeId,
        fparam_scope: ScopeId,
    ) {
        check_argument!(
            arg_list.is_param_list(compiler),
            "%s",
            arg_list.to_string(compiler)
        );
        while let Some(last_arg) = arg_list.get_last_child(compiler) {
            let mut arg_node = last_arg;
            if last_arg.is_default_value(compiler) {
                arg_node = last_arg.get_first_child(compiler).unwrap();
                if self.may_have_side_effects(compiler, last_arg.get_last_child(compiler).unwrap())
                {
                    break;
                }
            }

            if arg_node.is_rest(compiler) {
                arg_node = arg_node.get_first_child(compiler).unwrap();
            }

            if arg_node.is_destructuring_pattern(compiler) {
                if arg_node.has_children(compiler) {
                    // TODO(johnlenz): handle the case where there are no assignments.
                    break;
                } else {
                    // Remove empty destructuring patterns and their associated object literal
                    // assignment if it exists and if the right hand side does not have side
                    // effects. Note, a destructuring pattern with a "leftover" property key as in
                    // {a:{}} is not considered empty in this case!
                    NodeUtil::delete_node(compiler, last_arg);
                    let record = RemovalLogRecord::for_destructuring_arg(arg_list);
                    self.removal_log
                        .as_mut()
                        .unwrap()
                        .log(&mut || record.get(compiler));
                    continue;
                }
            }

            let var = self.get_var_for_name_node(compiler, arg_node, fparam_scope);
            let var_info = self.get_var_info(compiler, var);
            if self.var_info_is_removable(var_info) {
                NodeUtil::delete_node(compiler, last_arg);
                let record = RemovalLogRecord::for_named_arg(arg_node, arg_list);
                self.removal_log
                    .as_mut()
                    .unwrap()
                    .log(&mut || record.get(compiler));
            } else {
                break;
            }
        }
    }

    /// Handles a variable reference seen during traversal and returns a `VarInfo` object
    /// appropriate for the given `Var`.
    ///
    /// This is a wrapper for `getVarInfo` that handles additional logic needed when we're getting
    /// the `VarInfo` during traversal.
    // port: RemoveUnusedCode#traverseVar
    fn traverse_var(&mut self, compiler: &mut AbstractCompiler, var: VarId) -> VarInfoId {
        if self.remove_local_vars && var.is_arguments(compiler) {
            // If we are considering removing local variables, that includes parameters.
            // If `arguments` is used in a function we must consider all parameters to be
            // referenced.
            let function_scope = var
                .get_scope(compiler)
                .get_closest_hoist_scope(compiler)
                .unwrap();
            let param_list =
                NodeUtil::get_function_parameters(compiler, function_scope.get_root_node(compiler));
            let mut param = param_list.get_first_child(compiler);
            while let Some(p) = param {
                param = p.get_next(compiler);
                let Some(l_value) = name_of_param(compiler, p) else {
                    continue;
                };

                let param_var = self.get_var_for_name_node(compiler, l_value, function_scope);
                let var_info = self.get_var_info(compiler, param_var);
                self.var_info_set_is_explicitly_not_removable(compiler, var_info, |_| {
                    "parameter in function using arguments".to_string()
                });
            }
            // `arguments` is never removable.
            self.canonical_unremovable_var_info
        } else {
            self.get_var_info(compiler, var)
        }
    }

    /// Get the right `VarInfo` object to use for the given `Var`.
    ///
    /// This method is responsible for managing the entries in `varInfoMap`.
    ///
    /// Note: Several `Var`s may share the same `VarInfo` when they should be treated the same
    /// way.
    // port: RemoveUnusedCode#getVarInfo
    fn get_var_info(&mut self, compiler: &mut AbstractCompiler, var: VarId) -> VarInfoId {
        let can_cache_canonical = self.can_cache_var_lookup;
        if can_cache_canonical && let Some(var_info) = self.var_info_map.get(var) {
            if var_info == self.canonical_unremovable_var_info || !var.is_extern(compiler) {
                return var_info;
            }
            return self.canonical_unremovable_var_info;
        }
        // A CompilerInput can be marked extern after declaration. Check its live flag,
        // including on a cache hit, and keep every upstream diagnostic log entry.
        if var.is_extern(compiler) {
            if can_cache_canonical {
                self.var_info_map.insert_canonical(var);
            } else {
                let name = var.get_name(compiler);
                self.unremovable_log
                    .as_mut()
                    .unwrap()
                    .log(&mut || format!("{name}: extern"));
            }
            return self.canonical_unremovable_var_info;
        }
        let known = self.var_info_map.get(var);
        if self.reuse_var_classification
            && let Some(var_info) = known
        {
            return var_info;
        }
        let is_global = var.is_global(compiler);
        if compiler
            .get_coding_convention()
            .is_exported(&var.get_name(compiler), /* local= */ !is_global)
        {
            if can_cache_canonical {
                self.var_info_map.insert_canonical(var);
            } else {
                let name = var.get_name(compiler);
                self.unremovable_log
                    .as_mut()
                    .unwrap()
                    .log(&mut || format!("{name}: exported by convention"));
            }
            self.canonical_unremovable_var_info
        } else if var.is_arguments(compiler) {
            // No point in logging that we cannot remove "arguments"
            self.canonical_unremovable_var_info
        } else if let Some(var_info) = known {
            var_info
        } else {
            let scope_depth = var.get_scope(compiler).get_depth(compiler);
            let var_info = self.new_var_info(VarInfo::Real(RealVarInfo::new(
                var,
                scope_depth,
                var.get_name(compiler),
            )));
            let mut r = self.active_leaf;
            while r != NO_LEAF {
                let rec = &mut self.leaf_recorders[r as usize];
                if !rec.aborted && scope_depth >= rec.fparam_depth {
                    rec.local_var_infos.push(var_info);
                }
                r = rec.outer;
            }
            if var
                .get_parent_node(compiler)
                .unwrap()
                .is_param_list(compiler)
            {
                // Always re-run by `traverse_var` on cache hits; setting the flag directly avoids
                // spuriously aborting an active recorder that references an enclosing parameter.
                self.real_var_info(var_info)
                    .has_non_local_or_non_literal_value = true;
            }
            // Cannot use canonicalUnremovableVarInfo for the 2 non-removable cases below, because
            // each varInfo needs to track what value is assigned to it for the purpose of
            // correctly allowing or preventing removal of properties set on it.
            // Rust-only (performance divergence): the recordings of summaries do not see this
            // mark. It goes to a new var info, which has no removables, and the hit of a summary
            // makes the var info the same way (`traverse_var`); recording it would end the
            // recording of a function whose first reference to an outer var makes its var info.
            let recording = std::mem::replace(&mut self.active_leaf, NO_LEAF);
            if !self.remove_globals && is_global {
                self.var_info_set_is_explicitly_not_removable(compiler, var_info, |_| {
                    "not removing globals".to_string()
                });
            } else if !self.remove_local_vars && !is_global {
                self.var_info_set_is_explicitly_not_removable(compiler, var_info, |_| {
                    "not removing locals".to_string()
                });
            }
            self.active_leaf = recording;
            self.var_info_map.insert(var, var_info);
            var_info
        }
    }
}

/// Return the NAME node associated with a function parameter (the child of a PARAM_LIST), or
/// null if there is no single name.
// port: RemoveUnusedCode#nameOfParam
fn name_of_param(ast: &Ast, param: NodeId) -> Option<NodeId> {
    match param.get_token(ast) {
        Token::NAME => Some(param),
        Token::DEFAULT_VALUE => name_of_param(ast, param.get_first_child(ast).unwrap()),
        Token::ITER_REST => name_of_param(ast, param.get_only_child(ast)),
        Token::ARRAY_PATTERN | Token::OBJECT_PATTERN => None,
        _ => panic!(
            "Unexpected child of PARAM_LIST: {}",
            param.to_string_tree(ast)
        ),
    }
}

impl RemoveUnusedCode {
    /// Removes any vars in the scope that were not referenced. Removes any assignments to those
    /// variables as well.
    // port: RemoveUnusedCode#removeUnreferencedVarsAndPolyfills
    fn remove_unreferenced_vars_and_polyfills(&mut self, compiler: &mut AbstractCompiler) {
        for index in 0..self.var_info_map.order.len() {
            let (var, var_info) = self.var_info_map.order[index];
            if !self.var_info_is_removable(var_info) {
                continue;
            }

            let record = RemovalLogRecord::for_var(var.get_name(compiler));
            self.removal_log
                .as_mut()
                .unwrap()
                .log(&mut || record.get(compiler));
            // Regardless of what happens to the original declaration,
            // we need to remove all assigns, because they may contain references
            // to other unreferenced variables.
            self.var_info_remove_all_removables(compiler, var_info);

            let name_node = var.get_name_node(compiler).unwrap();
            let to_remove = name_node.get_parent(compiler);
            match to_remove {
                Some(to_remove) if !already_removed(compiler, to_remove) => {
                    if NodeUtil::is_function_expression(compiler, to_remove) {
                        // TODO(bradfordcsmith): Add a Removable for this case.
                        if !self.preserve_function_expression_names {
                            let fn_name_node = to_remove.get_first_child(compiler).unwrap();
                            compiler.report_change_to_enclosing_scope(fn_name_node);
                            fn_name_node.set_string(compiler, "");
                        }
                    } else {
                        // Removables are not created for theses cases.
                        // function foo(unused1 = someSideEffectingValue, ...unused2) {}
                        // removeUnreferencedFunctionArgs() is responsible for removing these.
                        // TODO(bradfordcsmith): handle parameter declarations with removables
                        check_state!(
                            to_remove.is_param_list(compiler)
                                || (to_remove
                                    .get_parent(compiler)
                                    .unwrap()
                                    .is_param_list(compiler)
                                    && (to_remove.is_default_value(compiler)
                                        || to_remove.is_rest(compiler))),
                            "unremoved code: %s",
                            to_remove.to_string(compiler)
                        );
                    }
                }
                _ => {
                    // assignedVarInfo.removeAllRemovables () already removed it
                }
            }
        }

        for (key, polyfill) in self.polyfills.values() {
            if self.polyfill_infos[polyfill.0].is_removable {
                let record = RemovalLogRecord::for_polyfill(self.polyfill_info_get_name(polyfill));
                self.removal_log
                    .as_mut()
                    .unwrap()
                    .log(&mut || record.get(compiler));
                let removable = self.polyfill_infos[polyfill.0].removable;
                self.removable_remove(compiler, removable);
                self.polyfills.remove_value(&key, polyfill);
            }
        }
    }

    // port: RemoveUnusedCode#mayHaveSideEffects
    #[inline]
    fn may_have_side_effects(&mut self, compiler: &mut AbstractCompiler, node: NodeId) -> bool {
        // Rust-only (performance divergence): inline fast path for trivial side-effect-free leaves
        // and function expressions (`A.prototype.m = function(){}`, `this.x = 0`, `this.y = a`),
        // skipping `AstAnalyzer` dispatch and `expr_reads_call_flags`.
        match node.get_token(&compiler.ast) {
            Token::NUMBER
            | Token::STRINGLIT
            | Token::TRUE
            | Token::FALSE
            | Token::NULL
            | Token::THIS
            | Token::BIGINT
            | Token::REGEXP => return false,
            Token::NAME => return node.has_children(&compiler.ast),
            Token::FUNCTION => return NodeUtil::is_function_declaration(&compiler.ast, node),
            Token::ARRAYLIT | Token::OBJECTLIT if !node.has_children(&compiler.ast) => {
                return false;
            }
            Token::NOT | Token::NEG | Token::POS | Token::BITNOT | Token::VOID | Token::TYPEOF => {
                if let Some(c) = node.get_first_child(&compiler.ast)
                    && matches!(
                        c.get_token(&compiler.ast),
                        Token::NUMBER
                            | Token::STRINGLIT
                            | Token::TRUE
                            | Token::FALSE
                            | Token::NULL
                            | Token::THIS
                            | Token::BIGINT
                    )
                {
                    return false;
                }
            }
            _ => {}
        }
        // check for @pureOrBreakMyCode on call expressions.
        let result = if node.is_call(compiler)
            && let Some(js_doc_info) = node.get_jsdoc_info_ref(compiler)
            && js_doc_info.is_pure_or_break_my_code()
        {
            false
        } else {
            self.ast_analyzer.may_have_side_effects(compiler, node)
        };
        if self.active_leaf != NO_LEAF && expr_reads_call_flags(compiler, node) {
            self.note_flag_check(node, u8::from(result));
        }
        result
    }

    /// Makes a new PolyfillInfo, including the correct Removable. Parses the name to determine
    /// whether this is a global, static, or prototype polyfill.
    // port: RemoveUnusedCode#createPolyfillInfo
    fn create_polyfill_info(
        &mut self,
        compiler: &mut AbstractCompiler,
        call: NodeId,
        scope: ScopeId,
        name: &str,
    ) -> PolyfillInfoId {
        check_state!(call.get_parent(compiler).unwrap().is_expr_result(compiler));
        // Make the removable and polyfill info.  Add continuations for all arguments.
        let mut builder = RemovableBuilder::new();
        let mut n = call.get_first_child(compiler).unwrap().get_next(compiler);
        while let Some(arg) = n {
            builder = builder.add_continuation(Continuation::new(arg, scope));
            n = arg.get_next(compiler);
        }
        let call_parent = call.get_parent(compiler).unwrap();
        let removable = builder.build_polyfill(self, compiler, call_parent);
        let Some(last_dot) = name.rfind('.') else {
            return self.new_polyfill_info(removable, name, PolyfillInfoKind::Global);
        };
        let mut owner = &name[..last_dot];
        let prop = &name[last_dot + 1..];
        if owner.ends_with(DOT_PROTOTYPE) {
            owner = &owner[..owner.len() - DOT_PROTOTYPE.len()];
            return self.new_polyfill_info(
                removable,
                prop,
                PolyfillInfoKind::PrototypeProperty {
                    polyfill_owner_name: owner.to_string(),
                },
            );
        }
        self.new_polyfill_info(
            removable,
            prop,
            PolyfillInfoKind::StaticProperty {
                polyfill_owner_name: owner.to_string(),
            },
        )
    }

    // port: RemoveUnusedCode#removeExpressionCompletely
    fn remove_expression_completely(
        &mut self,
        compiler: &mut AbstractCompiler,
        expression: NodeId,
    ) {
        check_state!(
            !NodeUtil::is_expression_result_used(compiler, expression),
            "%s",
            expression.to_string(compiler)
        );
        let parent = expression.get_parent(compiler).unwrap();
        if parent.is_expr_result(compiler) {
            NodeUtil::delete_node(compiler, parent);
        } else if parent.is_comma(compiler) {
            // Expression is probably the first child of the comma,
            // but it could be the second if the entire comma expression value is unused.
            let other_child = match expression.get_next(compiler) {
                Some(next) => next,
                None => expression.get_previous(compiler).unwrap(),
            };
            let other_child = other_child.detach(compiler);
            self.replace_node_with(compiler, parent, other_child);
        } else {
            // value isn't needed, but we need to keep the AST valid.
            let zero = IR::number(compiler, 0.0).srcref(compiler, expression);
            self.replace_node_with(compiler, expression, zero);
        }
    }

    // port: RemoveUnusedCode#replaceNodeWith
    fn replace_node_with(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        replacement: NodeId,
    ) {
        compiler.report_change_to_enclosing_scope(n);
        n.replace_with(compiler, replacement);
        NodeUtil::mark_functions_deleted(compiler, n);
    }
}

// port: RemoveUnusedCode#alreadyRemoved
fn already_removed(ast: &Ast, n: NodeId) -> bool {
    let Some(parent) = n.get_parent(ast) else {
        return true;
    };
    if parent.is_root(ast) {
        return false;
    }
    already_removed(ast, parent)
}

/// True for `this.propertyName`
// port: RemoveUnusedCode#isThisDotProperty
fn is_this_dot_property(ast: &Ast, n: NodeId) -> bool {
    NodeUtil::is_normal_or_opt_chain_get_prop(ast, n)
        && n.get_first_child(ast).unwrap().is_this(ast)
}

/// True for `(something).prototype.propertyName`
// port: RemoveUnusedCode#isDotPrototypeDotProperty
fn is_dot_prototype_dot_property(ast: &Ast, n: NodeId) -> bool {
    NodeUtil::is_normal_or_opt_chain_get_prop(ast, n)
        && is_dot_prototype(ast, n.get_first_child(ast).unwrap())
}

/// If `value_node` has the form `qualifiedName || defaultValue` and `qualifiedName` matches
/// `target_node`, return `defaultValue`. Otherwise return `value_node`.
// port: RemoveUnusedCode#maybeUnwrapQnameOrDefaultValueNode
fn maybe_unwrap_qname_or_default_value_node(
    ast: &Ast,
    target_node: NodeId,
    value_node: NodeId,
) -> NodeId {
    if value_node.is_or(ast) && target_node.is_qualified_name(ast) {
        let lhs_of_or = check_not_null!(value_node.get_first_child(ast));
        if lhs_of_or.matches_qualified_name_node(ast, target_node) {
            // We use `matchesQualifiedName` rather than `isEquivalentTo` to properly handle the
            // variable declaration case where the assigned value is a child of the name we want
            // to match.
            return value_node.get_last_child(ast).unwrap();
        }
    }
    value_node
}

// ---------------------------------------------------------------------------------------------
// Removable
// ---------------------------------------------------------------------------------------------

// port: RemoveUnusedCode.Kind
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Kind {
    // X = something;
    VARIABLE,
    // X.propertyName = something;
    // X.prototype.propertyName = something;
    NAMED_PROPERTY,
    // X[expression] = something;
    // X.prototype[expression] = something;
    COMPUTED_PROPERTY,
}

/// The Java subclass of a `Removable`, with the subclass's own fields.
#[derive(Clone, Debug)]
enum RemovableKind {
    UnusedReadReference {
        reference_node: NodeId,
    },
    InstanceofName {
        instanceof_node: NodeId,
    },
    WeakUsageCall {
        weak_call_node: NodeId,
    },
    IncOrDecOp {
        inc_or_dec_node: NodeId,
        to_preserve: Option<NodeId>,
    },
    IndirectAssign {
        root: NodeId,
    },
    Polyfill {
        polyfill_node: NodeId,
        is_patch: bool,
    },
    ClassDeclaration {
        class_declaration_node: NodeId,
    },
    NamedClassExpression {
        class_node: NodeId,
    },
    ClassOrPrototypeNamedProperty {
        property_node: NodeId,
    },
    ObjectDefinePropertiesDefinition {
        property_node: NodeId,
    },
    FunctionDeclaration {
        function_declaration_node: NodeId,
    },
    NameDeclarationStatement {
        declaration_statement: NodeId,
    },
    Assign {
        assign_node: NodeId,
        kind: Kind,
        var_info: Option<VarInfoId>,
    },
    AnonymousPrototypeNamedPropertyAssign {
        assign_node: NodeId,
    },
    ClassSetupCall {
        call_node: NodeId,
        class_defining_call: bool,
    },
    VanillaForNameDeclaration {
        name_node: NodeId,
    },
}

/// Represents a portion of the AST that can be removed.
// port: RemoveUnusedCode.Removable
struct Removable {
    continuations: Pending<Continuation>,

    /// Rust-only (performance divergence): AST node carrying the property name (read via
    /// `get_string_ref(ast)` during the read-only analysis phase instead of cloning `JsString`
    /// into every `Removable`).
    property_name_node: Option<NodeId>,

    /// If this object represents a variable declaration or assignment of a value, this is the
    /// node representing where the value is being stored. e.g. the LHS of an assignment.
    target_node: Option<NodeId>,

    is_prototype_dot_property_reference: bool,
    is_this_dot_property_reference: bool,

    is_removed: bool,
    /// Rust-only: for `var.p = value`, whether a function or class was assigned to the var when
    /// Java comes to the assignment (`EventOrder`).
    after_function_value: bool,
    created_top_gate: u32,
    created_leaf: u32,

    kind: RemovableKind,
}

impl Removable {
    // port: RemoveUnusedCode.Removable#Removable
    fn new(target_node: Option<NodeId>, builder: RemovableBuilder, kind: RemovableKind) -> Self {
        Self {
            continuations: builder.continuations,
            property_name_node: builder.property_name_node,
            is_prototype_dot_property_reference: builder.is_prototype_dot_property_reference,
            is_this_dot_property_reference: builder.is_this_dot_property_reference,
            target_node,
            is_removed: false,
            after_function_value: false,
            created_top_gate: 0,
            created_leaf: NO_LEAF,
            kind,
        }
    }
}

impl RemoveUnusedCode {
    fn new_removable(&mut self, mut removable: Removable) -> RemovableId {
        if self.active_leaf != NO_LEAF {
            removable.created_top_gate = self.active_top_gate;
            removable.created_leaf = self.active_leaf;
            let cm = self.active_cond_mask;
            match &mut removable.continuations {
                Pending::Empty => {}
                Pending::One(c) => {
                    c.leaf_owner = self.active_leaf;
                    c.top_gate = self.active_top_gate;
                    c.cond_mask = cm;
                }
                Pending::Many(cs) => {
                    for c in cs {
                        c.leaf_owner = self.active_leaf;
                        c.top_gate = self.active_top_gate;
                        c.cond_mask = cm;
                    }
                }
            }
        }
        self.removables.push(removable);
        RemovableId(self.removables.len() - 1)
    }

    fn target_node(&self, removable: RemovableId) -> NodeId {
        self.removables[removable.0].target_node.unwrap()
    }

    // port: RemoveUnusedCode.Removable#getPropertyName
    #[inline]
    fn removable_property_name_ref<'a>(
        removables: &'a [Removable],
        ast: &'a Ast,
        removable: RemovableId,
    ) -> &'a JsString {
        let r = &removables[removable.0];
        match r.kind {
            RemovableKind::IndirectAssign { .. } => {
                let target_node = check_not_null!(r.target_node);
                check_state!(
                    target_node.is_get_prop(ast),
                    "%s",
                    target_node.to_string(ast)
                );
                target_node.get_string_ref(ast)
            }
            _ => check_not_null!(r.property_name_node).get_string_ref(ast),
        }
    }

    fn removable_get_property_name(&self, ast: &Ast, removable: RemovableId) -> JsString {
        let r = &self.removables[removable.0];
        match r.kind {
            RemovableKind::IndirectAssign { .. } => {
                self.indirect_assign_get_property_name(ast, removable)
            }
            _ => check_not_null!(r.property_name_node).get_string(ast),
        }
    }

    // port: RemoveUnusedCode.IndirectAssign#getPropertyName
    fn indirect_assign_get_property_name(&self, ast: &Ast, removable: RemovableId) -> JsString {
        let target_node = self.target_node(removable);
        check_state!(
            target_node.is_get_prop(ast),
            "%s",
            target_node.to_string(ast)
        );
        target_node.get_string(ast)
    }

    /// Remove the associated nodes from the AST, unless they've already been removed.
    // port: RemoveUnusedCode.Removable#remove
    fn removable_remove(&mut self, compiler: &mut AbstractCompiler, removable: RemovableId) {
        if !self.removables[removable.0].is_removed {
            self.removables[removable.0].is_removed = true;
            self.removable_remove_internal(compiler, removable);
        }
    }

    /// Remove the associated nodes from the AST.
    // port: RemoveUnusedCode.Removable#removeInternal
    fn removable_remove_internal(
        &mut self,
        compiler: &mut AbstractCompiler,
        removable: RemovableId,
    ) {
        match self.removables[removable.0].kind.clone() {
            RemovableKind::UnusedReadReference { reference_node } => {
                self.unused_read_reference_remove_internal(compiler, reference_node)
            }
            RemovableKind::InstanceofName { instanceof_node } => {
                self.instanceof_name_remove_internal(compiler, instanceof_node)
            }
            RemovableKind::WeakUsageCall { weak_call_node } => {
                self.weak_usage_call_remove_internal(compiler, weak_call_node)
            }
            RemovableKind::IncOrDecOp {
                inc_or_dec_node,
                to_preserve,
            } => self.inc_or_dec_op_remove_internal(compiler, inc_or_dec_node, to_preserve),
            RemovableKind::IndirectAssign { root } => {
                self.indirect_assign_remove_internal(compiler, removable, root)
            }
            RemovableKind::Polyfill { polyfill_node, .. } => {
                // port: RemoveUnusedCode.Polyfill#removeInternal
                NodeUtil::delete_node(compiler, polyfill_node);
            }
            RemovableKind::ClassDeclaration {
                class_declaration_node,
            } => {
                // port: RemoveUnusedCode.ClassDeclaration#removeInternal
                NodeUtil::delete_node(compiler, class_declaration_node);
            }
            RemovableKind::NamedClassExpression { class_node } => {
                self.named_class_expression_remove_internal(compiler, class_node)
            }
            RemovableKind::ClassOrPrototypeNamedProperty { property_node } => {
                // port: RemoveUnusedCode.ClassOrPrototypeNamedProperty#removeInternal
                NodeUtil::delete_node(compiler, property_node);
            }
            RemovableKind::ObjectDefinePropertiesDefinition { property_node } => {
                // port: RemoveUnusedCode.ObjectDefinePropertiesDefinition#removeInternal
                NodeUtil::delete_node(compiler, property_node);
            }
            RemovableKind::FunctionDeclaration {
                function_declaration_node,
            } => {
                // port: RemoveUnusedCode.FunctionDeclaration#removeInternal
                NodeUtil::delete_node(compiler, function_declaration_node);
            }
            RemovableKind::NameDeclarationStatement {
                declaration_statement,
            } => self.name_declaration_statement_remove_internal(compiler, declaration_statement),
            RemovableKind::Assign { assign_node, .. } => {
                self.assign_remove_internal(compiler, assign_node)
            }
            RemovableKind::AnonymousPrototypeNamedPropertyAssign { assign_node } => self
                .anonymous_prototype_named_property_assign_remove_internal(compiler, assign_node),
            RemovableKind::ClassSetupCall {
                call_node,
                class_defining_call,
            } => self.class_setup_call_remove_internal(compiler, call_node, class_defining_call),
            RemovableKind::VanillaForNameDeclaration { name_node } => {
                self.vanilla_for_name_declaration_remove_internal(compiler, name_node)
            }
        }
    }

    // port: RemoveUnusedCode.Removable#applyContinuations
    fn removable_apply_continuations(&mut self, removable: RemovableId) {
        // Emptying the list also records that the continuations have been applied.
        // Enqueue them in their original order, after the current traversal.
        let continuations = std::mem::take(&mut self.removables[removable.0].continuations);
        for &c in continuations.as_slice() {
            self.worklist.push_back(c);
        }
    }

    /// True if this object represents assignment to a variable.
    // port: RemoveUnusedCode.Removable#isVariableAssignment
    fn removable_is_variable_assignment(&self, ast: &Ast, removable: RemovableId) -> bool {
        match self.removables[removable.0].kind {
            // port: RemoveUnusedCode.IndirectAssign#isVariableAssignment
            RemovableKind::IndirectAssign { .. } => self.target_node(removable).is_name(ast),
            // port: RemoveUnusedCode.ClassDeclaration#isVariableAssignment
            RemovableKind::ClassDeclaration { .. } => true,
            // port: RemoveUnusedCode.FunctionDeclaration#isVariableAssignment
            RemovableKind::FunctionDeclaration { .. } => true,
            // port: RemoveUnusedCode.NameDeclarationStatement#isVariableAssignment
            RemovableKind::NameDeclarationStatement { .. } => true,
            // port: RemoveUnusedCode.Assign#isVariableAssignment
            RemovableKind::Assign { kind, .. } => kind == Kind::VARIABLE,
            // port: RemoveUnusedCode.VanillaForNameDeclaration#isVariableAssignment
            RemovableKind::VanillaForNameDeclaration { .. } => true,
            _ => false,
        }
    }

    /// True if this object represents a named property, either assignment or declaration.
    // port: RemoveUnusedCode.Removable#isNamedProperty
    fn removable_is_named_property(&self, ast: &Ast, removable: RemovableId) -> bool {
        match self.removables[removable.0].kind {
            // port: RemoveUnusedCode.IndirectAssign#isNamedProperty
            RemovableKind::IndirectAssign { .. } => self.target_node(removable).is_get_prop(ast),
            _ => self.removables[removable.0].property_name_node.is_some(),
        }
    }

    /// True if this object represents assignment to a named property.
    ///
    /// This does not include class or object literal member declarations.
    // port: RemoveUnusedCode.Removable#isNamedPropertyAssignment
    fn removable_is_named_property_assignment(&self, ast: &Ast, removable: RemovableId) -> bool {
        match self.removables[removable.0].kind {
            // port: RemoveUnusedCode.IndirectAssign#isNamedPropertyAssignment
            RemovableKind::IndirectAssign { .. } => self.target_node(removable).is_get_prop(ast),
            // port: RemoveUnusedCode.Assign#isNamedPropertyAssignment
            RemovableKind::Assign { kind, .. } => kind == Kind::NAMED_PROPERTY,
            _ => false,
        }
    }

    // port: RemoveUnusedCode.Removable#isAssignedValueLocal
    fn removable_is_assigned_value_local(&mut self, ast: &Ast, removable: RemovableId) -> bool {
        match self.removables[removable.0].kind {
            // port: RemoveUnusedCode.ClassDeclaration#isAssignedValueLocal
            RemovableKind::ClassDeclaration { .. } => true,
            // port: RemoveUnusedCode.FunctionDeclaration#isAssignedValueLocal
            // The declared function is always created locally.
            RemovableKind::FunctionDeclaration { .. } => true,
            RemovableKind::NameDeclarationStatement {
                declaration_statement,
            } => {
                let result =
                    name_declaration_statement_is_assigned_value_local(ast, declaration_statement);
                if self.active_leaf != NO_LEAF
                    && let Some(init) = declaration_statement
                        .get_only_child(ast)
                        .get_first_child(ast)
                {
                    let value_node = maybe_unwrap_qname_or_default_value_node(
                        ast,
                        declaration_statement.get_only_child(ast),
                        init,
                    );
                    if expr_reads_new_flags(ast, value_node) {
                        self.note_flag_check(value_node, FLAG_CHECK_LOCAL_VALUE | u8::from(result));
                    }
                }
                result
            }
            // port: RemoveUnusedCode.Assign#isAssignedValueLocal
            RemovableKind::Assign { assign_node, .. } => {
                let result = assign_get_local_assigned_value(ast, assign_node).is_some();
                if self.active_leaf != NO_LEAF
                    && !NodeUtil::is_expression_result_used(ast, assign_node)
                {
                    let value_node = maybe_unwrap_qname_or_default_value_node(
                        ast,
                        assign_node.get_first_child(ast).unwrap(),
                        assign_node.get_last_child(ast).unwrap(),
                    );
                    if expr_reads_new_flags(ast, value_node) {
                        self.note_flag_check(value_node, FLAG_CHECK_LOCAL_VALUE | u8::from(result));
                    }
                }
                result
            }
            RemovableKind::VanillaForNameDeclaration { name_node } => {
                let result = vanilla_for_name_declaration_is_assigned_value_local(ast, name_node);
                if self.active_leaf != NO_LEAF
                    && let Some(init) = name_node.get_first_child(ast)
                {
                    let value_node = maybe_unwrap_qname_or_default_value_node(ast, name_node, init);
                    if expr_reads_new_flags(ast, value_node) {
                        self.note_flag_check(value_node, FLAG_CHECK_LOCAL_VALUE | u8::from(result));
                    }
                }
                result
            }
            _ => false, // assume non-local by default
        }
    }

    /// Returns the Node representing the local value that is being assigned or `None` if the
    /// value is non-local or cannot be determined.
    // port: RemoveUnusedCode.Removable#getLocalAssignedValue
    fn removable_get_local_assigned_value(
        &self,
        ast: &Ast,
        removable: RemovableId,
    ) -> Option<NodeId> {
        match self.removables[removable.0].kind {
            // port: RemoveUnusedCode.ClassDeclaration#getLocalAssignedValue
            RemovableKind::ClassDeclaration {
                class_declaration_node,
            } => Some(class_declaration_node),
            // port: RemoveUnusedCode.FunctionDeclaration#getLocalAssignedValue
            RemovableKind::FunctionDeclaration {
                function_declaration_node,
            } => Some(function_declaration_node),
            RemovableKind::NameDeclarationStatement {
                declaration_statement,
            } => name_declaration_statement_get_local_assigned_value(ast, declaration_statement),
            RemovableKind::Assign { assign_node, .. } => {
                assign_get_local_assigned_value(ast, assign_node)
            }
            RemovableKind::VanillaForNameDeclaration { name_node } => {
                vanilla_for_name_declaration_get_local_assigned_value(ast, name_node)
            }
            _ => None,
        }
    }

    /// Is this a direct assignment to `varName.prototype`?
    // port: RemoveUnusedCode.Removable#isPrototypeAssignment
    #[inline]
    fn removable_is_prototype_assignment(&self, ast: &Ast, removable: RemovableId) -> bool {
        self.removable_is_named_property_assignment(ast, removable)
            && Self::removable_property_name_ref(&self.removables, ast, removable)
                == &*PROTOTYPE_JS_STR
    }

    /// Is this an assignment to a property on a prototype object?
    // port: RemoveUnusedCode.Removable#isPrototypeDotPropertyReference
    fn removable_is_prototype_dot_property_reference(&self, removable: RemovableId) -> bool {
        self.removables[removable.0].is_prototype_dot_property_reference
    }

    // port: RemoveUnusedCode.Removable#isClassOrPrototypeNamedProperty
    fn removable_is_class_or_prototype_named_property(
        &self,
        ast: &Ast,
        removable: RemovableId,
    ) -> bool {
        match self.removables[removable.0].kind {
            // port: RemoveUnusedCode.ClassOrPrototypeNamedProperty#isClassOrPrototypeNamedProperty
            RemovableKind::ClassOrPrototypeNamedProperty { .. } => {
                !self.removable_is_static_property(ast, removable)
            }
            _ => false,
        }
    }

    // port: RemoveUnusedCode.Removable#isPrototypeProperty
    fn removable_is_prototype_property(&self, ast: &Ast, removable: RemovableId) -> bool {
        match self.removables[removable.0].kind {
            // port: RemoveUnusedCode.AnonymousPrototypeNamedPropertyAssign#isPrototypeProperty
            RemovableKind::AnonymousPrototypeNamedPropertyAssign { .. } => true,
            _ => {
                self.removable_is_prototype_dot_property_reference(removable)
                    || self.removable_is_class_or_prototype_named_property(ast, removable)
            }
        }
    }

    // port: RemoveUnusedCode.Removable#isThisDotPropertyReference
    fn removable_is_this_dot_property_reference(&self, ast: &Ast, removable: RemovableId) -> bool {
        match self.removables[removable.0].kind {
            // port: RemoveUnusedCode.IndirectAssign#isThisDotPropertyReference
            RemovableKind::IndirectAssign { .. } => {
                is_this_dot_property(ast, self.target_node(removable))
            }
            _ => self.removables[removable.0].is_this_dot_property_reference,
        }
    }

    // port: RemoveUnusedCode.Removable#isObjectDefinePropertiesDefinition
    fn removable_is_object_define_properties_definition(&self, removable: RemovableId) -> bool {
        // port: RemoveUnusedCode.ObjectDefinePropertiesDefinition#isObjectDefinePropertiesDefinition
        matches!(
            self.removables[removable.0].kind,
            RemovableKind::ObjectDefinePropertiesDefinition { .. }
        )
    }

    // TODO(b/134610338): Combine this method with `isPrototypeProperty`.
    // port: RemoveUnusedCode.Removable#isStaticProperty
    fn removable_is_static_property(&self, ast: &Ast, removable: RemovableId) -> bool {
        match self.removables[removable.0].kind {
            // port: RemoveUnusedCode.ClassOrPrototypeNamedProperty#isStaticProperty
            RemovableKind::ClassOrPrototypeNamedProperty { property_node } => {
                property_node.is_static_member(ast)
            }
            // port: RemoveUnusedCode.Assign#isStaticProperty
            RemovableKind::Assign { kind, var_info, .. } => {
                if kind == Kind::NAMED_PROPERTY
                    && let Some(var_info) = var_info
                    && self.var_info_has_function_or_class_literal_value(var_info)
                {
                    // We have either
                    // `classOrFunctionVar.prop = something;` which is static
                    // or
                    // `classOrFunctionVar.prototype.prop = something;` which is not.
                    self.target_node(removable)
                        .get_first_child(ast)
                        .unwrap()
                        .is_name(ast)
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    /// Would a nonlocal or nonliteral value prevent removal of a variable associated with this
    /// `Removable`?
    ///
    /// True if the nature of this removable is such that a variable associated with it must not
    /// be removed if its value or its prototype is not a local, literal value.
    // port: RemoveUnusedCode.Removable#preventsRemovalOfVariableWithNonLocalValueOrPrototype
    fn removable_prevents_removal_of_variable_with_non_local_value_or_prototype(
        &self,
        ast: &Ast,
        removable: RemovableId,
    ) -> bool {
        match self.removables[removable.0].kind {
            // port: RemoveUnusedCode.InstanceofName#preventsRemovalOfVariableWithNonLocalValueOrPrototype
            // If we aren't sure where X comes from and what aliases it might have, we cannot be
            // sure there are no instances of it.
            RemovableKind::InstanceofName { .. } => true,
            // port: RemoveUnusedCode.IndirectAssign#preventsRemovalOfVariableWithNonLocalValueOrPrototype
            RemovableKind::IndirectAssign { .. } => {
                let target_node = self.target_node(removable);
                if target_node.is_get_prop(ast) {
                    let get_prop_lhs = target_node.get_first_child(ast).unwrap();
                    // assignment to varName.property or varName.prototype.property
                    // cannot be removed unless varName and varName.prototype have literal, local
                    // values.
                    get_prop_lhs.is_name(ast) || is_name_dot_prototype(ast, get_prop_lhs)
                } else {
                    false
                }
            }
            // port: RemoveUnusedCode.Assign#preventsRemovalOfVariableWithNonLocalValueOrPrototype
            // If we don't know where the variable comes from or where it may go, then we don't
            // know whether it is safe to remove assignments to properties on it.
            // port: RemoveUnusedCode.Assign#isComputedPropertyAssignment (`kind == COMPUTED_PROPERTY`)
            RemovableKind::Assign { kind, .. } => {
                kind == Kind::NAMED_PROPERTY || kind == Kind::COMPUTED_PROPERTY
            }
            // port: RemoveUnusedCode.ClassSetupCall#preventsRemovalOfVariableWithNonLocalValueOrPrototype
            // If we aren't sure where X comes from and what aliases it might have, we cannot be
            // sure it's safe to remove the class setup for it.
            RemovableKind::ClassSetupCall { .. } => true,
            _ => false,
        }
    }

    // port: RemoveUnusedCode.Removable#toString
    #[allow(dead_code)] // Java's toString, for debugging
    fn removable_to_string(&self, ast: &Ast, removable: RemovableId) -> String {
        match self.removables[removable.0].kind {
            // port: RemoveUnusedCode.UnusedReadReference#toString
            RemovableKind::UnusedReadReference { reference_node } => {
                format!("UnusedReadReference:{}", reference_node.to_string(ast))
            }
            // port: RemoveUnusedCode.InstanceofName#toString
            RemovableKind::InstanceofName { instanceof_node } => {
                format!("InstanceofName:{}", instanceof_node.to_string(ast))
            }
            // port: RemoveUnusedCode.WeakUsageCall#toString
            RemovableKind::WeakUsageCall { weak_call_node } => {
                format!("weakUsageCall:{}", weak_call_node.to_string(ast))
            }
            // port: RemoveUnusedCode.IncOrDecOp#toString
            RemovableKind::IncOrDecOp {
                inc_or_dec_node, ..
            } => format!("IncOrDecOp:{}", inc_or_dec_node.to_string(ast)),
            // port: RemoveUnusedCode.Polyfill#toString
            RemovableKind::Polyfill {
                polyfill_node,
                is_patch,
            } => format!(
                "{}{}",
                if is_patch { "Patch:" } else { "Polyfill:" },
                polyfill_node.to_string(ast)
            ),
            // port: RemoveUnusedCode.ClassDeclaration#toString
            RemovableKind::ClassDeclaration {
                class_declaration_node,
            } => format!("ClassDeclaration:{}", class_declaration_node.to_string(ast)),
            // port: RemoveUnusedCode.NamedClassExpression#toString
            RemovableKind::NamedClassExpression { class_node } => {
                format!("NamedClassExpression:{}", class_node.to_string(ast))
            }
            // port: RemoveUnusedCode.ClassOrPrototypeNamedProperty#toString
            RemovableKind::ClassOrPrototypeNamedProperty { property_node } => {
                format!(
                    "ClassOrPrototypeNamedProperty:{}",
                    property_node.to_string(ast)
                )
            }
            // port: RemoveUnusedCode.FunctionDeclaration#toString
            RemovableKind::FunctionDeclaration {
                function_declaration_node,
            } => format!(
                "FunctionDeclaration:{}",
                function_declaration_node.to_string(ast)
            ),
            // port: RemoveUnusedCode.NameDeclarationStatement#toString
            RemovableKind::NameDeclarationStatement {
                declaration_statement,
            } => format!("NameDeclStmt:{}", declaration_statement.to_string(ast)),
            // port: RemoveUnusedCode.Assign#toString
            RemovableKind::Assign { assign_node, .. } => {
                format!("Assign:{}", assign_node.to_string(ast))
            }
            // port: RemoveUnusedCode.AnonymousPrototypeNamedPropertyAssign#toString
            RemovableKind::AnonymousPrototypeNamedPropertyAssign { assign_node } => format!(
                "AnonymousPrototypeNamedPropertyAssign:{}",
                assign_node.to_string(ast)
            ),
            // port: RemoveUnusedCode.ClassSetupCall#toString
            RemovableKind::ClassSetupCall { call_node, .. } => {
                format!("ClassSetupCall:{}", call_node.to_string(ast))
            }
            // Object#toString (no override): class name and identity hash
            RemovableKind::IndirectAssign { .. }
            | RemovableKind::ObjectDefinePropertiesDefinition { .. }
            | RemovableKind::VanillaForNameDeclaration { .. } => {
                format!("Removable@{}", removable.0)
            }
        }
    }
}

// port: RemoveUnusedCode.RemovableBuilder
#[derive(Default)]
struct RemovableBuilder {
    continuations: Pending<Continuation>,

    property_name_node: Option<NodeId>,
    is_prototype_dot_property_reference: bool,
    is_this_dot_property_reference: bool,
}

impl RemovableBuilder {
    fn new() -> Self {
        Self::default()
    }

    // port: RemoveUnusedCode.RemovableBuilder#addContinuation
    fn add_continuation(mut self, continuation: Continuation) -> Self {
        self.continuations.push(continuation);
        self
    }

    // port: RemoveUnusedCode.RemovableBuilder#setIsPrototypeDotPropertyReference
    fn set_is_prototype_dot_property_reference(mut self, value: bool) -> Self {
        self.is_prototype_dot_property_reference = value;
        self
    }

    // port: RemoveUnusedCode.RemovableBuilder#setIsThisDotPropertyReference
    fn set_is_this_dot_property_reference(mut self, value: bool) -> Self {
        self.is_this_dot_property_reference = value;
        self
    }

    // port: RemoveUnusedCode.RemovableBuilder#buildIndirectAssign
    fn build_indirect_assign(
        self,
        rc: &mut RemoveUnusedCode,
        ast: &Ast,
        root: NodeId,
        target_node: NodeId,
    ) -> RemovableId {
        // port: RemoveUnusedCode.IndirectAssign#IndirectAssign
        let removable = Removable::new(
            Some(target_node),
            self,
            RemovableKind::IndirectAssign { root },
        );
        let root_parent = root.get_parent(ast).unwrap();
        check_state!(
            root_parent.is_destructuring_pattern(ast) || root_parent.is_param_list(ast),
            "%s",
            root_parent.to_string(ast)
        );
        check_state!(
            target_node.is_name(ast) || target_node.is_get_prop(ast),
            "%s",
            target_node.to_string(ast)
        );
        rc.new_removable(removable)
    }

    // port: RemoveUnusedCode.RemovableBuilder#buildPolyfill
    fn build_polyfill(
        self,
        rc: &mut RemoveUnusedCode,
        ast: &Ast,
        polyfill_node: NodeId,
    ) -> RemovableId {
        // port: RemoveUnusedCode.Polyfill#Polyfill
        let is_patch = polyfill_node
            .get_first_first_child(ast)
            .unwrap()
            .get_string(ast)
            .to_string_lossy()
            .contains("patch");
        rc.new_removable(Removable::new(
            /* targetNode= */ None,
            self,
            RemovableKind::Polyfill {
                polyfill_node,
                is_patch,
            },
        ))
    }

    // port: RemoveUnusedCode.RemovableBuilder#buildClassDeclaration
    fn build_class_declaration(
        self,
        rc: &mut RemoveUnusedCode,
        ast: &Ast,
        class_node: NodeId,
    ) -> RemovableId {
        // port: RemoveUnusedCode.ClassDeclaration#ClassDeclaration
        // First child of the CLASS is the NAME node for the name to which the class is being
        // assigned.
        rc.new_removable(Removable::new(
            class_node.get_first_child(ast),
            self,
            RemovableKind::ClassDeclaration {
                class_declaration_node: class_node,
            },
        ))
    }

    // port: RemoveUnusedCode.RemovableBuilder#buildNamedClassExpression
    fn build_named_class_expression(
        self,
        rc: &mut RemoveUnusedCode,
        ast: &Ast,
        class_node: NodeId,
    ) -> RemovableId {
        // port: RemoveUnusedCode.NamedClassExpression#NamedClassExpression
        rc.new_removable(Removable::new(
            class_node.get_first_child(ast),
            self,
            RemovableKind::NamedClassExpression { class_node },
        ))
    }

    // port: RemoveUnusedCode.RemovableBuilder#buildClassOrPrototypeNamedProperty
    fn build_class_or_prototype_named_property(
        mut self,
        rc: &mut RemoveUnusedCode,
        ast: &Ast,
        property_node: NodeId,
    ) -> RemovableId {
        check_argument!(
            property_node.is_member_function_def(ast)
                || property_node.is_member_field_def(ast)
                || NodeUtil::is_get_or_set_key(ast, property_node)
                || (property_node.is_string_key(ast) && !property_node.is_quoted_string_key(ast)),
            "%s",
            property_node.to_string(ast)
        );
        self.property_name_node = Some(property_node);
        // port: RemoveUnusedCode.ClassOrPrototypeNamedProperty#ClassOrPrototypeNamedProperty
        rc.new_removable(Removable::new(
            /* targetNode= */ None,
            self,
            RemovableKind::ClassOrPrototypeNamedProperty { property_node },
        ))
    }

    // port: RemoveUnusedCode.RemovableBuilder#buildObjectDefinePropertiesDefinition
    fn build_object_define_properties_definition(
        mut self,
        rc: &mut RemoveUnusedCode,
        _ast: &Ast,
        property_node: NodeId,
    ) -> RemovableId {
        self.property_name_node = Some(property_node);
        // port: RemoveUnusedCode.ObjectDefinePropertiesDefinition#ObjectDefinePropertiesDefinition
        rc.new_removable(Removable::new(
            /* targetNode= */ None,
            self,
            RemovableKind::ObjectDefinePropertiesDefinition { property_node },
        ))
    }

    // port: RemoveUnusedCode.RemovableBuilder#buildFunctionDeclaration
    fn build_function_declaration(
        self,
        rc: &mut RemoveUnusedCode,
        ast: &Ast,
        function_node: NodeId,
    ) -> RemovableId {
        // port: RemoveUnusedCode.FunctionDeclaration#FunctionDeclaration
        rc.new_removable(Removable::new(
            function_node.get_first_child(ast),
            self,
            RemovableKind::FunctionDeclaration {
                function_declaration_node: function_node,
            },
        ))
    }

    // port: RemoveUnusedCode.RemovableBuilder#buildNameDeclarationStatement
    fn build_name_declaration_statement(
        self,
        rc: &mut RemoveUnusedCode,
        ast: &Ast,
        declaration_statement: NodeId,
    ) -> RemovableId {
        // port: RemoveUnusedCode.NameDeclarationStatement#NameDeclarationStatement
        let removable = Removable::new(
            Some(declaration_statement.get_only_child(ast)),
            self,
            RemovableKind::NameDeclarationStatement {
                declaration_statement,
            },
        );
        check_argument!(
            NodeUtil::is_name_declaration(ast, Some(declaration_statement)),
            "%s",
            declaration_statement.to_string(ast)
        );
        rc.new_removable(removable)
    }

    // port: RemoveUnusedCode.RemovableBuilder#buildNamedPropertyAssign(Node,Node)
    fn build_named_property_assign(
        self,
        rc: &mut RemoveUnusedCode,
        ast: &Ast,
        assign_node: NodeId,
        property_node: NodeId,
    ) -> RemovableId {
        self.build_named_property_assign_with_var_info(rc, ast, assign_node, property_node, None)
    }

    // port: RemoveUnusedCode.RemovableBuilder#buildNamedPropertyAssign(Node,Node,VarInfo)
    fn build_named_property_assign_with_var_info(
        mut self,
        rc: &mut RemoveUnusedCode,
        ast: &Ast,
        assign_node: NodeId,
        property_node: NodeId,
        var_info: Option<VarInfoId>,
    ) -> RemovableId {
        self.property_name_node = Some(property_node);
        Self::new_assign(
            self,
            rc,
            ast,
            assign_node,
            Kind::NAMED_PROPERTY,
            Some(property_node),
            var_info,
        )
    }

    // port: RemoveUnusedCode.RemovableBuilder#buildComputedPropertyAssign
    fn build_computed_property_assign(
        self,
        rc: &mut RemoveUnusedCode,
        ast: &Ast,
        assign_node: NodeId,
        property_node: NodeId,
        var_info: VarInfoId,
    ) -> RemovableId {
        Self::new_assign(
            self,
            rc,
            ast,
            assign_node,
            Kind::COMPUTED_PROPERTY,
            Some(property_node),
            Some(var_info),
        )
    }

    // port: RemoveUnusedCode.RemovableBuilder#buildVariableAssign
    fn build_variable_assign(
        self,
        rc: &mut RemoveUnusedCode,
        ast: &Ast,
        assign_node: NodeId,
        var_info: VarInfoId,
    ) -> RemovableId {
        Self::new_assign(
            self,
            rc,
            ast,
            assign_node,
            Kind::VARIABLE,
            /* propertyNode= */ None,
            Some(var_info),
        )
    }

    // port: RemoveUnusedCode.Assign#Assign
    fn new_assign(
        builder: RemovableBuilder,
        rc: &mut RemoveUnusedCode,
        ast: &Ast,
        assign_node: NodeId,
        kind: Kind,
        property_node: Option<NodeId>,
        var_info: Option<VarInfoId>,
    ) -> RemovableId {
        let removable = Removable::new(
            assign_node.get_first_child(ast),
            builder,
            RemovableKind::Assign {
                assign_node,
                kind,
                var_info,
            },
        );
        check_argument!(
            NodeUtil::is_assignment_op(ast, assign_node),
            "%s",
            assign_node.to_string(ast)
        );
        let property_node_string = || match property_node {
            None => "null".to_string(),
            Some(n) => n.to_string(ast),
        };
        if kind == Kind::VARIABLE {
            check_argument!(
                property_node.is_none(),
                "got property node for simple variable assignment: %s",
                property_node_string()
            );
            check_argument!(
                var_info.is_some(),
                "missing VarInfo for variable assignment: %s",
                property_node_string()
            );
        } else {
            check_argument!(property_node.is_some(), "missing property node");
            if kind == Kind::NAMED_PROPERTY {
                check_argument!(
                    property_node.unwrap().is_get_prop(ast),
                    "property name is not a GETPROP: %s",
                    property_node_string()
                );
            }
        }
        rc.new_removable(removable)
    }

    // port: RemoveUnusedCode.RemovableBuilder#buildClassSetupCall(Node)
    fn build_class_setup_call(
        self,
        rc: &mut RemoveUnusedCode,
        ast: &Ast,
        call_node: NodeId,
    ) -> RemovableId {
        self.build_class_setup_call_with_class_defining_call(
            rc, ast, call_node, /* classDefiningCall= */ false,
        )
    }

    // port: RemoveUnusedCode.RemovableBuilder#buildClassSetupCall(Node,boolean)
    fn build_class_setup_call_with_class_defining_call(
        self,
        rc: &mut RemoveUnusedCode,
        _ast: &Ast,
        call_node: NodeId,
        class_defining_call: bool,
    ) -> RemovableId {
        // port: RemoveUnusedCode.ClassSetupCall#ClassSetupCall
        rc.new_removable(Removable::new(
            /* targetNode= */ None,
            self,
            RemovableKind::ClassSetupCall {
                call_node,
                class_defining_call,
            },
        ))
    }

    // port: RemoveUnusedCode.RemovableBuilder#buildVanillaForNameDeclaration
    fn build_vanilla_for_name_declaration(
        self,
        rc: &mut RemoveUnusedCode,
        _ast: &Ast,
        name_node: NodeId,
    ) -> RemovableId {
        // port: RemoveUnusedCode.VanillaForNameDeclaration#VanillaForNameDeclaration
        rc.new_removable(Removable::new(
            Some(name_node),
            self,
            RemovableKind::VanillaForNameDeclaration { name_node },
        ))
    }

    // port: RemoveUnusedCode.RemovableBuilder#buildAnonymousPrototypeNamedPropertyAssign
    fn build_anonymous_prototype_named_property_assign(
        mut self,
        rc: &mut RemoveUnusedCode,
        ast: &Ast,
        assign_node: NodeId,
        property_node: NodeId,
    ) -> RemovableId {
        self.property_name_node = Some(property_node);
        // port: RemoveUnusedCode.AnonymousPrototypeNamedPropertyAssign#AnonymousPrototypeNamedPropertyAssign
        check_not_null!(self.property_name_node);
        let removable = Removable::new(
            assign_node.get_first_child(ast),
            self,
            RemovableKind::AnonymousPrototypeNamedPropertyAssign { assign_node },
        );
        check_argument!(assign_node.is_assign(ast), "%s", assign_node.to_string(ast));
        rc.new_removable(removable)
    }

    // port: RemoveUnusedCode.RemovableBuilder#buildIncOrDepOp
    fn build_inc_or_dep_op(
        mut self,
        rc: &mut RemoveUnusedCode,
        ast: &Ast,
        inc_or_dec_op: NodeId,
        property_node: NodeId,
        to_preseve: Option<NodeId>,
    ) -> RemovableId {
        self.property_name_node = Some(property_node);
        // port: RemoveUnusedCode.IncOrDecOp#IncOrDecOp
        let removable = Removable::new(
            Some(inc_or_dec_op.get_only_child(ast)),
            self,
            RemovableKind::IncOrDecOp {
                inc_or_dec_node: inc_or_dec_op,
                to_preserve: to_preseve,
            },
        );
        check_argument!(
            inc_or_dec_op.is_inc(ast) || inc_or_dec_op.is_dec(ast),
            "%s",
            inc_or_dec_op.to_string(ast)
        );

        let arg = inc_or_dec_op.get_only_child(ast);
        // TODO(bradfordcsmith): handle `name;` and `name.property;` references
        check_state!(
            is_this_dot_property(ast, arg) || is_dot_prototype_dot_property(ast, arg),
            "%s",
            arg.to_string(ast)
        );
        rc.new_removable(removable)
    }

    // port: RemoveUnusedCode.RemovableBuilder#buildUnusedReadReference
    fn build_unused_read_reference(
        mut self,
        rc: &mut RemoveUnusedCode,
        ast: &Ast,
        reference_node: NodeId,
        property_node: NodeId,
    ) -> RemovableId {
        self.property_name_node = Some(property_node);
        // port: RemoveUnusedCode.UnusedReadReference#UnusedReadReference
        let removable = Removable::new(
            /* targetNode= */ None,
            self,
            RemovableKind::UnusedReadReference { reference_node },
        );
        // TODO(bradfordcsmith): handle `name;` and `name.property;` references
        check_state!(
            is_this_dot_property(ast, reference_node)
                || is_dot_prototype_dot_property(ast, reference_node),
            "%s",
            reference_node.to_string(ast)
        );
        rc.new_removable(removable)
    }

    // port: RemoveUnusedCode.RemovableBuilder#buildInstanceofName
    fn build_instanceof_name(
        self,
        rc: &mut RemoveUnusedCode,
        ast: &Ast,
        instanceof_node: NodeId,
    ) -> RemovableId {
        // port: RemoveUnusedCode.InstanceofName#InstanceofName
        let removable = Removable::new(
            /* targetNode= */ None,
            self,
            RemovableKind::InstanceofName { instanceof_node },
        );
        check_argument!(
            instanceof_node.is_instance_of(ast),
            "%s",
            instanceof_node.to_string(ast)
        );
        rc.new_removable(removable)
    }

    // port: RemoveUnusedCode.RemovableBuilder#buildWeakUsageCall
    fn build_weak_usage_call(
        self,
        rc: &mut RemoveUnusedCode,
        ast: &Ast,
        weak_usage_call: NodeId,
    ) -> RemovableId {
        // port: RemoveUnusedCode.WeakUsageCall#WeakUsageCall
        let removable = Removable::new(
            /* targetNode= */ None,
            self,
            RemovableKind::WeakUsageCall {
                weak_call_node: weak_usage_call,
            },
        );
        check_argument!(
            weak_usage_call.is_call(ast),
            "%s",
            weak_usage_call.to_string(ast)
        );
        rc.new_removable(removable)
    }
}

impl RemoveUnusedCode {
    // port: RemoveUnusedCode.UnusedReadReference#removeInternal
    fn unused_read_reference_remove_internal(
        &mut self,
        compiler: &mut AbstractCompiler,
        reference_node: NodeId,
    ) {
        if !already_removed(compiler, reference_node) {
            if is_this_dot_property(compiler, reference_node) {
                self.remove_expression_completely(compiler, reference_node);
            } else {
                check_state!(
                    is_dot_prototype_dot_property(compiler, reference_node),
                    "%s",
                    reference_node.to_string(compiler)
                );
                // objExpression.prototype.propertyName
                let obj_expression = reference_node.get_first_first_child(compiler).unwrap();
                if self.may_have_side_effects(compiler, obj_expression) {
                    let detached = obj_expression.detach(compiler);
                    self.replace_node_with(compiler, reference_node, detached);
                } else {
                    self.remove_expression_completely(compiler, reference_node);
                }
            }
        }
    }

    // port: RemoveUnusedCode.InstanceofName#removeInternal
    fn instanceof_name_remove_internal(
        &mut self,
        compiler: &mut AbstractCompiler,
        instanceof_node: NodeId,
    ) {
        if !already_removed(compiler, instanceof_node) {
            let lhs = instanceof_node.get_first_child(compiler).unwrap();
            let false_node = IR::false_node(compiler).srcref(compiler, instanceof_node);
            if self.may_have_side_effects(compiler, lhs) {
                let lhs = lhs.detach(compiler);
                let comma = IR::comma(compiler, lhs, false_node).srcref(compiler, instanceof_node);
                self.replace_node_with(compiler, instanceof_node, comma);
            } else {
                self.replace_node_with(compiler, instanceof_node, false_node);
            }
        }
    }

    // port: RemoveUnusedCode.WeakUsageCall#removeInternal
    fn weak_usage_call_remove_internal(
        &mut self,
        compiler: &mut AbstractCompiler,
        weak_call_node: NodeId,
    ) {
        if !already_removed(compiler, weak_call_node) {
            let undefined_node = NodeUtil::new_undefined_node(compiler, Some(weak_call_node));
            self.replace_node_with(compiler, weak_call_node, undefined_node);
        }
    }

    // port: RemoveUnusedCode.IncOrDecOp#removeInternal
    fn inc_or_dec_op_remove_internal(
        &mut self,
        compiler: &mut AbstractCompiler,
        inc_or_dec_node: NodeId,
        to_preserve: Option<NodeId>,
    ) {
        if already_removed(compiler, inc_or_dec_node) {
            return;
        }

        let arg = inc_or_dec_node.get_only_child(compiler);
        check_state!(arg.is_get_prop(compiler), "%s", arg.to_string(compiler));

        match to_preserve {
            None => self.remove_expression_completely(compiler, inc_or_dec_node),
            Some(to_preserve) => {
                let detached = to_preserve.detach(compiler);
                self.replace_node_with(compiler, inc_or_dec_node, detached);
            }
        }
    }

    // port: RemoveUnusedCode.IndirectAssign#removeInternal
    fn indirect_assign_remove_internal(
        &mut self,
        compiler: &mut AbstractCompiler,
        removable: RemovableId,
        root: NodeId,
    ) {
        if !already_removed(compiler, self.target_node(removable)) {
            self.indirect_assign_remove_root(compiler, root);
        }
    }

    // port: RemoveUnusedCode.IndirectAssign#removeRoot
    fn indirect_assign_remove_root(&mut self, compiler: &mut AbstractCompiler, root: NodeId) {
        let root_parent = root.get_parent(compiler).unwrap();

        match root_parent.get_token(compiler) {
            Token::ARRAY_PATTERN => {
                // [a, root, b] = something;
                // [a, root] = something;
                // Replace root with an empty node to avoid messing up the order of patterns,
                // then clean up trailing empties.
                let empty = IR::empty(compiler).srcref(compiler, root);
                self.replace_node_with(compiler, root, empty);
                // We prefer `[a, b]` to `[a, b, , , , ]`
                // So remove any trailing empty nodes.
                let mut maybe_empty = root_parent.get_last_child(compiler);
                while let Some(e) = maybe_empty
                    && e.is_empty(compiler)
                {
                    e.detach(compiler);
                    maybe_empty = root_parent.get_last_child(compiler);
                }
                compiler.report_change_to_enclosing_scope(root_parent);
                // TODO(bradfordcsmith): If the array pattern is now empty, try to remove it
                // entirely.
            }
            Token::PARAM_LIST => {
                if !root.is_default_value(compiler) {
                    // removeUnreferencedFunctionArgs() is responsible for removal of function
                    // parameter positions, so all we can do here is remove the default value.
                    // NOTE: traverseRest() avoids creating a removable for a rest parameter.
                    // TODO(bradfordcsmith): Handle parameter removal consistently with other
                    // removals.
                    return;
                }

                // function(removableName = removableValue)
                compiler.report_change_to_enclosing_scope(root_parent);
                // preserve the slot in the parameter list
                let name = root.get_first_child(compiler).unwrap();
                check_state!(name.is_name(compiler));
                if root_parent.get_last_child(compiler) == Some(root)
                    && self.remove_globals
                    && self.can_remove_parameters(compiler, root_parent)
                {
                    // function(p1, removableName = removableDefault)
                    // and we're allowed to remove the parameter entirely
                    root.detach(compiler);
                } else {
                    // function(removableName = removableDefault, otherParam)
                    // or removableName is at the end, but cannot be completely removed.
                    let name = name.detach(compiler);
                    root.replace_with(compiler, name);
                }
                NodeUtil::mark_functions_deleted(compiler, root);
            }
            Token::OBJECT_PATTERN => {
                // ({ [propExpression]: root } = something)
                // becomes
                // ({} = something)
                NodeUtil::delete_node(compiler, root)
            }
            _ => panic!(
                "Unexpected parent of indirect assignment: {}",
                root_parent.to_string_tree(compiler)
            ),
        }
    }

    // port: RemoveUnusedCode.NamedClassExpression#removeInternal
    fn named_class_expression_remove_internal(
        &mut self,
        compiler: &mut AbstractCompiler,
        class_node: NodeId,
    ) {
        if !already_removed(compiler, class_node) {
            let name_node = class_node.get_first_child(compiler).unwrap();
            if !name_node.is_empty(compiler) {
                // Just empty the class's name. If the expression is assigned to an unused
                // variable, then the whole class might still be removed as part of that
                // assignment.
                let empty = IR::empty(compiler).srcref(compiler, name_node);
                name_node.replace_with(compiler, empty);
                compiler.report_change_to_enclosing_scope(class_node);
            }
        }
    }

    // port: RemoveUnusedCode.NameDeclarationStatement#removeInternal
    fn name_declaration_statement_remove_internal(
        &mut self,
        compiler: &mut AbstractCompiler,
        declaration_statement: NodeId,
    ) {
        let name_node = declaration_statement.get_only_child(compiler);
        let value_node = name_node.get_first_child(compiler);
        if let Some(value_node) = value_node
            && self.may_have_side_effects(compiler, value_node)
        {
            compiler.report_change_to_enclosing_scope(declaration_statement);
            value_node.detach(compiler);
            let expr_result = IR::expr_result(compiler, value_node).srcref(compiler, value_node);
            declaration_statement.replace_with(compiler, expr_result);
        } else {
            NodeUtil::delete_node(compiler, declaration_statement);
        }
    }

    /// Replace the current assign with its right hand side.
    // port: RemoveUnusedCode.Assign#removeInternal
    fn assign_remove_internal(&mut self, compiler: &mut AbstractCompiler, assign_node: NodeId) {
        if already_removed(compiler, assign_node) {
            return;
        }
        let parent = assign_node.get_parent(compiler).unwrap();
        compiler.report_change_to_enclosing_scope(parent);
        let lhs = assign_node.get_first_child(compiler).unwrap();
        let rhs = assign_node.get_second_child(compiler).unwrap();
        let must_preserve_rhs = self.may_have_side_effects(compiler, rhs)
            || NodeUtil::is_expression_result_used(compiler, assign_node);
        let must_preserve_get_elm_expr = lhs.is_get_elem(compiler)
            && self.may_have_side_effects(compiler, lhs.get_last_child(compiler).unwrap());

        if must_preserve_rhs && must_preserve_get_elm_expr {
            let key = lhs.get_last_child(compiler).unwrap().detach(compiler);
            let rhs = rhs.detach(compiler);
            let replacement = IR::comma(compiler, key, rhs).srcref(compiler, assign_node);
            self.replace_node_with(compiler, assign_node, replacement);
        } else if must_preserve_get_elm_expr {
            let key = lhs.get_last_child(compiler).unwrap().detach(compiler);
            self.replace_node_with(compiler, assign_node, key);
        } else if must_preserve_rhs {
            let rhs = rhs.detach(compiler);
            self.replace_node_with(compiler, assign_node, rhs);
        } else {
            self.remove_expression_completely(compiler, assign_node);
        }
    }

    // port: RemoveUnusedCode.AnonymousPrototypeNamedPropertyAssign#removeInternal
    fn anonymous_prototype_named_property_assign_remove_internal(
        &mut self,
        compiler: &mut AbstractCompiler,
        assign_node: NodeId,
    ) {
        if already_removed(compiler, assign_node) {
            return;
        }
        let parent = assign_node.get_parent(compiler).unwrap();
        compiler.report_change_to_enclosing_scope(parent);
        let lhs = assign_node.get_first_child(compiler).unwrap();
        let rhs = assign_node.get_last_child(compiler).unwrap();

        check_state!(lhs.is_get_prop(compiler), "%s", lhs.to_string(compiler));
        let obj_dot_prototype = lhs.get_first_child(compiler).unwrap();
        check_state!(
            obj_dot_prototype.is_get_prop(compiler),
            "%s",
            obj_dot_prototype.to_string(compiler)
        );
        let obj_expression = obj_dot_prototype.get_first_child(compiler).unwrap();
        check_state!(
            obj_dot_prototype.get_string_ref(compiler) == "prototype",
            "%s",
            obj_dot_prototype.to_string(compiler)
        );

        let must_preserve_rhs = self.may_have_side_effects(compiler, rhs)
            || NodeUtil::is_expression_result_used(compiler, assign_node);
        let must_preserve_obj_expression = self.may_have_side_effects(compiler, obj_expression);

        if must_preserve_rhs && must_preserve_obj_expression {
            let obj_expression = obj_expression.detach(compiler);
            let rhs = rhs.detach(compiler);
            let replacement =
                IR::comma(compiler, obj_expression, rhs).srcref(compiler, assign_node);
            self.replace_node_with(compiler, assign_node, replacement);
        } else if must_preserve_obj_expression {
            let obj_expression = obj_expression.detach(compiler);
            self.replace_node_with(compiler, assign_node, obj_expression);
        } else if must_preserve_rhs {
            let rhs = rhs.detach(compiler);
            self.replace_node_with(compiler, assign_node, rhs);
        } else {
            self.remove_expression_completely(compiler, assign_node);
        }
    }

    // port: RemoveUnusedCode.ClassSetupCall#removeInternal
    fn class_setup_call_remove_internal(
        &mut self,
        compiler: &mut AbstractCompiler,
        call_node: NodeId,
        class_defining_call: bool,
    ) {
        if already_removed(compiler, call_node) {
            return;
        }
        let parent = call_node.get_parent(compiler).unwrap();

        let mut replacement: Option<NodeId> = None;
        // Need to keep call args that have side effects.
        // Easiest thing to do is break apart the call node as we go.
        // First child is the callee (aka. Object.defineProperties or equivalent).
        let callee = call_node.get_first_child(compiler).unwrap();
        while let Some(arg) = call_node
            .get_last_child(compiler)
            .filter(|&arg| arg != callee)
        {
            // If this is a class defining call, the arguments are well defined and verified so
            // they are always safe to drop. Check side effects before detaching because
            // mayHaveSideEffects() inspects arg.getParent() (e.g. NodeUtil.isFunctionDeclaration()
            // for a FUNCTION argument).
            let keep_for_side_effects =
                !class_defining_call && self.may_have_side_effects(compiler, arg);
            arg.detach(compiler);
            if keep_for_side_effects {
                replacement = Some(match replacement {
                    None => arg,
                    Some(replacement) => {
                        IR::comma(compiler, arg, replacement).srcref(compiler, call_node)
                    }
                });
            } else {
                NodeUtil::mark_functions_deleted(compiler, arg);
            }
        }
        callee.detach(compiler);

        // This can be part of an arbitrary expression but the results must be unused.
        if let Some(replacement) = replacement {
            self.replace_node_with(compiler, call_node, replacement);
        } else if parent.is_expr_result(compiler) {
            NodeUtil::delete_node(compiler, parent);
        } else {
            // We have been asked to remove the value inside an expression. This will only happen
            // if we know the result of this sub-expression is otherwise unused (doesn't change
            // the result of the expression when removed).
            if parent.is_comma(compiler) || parent.is_and(compiler) || parent.is_or(compiler) {
                if parent.get_first_child(compiler) == Some(call_node) {
                    // `(goog.inherits(A, B), something)` -> `something`
                    let rhs = check_not_null!(call_node.get_next(compiler));
                    compiler.report_change_to_enclosing_scope(parent);
                    let rhs = rhs.detach(compiler);
                    parent.replace_with(compiler, rhs);
                } else {
                    // `(something, Object.defineProperties(A, B))` -> `something`
                    let lhs = parent.get_first_child(compiler).unwrap();
                    compiler.report_change_to_enclosing_scope(parent);
                    let lhs = lhs.detach(compiler);
                    parent.replace_with(compiler, lhs);
                }
            } else {
                // `x ? Object.defineProperties(A, B) : something` -> `x ? 0 : something`
                // Leave simplifying arbitrary expressions to the peephole passes.
                compiler.report_change_to_enclosing_scope(parent);
                let zero = IR::number(compiler, 0.0);
                call_node.replace_with(compiler, zero);
            }
        }
    }

    // port: RemoveUnusedCode.VanillaForNameDeclaration#removeInternal
    fn vanilla_for_name_declaration_remove_internal(
        &mut self,
        compiler: &mut AbstractCompiler,
        name_node: NodeId,
    ) {
        let declaration = check_not_null!(name_node.get_parent(compiler));
        compiler.report_change_to_enclosing_scope(declaration);
        // NOTE: We don't need to preserve the initializer value, because we currently do not
        //     remove for-loop vars whose initializing values have side effects.
        if name_node.get_previous(compiler).is_none() && name_node.get_next(compiler).is_none() {
            // only child, so we can remove the whole declaration
            let empty = IR::empty(compiler).srcref(compiler, declaration);
            declaration.replace_with(compiler, empty);
        } else {
            name_node.detach(compiler);
        }
        NodeUtil::mark_functions_deleted(compiler, name_node);
    }
}

/// Rust-only (performance divergence): whether `AstAnalyzer::may_have_side_effects` /
/// `RemoveUnusedCode::may_have_side_effects` can read `SIDE_EFFECT_FLAGS` or `JSDOC_INFO` inside
/// `node` (only possible on `CALL`, `OPTCHAIN_CALL`, `NEW`, or `TAGGED_TEMPLATELIT` outside nested
/// functions).
fn expr_reads_call_flags(ast: &Ast, node: NodeId) -> bool {
    match node.get_token(ast) {
        Token::CALL | Token::OPTCHAIN_CALL | Token::NEW | Token::TAGGED_TEMPLATELIT => true,
        Token::FUNCTION => false,
        _ => {
            let mut child = node.get_first_child(ast);
            while let Some(c) = child {
                if expr_reads_call_flags(ast, c) {
                    return true;
                }
                child = c.get_next(ast);
            }
            false
        }
    }
}

/// Rust-only (performance divergence): whether `NodeUtil::evaluates_to_local_value` on `value`
/// reaches a `Token::NEW` node (the only case where `evaluates_to_local_value` reads
/// `SIDE_EFFECT_FLAGS`).
fn expr_reads_new_flags(ast: &Ast, value: NodeId) -> bool {
    match value.get_token(ast) {
        Token::NEW => true,
        Token::COMMA => expr_reads_new_flags(ast, value.get_last_child(ast).unwrap()),
        Token::CAST => expr_reads_new_flags(ast, value.get_first_child(ast).unwrap()),
        Token::AND | Token::OR | Token::COALESCE => {
            expr_reads_new_flags(ast, value.get_first_child(ast).unwrap())
                || expr_reads_new_flags(ast, value.get_last_child(ast).unwrap())
        }
        Token::HOOK => {
            expr_reads_new_flags(ast, value.get_second_child(ast).unwrap())
                || expr_reads_new_flags(ast, value.get_last_child(ast).unwrap())
        }
        _ => false,
    }
}

// port: RemoveUnusedCode.NameDeclarationStatement#isAssignedValueLocal
fn name_declaration_statement_is_assigned_value_local(
    ast: &Ast,
    declaration_statement: NodeId,
) -> bool {
    let name_node = declaration_statement.get_only_child(ast);
    let Some(initial_value_node) = name_node.get_first_child(ast) else {
        // `var foo;`
        // the "assigned" value is undefined, which should be considered a "local" value,
        // since it is a constant.
        return true;
    };
    // Handle `var name = name || defaultValue;`
    let value_node = maybe_unwrap_qname_or_default_value_node(ast, name_node, initial_value_node);
    NodeUtil::evaluates_to_local_value(ast, value_node)
}

// port: RemoveUnusedCode.NameDeclarationStatement#getLocalAssignedValue
fn name_declaration_statement_get_local_assigned_value(
    ast: &Ast,
    declaration_statement: NodeId,
) -> Option<NodeId> {
    let name_node = declaration_statement.get_only_child(ast);
    // `var foo;` has no node to represent the `undefined` value that is assigned.
    let initial_value_node = name_node.get_first_child(ast)?;
    // Handle `var name = name || defaultValue;`
    let value_node = maybe_unwrap_qname_or_default_value_node(ast, name_node, initial_value_node);
    if NodeUtil::evaluates_to_local_value(ast, value_node) {
        Some(value_node)
    } else {
        None
    }
}

// port: RemoveUnusedCode.Assign#getLocalAssignedValue
fn assign_get_local_assigned_value(ast: &Ast, assign_node: NodeId) -> Option<NodeId> {
    if NodeUtil::is_expression_result_used(ast, assign_node) {
        // assigned value may escape or be aliased
        None
    } else {
        // Handle `qname = qname || defaultValue;`
        let value_node = maybe_unwrap_qname_or_default_value_node(
            ast,
            assign_node.get_first_child(ast).unwrap(),
            assign_node.get_last_child(ast).unwrap(),
        );
        if NodeUtil::evaluates_to_local_value(ast, value_node) {
            Some(value_node)
        } else {
            None
        }
    }
}

// port: RemoveUnusedCode.VanillaForNameDeclaration#isAssignedValueLocal
fn vanilla_for_name_declaration_is_assigned_value_local(ast: &Ast, name_node: NodeId) -> bool {
    let Some(initial_value_node) = name_node.get_first_child(ast) else {
        // `var foo;`
        // the "assigned" value is undefined, which should be considered a "local" value,
        // since it is a constant.
        return true;
    };
    // Handle `var name = name || defaultValue;`
    let value_node = maybe_unwrap_qname_or_default_value_node(ast, name_node, initial_value_node);
    NodeUtil::evaluates_to_local_value(ast, value_node)
}

// port: RemoveUnusedCode.VanillaForNameDeclaration#getLocalAssignedValue
fn vanilla_for_name_declaration_get_local_assigned_value(
    ast: &Ast,
    name_node: NodeId,
) -> Option<NodeId> {
    // `var foo;` has no node to represent the `undefined` value that is assigned.
    let initial_value_node = name_node.get_first_child(ast)?;
    // Handle `var name = name || defaultValue;`
    let value_node = maybe_unwrap_qname_or_default_value_node(ast, name_node, initial_value_node);
    if NodeUtil::evaluates_to_local_value(ast, value_node) {
        Some(value_node)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------------------------
// VarInfo
// ---------------------------------------------------------------------------------------------

/// Tracks whether a variable is removable or not, including tracking the Removable objects
/// associated with it.
// port: RemoveUnusedCode.VarInfo
enum VarInfo {
    /// Represents a variable that we know can never be removed regardless of how it is used.
    ///
    /// We create just one instance of this class and use it for many variables in order to save
    /// memory.
    // port: RemoveUnusedCode.CanonicalUnremovableVarInfo
    CanonicalUnremovable,
    Real(RealVarInfo),
}

/// Tracks the removable code and other state related to variables we may be able to remove.
// port: RemoveUnusedCode.RealVarInfo
struct RealVarInfo {
    var_id: VarId,
    scope_depth: i32,
    var_name: JsString,

    /// Objects that represent variable declarations, assignments, or class setup calls that can
    /// be removed.
    ///
    /// NOTE: Once we realize that we cannot remove the variable, this list will be cleared and no
    /// more will be added.
    removables: Pending<RemovableId>,

    is_entirely_removable: bool,

    // At least one assignment to the variable is a non-local and/or non-literal value.
    has_non_local_or_non_literal_value: bool,

    // NOTE: We are assuming that if one value assigned to a variable is a class or function
    //     literal, than it is very likely that all other values, if any, assigned to the variable
    //     are functions or classes. At present this information is used only to decide whether
    //     `varName.propName = something` should be considered to be an ES5-style static property.
    //     If this assumption is wrong we may end up removing `propName` even though it's not
    //     actually a static class property. This seems a reasonable risk, because that removal
    //     would only occur if there were no references to `propName` anywhere in the sources or
    //     externs.
    //
    // At least one assignment to the variable is a function or class literal.
    has_function_or_class_literal_value: bool,
    requires_local_literal_value_for_removal: bool,
    /// Rust-only (performance divergence): property gate indices in the enclosing top-level
    /// [`StagedRecorder`] when this local variable transitioned to non-removable / non-local /
    /// requires-local-literal.
    marked_top_gate: u32,
    non_local_top_gate: u32,
    req_local_top_gate: u32,
    fn_class_top_gate: u32,
    marked_cond_mask: u64,
    non_local_cond_mask: u64,
    req_local_cond_mask: u64,
    /// The traversals of the removables added to the var and of its marking (`EventOrder`).
    events: VarEvents,
    /// The traversal in which the first function or class was assigned to the var, and the
    /// number of vars that had one before (`EventOrder::function_values`).
    function_value_root: Option<NodeId>,
    function_value_index: u32,
    /// The events of the var up to the last `var.p = value` that was found not to be removable
    /// because no function or class was assigned to the var yet, and whether one of these
    /// assignments pinned a property that was not pinned.
    kept_prop_assigns: VarEvents,
    pinned_by_prop_assign: bool,
}

impl RealVarInfo {
    // port: RemoveUnusedCode.RealVarInfo#RealVarInfo
    fn new(var_id: VarId, scope_depth: i32, var_name: JsString) -> Self {
        Self {
            var_id,
            scope_depth,
            var_name,
            removables: Pending::Empty,
            is_entirely_removable: true,
            has_non_local_or_non_literal_value: false,
            has_function_or_class_literal_value: false,
            requires_local_literal_value_for_removal: false,
            marked_top_gate: 0,
            non_local_top_gate: 0,
            req_local_top_gate: 0,
            fn_class_top_gate: 0,
            marked_cond_mask: 0,
            non_local_cond_mask: 0,
            req_local_cond_mask: 0,
            events: VarEvents::None,
            function_value_root: None,
            function_value_index: 0,
            kept_prop_assigns: VarEvents::None,
            pinned_by_prop_assign: false,
        }
    }

    /// Records an event of the var in the traversal from `root` (`EventOrder`).
    #[inline]
    fn note_event(&mut self, root: Option<NodeId>) {
        self.events = match (self.events, root) {
            (VarEvents::None, Some(root)) => VarEvents::From(root),
            (VarEvents::From(known), Some(root)) if known == root => return,
            _ => VarEvents::Several,
        };
    }
}

impl RemoveUnusedCode {
    fn new_var_info(&mut self, var_info: VarInfo) -> VarInfoId {
        self.var_infos.push(var_info);
        VarInfoId(self.var_infos.len() - 1)
    }

    fn real_var_info(&mut self, var_info: VarInfoId) -> &mut RealVarInfo {
        match &mut self.var_infos[var_info.0] {
            VarInfo::Real(real) => real,
            VarInfo::CanonicalUnremovable => unreachable!(),
        }
    }

    fn removable_target_var_name_node(&self, ast: &Ast, removable: RemovableId) -> Option<NodeId> {
        match self.removables[removable.0].kind {
            RemovableKind::InstanceofName { instanceof_node } => instanceof_node
                .get_second_child(ast)
                .filter(|n| n.is_name(ast)),
            RemovableKind::Assign {
                assign_node, kind, ..
            } => {
                let lhs = assign_node.get_first_child(ast)?;
                match kind {
                    Kind::VARIABLE => lhs.is_name(ast).then_some(lhs),
                    Kind::NAMED_PROPERTY | Kind::COMPUTED_PROPERTY => {
                        let obj = lhs.get_first_child(ast)?;
                        if obj.is_name(ast) {
                            Some(obj)
                        } else if is_name_dot_prototype(ast, obj) {
                            obj.get_first_child(ast)
                        } else {
                            None
                        }
                    }
                }
            }
            RemovableKind::IndirectAssign { .. } => {
                let target = self.removables[removable.0].target_node?;
                if target.is_name(ast) {
                    Some(target)
                } else if target.is_get_prop(ast) {
                    let obj = target.get_first_child(ast)?;
                    if obj.is_name(ast) {
                        Some(obj)
                    } else if is_name_dot_prototype(ast, obj) {
                        obj.get_first_child(ast)
                    } else {
                        None
                    }
                } else if is_name_dot_prototype(ast, target) {
                    target.get_first_child(ast)
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// Add a Removable representing code that must be removed if this variable is removed.
    ///
    /// - The contents of the Removable could cause the variable to be no longer safe to remove.
    /// - If the variable is not safe to remove, this method will either apply the continuations
    ///   within the `removable` or allow it to be considered for independent removal.
    // port: RemoveUnusedCode.VarInfo#addRemovable
    fn var_info_add_removable(
        &mut self,
        compiler: &mut AbstractCompiler,
        var_info: VarInfoId,
        removable: RemovableId,
    ) {
        match &self.var_infos[var_info.0] {
            // port: RemoveUnusedCode.CanonicalUnremovableVarInfo#addRemovable
            VarInfo::CanonicalUnremovable => {
                if self.active_leaf != NO_LEAF {
                    let is_local_exported_param = matches!(
                        self.removables[removable.0].kind,
                        RemovableKind::IndirectAssign { root }
                            if root.is_name(&compiler.ast)
                                && root
                                    .get_parent(&compiler.ast)
                                    .is_some_and(|p| p.is_param_list(&compiler.ast))
                    );
                    if !is_local_exported_param {
                        let is_named_prop = self.removable_is_named_property(compiler, removable);
                        let is_safe_non_prop = matches!(
                            self.removables[removable.0].kind,
                            RemovableKind::InstanceofName { .. }
                                | RemovableKind::Assign {
                                    kind: Kind::VARIABLE | Kind::COMPUTED_PROPERTY,
                                    ..
                                }
                        );
                        if !is_named_prop && !is_safe_non_prop {
                            self.abort_active_leaf();
                        } else if let Some(target_name_node) =
                            self.removable_target_var_name_node(&compiler.ast, removable)
                        {
                            let target_spelling = target_name_node.get_string_ref(&compiler.ast);
                            let may_be_local_exported = compiler
                                .get_coding_convention()
                                .is_exported(target_spelling, /* local= */ true);
                            let sets_req_local = !matches!(
                                self.removables[removable.0].kind,
                                RemovableKind::Assign {
                                    kind: Kind::VARIABLE,
                                    ..
                                }
                            );
                            let cond_mask = self.active_cond_mask;
                            let mut r = self.active_leaf;
                            let mut req_recorded = false;
                            while r != NO_LEAF {
                                let outer = self.leaf_recorders[r as usize].outer;
                                let rec = &mut self.leaf_recorders[r as usize];
                                if !rec.aborted
                                    && let Some(entry) = rec.outer_vars.iter_mut().find(|e| {
                                        e.1.get_string_ref(&compiler.ast) == target_spelling
                                    })
                                {
                                    if may_be_local_exported && entry.1 != target_name_node {
                                        self.abort_single_recorder(r);
                                    } else {
                                        if !req_recorded {
                                            entry.2 |= OUTER_REQUIRES_NON_REMOVABLE;
                                            req_recorded = true;
                                        }
                                        if sets_req_local
                                            && rec.fparam_depth < 63
                                            && (cond_mask & (1u64 << rec.fparam_depth)) == 0
                                        {
                                            entry.2 |= OUTER_REQUIRES_LOCAL_LITERAL;
                                        }
                                    }
                                }
                                r = outer;
                            }
                            self.active_leaf = self.live_leaf(self.active_leaf);
                            if self.active_leaf != NO_LEAF {
                                let cm = self.active_recorders_mask(0);
                                self.stamp_removable_cont_cond(removable, cm);
                            }
                        } else {
                            self.abort_active_leaf();
                        }
                    }
                }
                // Immediately pass the argument off for potential independent removal.
                self.consider_for_independent_removal(compiler, removable);
            }
            VarInfo::Real(real) => {
                if self.active_leaf != NO_LEAF {
                    let depth = real.scope_depth;
                    let var_id = real.var_id;
                    let can_keep_outer_leaf = match self.removables[removable.0].kind {
                        RemovableKind::InstanceofName { .. } => true,
                        RemovableKind::Assign {
                            kind: Kind::COMPUTED_PROPERTY,
                            ..
                        } => true,
                        RemovableKind::Assign {
                            kind: Kind::VARIABLE,
                            assign_node,
                            ..
                        } => {
                            // Only safe when `real_var_info_add_removable` cannot mutate
                            // `has_function_or_class_literal_value`.
                            NodeUtil::is_expression_result_used(&compiler.ast, assign_node)
                                || assign_get_local_assigned_value(&compiler.ast, assign_node)
                                    .is_none_or(|v| {
                                        !v.is_function(&compiler.ast) && !v.is_class(&compiler.ast)
                                    })
                        }
                        RemovableKind::Assign {
                            kind: Kind::NAMED_PROPERTY,
                            assign_node,
                            ..
                        } => assign_node
                            .get_first_child(&compiler.ast)
                            .and_then(|lhs| lhs.get_first_child(&compiler.ast))
                            .is_some_and(|obj| {
                                obj.is_name(&compiler.ast)
                                    || is_name_dot_prototype(&compiler.ast, obj)
                            }),
                        _ => false,
                    };
                    if can_keep_outer_leaf {
                        let sets_req_local = !matches!(
                            self.removables[removable.0].kind,
                            RemovableKind::Assign {
                                kind: Kind::VARIABLE,
                                ..
                            }
                        );
                        let cond_mask = self.active_cond_mask;
                        let mut r = self.active_leaf;
                        let mut req_recorded = false;
                        while r != NO_LEAF {
                            let outer = self.leaf_recorders[r as usize].outer;
                            let rec = &mut self.leaf_recorders[r as usize];
                            let rec_depth = rec.fparam_depth;
                            if !rec.aborted && depth < rec_depth {
                                if let Some(entry) = rec.outer_var_entry(var_id) {
                                    if !req_recorded {
                                        entry.2 |= OUTER_REQUIRES_NON_REMOVABLE;
                                        req_recorded = true;
                                    }
                                    if sets_req_local
                                        && rec_depth < 63
                                        && (cond_mask & (1u64 << rec_depth)) == 0
                                    {
                                        entry.2 |= OUTER_REQUIRES_LOCAL_LITERAL;
                                    }
                                } else {
                                    self.abort_single_recorder(r);
                                }
                            }
                            r = outer;
                        }
                        self.active_leaf = self.live_leaf(self.active_leaf);
                        if self.active_leaf != NO_LEAF {
                            let cm = self.active_recorders_mask(depth);
                            self.stamp_removable_cont_cond(removable, cm);
                        }
                    } else {
                        self.abort_leaves_inside(depth);
                    }
                }
                self.real_var_info_add_removable(compiler, var_info, removable);
            }
        }
    }

    /// Rust-only (performance divergence): records that the function or class `value` is assigned
    /// to a var (`EventOrder`). When Java may do that before an assignment `var.p = value` that
    /// was kept here because no function was assigned yet, the order of the run is in doubt if
    /// that pinned `p`, and no summary may say that the assignment pins it.
    fn note_function_value(&mut self, ast: &Ast, var_info: VarInfoId, value: NodeId) {
        let root = self.order.root;
        let index = self.order.function_values;
        let real = self.real_var_info(var_info);
        let kept = real.kept_prop_assigns;
        let pinned = real.pinned_by_prop_assign;
        if !real.has_function_or_class_literal_value {
            real.function_value_root = root;
            real.function_value_index = index;
            self.order.function_values += 1;
        }
        let in_order = match kept {
            VarEvents::None => true,
            VarEvents::From(root) => is_inside(ast, value, root),
            VarEvents::Several => false,
        };
        if !in_order {
            self.order.pin_in_doubt |= pinned;
            self.abort_active_leaf();
        }
    }

    /// Rust-only (performance divergence): records that `removable`, which is not independently
    /// removable, is kept (`EventOrder`); `pins`: that pins its property.
    #[inline]
    fn note_kept_prop_assign(&mut self, removable: RemovableId, pins: bool) {
        if self.remove_unused_this_properties
            && let RemovableKind::Assign {
                kind: Kind::NAMED_PROPERTY,
                var_info: Some(var_info),
                ..
            } = self.removables[removable.0].kind
            && !self.removable_is_prototype_dot_property_reference(removable)
            && let VarInfo::Real(real) = &mut self.var_infos[var_info.0]
        {
            real.kept_prop_assigns = real.events;
            real.pinned_by_prop_assign |= pins;
        }
    }

    /// Rust-only (performance divergence): whether this run may keep or remove something else than
    /// Java because it did things in another order (`EventOrder`).
    fn order_in_doubt(&self, compiler: &AbstractCompiler) -> bool {
        if !self.order.moved || !self.remove_unused_this_properties {
            return false;
        }
        if self.order.pin_in_doubt {
            return true;
        }
        // The assignments about to be removed because a function or class was assigned to the var.
        let in_doubt = |removable: RemovableId| {
            let RemovableKind::Assign {
                assign_node,
                kind: Kind::NAMED_PROPERTY,
                var_info: Some(var_info),
            } = self.removables[removable.0].kind
            else {
                return false;
            };
            let VarInfo::Real(real) = &self.var_infos[var_info.0] else {
                return false;
            };
            !self.removable_is_prototype_property(compiler, removable)
                && !(self.removables[removable.0].after_function_value
                    && real
                        .function_value_root
                        .is_some_and(|root| is_inside(compiler, assign_node, root)))
        };
        if self.use_dense_props {
            self.unpinned_prop_order.iter().any(|&prop_id| {
                !self.pinned_prop_ids[prop_id as usize]
                    && self.removables_by_prop_id[prop_id as usize]
                        .as_slice()
                        .iter()
                        .any(|&removable| in_doubt(removable))
            })
        } else {
            self.removables_for_property_names
                .key_set()
                .iter()
                .flat_map(|name| self.removables_for_property_names.get(name))
                .any(in_doubt)
        }
    }

    /// Rust-only (performance divergence): runs the pass on the unchanged tree again, without
    /// summaries and thus in Java's order.
    fn traverse_in_order(&mut self, compiler: &mut AbstractCompiler, root: NodeId) {
        let mut builder = Self::builder(compiler);
        builder.remove_local_vars = self.remove_local_vars;
        builder.remove_globals = self.remove_globals;
        builder.preserve_function_expression_names = self.preserve_function_expression_names;
        builder.remove_unused_prototype_properties = self.remove_unused_prototype_properties;
        builder.remove_unused_this_properties = self.remove_unused_this_properties;
        builder.remove_unused_object_define_properties_definitions =
            self.remove_unused_object_define_properties_definitions;
        builder.remove_unused_polyfills = self.remove_unused_polyfills;
        builder.assume_getters_are_pure = self.assume_getters_are_pure;
        builder.disambiguate_properties = self.disambiguate_properties;
        let mut again = Box::new(builder.build());
        again.in_order = true;
        let externs = root
            .get_previous(compiler)
            .expect("the externs come before the scripts");
        again.process_once(compiler, externs, root);
    }

    // port: RemoveUnusedCode.RealVarInfo#addRemovable
    fn real_var_info_add_removable(
        &mut self,
        compiler: &mut AbstractCompiler,
        var_info: VarInfoId,
        removable: RemovableId,
    ) {
        let order_root = self.order.root;
        let real = self.real_var_info(var_info);
        let scope_depth = real.scope_depth;
        real.note_event(order_root);
        if self.removable_is_variable_assignment(compiler, removable) {
            // class name {}
            // function name {}
            // let name = something;
            // name = something;
            // let {a} = something;
            if self.removable_is_assigned_value_local(compiler, removable) {
                let local_value = self.removable_get_local_assigned_value(compiler, removable);
                // Still have to check for null local value because of variable declarations
                // without initial values.
                // `var a;` isAssignedValueLocal() == true but getLocalAssignedValue() == null
                if let Some(local_value) = local_value
                    && (local_value.is_function(compiler) || local_value.is_class(compiler))
                {
                    self.note_function_value(compiler, var_info, local_value);
                    let top_gate = self.active_top_gate;
                    let is_local_staged = self.active_top_staged_if_local(scope_depth).is_some();
                    let real = self.real_var_info(var_info);
                    if !real.has_function_or_class_literal_value && is_local_staged {
                        real.fn_class_top_gate = top_gate;
                    }
                    real.has_function_or_class_literal_value = true;
                }
            } else {
                let top_gate = self.active_top_gate;
                let cond_mask = self.active_cond_mask;
                let is_local_staged = self.active_top_staged_if_local(scope_depth).is_some();
                let real = self.real_var_info(var_info);
                if !real.has_non_local_or_non_literal_value {
                    if is_local_staged {
                        real.non_local_top_gate = top_gate;
                    }
                    real.non_local_cond_mask = cond_mask;
                }
                real.has_non_local_or_non_literal_value = true;
            }
        } else if self.removable_is_prototype_assignment(compiler, removable)
            && !self.removable_is_assigned_value_local(compiler, removable)
        {
            // `name.prototype = someNonLocalValue;`
            let top_gate = self.active_top_gate;
            let cond_mask = self.active_cond_mask;
            let is_local_staged = self.active_top_staged_if_local(scope_depth).is_some();
            let real = self.real_var_info(var_info);
            if !real.has_non_local_or_non_literal_value {
                if is_local_staged {
                    real.non_local_top_gate = top_gate;
                }
                real.non_local_cond_mask = cond_mask;
            }
            real.has_non_local_or_non_literal_value = true;
        }
        if self.removable_prevents_removal_of_variable_with_non_local_value_or_prototype(
            compiler, removable,
        ) {
            let top_gate = self.active_top_gate;
            let cond_mask = self.active_cond_mask;
            let is_local_staged = self.active_top_staged_if_local(scope_depth).is_some();
            let waited = self.order.waited.clone();
            let real = self.real_var_info(var_info);
            if !real.requires_local_literal_value_for_removal {
                if is_local_staged {
                    real.req_local_top_gate = top_gate;
                }
                real.req_local_cond_mask = cond_mask;
            }
            real.requires_local_literal_value_for_removal = true;
            let after_function_value = real.has_function_or_class_literal_value
                && !waited.contains(&real.function_value_index);
            self.removables[removable.0].after_function_value = after_function_value;
        }
        let trigger_not_removable = {
            let real = self.real_var_info(var_info);
            real.is_entirely_removable
                && real.has_non_local_or_non_literal_value
                && real.requires_local_literal_value_for_removal
        };
        if trigger_not_removable {
            let prev_leaf = self.active_leaf;
            let prev_top_gate = self.active_top_gate;
            let prev_cond_mask = self.active_cond_mask;
            // Suspend recorders nested inside `scope_depth` so an implicit trigger on an outer
            // var (which depends on external removables) does not record `OUTER_MARK_NOT_REMOVABLE`.
            let mut r = self.active_leaf;
            while r != NO_LEAF
                && (self.leaf_recorders[r as usize].aborted
                    || scope_depth < self.leaf_recorders[r as usize].fparam_depth)
            {
                r = self.leaf_recorders[r as usize].outer;
            }
            self.active_leaf = r;
            let (nl_c, rl_c) = {
                let real = self.real_var_info(var_info);
                (real.non_local_cond_mask, real.req_local_cond_mask)
            };
            self.active_cond_mask = nl_c | rl_c;
            if let Some(top) = self.active_top_staged_if_local(scope_depth) {
                let (nl_g, rl_g) = {
                    let real = self.real_var_info(var_info);
                    (real.non_local_top_gate, real.req_local_top_gate)
                };
                self.active_top_gate = self.staged_union_gates(top, nl_g, rl_g);
            }
            self.var_info_set_is_explicitly_not_removable(compiler, var_info, |_| {
                "hasNonLocalOrNonLiteralValue && requiresLocalLiteralValueForRemoval".to_string()
            });
            self.active_leaf = self.live_leaf(prev_leaf);
            self.active_top_gate = prev_top_gate;
            self.active_cond_mask = prev_cond_mask;
        }

        if self.real_var_info(var_info).is_entirely_removable {
            // Store for possible removal later.
            self.real_var_info(var_info).removables.push(removable);
        } else {
            let m_cm = self.real_var_info(var_info).marked_cond_mask;
            if self.active_leaf != NO_LEAF && m_cm != 0 {
                self.stamp_removable_cont_cond(removable, m_cm);
            }
            if let Some(top) = self.active_top_staged_if_local(scope_depth) {
                let prev_top_gate = self.active_top_gate;
                let created_gate = self.removables[removable.0].created_top_gate;
                let marked_gate = self.real_var_info(var_info).marked_top_gate;
                let g1 = self.staged_union_gates(top, prev_top_gate, created_gate);
                self.active_top_gate = self.staged_union_gates(top, g1, marked_gate);
                self.consider_for_independent_removal(compiler, removable);
                self.active_top_gate = prev_top_gate;
            } else {
                self.consider_for_independent_removal(compiler, removable);
            }
        }
    }

    /// At the current point of execution, does the variable appear safe to remove?
    // port: RemoveUnusedCode.VarInfo#isRemovable
    #[inline]
    fn var_info_is_removable(&self, var_info: VarInfoId) -> bool {
        if var_info.0 == 0 {
            return false;
        }
        match &self.var_infos[var_info.0] {
            // port: RemoveUnusedCode.CanonicalUnremovableVarInfo#isRemovable
            VarInfo::CanonicalUnremovable => false,
            // port: RemoveUnusedCode.RealVarInfo#isRemovable
            VarInfo::Real(real) => real.is_entirely_removable,
        }
    }

    /// Record that the variable cannot be removed.
    ///
    /// If the variable was previously considered safe to remove, then this method will examine
    /// all of the `Removable` objects associated with this variable and either apply their
    /// continuations or consider them for independent removal.
    // port: RemoveUnusedCode.VarInfo#setIsExplicitlyNotRemovable
    fn var_info_set_is_explicitly_not_removable(
        &mut self,
        compiler: &mut AbstractCompiler,
        var_info: VarInfoId,
        reason_supplier: impl FnOnce(&Ast) -> String,
    ) {
        // The scope depth of a var that lies outside of an active recorder: what marking it
        // causes is not recorded there (a hit marks it again), only in the recorders around it
        // that hold the var.
        let mut suspend_depth = None;
        if self.active_leaf != NO_LEAF {
            let outer_var = match &self.var_infos[var_info.0] {
                VarInfo::CanonicalUnremovable => None,
                VarInfo::Real(real) => Some((real.scope_depth, real.var_id)),
            };
            let top_gate = self.active_top_gate;
            let cond_mask = self.active_cond_mask;
            let mut r = self.active_leaf;
            while r != NO_LEAF {
                let outer = self.leaf_recorders[r as usize].outer;
                let rec = &mut self.leaf_recorders[r as usize];
                if !rec.aborted {
                    let mark_bits =
                        if rec.fparam_depth < 63 && (cond_mask & (1u64 << rec.fparam_depth)) == 0 {
                            OUTER_MARK_NOT_REMOVABLE | OUTER_UNCOND_MARK
                        } else {
                            OUTER_MARK_NOT_REMOVABLE
                        };
                    match outer_var {
                        None => {
                            if let Some(v) = rec.last_outer_var
                                && let Some(entry) = rec.outer_var_entry(v)
                            {
                                entry.2 |= mark_bits;
                                if let Some(staged) = rec.staged.as_mut() {
                                    staged.record_outer_var(top_gate, v, OUTER_MARK_NOT_REMOVABLE);
                                }
                            }
                        }
                        Some((depth, var_id)) if depth < rec.fparam_depth => {
                            if let Some(entry) = rec.outer_var_entry(var_id) {
                                entry.2 |= mark_bits;
                                if let Some(staged) = rec.staged.as_mut() {
                                    staged.record_outer_var(
                                        top_gate,
                                        var_id,
                                        OUTER_MARK_NOT_REMOVABLE,
                                    );
                                }
                            } else {
                                self.abort_single_recorder(r);
                            }
                            suspend_depth = Some(depth);
                        }
                        Some(_) => {}
                    }
                }
                r = outer;
            }
            self.active_leaf = self.live_leaf(self.active_leaf);
        }
        match &mut self.var_infos[var_info.0] {
            // port: RemoveUnusedCode.CanonicalUnremovableVarInfo#setIsExplicitlyNotRemovable
            VarInfo::CanonicalUnremovable => {
                // nothing to do
            }
            // port: RemoveUnusedCode.RealVarInfo#setIsExplicitlyNotRemovable
            VarInfo::Real(real) => {
                if real.is_entirely_removable {
                    real.is_entirely_removable = false;
                    real.marked_cond_mask = self.active_cond_mask;
                    real.note_event(self.order.root);
                    let real_scope_depth = real.scope_depth;
                    let var_name = real.var_name.clone();
                    let removables = std::mem::take(&mut real.removables);
                    let ast: &Ast = compiler;
                    // Java formats the message eagerly; the reason is a pure function of the
                    // AST, so it is formatted only when the log file writes it (the default
                    // NoOpLogFile never does).
                    let mut reason_supplier = Some(reason_supplier);
                    self.unremovable_log.as_mut().unwrap().log(&mut || {
                        let reason = reason_supplier.take().map_or_else(String::new, |f| f(ast));
                        format!("{var_name}: {reason}")
                    });
                    let saved_leaf = self.active_leaf;
                    let saved_top_gate = self.active_top_gate;
                    let saved_direct_pin = std::mem::replace(&mut self.direct_pin_leaf, NO_LEAF);
                    let mark_cm = self.active_cond_mask;
                    if let Some(depth) = suspend_depth {
                        let mut r = self.active_leaf;
                        while r != NO_LEAF
                            && (self.leaf_recorders[r as usize].aborted
                                || depth < self.leaf_recorders[r as usize].fparam_depth)
                        {
                            r = self.leaf_recorders[r as usize].outer;
                        }
                        self.active_leaf = r;
                    }
                    let base_leaf = self.active_leaf;
                    let top_local = self.active_top_staged_if_local(real_scope_depth);
                    let mark_gate = if top_local.is_some() {
                        let mg = self.active_top_gate;
                        self.real_var_info(var_info).marked_top_gate = mg;
                        mg
                    } else {
                        0
                    };
                    for &r in removables.as_slice() {
                        let created_leaf = self.removables[r.0].created_leaf;
                        let is_outer_created = created_leaf != NO_LEAF
                            && self.leaf_recorders[created_leaf as usize].fparam_depth
                                > real_scope_depth;
                        if is_outer_created {
                            let mut cur = created_leaf;
                            let (overflow, mask) =
                                (self.polyfill_mask_overflow, self.current_polyfill_mask);
                            while cur != NO_LEAF {
                                let outer = self.leaf_recorders[cur as usize].outer;
                                if !self.leaf_recorders[cur as usize].aborted {
                                    let func = self.leaf_recorders[cur as usize].function;
                                    let rec_mask = self.leaf_recorders[cur as usize].polyfill_mask;
                                    let polyfill_independent = self
                                        .verify_expected
                                        .get(&func)
                                        .is_some_and(|s| s.polyfill_mask == u128::MAX);
                                    if overflow || (!polyfill_independent && rec_mask != mask) {
                                        self.abort_single_recorder(cur);
                                    } else {
                                        self.leaf_recorders[cur as usize].last_outer_var = None;
                                    }
                                }
                                cur = outer;
                            }
                            self.active_leaf = self.live_leaf(created_leaf);
                        } else {
                            self.active_leaf = self.live_leaf(base_leaf);
                        }
                        if self.active_leaf != NO_LEAF && mark_cm != 0 {
                            self.stamp_removable_cont_cond(r, mark_cm);
                        }
                        let created_gate = self.removables[r.0].created_top_gate;
                        self.active_top_gate = if let Some(top) = top_local {
                            self.staged_union_gates(top, mark_gate, created_gate)
                        } else if self.active_leaf != NO_LEAF {
                            created_gate
                        } else {
                            0
                        };
                        self.consider_for_independent_removal(compiler, r);
                    }
                    self.active_leaf = self.live_leaf(saved_leaf);
                    self.active_top_gate = saved_top_gate;
                    self.direct_pin_leaf = saved_direct_pin;
                }
            }
        }
    }

    /// Record that at least one value assigned to the variable is non-local (comes from or
    /// escapes to another scope) and / or non-literal.
    // port: RemoveUnusedCode.VarInfo#setHasNonLocalOrNonLiteralValue
    fn var_info_set_has_non_local_or_non_literal_value(&mut self, var_info: VarInfoId) {
        let (was_non_local, depth) = match &mut self.var_infos[var_info.0] {
            // port: RemoveUnusedCode.CanonicalUnremovableVarInfo#setHasNonLocalOrNonLiteralValue
            VarInfo::CanonicalUnremovable => return,
            // port: RemoveUnusedCode.RealVarInfo#setHasNonLocalOrNonLiteralValue
            VarInfo::Real(real) => {
                let prev = real.has_non_local_or_non_literal_value;
                if !prev {
                    real.non_local_cond_mask = self.active_cond_mask;
                }
                real.has_non_local_or_non_literal_value = true;
                real.note_event(self.order.root);
                (prev, real.scope_depth)
            }
        };
        if !was_non_local && self.active_top_staged_if_local(depth).is_some() {
            let top_gate = self.active_top_gate;
            self.real_var_info(var_info).non_local_top_gate = top_gate;
        }
        if self.active_leaf != NO_LEAF {
            self.abort_leaves_inside(depth);
        }
    }

    /// Is at least one value assigned to the variable a function or class literal?
    // port: RemoveUnusedCode.VarInfo#hasFunctionOrClassLiteralValue
    fn var_info_has_function_or_class_literal_value(&self, var_info: VarInfoId) -> bool {
        match &self.var_infos[var_info.0] {
            // port: RemoveUnusedCode.CanonicalUnremovableVarInfo#hasFunctionOrClassLiteralValue
            // Returning false here will prevent some properties assigned on unremovable variables
            // from being independently removed, but returning `true` would cause incorrect
            // removal of properties.
            VarInfo::CanonicalUnremovable => false,
            // port: RemoveUnusedCode.RealVarInfo#hasFunctionOrClassLiteralValue
            VarInfo::Real(real) => real.has_function_or_class_literal_value,
        }
    }

    /// Invokes the `remove()` method on all removables associated with this variable.
    ///
    /// Does nothing if the variable has been found to be unsafe to remove.
    // port: RemoveUnusedCode.VarInfo#removeAllRemovables
    fn var_info_remove_all_removables(
        &mut self,
        compiler: &mut AbstractCompiler,
        var_info: VarInfoId,
    ) {
        match &mut self.var_infos[var_info.0] {
            // port: RemoveUnusedCode.CanonicalUnremovableVarInfo#removeAllRemovables
            VarInfo::CanonicalUnremovable => {
                // nothing to do
            }
            // port: RemoveUnusedCode.RealVarInfo#removeAllRemovables
            VarInfo::Real(real) => {
                check_state!(real.is_entirely_removable);
                let removables = std::mem::take(&mut real.removables);
                for &removable in removables.as_slice() {
                    self.removable_remove(compiler, removable);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// PolyfillInfo
// ---------------------------------------------------------------------------------------------

/// The Java subclass of a `PolyfillInfo`.
enum PolyfillInfoKind {
    // port: RemoveUnusedCode.GlobalPolyfillInfo
    Global,
    // port: RemoveUnusedCode.StaticPropertyPolyfillInfo
    StaticProperty {
        // Name of the owning type, used only for debugging.
        polyfill_owner_name: String,
    },
    // port: RemoveUnusedCode.PrototypePropertyPolyfillInfo
    PrototypeProperty {
        // Name of the owning type, used only for debugging.
        polyfill_owner_name: String,
    },
}

/// Stores information about definitions and usages of polyfills.
///
/// The polyfill removal strategy is as follows. First, look for all the polyfill definitions,
/// whose names are stores as strings passed as the first argument to `$jscomp.polyfill`. Each
/// definition falls into one of three categories: (1) global names, such as `Map` or `Promise`;
/// (2) static properties, such as `Array.from` or `Reflect.get`, which must always have exactly
/// two name components; or (3) prototype properties, such as `String.prototype.repeat` or
/// `Promise.prototype.finally`, which must always have exactly three name components. The
/// definition can be removed once it is found that there are no references to it.
///
/// References are ignored if they are "guarded". This allows removing, e.g, the Promise polyfill
/// if it is only referenced in `if (typeof Promise === 'function') { use(Promise); }`. Note that
/// a guarded reference to a polyfill does not guarantee its removal, either. Polyfills may have
/// nonguarded references as well.
// port: RemoveUnusedCode.PolyfillInfo
struct PolyfillInfo {
    /// The `Polyfill` instance corresponding to the polyfill's definition.
    removable: RemovableId,

    /// The rightmost component of the polyfill's qualified name (does not contain a dot).
    key: JsString,

    /// Whether the polyfill is unreferenced and this can be removed safely.
    is_removable: bool,

    kind: PolyfillInfoKind,
}

impl RemoveUnusedCode {
    // port: RemoveUnusedCode.PolyfillInfo#PolyfillInfo
    // port: RemoveUnusedCode.GlobalPolyfillInfo#GlobalPolyfillInfo
    // port: RemoveUnusedCode.StaticPropertyPolyfillInfo#StaticPropertyPolyfillInfo
    // port: RemoveUnusedCode.PrototypePropertyPolyfillInfo#PrototypePropertyPolyfillInfo
    fn new_polyfill_info(
        &mut self,
        removable: RemovableId,
        key: &str,
        kind: PolyfillInfoKind,
    ) -> PolyfillInfoId {
        self.polyfill_infos.push(PolyfillInfo {
            removable,
            key: JsString::from(key),
            is_removable: true,
            kind,
        });
        PolyfillInfoId(self.polyfill_infos.len() - 1)
    }

    /// Accepts a NAME or GETPROP node whose (property) string matches `key` and checks whether
    /// the node should be considered as a possible reference to this polyfill. If so, mark the
    /// polyfill as referenced and therefore not removable.
    // port: RemoveUnusedCode.PolyfillInfo#considerPossibleReference
    fn polyfill_info_consider_possible_reference(
        &mut self,
        compiler: &mut AbstractCompiler,
        polyfill_info: PolyfillInfoId,
        n: NodeId,
    ) {
        if !self.polyfill_infos[polyfill_info.0].is_removable {
            return;
        }
        let removable = self.polyfill_infos[polyfill_info.0].removable;
        let is_patch = match self.removables[removable.0].kind {
            RemovableKind::Polyfill { is_patch, .. } => is_patch,
            _ => unreachable!(),
        };
        let could_match = match &self.polyfill_infos[polyfill_info.0].kind {
            PolyfillInfoKind::Global => {
                n.is_name(compiler) || NodeUtil::is_normal_or_opt_chain_get_prop(compiler, n)
            }
            PolyfillInfoKind::StaticProperty { .. } => {
                NodeUtil::is_normal_or_opt_chain_get_prop(compiler, n)
            }
            PolyfillInfoKind::PrototypeProperty {
                polyfill_owner_name,
            } => {
                NodeUtil::is_normal_or_opt_chain_get_prop(compiler, n)
                    && !(self.disambiguate_properties
                        && self.polyfill_usage_finder.is_disjoint_from_iterator(
                            compiler,
                            n,
                            Some(polyfill_owner_name),
                        ))
            }
        };
        if !could_match {
            return;
        }
        if !self.use_polyfill_summary_refs() {
            self.abort_active_leaf();
        }
        let guarded = !is_patch && self.is_guarded_polyfill_use(compiler, n);
        let mut marked_now = false;
        let mut any_still_removable = true;
        if !guarded {
            self.polyfill_info_consider_possible_reference_internal(compiler, polyfill_info, n);
            if !self.polyfill_infos[polyfill_info.0].is_removable {
                marked_now = true;
                if self.can_use_leaf_cache && !self.polyfill_mask_overflow {
                    let key = self.polyfill_infos[polyfill_info.0].key.clone();
                    any_still_removable = self
                        .polyfills
                        .get(&key)
                        .into_iter()
                        .any(|id| self.polyfill_infos[id.0].is_removable);
                    if !any_still_removable
                        && let Some(bit) = compiler.remove_unused_code_cache.polyfill_bit(&key)
                    {
                        self.removable_polyfill_mask &= !bit;
                    }
                }
            }
        }
        if self.active_leaf != NO_LEAF {
            if !self.can_use_leaf_cache || self.polyfill_mask_overflow {
                self.abort_active_leaf();
            } else {
                let key = self.polyfill_infos[polyfill_info.0].key.clone();
                if let Some(bit) = compiler.remove_unused_code_cache.polyfill_bit(&key) {
                    let is_complete_unguarded = marked_now && !any_still_removable && {
                        let infos = self.polyfills.get(&key);
                        infos.len() <= 1
                            || infos
                                .into_iter()
                                .all(|id| match &self.polyfill_infos[id.0].kind {
                                    PolyfillInfoKind::Global => {
                                        n.is_name(compiler)
                                            || NodeUtil::is_normal_or_opt_chain_get_prop(
                                                compiler, n,
                                            )
                                    }
                                    PolyfillInfoKind::StaticProperty { .. } => {
                                        NodeUtil::is_normal_or_opt_chain_get_prop(compiler, n)
                                    }
                                    PolyfillInfoKind::PrototypeProperty {
                                        polyfill_owner_name,
                                    } => {
                                        NodeUtil::is_normal_or_opt_chain_get_prop(compiler, n)
                                            && !(self.disambiguate_properties
                                                && self
                                                    .polyfill_usage_finder
                                                    .is_disjoint_from_iterator(
                                                        compiler,
                                                        n,
                                                        Some(polyfill_owner_name),
                                                    ))
                                    }
                                })
                    };
                    self.record_polyfill_witness_in_leaves(
                        n,
                        bit,
                        is_complete_unguarded,
                        marked_now,
                    );
                } else {
                    self.abort_active_leaf();
                }
            }
        }
        if marked_now {
            self.removable_apply_continuations(removable);
        }
    }

    // port: RemoveUnusedCode.PolyfillInfo#getName
    fn polyfill_info_get_name(&self, polyfill_info: PolyfillInfoId) -> String {
        let info = &self.polyfill_infos[polyfill_info.0];
        match &info.kind {
            PolyfillInfoKind::Global => info.key.to_string_lossy(),
            // port: RemoveUnusedCode.StaticPropertyPolyfillInfo#getName
            PolyfillInfoKind::StaticProperty {
                polyfill_owner_name,
            } => format!("{}.{}", polyfill_owner_name, info.key),
            // port: RemoveUnusedCode.PrototypePropertyPolyfillInfo#getName
            PolyfillInfoKind::PrototypeProperty {
                polyfill_owner_name,
            } => format!("{}.prototype.{}", polyfill_owner_name, info.key),
        }
    }

    /// Template method to check the node.
    // port: RemoveUnusedCode.PolyfillInfo#considerPossibleReferenceInternal
    fn polyfill_info_consider_possible_reference_internal(
        &mut self,
        compiler: &mut AbstractCompiler,
        polyfill_info: PolyfillInfoId,
        possibly_referencing_node: NodeId,
    ) {
        let info = &mut self.polyfill_infos[polyfill_info.0];
        match info.kind {
            // port: RemoveUnusedCode.GlobalPolyfillInfo#considerPossibleReferenceInternal
            PolyfillInfoKind::Global => {
                if possibly_referencing_node.is_name(compiler) {
                    // A matching NAME node must be a reference (there's no need to check that the
                    // referenced Var is global, since local variables have all been renamed by
                    // normalization).
                    info.is_removable = false;
                } else if NodeUtil::is_normal_or_opt_chain_get_prop(
                    compiler,
                    possibly_referencing_node,
                ) {
                    // Assume that the owner is possibly the global `this` and skip removal.
                    info.is_removable = false;
                }
            }
            // port: RemoveUnusedCode.StaticPropertyPolyfillInfo#considerPossibleReferenceInternal
            PolyfillInfoKind::StaticProperty { .. } => {
                if NodeUtil::is_normal_or_opt_chain_get_prop(compiler, possibly_referencing_node) {
                    info.is_removable = false;
                }
            }
            // port: RemoveUnusedCode.PrototypePropertyPolyfillInfo#considerPossibleReferenceInternal
            PolyfillInfoKind::PrototypeProperty {
                ref polyfill_owner_name,
            } => {
                if NodeUtil::is_normal_or_opt_chain_get_prop(compiler, possibly_referencing_node) {
                    if self.disambiguate_properties
                        && self.polyfill_usage_finder.is_disjoint_from_iterator(
                            compiler,
                            possibly_referencing_node,
                            Some(polyfill_owner_name),
                        )
                    {
                        return;
                    }
                    // Prototype properties are simply not removable.
                    info.is_removable = false;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        abstract_compiler::LifeCycleStage, compiler::Compiler, compiler_options::CompilerOptions,
        source_file::SourceFile,
    };

    /// Runs the pass, detaches the first statement of the last function in the script, runs the
    /// pass again, and returns the source and whether the second run was skipped.
    fn run_without_first_statement(js: &str) -> (String, bool) {
        let file = |name: &str, code: &str| Arc::new(SourceFile::from_code(name, code));
        let mut compiler = Compiler::new();
        compiler.init(
            &[file("externs", "var window, Object; function alert(x) {}")],
            &[file("testcode", js)],
            CompilerOptions::new(),
        );
        compiler.parse_inputs();
        let externs = compiler.get_externs_root().unwrap();
        let root = compiler.get_js_root().unwrap();
        compiler.set_life_cycle_stage(LifeCycleStage::NORMALIZED);
        compiler.set_accessor_summary(Arc::new(AccessorSummary::create(Default::default())));
        compiler.set_extern_properties(["f", "g"].map(String::from).into_iter().collect());
        let run = |compiler: &mut Compiler| {
            compiler.before_pass("RemoveUnusedCode");
            let pass = RemoveUnusedCode::builder(compiler)
                .remove_local_vars(true)
                .remove_globals(true)
                .remove_unused_prototype_properties(true)
                .remove_unused_this_properties(true)
                .remove_unused_object_define_properties_definitions(true)
                .build();
            Box::new(pass).process_once(compiler, externs, root);
        };
        let before = compiler.to_source_for_node(root);
        run(&mut compiler);
        assert_eq!(
            compiler.to_source_for_node(root),
            before,
            "the first run changed the code"
        );
        let mut function = root.get_last_child(&compiler).unwrap();
        while !function.is_function(&compiler) {
            function = function.get_last_child(&compiler).unwrap();
        }
        let body = function.get_last_child(&compiler).unwrap();
        let first = body.get_first_child(&compiler).unwrap();
        compiler.report_change_to_enclosing_scope(first);
        first.detach(&mut compiler.ast);
        let runs = compiler.remove_unused_code_cache.run_count;
        run(&mut compiler);
        let skipped = compiler.remove_unused_code_cache.run_count == runs;
        (compiler.to_source_for_node(root), skipped)
    }

    #[test]
    fn a_run_is_not_skipped_when_a_removable_assignment_holds_the_last_read() {
        // The statement that goes away holds the only read that does not depend on itself.
        for (js, removed) in [
            // A property and an outer var, read in the value assigned to them.
            (
                "window.f = function(x) { alert(function() { return x.p; }); alert(x); \
                 window.g = class { constructor(q) { this.p = q.p; } }; };",
                "this.p",
            ),
            (
                "var list = null; \
                 window.f = function(x) { alert(function() { return list; }); alert(x); list = [x, list]; };",
                "list",
            ),
            // A method that calls itself on another object.
            (
                "window.f = function(x) { alert(function() { return x.p; }); alert(x); \
                 window.g = class { p(q) { q.p(1); } }; };",
                "p(q)",
            ),
            // Two functions whose assignments support each other.
            (
                "window.g = function() { window.g = class { constructor(q) { this.r = q.p; } }; }; \
                 window.f = function(x) { alert(function() { return x.r; }); alert(x); \
                 window.g = class { constructor(q) { this.p = q.r; } }; };",
                "this.r",
            ),
            (
                "function C() {} window.g = C; window.f = function(x) { \
                 alert(function() { return x.p; }); alert(x); \
                 Object.defineProperties(C, {p: {value: function() { return C.p; }}}); };",
                "return C.p",
            ),
        ] {
            let (out, skipped) = run_without_first_statement(js);
            assert!(!skipped && !out.contains(removed), "{js} became {out}");
        }
    }

    #[test]
    fn a_run_is_skipped_when_the_changed_function_contributes_the_same_unconditionally() {
        for js in [
            "var a = window; window.f = function(x) { alert(1); alert(x.p); alert(a); };",
            // The function itself pins the property it assigns.
            "window.g = function(x) { alert(x.p); }; \
             window.f = function(x) { alert(1); this.p = x; alert(x.p); };",
            // `window` is never removable.
            "window.f = function(x) { alert(1); alert(x); window.g = x; };",
        ] {
            let (out, skipped) = run_without_first_statement(js);
            assert!(skipped, "{js} became {out}");
        }
    }

    #[test]
    fn leaf_dead_props_preserves_internally_pinned_property_write() {
        // Regression test: `this.onStart = undefined` is written unconditionally and read
        // conditionally inside `this.itemStart = function() { return scope.onStart; }`.
        // When `itemStart` is pinned externally and `onStart` is not, `onStart` must still be
        // pinned and `this.onStart = undefined` must NOT be finalized as a dead property.
        let file = |name: &str, code: &str| Arc::new(SourceFile::from_code(name, code));
        let js = "\
            class Manager {\
              constructor(a) {\
                var scope = this;\
                this.onStart = void 0;\
                this.dead = a;\
                this.itemStart = function() { return scope.onStart; };\
              }\
            }\
            window.f = function() { var m = new Manager(1); return m.itemStart(); };";
        let mut compiler = Compiler::new();
        compiler.init(
            &[file("externs", "var window;")],
            &[file("testcode", js)],
            CompilerOptions::new(),
        );
        compiler.parse_inputs();
        let externs = compiler.get_externs_root().unwrap();
        let root = compiler.get_js_root().unwrap();
        compiler.set_life_cycle_stage(LifeCycleStage::NORMALIZED);
        compiler.set_accessor_summary(Arc::new(AccessorSummary::create(Default::default())));
        compiler.set_extern_properties(["f"].map(String::from).into_iter().collect());
        compiler.before_pass("RemoveUnusedCode");
        let pass = RemoveUnusedCode::builder(&compiler)
            .remove_local_vars(true)
            .remove_globals(true)
            .remove_unused_prototype_properties(true)
            .remove_unused_this_properties(true)
            .remove_unused_object_define_properties_definitions(true)
            .build();
        Box::new(pass).process_once(&mut compiler, externs, root);
        let out = compiler.to_source_for_node(root);
        assert!(out.contains("this.onStart"), "lost live write: {out}");
        assert!(!out.contains("this.dead"), "kept dead write: {out}");
    }

    #[test]
    fn sparse_var_info_lookup_preserves_first_visit_order() {
        let var = |index: usize| VarId(((index + 1) as u32).try_into().unwrap());
        let mut map = VarInfoMap::default();
        let variables = [var(3 * VarInfoMap::PAGE_SIZE), var(0), var(255), var(256)];
        for (index, &var) in variables.iter().enumerate() {
            assert_eq!(map.get(var), None);
            map.insert(var, VarInfoId(index + 1));
        }
        assert_eq!(map.get(var(2 * VarInfoMap::PAGE_SIZE)), None);
        assert_eq!(map.get(var(1)), None);
        for (index, &var) in variables.iter().enumerate() {
            let id = VarInfoId(index + 1);
            assert_eq!(map.get(var), Some(id));
            assert_eq!(map.order[index], (var, id));
        }
    }
}
