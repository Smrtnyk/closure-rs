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
//! nested function-expression) `FUNCTION` subtrees for `RemoveUnusedCode` on worker threads using
//! only `&Ast` before the main worklist starts, populating the existing
//! `RemoveUnusedCodeCache::summaries` table.
//!
//! Run 1 partitions `root`'s scripts/top-level statements across worker threads (no serial full-AST
//! walk). Later runs query `SyntacticScopeCache::nodes_changed_since` so quiet runs skip in O(1)
//! and active runs pass only the changed `FUNCTION`s straight to workers.
//!
//! Any function containing constructs outside the supported subset returns `None` and falls back
//! to the normal serial traversal on the compiler thread.
//!
//! `CLOSURE_RS_RUC_PARALLEL_PREFILL=off` disables pre-summarization; `=verify` forces prefill
//! even on single-threaded runs and verifies every hit against Java's traversal via
//! `RemoveUnusedCode::verify_same_summary`.

use super::{
    CleanRun, LeafFunctionSummary, MAX_LEAF_OUTER_VARS, NESTED_LEAF_RECORDING, RemoveUnusedCode,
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
    parallel_parse::{parallel_thread_count, run_scoped_indexed},
    syntactic_scope_cache::{DeepFunctionStamp, SyntacticScopeCache},
};
use closure_rhino::{
    fast_hash::{IndexSet, LookupMap, LookupSet},
    js_string::JsString,
    node::{Ast, NodeId},
    token::Token,
};
use std::{
    collections::VecDeque,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, Ordering},
    },
};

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

struct SharedCtx<'a> {
    ast: &'a Ast,
    ast_analyzer: &'a AstAnalyzer,
    accessor_summary: &'a AccessorSummary,
    coding_convention: &'a dyn CodingConvention,
    extern_properties: &'a IndexSet<JsString>,
    polyfill_keys: &'a LookupSet<JsString>,
    polyfill_key_mask: u64,
    prop_universe: &'a IndexSet<JsString>,
    summaries: &'a LookupMap<NodeId, Arc<LeafFunctionSummary>>,
    flags: u16,
    nested_enabled: bool,
    tracks_removable_properties: bool,
    remove_local_vars: bool,
    remove_globals: bool,
    remove_unused_this_properties: bool,
    remove_unused_polyfills: bool,
    assume_getters_are_pure: bool,
}

struct PrecomputedLeaf {
    function: NodeId,
    stamp: DeepFunctionStamp,
    reads_flags: bool,
    parent: Option<NodeId>,
    name_value_used: bool,
    outer_vars: Box<[(NodeId, bool)]>,
    pinned_props: Vec<JsString>,
    required_pinned_props: Vec<JsString>,
}

struct LocalVar {
    is_removable: bool,
    has_non_local: bool,
    has_function_literal: bool,
    requires_local_literal: bool,
    has_removables: bool,
    is_benign_unused_param: bool,
    continuations: Vec<(NodeId, usize)>,
    deferred_props: Vec<JsString>,
    had_named_prop_assign: bool,
}

struct LocalScope {
    parent: Option<usize>,
    vars: Vec<(JsString, usize)>,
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
        let now_mark = SyntacticScopeCache::change_mark(compiler);

        let flags = self.flags_bits();
        let prev_mark = if compiler.remove_unused_code_cache.prefill_flags == Some(flags) {
            compiler.remove_unused_code_cache.prefill_mark
        } else {
            None
        };

        // On later runs with the same flags, collect only the changed FUNCTION nodes directly from
        // `SyntacticScopeCache::nodes_changed_since` (O(changed), ~0.05ms on quiet runs).
        let changed_fns: Option<Vec<(NodeId, DeepFunctionStamp)>> = if let Some(mark) = prev_mark {
            let struct_nodes = SyntacticScopeCache::nodes_changed_since(compiler, &mark, false);
            let flag_nodes = SyntacticScopeCache::nodes_changed_since(compiler, &mark, true);
            if let (Some(sn), Some(fn_nodes)) = (struct_nodes, flag_nodes) {
                let ast: &Ast = compiler;
                let scope_cache = &compiler.syntactic_scope_cache;
                let summaries = &compiler.remove_unused_code_cache.summaries;
                let mut seen: LookupSet<NodeId> = LookupSet::default();
                let mut fns: Vec<(NodeId, DeepFunctionStamp)> = Vec::new();
                for n in sn.into_iter().chain(fn_nodes) {
                    let mut cur = Some(n);
                    let mut under_root = false;
                    let mut enclosing: Vec<NodeId> = Vec::new();
                    while let Some(c) = cur {
                        if c == root {
                            under_root = true;
                            break;
                        }
                        if c.is_function(ast) {
                            if seen.contains(&c) {
                                under_root = true;
                                break;
                            }
                            enclosing.push(c);
                        }
                        cur = c.get_parent(ast);
                    }
                    if !under_root {
                        continue;
                    }
                    for f in enclosing {
                        if !seen.insert(f) {
                            continue;
                        }
                        let stamp = scope_cache.recorded_deep_stamp(f);
                        let parent = f.get_parent(ast);
                        let nvu = Self::function_name_value_used_ast(ast, f);
                        let already_valid = summaries.get(&f).is_some_and(|s| {
                            s.flags == flags
                                && s.parent == parent
                                && s.name_value_used == nvu
                                && if s.reads_flags {
                                    s.stamp == stamp
                                } else {
                                    s.stamp.structural_eq(stamp)
                                }
                        });
                        if !already_valid
                            && (!self.remove_globals
                                || !Self::trailing_parameter_is_empty_pattern(ast, f))
                        {
                            fns.push((f, stamp));
                        }
                    }
                }
                Some(fns)
            } else {
                None
            }
        } else {
            None
        };

        // Fast exit on quiet later runs without touching polyfills or spawning workers.
        let incr_threads = if let Some(fns) = &changed_fns {
            if fns.is_empty() {
                compiler.remove_unused_code_cache.prefill_flags = Some(flags);
                compiler.remove_unused_code_cache.prefill_mark = Some(now_mark);
                return;
            }
            let threads = if mode == ParallelPrefillMode::Verify {
                parallel_thread_count(fns.len(), 1, 8).max(1)
            } else {
                let ast: &Ast = compiler;
                // Cap per-function char contribution so one giant enclosing IIFE doesn't trigger
                // thread spawning when only a handful of inner functions changed.
                let capped_chars: usize = fns
                    .iter()
                    .map(|&(f, _)| (f.get_length(ast).max(0) as usize).min(32_000))
                    .sum();
                if fns.len() < 256 && !(fns.len() >= 64 && capped_chars >= 256_000) {
                    1
                } else {
                    parallel_thread_count(fns.len(), 32, 8)
                }
            };
            if mode != ParallelPrefillMode::Verify && threads < 2 {
                compiler.remove_unused_code_cache.prefill_flags = Some(flags);
                compiler.remove_unused_code_cache.prefill_mark = Some(now_mark);
                return;
            }
            threads
        } else {
            0
        };

        // Collect polyfill keys from previous runs + top-level `$jscomp.polyfill(...)` statements.
        let mut polyfill_keys: LookupSet<JsString> = LookupSet::default();
        let mut polyfill_key_mask = 0u64;
        if self.remove_unused_polyfills {
            for key in &compiler.remove_unused_code_cache.polyfill_universe {
                polyfill_key_mask |= 1u64 << (key.hash_code() as u32 & 63);
                polyfill_keys.insert(key.clone());
            }
            let ast: &Ast = compiler;
            let mut script = root.get_first_child(ast);
            while let Some(s) = script {
                collect_top_level_polyfills(ast, s, &mut polyfill_keys, &mut polyfill_key_mask);
                script = s.get_next(ast);
            }
        }

        let ordered: Vec<(usize, Vec<PrecomputedLeaf>)> = if let Some(mut fns) = changed_fns {
            let ast: &Ast = compiler;
            // Longest-processing-time-first for balanced worker tails.
            fns.sort_unstable_by_key(|b| std::cmp::Reverse(b.0.get_length(ast)));
            let threads = incr_threads;
            let ctx = SharedCtx {
                ast: &compiler.ast,
                ast_analyzer: &self.ast_analyzer,
                accessor_summary: &accessor_summary,
                coding_convention: compiler.get_coding_convention(),
                extern_properties: &self.extern_properties,
                polyfill_keys: &polyfill_keys,
                polyfill_key_mask,
                prop_universe: &compiler.remove_unused_code_cache.prop_universe,
                summaries: &compiler.remove_unused_code_cache.summaries,
                flags,
                nested_enabled: *NESTED_LEAF_RECORDING,
                tracks_removable_properties: self.tracks_removable_properties(),
                remove_local_vars: self.remove_local_vars,
                remove_globals: self.remove_globals,
                remove_unused_this_properties: self.remove_unused_this_properties,
                remove_unused_polyfills: self.remove_unused_polyfills,
                assume_getters_are_pure: self.assume_getters_are_pure,
            };
            let saw_nested_polyfill = AtomicBool::new(false);
            let scope_cache = &compiler.syntactic_scope_cache;
            let batches = run_scoped_indexed("closure-ruc-leaf", threads, &fns, |_, &(f, st)| {
                let empty_local: Vec<PrecomputedLeaf> = Vec::new();
                let empty_map: LookupMap<NodeId, usize> = LookupMap::default();
                let leaf = summarize_leaf(
                    &ctx,
                    scope_cache,
                    &empty_local,
                    &empty_map,
                    f,
                    st,
                    &saw_nested_polyfill,
                )?;
                Some(vec![leaf])
            });
            if saw_nested_polyfill.load(Ordering::Relaxed) {
                return;
            }
            let mut out = Vec::new();
            for batch in batches {
                out.extend(batch);
            }
            out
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

            let ctx = SharedCtx {
                ast: &compiler.ast,
                ast_analyzer: &self.ast_analyzer,
                accessor_summary: &accessor_summary,
                coding_convention: compiler.get_coding_convention(),
                extern_properties: &self.extern_properties,
                polyfill_keys: &polyfill_keys,
                polyfill_key_mask,
                prop_universe: &compiler.remove_unused_code_cache.prop_universe,
                summaries: &compiler.remove_unused_code_cache.summaries,
                flags,
                nested_enabled: *NESTED_LEAF_RECORDING,
                tracks_removable_properties: self.tracks_removable_properties(),
                remove_local_vars: self.remove_local_vars,
                remove_globals: self.remove_globals,
                remove_unused_this_properties: self.remove_unused_this_properties,
                remove_unused_polyfills: self.remove_unused_polyfills,
                assume_getters_are_pure: self.assume_getters_are_pure,
            };
            let scope_cache = &compiler.syntactic_scope_cache;
            let saw_nested_polyfill = AtomicBool::new(false);
            let batches =
                run_scoped_indexed("closure-ruc-leaf", threads, &work_units, |_, &unit| {
                    let out = summarize_work_unit(&ctx, scope_cache, unit, &saw_nested_polyfill);
                    (!out.is_empty()).then_some(out)
                });
            if saw_nested_polyfill.load(Ordering::Relaxed) {
                return;
            }
            let mut out = Vec::new();
            for batch in batches {
                out.extend(batch);
            }
            out
        };

        let mut ordered = ordered;
        ordered.sort_unstable_by_key(|(idx, _)| *idx);

        for (_, leaves) in ordered {
            for leaf in leaves {
                let pinned_props: Box<[u32]> = leaf
                    .pinned_props
                    .into_iter()
                    .map(|prop| compiler.remove_unused_code_cache.intern_prop(prop))
                    .collect();
                let required_pinned_props: Box<[u32]> = leaf
                    .required_pinned_props
                    .into_iter()
                    .map(|prop| compiler.remove_unused_code_cache.intern_prop(prop))
                    .collect();
                let summary = Arc::new(LeafFunctionSummary {
                    stamp: leaf.stamp,
                    reads_flags: leaf.reads_flags,
                    parent: leaf.parent,
                    name_value_used: leaf.name_value_used,
                    name_non_local: false,
                    flags,
                    // Verified to contain no NAME/GETPROP matching any polyfill key in `root`.
                    polyfill_mask: u128::MAX,
                    required_used_polyfills: 0,
                    outer_vars: leaf.outer_vars,
                    pinned_props,
                    required_pinned_props,
                });
                compiler
                    .remove_unused_code_cache
                    .summaries
                    .insert(leaf.function, summary);
            }
        }
        compiler.remove_unused_code_cache.prefill_flags = Some(flags);
        compiler.remove_unused_code_cache.prefill_mark = Some(now_mark);
        let prop_universe = &compiler.remove_unused_code_cache.prop_universe;
        let old_len = self.pinned_prop_ids.len();
        let new_len = prop_universe.len();
        if old_len < new_len {
            self.pinned_prop_ids.reserve(new_len - old_len);
            for i in old_len..new_len {
                self.pinned_prop_ids
                    .push(self.pinned_property_names.contains(&prop_universe[i]));
            }
        }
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
        let mut polyfill_keys: LookupSet<JsString> = LookupSet::default();
        let mut polyfill_key_mask = 0u64;
        if self.remove_unused_polyfills {
            for key in &compiler.remove_unused_code_cache.polyfill_universe {
                polyfill_key_mask |= 1u64 << (key.hash_code() as u32 & 63);
                polyfill_keys.insert(key.clone());
            }
            let ast: &Ast = compiler;
            let mut script = root.get_first_child(ast);
            while let Some(s) = script {
                collect_top_level_polyfills(ast, s, &mut polyfill_keys, &mut polyfill_key_mask);
                script = s.get_next(ast);
            }
        }

        let threads = if mode == ParallelPrefillMode::Verify {
            parallel_thread_count(candidates.len(), 1, 8).max(1)
        } else if candidates.len() >= 64 {
            parallel_thread_count(candidates.len(), 16, 8).max(1)
        } else {
            1
        };

        let ctx = SharedCtx {
            ast: &compiler.ast,
            ast_analyzer: &self.ast_analyzer,
            accessor_summary: &accessor_summary,
            coding_convention: compiler.get_coding_convention(),
            extern_properties: &clean.extern_properties,
            polyfill_keys: &polyfill_keys,
            polyfill_key_mask,
            prop_universe: &compiler.remove_unused_code_cache.prop_universe,
            summaries: &compiler.remove_unused_code_cache.summaries,
            flags,
            nested_enabled: *NESTED_LEAF_RECORDING,
            tracks_removable_properties: self.tracks_removable_properties(),
            remove_local_vars: self.remove_local_vars,
            remove_globals: self.remove_globals,
            remove_unused_this_properties: self.remove_unused_this_properties,
            remove_unused_polyfills: self.remove_unused_polyfills,
            assume_getters_are_pure: self.assume_getters_are_pure,
        };
        let scope_cache = &compiler.syntactic_scope_cache;
        let saw_nested_polyfill = AtomicBool::new(false);
        let any_mismatch = AtomicBool::new(false);
        let covered = &clean.covered;
        let clean_pinned = &clean.pinned;

        let batches = run_scoped_indexed(
            "closure-ruc-clean",
            threads,
            candidates,
            |_, &function| -> Option<CleanVerifyOutcome> {
                if any_mismatch.load(Ordering::Relaxed)
                    || saw_nested_polyfill.load(Ordering::Relaxed)
                {
                    return None;
                }
                let old = covered.get(&function)?;
                if old.name_non_local
                    || old.required_used_polyfills != 0
                    || (ctx.remove_globals
                        && RemoveUnusedCode::trailing_parameter_is_empty_pattern(ctx.ast, function))
                    || !function_has_standard_enclosing_scope(ctx.ast, root, function)
                {
                    return Some(CleanVerifyOutcome::Fallback(function));
                }
                let stamp = scope_cache.recorded_deep_stamp(function);
                let empty_local: Vec<PrecomputedLeaf> = Vec::new();
                let empty_map: LookupMap<NodeId, usize> = LookupMap::default();
                let Some(leaf) = summarize_leaf(
                    &ctx,
                    scope_cache,
                    &empty_local,
                    &empty_map,
                    function,
                    stamp,
                    &saw_nested_polyfill,
                ) else {
                    return Some(CleanVerifyOutcome::Fallback(function));
                };
                if leaf_matches_clean_old(ctx.ast, ctx.prop_universe, clean_pinned, &leaf, old) {
                    Some(CleanVerifyOutcome::Matched(leaf))
                } else {
                    any_mismatch.store(true, Ordering::Relaxed);
                    Some(CleanVerifyOutcome::Mismatch)
                }
            },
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
                    let pinned_props: Box<[u32]> = leaf
                        .pinned_props
                        .into_iter()
                        .map(|prop| compiler.remove_unused_code_cache.intern_prop(prop))
                        .collect();
                    let required_pinned_props: Box<[u32]> = leaf
                        .required_pinned_props
                        .into_iter()
                        .map(|prop| compiler.remove_unused_code_cache.intern_prop(prop))
                        .collect();
                    let summary = Arc::new(LeafFunctionSummary {
                        stamp: leaf.stamp,
                        reads_flags: leaf.reads_flags,
                        parent: leaf.parent,
                        name_value_used: leaf.name_value_used,
                        name_non_local: false,
                        flags,
                        polyfill_mask: u128::MAX,
                        required_used_polyfills: 0,
                        outer_vars: leaf.outer_vars,
                        pinned_props,
                        required_pinned_props,
                    });
                    clean.covered.insert(leaf.function, Arc::clone(&summary));
                    compiler
                        .remove_unused_code_cache
                        .summaries
                        .insert(leaf.function, summary);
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
    if leaf.outer_vars.len() != old.outer_vars.len() {
        return false;
    }
    if !leaf
        .required_pinned_props
        .iter()
        .all(|prop| clean_pinned.contains(prop))
    {
        return false;
    }
    if leaf.pinned_props.len() != old.pinned_props.len()
        || leaf.required_pinned_props.len() != old.required_pinned_props.len()
    {
        return false;
    }
    if !leaf.pinned_props.is_empty() {
        let mut old_pinned: LookupSet<&JsString> = LookupSet::with_capacity(old.pinned_props.len());
        for &id in &old.pinned_props {
            old_pinned.insert(&prop_universe[id as usize]);
        }
        if old_pinned.len() != leaf.pinned_props.len()
            || !leaf.pinned_props.iter().all(|p| old_pinned.contains(p))
        {
            return false;
        }
    }
    if !leaf.required_pinned_props.is_empty() {
        let mut old_req: LookupSet<&JsString> =
            LookupSet::with_capacity(old.required_pinned_props.len());
        for &id in &old.required_pinned_props {
            old_req.insert(&prop_universe[id as usize]);
        }
        if old_req.len() != leaf.required_pinned_props.len()
            || !leaf
                .required_pinned_props
                .iter()
                .all(|p| old_req.contains(p))
        {
            return false;
        }
    }
    if !leaf.outer_vars.is_empty() {
        let mut old_outer: LookupSet<(&JsString, bool)> =
            LookupSet::with_capacity(old.outer_vars.len());
        for &(node, mark) in &old.outer_vars {
            old_outer.insert((node.get_string_ref(ast), mark));
        }
        if old_outer.len() != leaf.outer_vars.len()
            || !leaf
                .outer_vars
                .iter()
                .all(|&(node, mark)| old_outer.contains(&(node.get_string_ref(ast), mark)))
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

fn collect_top_level_polyfills(
    ast: &Ast,
    script: NodeId,
    keys: &mut LookupSet<JsString>,
    mask: &mut u64,
) {
    let mut stmt = script.get_first_child(ast);
    while let Some(s) = stmt {
        if s.is_expr_result(ast)
            && let Some(call) = s.get_first_child(ast)
            && (call.is_call(ast) || call.is_opt_chain_call(ast))
            && let Some(callee) = call.get_first_child(ast)
            && is_jscomp_polyfill(ast, callee)
            && let Some(first_arg) = callee.get_next(ast)
            && first_arg.is_string_lit(ast)
        {
            let raw = first_arg.get_string_ref(ast).to_string_lossy();
            let key = if callee
                .get_string_ref(ast)
                .ends_with("polyfillTypedArrayMethod")
            {
                JsString::from(raw.as_str())
            } else {
                JsString::from(raw.rsplit('.').next().unwrap_or(raw.as_str()))
            };
            *mask |= 1u64 << (key.hash_code() as u32 & 63);
            keys.insert(key);
        }
        stmt = s.get_next(ast);
    }
}

fn summarize_work_unit(
    ctx: &SharedCtx<'_>,
    scope_cache: &SyntacticScopeCache,
    unit: WorkUnit,
    saw_nested_polyfill: &AtomicBool,
) -> Vec<PrecomputedLeaf> {
    let ast = ctx.ast;
    let mut out: Vec<PrecomputedLeaf> = Vec::new();
    let mut local_map: LookupMap<NodeId, usize> = LookupMap::default();
    let mut stack: Vec<(NodeId, bool)> = Vec::with_capacity(64);
    let mut cur = Some(unit.first);
    for _ in 0..unit.count {
        let Some(node) = cur else {
            break;
        };
        stack.clear();
        stack.push((node, false));
        while let Some((n, is_exit)) = stack.pop() {
            if is_exit {
                let stamp = scope_cache.recorded_deep_stamp(n);
                let parent = n.get_parent(ast);
                let nvu = RemoveUnusedCode::function_name_value_used_ast(ast, n);
                let already_valid = ctx.summaries.get(&n).is_some_and(|s| {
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
                        &out,
                        &local_map,
                        n,
                        stamp,
                        saw_nested_polyfill,
                    )
                {
                    let idx = out.len();
                    local_map.insert(n, idx);
                    out.push(leaf);
                }
                continue;
            }
            let tok = n.get_token(ast);
            if tok == Token::FUNCTION {
                stack.push((n, true));
            } else if ctx.remove_unused_polyfills
                && (tok == Token::CALL || tok == Token::OPTCHAIN_CALL)
                && let Some(callee) = n.get_first_child(ast)
                && is_jscomp_polyfill(ast, callee)
                && !n.get_parent(ast).is_some_and(|p| {
                    p.is_expr_result(ast) && p.get_parent(ast).is_some_and(|g| g.is_script(ast))
                })
            {
                saw_nested_polyfill.store(true, Ordering::Relaxed);
                return Vec::new();
            }
            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                stack.push((c, false));
                child = c.get_next(ast);
            }
        }
        if saw_nested_polyfill.load(Ordering::Relaxed) {
            return Vec::new();
        }
        cur = node.get_next(ast);
    }
    out
}

enum NestedSummaryRef<'a> {
    Local(&'a PrecomputedLeaf),
    Cached(&'a LeafFunctionSummary),
}

struct LeafSim<'a> {
    ctx: &'a SharedCtx<'a>,
    scope_cache: &'a SyntacticScopeCache,
    local_leaves: &'a [PrecomputedLeaf],
    local_map: &'a LookupMap<NodeId, usize>,
    locals: Vec<LocalVar>,
    scopes: Vec<LocalScope>,
    block_scopes: LookupMap<NodeId, usize>,
    outer_vars: Vec<(JsString, NodeId, bool)>,
    pinned_props: IndexSet<JsString>,
    required_pinned_props: IndexSet<JsString>,
    worklist: VecDeque<(NodeId, usize)>,
    reads_flags: bool,
}

impl<'a> LeafSim<'a> {
    #[inline]
    fn may_match_polyfill(&self, name: &JsString) -> bool {
        self.ctx.remove_unused_polyfills
            && (self.ctx.polyfill_key_mask & (1u64 << (name.hash_code() as u32 & 63)) != 0)
            && self.ctx.polyfill_keys.contains(name)
    }

    fn lookup_nested_summary(&self, f: NodeId) -> Option<NestedSummaryRef<'a>> {
        if !self.ctx.nested_enabled {
            return None;
        }
        if let Some(&idx) = self.local_map.get(&f) {
            return Some(NestedSummaryRef::Local(&self.local_leaves[idx]));
        }
        let s = self.ctx.summaries.get(&f)?;
        let ast = self.ctx.ast;
        let stamp = self.scope_cache.recorded_deep_stamp(f);
        let stamp_ok = if s.reads_flags {
            s.stamp == stamp
        } else {
            s.stamp.structural_eq(stamp)
        };
        if s.flags == self.ctx.flags
            && s.polyfill_mask == u128::MAX
            && s.required_used_polyfills == 0
            && !s.name_non_local
            && s.parent == f.get_parent(ast)
            && s.name_value_used == RemoveUnusedCode::function_name_value_used_ast(ast, f)
            && stamp_ok
        {
            Some(NestedSummaryRef::Cached(s))
        } else {
            None
        }
    }

    fn resolve_local(&self, scope_idx: usize, name: &JsString) -> Option<usize> {
        let mut cur = Some(scope_idx);
        while let Some(idx) = cur {
            let scope = &self.scopes[idx];
            for (k, v) in &scope.vars {
                if k == name {
                    return Some(*v);
                }
            }
            cur = scope.parent;
        }
        None
    }

    fn record_outer(&mut self, name_node: NodeId, mark_not_removable: bool) -> bool {
        let name = name_node.get_string_ref(self.ctx.ast);
        if name == "arguments" {
            return false;
        }
        for (existing, _, not_rem) in &mut self.outer_vars {
            if existing == name {
                if mark_not_removable {
                    *not_rem = true;
                }
                return true;
            }
        }
        if self.outer_vars.len() >= MAX_LEAF_OUTER_VARS {
            return false;
        }
        self.outer_vars
            .push((name.clone(), name_node, mark_not_removable));
        true
    }

    fn pin_prop(&mut self, prop: &JsString) {
        if self.ctx.tracks_removable_properties && !self.ctx.extern_properties.contains(prop) {
            self.pinned_props.insert(prop.clone());
        }
    }

    fn mark_local_not_removable(&mut self, idx: usize) {
        let lv = &mut self.locals[idx];
        if lv.is_removable {
            lv.is_removable = false;
            let conts = std::mem::take(&mut lv.continuations);
            let props = std::mem::take(&mut lv.deferred_props);
            for cont in conts {
                self.worklist.push_back(cont);
            }
            for prop in props {
                self.pin_prop(&prop);
            }
        }
    }

    fn may_have_side_effects(&mut self, node: NodeId) -> Option<bool> {
        let ast = self.ctx.ast;
        if expr_reads_call_flags(ast, node) {
            self.reads_flags = true;
        }
        if node.is_call(ast)
            && let Some(info) = node.get_jsdoc_info_ref(ast)
            && info.is_pure_or_break_my_code()
        {
            return Some(false);
        }
        if self.ctx.ast_analyzer.uses_types_for_local_optimization()
            && subtree_has_uncolored_jstype(ast, node)
        {
            return None;
        }
        let mut cx = TypedAstAnalyzerContext {
            ast,
            type_registry: None,
        };
        Some(self.ctx.ast_analyzer.may_have_side_effects(&mut cx, node))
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

    fn sim_children(&mut self, n: NodeId, scope_idx: usize) -> Option<()> {
        let mut child = n.get_first_child(self.ctx.ast);
        while let Some(c) = child {
            self.sim_node(c, scope_idx)?;
            child = c.get_next(self.ctx.ast);
        }
        Some(())
    }

    fn sim_node(&mut self, n: NodeId, scope_idx: usize) -> Option<()> {
        let ast = self.ctx.ast;
        match n.get_token(ast) {
            Token::FUNCTION => {
                // Only non-declaration function expressions whose own summary is already available
                // reach here (validated during the syntax screen).
                let nested = self.lookup_nested_summary(n)?;
                match nested {
                    NestedSummaryRef::Local(leaf) => {
                        self.reads_flags |= leaf.reads_flags;
                        for &(name_node, mark_not_rem) in &leaf.outer_vars {
                            let name = name_node.get_string_ref(ast);
                            if let Some(idx) = self.resolve_local(scope_idx, name) {
                                if mark_not_rem {
                                    self.mark_local_not_removable(idx);
                                }
                            } else if !self.record_outer(name_node, mark_not_rem) {
                                return None;
                            }
                        }
                        for prop in &leaf.pinned_props {
                            self.pin_prop(prop);
                        }
                        for prop in &leaf.required_pinned_props {
                            self.required_pinned_props.insert(prop.clone());
                        }
                    }
                    NestedSummaryRef::Cached(s) => {
                        self.reads_flags |= s.reads_flags;
                        for &(name_node, mark_not_rem) in &s.outer_vars {
                            let name = name_node.get_string_ref(ast);
                            if let Some(idx) = self.resolve_local(scope_idx, name) {
                                if mark_not_rem {
                                    self.mark_local_not_removable(idx);
                                }
                            } else if !self.record_outer(name_node, mark_not_rem) {
                                return None;
                            }
                        }
                        for &prop_id in &s.pinned_props {
                            let prop = &self.ctx.prop_universe[prop_id as usize];
                            self.pin_prop(prop);
                        }
                        for &prop_id in &s.required_pinned_props {
                            let prop = &self.ctx.prop_universe[prop_id as usize];
                            self.required_pinned_props.insert(prop.clone());
                        }
                    }
                }
                Some(())
            }
            Token::CATCH => {
                let catch_scope = *self.block_scopes.get(&n)?;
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
                if self
                    .ctx
                    .coding_convention
                    .is_property_rename_function(ast, callee)
                    && let Some(arg) = callee.get_next(ast)
                    && arg.is_string_lit(ast)
                {
                    self.pin_prop(arg.get_string_ref(ast));
                }
                self.sim_children(n, scope_idx)
            }
            Token::SWITCH_BODY | Token::BLOCK => {
                let next_scope = self.block_scopes.get(&n).copied().unwrap_or(scope_idx);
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
                let for_scope = self.block_scopes.get(&n).copied().unwrap_or(scope_idx);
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
                let for_scope = self.block_scopes.get(&n).copied().unwrap_or(scope_idx);
                let target = n.get_first_child(ast).unwrap();
                let collection = target.get_next(ast).unwrap();
                let body = collection.get_next(ast).unwrap();
                if target.is_name(ast) {
                    let name = target.get_string_ref(ast);
                    if let Some(idx) = self.resolve_local(for_scope, name) {
                        self.mark_local_not_removable(idx);
                    } else if !self.record_outer(target, true) {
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
                    if name == "arguments" {
                        if self.ctx.remove_local_vars {
                            let param_count = self.scopes[0].vars.len();
                            for i in 0..param_count {
                                let idx = self.scopes[0].vars[i].1;
                                self.mark_local_not_removable(idx);
                            }
                        }
                    } else if let Some(idx) = self.resolve_local(scope_idx, name) {
                        self.mark_local_not_removable(idx);
                    } else if !self.record_outer(n, true) {
                        return None;
                    }
                }
                Some(())
            }
            Token::GETPROP | Token::OPTCHAIN_GETPROP => {
                let obj = n.get_first_child(ast).unwrap();
                if NodeUtil::is_expression_result_used(ast, n)
                    || self.consider_accessor(n, PropertyAccessKind::GETTER_ONLY)
                {
                    self.pin_prop(n.get_string_ref(ast));
                    self.sim_node(obj, scope_idx)
                } else if obj.is_this(ast) || is_dot_prototype(ast, obj) {
                    None
                } else {
                    self.pin_prop(n.get_string_ref(ast));
                    self.sim_node(obj, scope_idx)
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
                    self.locals[idx].has_removables = true;
                }
                Some(val) => {
                    if self.may_have_side_effects(val)? {
                        self.mark_local_not_removable(idx);
                        self.sim_node(val, scope_idx)?;
                    } else {
                        let unwrapped = maybe_unwrap_qname_or_default_value_node(ast, c, val);
                        if expr_reads_new_flags(ast, unwrapped) {
                            self.reads_flags = true;
                        }
                        let is_local = NodeUtil::evaluates_to_local_value(ast, unwrapped);
                        let lv = &mut self.locals[idx];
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
                        if self.locals[idx].is_removable {
                            self.locals[idx].continuations.push((val, scope_idx));
                        } else {
                            self.worklist.push_back((val, scope_idx));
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
            if expr_reads_new_flags(ast, unwrapped) {
                self.reads_flags = true;
            }
            if NodeUtil::evaluates_to_local_value(ast, unwrapped) {
                if unwrapped.is_function(ast) {
                    if self.locals[idx].had_named_prop_assign
                        && self.ctx.remove_unused_this_properties
                    {
                        return None;
                    }
                    self.locals[idx].has_function_literal = true;
                }
            } else {
                self.locals[idx].has_non_local = true;
            }
        }
        let lv = &mut self.locals[idx];
        lv.has_removables = true;
        if lv.has_non_local && lv.requires_local_literal {
            self.mark_local_not_removable(idx);
        }
        if let Some(val) = deferred {
            if self.locals[idx].is_removable {
                self.locals[idx].continuations.push((val, scope_idx));
            } else {
                self.worklist.push_back((val, scope_idx));
            }
        }
        Some(())
    }

    fn sim_assign(&mut self, assign: NodeId, scope_idx: usize) -> Option<()> {
        let ast = self.ctx.ast;
        let lhs = assign.get_first_child(ast).unwrap();
        let rhs = assign.get_last_child(ast).unwrap();
        if lhs.is_name(ast) {
            let idx = self.resolve_local(scope_idx, lhs.get_string_ref(ast))?;
            let result_used = NodeUtil::is_expression_result_used(ast, assign);
            let eager = self.may_have_side_effects(rhs)? || result_used;
            if eager {
                self.sim_node(rhs, scope_idx)?;
            }
            let (is_local, is_fn_lit) = if result_used {
                (false, false)
            } else {
                let unwrapped = maybe_unwrap_qname_or_default_value_node(ast, lhs, rhs);
                if expr_reads_new_flags(ast, unwrapped) {
                    self.reads_flags = true;
                }
                let local = NodeUtil::evaluates_to_local_value(ast, unwrapped);
                (local, local && unwrapped.is_function(ast))
            };
            let lv = &mut self.locals[idx];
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
                if self.locals[idx].is_removable {
                    self.locals[idx].continuations.push((rhs, scope_idx));
                } else {
                    self.worklist.push_back((rhs, scope_idx));
                }
            }
            Some(())
        } else if lhs.is_get_prop(ast) {
            let obj = lhs.get_first_child(ast).unwrap();
            if self.consider_accessor(lhs, PropertyAccessKind::SETTER_ONLY) {
                self.sim_node(obj, scope_idx)?;
                return self.sim_node(rhs, scope_idx);
            }
            if obj.is_name(ast) {
                if lhs.get_string_ref(ast) == "prototype" {
                    return None;
                }
                let idx = self.resolve_local(scope_idx, obj.get_string_ref(ast))?;
                // Static property assignment (`fn.prop = rhs`) on a local function literal is
                // independently removable when `remove_unused_this_properties` is enabled.
                if self.locals[idx].has_function_literal && self.ctx.remove_unused_this_properties {
                    return None;
                }
                let eager = self.may_have_side_effects(rhs)?
                    || NodeUtil::is_expression_result_used(ast, assign);
                if eager {
                    self.sim_node(rhs, scope_idx)?;
                }
                let lv = &mut self.locals[idx];
                lv.has_removables = true;
                lv.had_named_prop_assign = true;
                lv.requires_local_literal = true;
                if lv.has_non_local {
                    self.mark_local_not_removable(idx);
                }
                let prop = lhs.get_string_ref(ast);
                let pin_needed = self.ctx.tracks_removable_properties
                    && !self.ctx.extern_properties.contains(prop)
                    && !self.ctx.coding_convention.is_exported(prop, false);
                if self.locals[idx].is_removable {
                    if !eager {
                        self.locals[idx].continuations.push((rhs, scope_idx));
                    }
                    if pin_needed {
                        self.locals[idx].deferred_props.push(prop.clone());
                    }
                } else {
                    if !eager {
                        self.worklist.push_back((rhs, scope_idx));
                    }
                    if pin_needed {
                        self.pin_prop(prop);
                    }
                }
                Some(())
            } else if obj.is_this(ast) {
                let prop = lhs.get_string_ref(ast);
                let is_extern = self.ctx.extern_properties.contains(prop);
                let is_exported = self.ctx.coding_convention.is_exported(prop, false);
                let is_indep = self.ctx.remove_unused_this_properties;
                let eager = self.may_have_side_effects(rhs)?
                    || NodeUtil::is_expression_result_used(ast, assign);
                if eager {
                    self.sim_node(rhs, scope_idx)?;
                } else {
                    self.worklist.push_back((rhs, scope_idx));
                }
                if self.ctx.tracks_removable_properties && !is_extern && !is_exported {
                    if is_indep {
                        self.required_pinned_props.insert(prop.clone());
                    } else {
                        self.pin_prop(prop);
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
                let idx = self.resolve_local(scope_idx, obj.get_string_ref(ast))?;
                let key_eager = self.may_have_side_effects(key)?;
                if key_eager {
                    self.sim_node(key, scope_idx)?;
                }
                let rhs_eager = self.may_have_side_effects(rhs)?
                    || NodeUtil::is_expression_result_used(ast, assign);
                if rhs_eager {
                    self.sim_node(rhs, scope_idx)?;
                }
                let lv = &mut self.locals[idx];
                lv.has_removables = true;
                lv.requires_local_literal = true;
                if lv.has_non_local {
                    self.mark_local_not_removable(idx);
                }
                if self.locals[idx].is_removable {
                    if !key_eager {
                        self.locals[idx].continuations.push((key, scope_idx));
                    }
                    if !rhs_eager {
                        self.locals[idx].continuations.push((rhs, scope_idx));
                    }
                } else {
                    if !key_eager {
                        self.worklist.push_back((key, scope_idx));
                    }
                    if !rhs_eager {
                        self.worklist.push_back((rhs, scope_idx));
                    }
                }
                Some(())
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
                let is_extern = self.ctx.extern_properties.contains(prop);
                let is_exported = self.ctx.coding_convention.is_exported(prop, false);
                let eager = self.may_have_side_effects(rhs)?;
                if eager {
                    self.sim_node(rhs, scope_idx)?;
                } else {
                    self.worklist.push_back((rhs, scope_idx));
                }
                if self.ctx.tracks_removable_properties && !is_extern && !is_exported {
                    if self.ctx.remove_unused_this_properties {
                        self.required_pinned_props.insert(prop.clone());
                    } else {
                        self.pin_prop(prop);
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
                let is_extern = self.ctx.extern_properties.contains(prop);
                let is_exported = self.ctx.coding_convention.is_exported(prop, false);
                if self.ctx.tracks_removable_properties && !is_extern && !is_exported {
                    if self.ctx.remove_unused_this_properties {
                        self.required_pinned_props.insert(prop.clone());
                    } else {
                        self.pin_prop(prop);
                    }
                }
                return Some(());
            }
            if is_dot_prototype(ast, obj) {
                return None;
            }
            return self.sim_node(arg, scope_idx);
        }
        if arg.is_name(ast) {
            let idx = self.resolve_local(scope_idx, arg.get_string_ref(ast))?;
            self.locals[idx].has_removables = true;
            return Some(());
        }
        self.sim_node(arg, scope_idx)
    }
}

fn subtree_has_uncolored_jstype(ast: &Ast, root: NodeId) -> bool {
    if root.get_color_ref(ast).is_none() && root.get_jstype(ast).is_some() {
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

fn summarize_leaf(
    ctx: &SharedCtx<'_>,
    scope_cache: &SyntacticScopeCache,
    local_leaves: &[PrecomputedLeaf],
    local_map: &LookupMap<NodeId, usize>,
    function: NodeId,
    stamp: DeepFunctionStamp,
    saw_nested_polyfill: &AtomicBool,
) -> Option<PrecomputedLeaf> {
    let ast = ctx.ast;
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
    if is_named
        && (!is_fn_decl
            || name_value_used
            || fn_name_ref == "arguments"
            || fn_name_ref == "eval"
            || (ctx.remove_unused_polyfills
                && (ctx.polyfill_key_mask & (1u64 << (fn_name_ref.hash_code() as u32 & 63)) != 0)
                && ctx.polyfill_keys.contains(fn_name_ref)))
    {
        return None;
    }

    let mut sim = LeafSim {
        ctx,
        scope_cache,
        local_leaves,
        local_map,
        locals: Vec::new(),
        scopes: vec![
            LocalScope {
                parent: None,
                vars: Vec::new(),
            },
            LocalScope {
                parent: Some(0),
                vars: Vec::new(),
            },
        ],
        block_scopes: LookupMap::default(),
        outer_vars: Vec::new(),
        pinned_props: IndexSet::default(),
        required_pinned_props: IndexSet::default(),
        worklist: VecDeque::new(),
        reads_flags: false,
    };

    // Declare simple parameters in scope 0 (`fparam_scope`).
    let mut param = paramlist.get_first_child(ast);
    while let Some(p) = param {
        if !p.is_name(ast) || p.has_children(ast) {
            return None;
        }
        let name = p.get_string_ref(ast);
        if name == "arguments" || name == "eval" || sim.may_match_polyfill(name) {
            return None;
        }
        if sim.scopes[0].vars.iter().any(|(k, _)| k == name) {
            return None;
        }
        let is_exported = ctx.coding_convention.is_exported(name, true);
        let is_benign =
            !ctx.remove_globals || (p.is_unused_parameter(ast) && p.get_next(ast).is_some());
        let idx = sim.locals.len();
        sim.locals.push(LocalVar {
            is_removable: ctx.remove_local_vars && !is_exported,
            has_non_local: true,
            has_function_literal: false,
            requires_local_literal: false,
            has_removables: false,
            is_benign_unused_param: is_benign,
            continuations: Vec::new(),
            deferred_props: Vec::new(),
            had_named_prop_assign: false,
        });
        sim.scopes[0].vars.push((name.clone(), idx));
        param = p.get_next(ast);
    }

    // Syntax screen + scope discovery over `body`.
    let mut scan: Vec<(NodeId, usize)> = Vec::new();
    let mut child = body.get_first_child(ast);
    while let Some(c) = child {
        scan.push((c, 1));
        child = c.get_next(ast);
    }
    while let Some((n, cur_scope)) = scan.pop() {
        let tok = n.get_token(ast);
        match tok {
            Token::FUNCTION => {
                // Absorb nested function expressions whose own summary is already available
                // (without scanning inside their already-validated subtrees).
                if NodeUtil::is_function_declaration(ast, n)
                    || sim.lookup_nested_summary(n).is_none()
                {
                    return None;
                }
                continue;
            }
            Token::INSTANCEOF if n.get_second_child(ast).is_none_or(|rhs| rhs.is_name(ast)) => {
                return None;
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
                if n.is_private_identifier(ast) {
                    return None;
                }
                let name = n.get_string_ref(ast);
                if (name == "arguments" && function.is_arrow_function(ast))
                    || name == "eval"
                    || sim.may_match_polyfill(name)
                {
                    return None;
                }
            }
            Token::GETPROP | Token::OPTCHAIN_GETPROP
                if sim.may_match_polyfill(n.get_string_ref(ast)) =>
            {
                return None;
            }
            Token::CALL | Token::OPTCHAIN_CALL => {
                let callee = n.get_first_child(ast).unwrap();
                if ctx.remove_unused_polyfills && is_jscomp_polyfill(ast, callee) {
                    saw_nested_polyfill.store(true, Ordering::Relaxed);
                    return None;
                }
                if NodeUtil::is_object_define_properties_definition(ast, n)
                    || NodeUtil::is_goog_weak_usage_call(ast, n)
                    || ctx
                        .coding_convention
                        .get_classes_defined_by_call(ast, n)
                        .is_some()
                {
                    return None;
                }
            }
            Token::OBJECTLIT => {
                let parent = n.get_parent(ast).unwrap();
                if is_assignment_to_prototype(ast, parent)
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
                    if name == "arguments" || name == "eval" || sim.may_match_polyfill(name) {
                        return None;
                    }
                    if sim.scopes[0].vars.iter().any(|(k, _)| k == name) {
                        return None;
                    }
                    if !sim.scopes[1].vars.iter().any(|(k, _)| k == name) {
                        let is_exported = ctx.coding_convention.is_exported(name, true);
                        let idx = sim.locals.len();
                        sim.locals.push(LocalVar {
                            is_removable: ctx.remove_local_vars && !is_exported,
                            has_non_local: false,
                            has_function_literal: false,
                            requires_local_literal: false,
                            has_removables: false,
                            is_benign_unused_param: false,
                            continuations: Vec::new(),
                            deferred_props: Vec::new(),
                            had_named_prop_assign: false,
                        });
                        sim.scopes[1].vars.push((name.clone(), idx));
                    }
                    if let Some(init) = d.get_first_child(ast) {
                        scan.push((init, cur_scope));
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
                    if name == "arguments" || name == "eval" || sim.may_match_polyfill(name) {
                        return None;
                    }
                    if !sim.scopes[cur_scope].vars.iter().any(|(k, _)| k == name) {
                        let is_exported = ctx.coding_convention.is_exported(name, true);
                        let idx = sim.locals.len();
                        sim.locals.push(LocalVar {
                            is_removable: ctx.remove_local_vars && !is_exported,
                            has_non_local: false,
                            has_function_literal: false,
                            requires_local_literal: false,
                            has_removables: false,
                            is_benign_unused_param: false,
                            continuations: Vec::new(),
                            deferred_props: Vec::new(),
                            had_named_prop_assign: false,
                        });
                        sim.scopes[cur_scope].vars.push((name.clone(), idx));
                    }
                    if let Some(init) = d.get_first_child(ast) {
                        scan.push((init, cur_scope));
                    }
                    decl = d.get_next(ast);
                }
                continue;
            }
            Token::CATCH => {
                let exc = n.get_first_child(ast).unwrap();
                let block = exc.get_next(ast).unwrap();
                let catch_scope = sim.scopes.len();
                sim.scopes.push(LocalScope {
                    parent: Some(cur_scope),
                    vars: Vec::new(),
                });
                sim.block_scopes.insert(n, catch_scope);
                if exc.is_name(ast) {
                    let name = exc.get_string_ref(ast);
                    if name == "arguments" || name == "eval" || sim.may_match_polyfill(name) {
                        return None;
                    }
                    let is_exported = ctx.coding_convention.is_exported(name, true);
                    let idx = sim.locals.len();
                    sim.locals.push(LocalVar {
                        is_removable: ctx.remove_local_vars && !is_exported,
                        has_non_local: false,
                        has_function_literal: false,
                        requires_local_literal: false,
                        has_removables: false,
                        is_benign_unused_param: false,
                        continuations: Vec::new(),
                        deferred_props: Vec::new(),
                        had_named_prop_assign: false,
                    });
                    sim.scopes[catch_scope].vars.push((name.clone(), idx));
                } else if !exc.is_empty(ast) {
                    return None;
                }
                scan.push((block, catch_scope));
                continue;
            }
            Token::FOR | Token::FOR_IN | Token::FOR_OF | Token::FOR_AWAIT_OF => {
                let next_scope = if NodeUtil::creates_block_scope(ast, n) {
                    let id = sim.scopes.len();
                    sim.scopes.push(LocalScope {
                        parent: Some(cur_scope),
                        vars: Vec::new(),
                    });
                    sim.block_scopes.insert(n, id);
                    id
                } else {
                    cur_scope
                };
                let mut c = n.get_first_child(ast);
                while let Some(ch) = c {
                    scan.push((ch, next_scope));
                    c = ch.get_next(ast);
                }
                continue;
            }
            Token::BLOCK | Token::SWITCH_BODY => {
                let next_scope = if NodeUtil::creates_block_scope(ast, n) {
                    let id = sim.scopes.len();
                    sim.scopes.push(LocalScope {
                        parent: Some(cur_scope),
                        vars: Vec::new(),
                    });
                    sim.block_scopes.insert(n, id);
                    id
                } else {
                    cur_scope
                };
                let mut c = n.get_first_child(ast);
                while let Some(ch) = c {
                    scan.push((ch, next_scope));
                    c = ch.get_next(ast);
                }
                continue;
            }
            _ => {}
        }
        let mut c = n.get_first_child(ast);
        while let Some(ch) = c {
            scan.push((ch, cur_scope));
            c = ch.get_next(ast);
        }
    }

    if is_fn_decl && !sim.record_outer(name_node, false) {
        return None;
    }

    sim.sim_children(body, 1)?;
    while let Some((node, scope_idx)) = sim.worklist.pop_front() {
        sim.sim_node(node, scope_idx)?;
    }

    if !sim
        .locals
        .iter()
        .all(|lv| !lv.is_removable || (lv.is_benign_unused_param && !lv.has_removables))
    {
        return None;
    }

    Some(PrecomputedLeaf {
        function,
        stamp,
        reads_flags: sim.reads_flags,
        parent: function.get_parent(ast),
        name_value_used,
        outer_vars: sim
            .outer_vars
            .into_iter()
            .map(|(_, node, not_rem)| (node, not_rem))
            .collect(),
        pinned_props: sim.pinned_props.into_iter().collect(),
        required_pinned_props: sim.required_pinned_props.into_iter().collect(),
    })
}
