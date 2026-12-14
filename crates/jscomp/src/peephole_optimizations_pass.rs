/*
 * Copyright 2010 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/PeepholeOptimizationsPass.java.

//! Port of `PeepholeOptimizationsPass.java`.
//!
//! A compiler pass to run various peephole optimizations (e.g. constant folding, some useless
//! code removal, some minimizations).

use crate::{
    abstract_compiler::AbstractCompiler,
    abstract_peephole_optimization::{AbstractPeepholeOptimization, FastTokenFilter},
    accessor_summary::AccessorSummary,
    compiler_pass::CompilerPass,
    node_traversal::NodeTraversal,
    node_util::NodeUtil,
    parallel_parse::{
        parallel_thread_count, parallel_thread_count_for_chars, root_source_chars,
        run_scoped_indexed,
    },
    platform::Platform,
    syntactic_scope_cache::{DeepFunctionStamp, SyntacticScopeCache},
};
use closure_parsing::parser::feature_set::{Feature, FeatureSet};
use closure_rhino::{
    fast_hash::LookupMap,
    js_string::JsString,
    jscomp_base::Tri,
    node::{Ast, NodeId, SideEffectFlags},
    token::Token,
};
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, LazyLock},
};

pub struct PeepholeOptimizationsPass {
    pass_name: String,
    // NOTE: Use a native array rather than a List to avoid creating iterators for every node in
    // the AST.
    peephole_optimizations: Vec<Box<dyn AbstractPeepholeOptimization>>,
    retraverse_on_change: bool,
    candidates: Option<Box<CandidateRules>>,
    fixpoint_rules: Option<Box<FixpointRules>>,
    prescreen_rules: Option<PrescreenRules>,
}

impl PeepholeOptimizationsPass {
    /// Creates a peephole optimization pass that runs the given optimizations.
    // port: PeepholeOptimizationsPass#PeepholeOptimizationsPass(AbstractCompiler, String, List)
    // port: PeepholeOptimizationsPass#PeepholeOptimizationsPass(AbstractCompiler, String, AbstractPeepholeOptimization...)
    // (Rust has no overloads: the varargs constructor only wraps its array in a list, so both
    // constructors are this function, which takes the list.)
    pub fn new(
        pass_name: impl Into<String>,
        optimizations: Vec<Box<dyn AbstractPeepholeOptimization>>,
    ) -> Self {
        let pass_name = pass_name.into();
        let candidates = CandidateRules::new(&optimizations);
        let fixpoint_rules = FixpointRules::new(&pass_name, &optimizations);
        let prescreen_rules = PrescreenRules::new(&pass_name, &optimizations);
        Self {
            candidates,
            fixpoint_rules,
            prescreen_rules,
            pass_name,
            peephole_optimizations: optimizations,
            retraverse_on_change: true,
        }
    }

    // port: PeepholeOptimizationsPass#setRetraverseOnChange
    pub fn set_retraverse_on_change(&mut self, retraverse: bool) {
        self.retraverse_on_change = retraverse;
    }

    /// Make sure that all the optimizations have the current compiler so they can report errors.
    // port: PeepholeOptimizationsPass#beginTraversal
    fn begin_traversal(&mut self, compiler: &mut AbstractCompiler) {
        for optimization in self.peephole_optimizations.iter_mut() {
            optimization.begin_traversal(compiler);
        }
    }

    /// End the traversal.
    // port: PeepholeOptimizationsPass#endTraversal
    fn end_traversal(&mut self) {
        for optimization in self.peephole_optimizations.iter_mut() {
            optimization.end_traversal();
        }
    }
}

impl CompilerPass for PeepholeOptimizationsPass {
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }

    // port: PeepholeOptimizationsPass#process
    fn process(&mut self, compiler: &mut AbstractCompiler, _externs: NodeId, root: NodeId) {
        if self.peephole_optimizations.is_empty() {
            return;
        }
        self.begin_traversal(compiler);

        // Repeat to an internal fixed point.
        let mut changed_scope_nodes = compiler
            .get_change_tracker()
            .get_changed_scope_nodes_for_pass(&self.pass_name);
        // Rust-only (performance divergence): narrow passes (e.g. `postNormalizePeephole`) keep
        // their own per-pass `PeepholeFixpoint` table so they do not overwrite the rich
        // `MARK_LATE_CLEAN` marks recorded by `peepholeOptimizations` before
        // `latePeepholeOptimizations` runs.
        let mut local_records = self
            .fixpoint_rules
            .as_deref()
            .is_some_and(|rules| rules.preserve_compiler_records)
            .then(PeepholeFixpoint::default);
        let mut round_idx = 0usize;
        while changed_scope_nodes
            .as_ref()
            .is_none_or(|nodes| !nodes.is_empty())
        {
            // Rust-only (performance divergence): walk the AST directly in post-order instead of
            // building a `NodeTraversal` / `MemoizedScopeCreator` for every changed scope root,
            // filter high-frequency tokens inline before virtual dispatch, and pre-screen
            // provably-clean statements in parallel across `&Ast` workers into `PeepholeFixpoint`
            // on Round 1 and large Round 2 batches (`>= 256` changed scopes, gated on source size).
            let mut fixpoint = match self.fixpoint_rules.as_deref() {
                Some(rules) => FixpointRun::start(compiler, rules, local_records.as_mut()),
                None => FixpointRun::default(),
            };
            let run_prescreen = round_idx == 0
                || (round_idx == 1
                    && changed_scope_nodes
                        .as_deref()
                        .is_some_and(|nodes| nodes.len() >= PRESCREEN_MIN_CHANGED_SCOPES))
                || *PRESCREEN_MODE == PrescreenMode::Verify;
            if fixpoint.active
                && run_prescreen
                && let Some(prescreen) = self.prescreen_rules
            {
                fixpoint.prescreen_parallel(
                    compiler,
                    prescreen,
                    root,
                    changed_scope_nodes.as_deref(),
                    round_idx > 0,
                );
            }
            round_idx += 1;
            let mut walker = PeepWalker {
                candidates: self.candidates.as_deref(),
                peephole_optimizations: &mut self.peephole_optimizations,
                normalized: compiler.get_life_cycle_stage().is_normalized(),
                has_pending_features: false,
                last_script: None,
                last_node: None,
                fixpoint,
            };
            let result = catch_unwind(AssertUnwindSafe(|| match &changed_scope_nodes {
                None => {
                    if walker.fixpoint.active {
                        walker.traverse_full::<true>(compiler, root, None, false, false);
                    } else {
                        walker.traverse_full::<false>(compiler, root, None, false, false);
                    }
                    walker.flush_features(compiler, None);
                }
                Some(nodes) => {
                    for &scope_node in nodes {
                        let script = find_enclosing_script(compiler, scope_node);
                        if walker.fixpoint.active {
                            walker.traverse_scope_root::<true>(
                                compiler, scope_node, scope_node, script, false, false,
                            );
                        } else {
                            walker.traverse_scope_root::<false>(
                                compiler, scope_node, scope_node, script, false, false,
                            );
                        }
                        walker.flush_features(compiler, script);
                    }
                }
            }));
            let (last_script, last_node) = (walker.last_script, walker.last_node);
            walker.fixpoint.finish(
                compiler,
                &self.pass_name,
                changed_scope_nodes.is_none(),
                local_records.as_mut(),
            );
            if let Err(unexpected_exception) = result {
                NodeTraversal::throw_unexpected_exception_at(
                    compiler,
                    last_script,
                    last_node,
                    unexpected_exception,
                );
            }

            // Cancel the fixed point if requested.
            if !self.retraverse_on_change {
                break;
            }
            changed_scope_nodes = compiler
                .get_change_tracker()
                .get_changed_scope_nodes_for_pass(&self.pass_name);
        }

        self.end_traversal();
    }
}

/// One bit per optimization in pass order. Unrestricted rules run for every token. A long
/// user-provided sequence retains the ordinary loop.
struct CandidateRules {
    tokens: [u16; Token::PLACEHOLDER3 as usize + 1],
    /// The optimizations that may add features (`may_add_features`).
    adds_features: u16,
    unrestricted: u16,
    name_always: u16,
    name_undefined: u16,
    getprop_always: u16,
    getprop_window: u16,
    getprop_literal: u16,
    call_always: u16,
    call_define_properties: u16,
    call_known_methods: u16,
    call_sub_alt: u16,
    block_always: u16,
    block_statement_fusion: u16,
    assign_always: u16,
    assign_fold_late: u16,
    assign_remove_dead: u16,
    expr_result_always: u16,
    expr_result_comma: u16,
    var_always: u16,
    var_destructuring: u16,
    return_always: u16,
    return_min_cond: u16,
    throw_always: u16,
    throw_min_cond: u16,
}

impl CandidateRules {
    fn new(optimizations: &[Box<dyn AbstractPeepholeOptimization>]) -> Option<Box<Self>> {
        if optimizations.is_empty() || optimizations.len() > u16::BITS as usize {
            return None;
        }
        let mut rules = Box::new(Self {
            tokens: [0; Token::PLACEHOLDER3 as usize + 1],
            adds_features: 0,
            unrestricted: 0,
            name_always: 0,
            name_undefined: 0,
            getprop_always: 0,
            getprop_window: 0,
            getprop_literal: 0,
            call_always: 0,
            call_define_properties: 0,
            call_known_methods: 0,
            call_sub_alt: 0,
            block_always: 0,
            block_statement_fusion: 0,
            assign_always: 0,
            assign_fold_late: 0,
            assign_remove_dead: 0,
            expr_result_always: 0,
            expr_result_comma: 0,
            var_always: 0,
            var_destructuring: 0,
            return_always: 0,
            return_min_cond: 0,
            throw_always: 0,
            throw_min_cond: 0,
        });
        for (index, optimization) in optimizations.iter().enumerate() {
            let bit = 1 << index;
            if optimization.may_add_features() {
                rules.adds_features |= bit;
            }
            let class_name = optimization.get_class_name();
            match optimization.candidate_tokens() {
                Some(tokens) => {
                    for &token in tokens {
                        *rules.tokens.get_mut(token as usize)? |= bit;
                        match token {
                            Token::NAME => match optimization.fast_token_filter(Token::NAME) {
                                FastTokenFilter::NameIsUndefined => rules.name_undefined |= bit,
                                _ => rules.name_always |= bit,
                            },
                            Token::GETPROP => {
                                match optimization.fast_token_filter(Token::GETPROP) {
                                    FastTokenFilter::GetPropOnWindow => rules.getprop_window |= bit,
                                    FastTokenFilter::GetPropOnLiteral => {
                                        rules.getprop_literal |= bit
                                    }
                                    _ => rules.getprop_always |= bit,
                                }
                            }
                            Token::CALL => match class_name {
                                CLASS_FOLD_CONSTANTS => rules.call_define_properties |= bit,
                                CLASS_REPLACE_KNOWN_METHODS => rules.call_known_methods |= bit,
                                CLASS_SUBSTITUTE_ALTERNATE_SYNTAX => rules.call_sub_alt |= bit,
                                _ => rules.call_always |= bit,
                            },
                            Token::BLOCK => match class_name {
                                CLASS_STATEMENT_FUSION => rules.block_statement_fusion |= bit,
                                _ => rules.block_always |= bit,
                            },
                            Token::ASSIGN => match class_name {
                                CLASS_FOLD_CONSTANTS => rules.assign_fold_late |= bit,
                                CLASS_REMOVE_DEAD_CODE => rules.assign_remove_dead |= bit,
                                _ => rules.assign_always |= bit,
                            },
                            Token::EXPR_RESULT => match class_name {
                                CLASS_SUBSTITUTE_ALTERNATE_SYNTAX => rules.expr_result_comma |= bit,
                                _ => rules.expr_result_always |= bit,
                            },
                            Token::VAR => match class_name {
                                CLASS_REMOVE_DEAD_CODE => rules.var_destructuring |= bit,
                                _ => rules.var_always |= bit,
                            },
                            Token::RETURN => match class_name {
                                CLASS_MINIMIZE_CONDITIONS => rules.return_min_cond |= bit,
                                _ => rules.return_always |= bit,
                            },
                            Token::THROW => match class_name {
                                CLASS_MINIMIZE_CONDITIONS => rules.throw_min_cond |= bit,
                                _ => rules.throw_always |= bit,
                            },
                            _ => {}
                        }
                    }
                }
                None => {
                    rules.unrestricted |= bit;
                    rules.name_always |= bit;
                    rules.getprop_always |= bit;
                    rules.call_always |= bit;
                    rules.block_always |= bit;
                    rules.assign_always |= bit;
                    rules.expr_result_always |= bit;
                    rules.var_always |= bit;
                    rules.return_always |= bit;
                    rules.throw_always |= bit;
                }
            }
        }
        if rules.unrestricted.count_ones() as usize == optimizations.len() {
            return None;
        }
        for mask in &mut rules.tokens {
            *mask |= rules.unrestricted;
        }
        Some(rules)
    }

    #[inline]
    fn mask_for_node(&self, ast: &Ast, n: NodeId, token: Token, normalized: bool) -> u16 {
        match token {
            Token::NAME => {
                let mut mask = self.name_always;
                if normalized
                    && self.name_undefined != 0
                    && n.string_payload(ast).is_some_and(|s| s == "undefined")
                {
                    mask |= self.name_undefined;
                }
                mask
            }
            Token::GETPROP => {
                let mut mask = self.getprop_always;
                let check_window = normalized && self.getprop_window != 0;
                if (check_window || self.getprop_literal != 0)
                    && let Some(left) = n.get_first_child(ast)
                {
                    match left.get_token(ast) {
                        Token::NAME
                            if check_window
                                && left.string_payload(ast).is_some_and(|s| s == "window") =>
                        {
                            mask |= self.getprop_window;
                        }
                        Token::OBJECTLIT | Token::ARRAYLIT | Token::STRINGLIT => {
                            mask |= self.getprop_literal;
                        }
                        _ => {}
                    }
                }
                mask
            }
            Token::CALL => {
                let mut mask = self.call_always;
                if (self.call_define_properties | self.call_known_methods | self.call_sub_alt) != 0
                    && let Some(target) = n.get_first_child(ast)
                {
                    match target.get_token(ast) {
                        Token::GETPROP => {
                            if let Some(prop) = target.string_payload(ast) {
                                if self.call_define_properties != 0 && prop == "defineProperties" {
                                    mask |= self.call_define_properties;
                                }
                                if self.call_known_methods != 0
                                    && is_known_methods_getprop_target(ast, target, prop)
                                {
                                    mask |= self.call_known_methods;
                                }
                            } else {
                                mask |= self.call_define_properties | self.call_known_methods;
                            }
                        }
                        Token::NAME => {
                            if let Some(name) = target.string_payload(ast) {
                                if self.call_sub_alt != 0 && is_sub_alt_call_name(name) {
                                    mask |= self.call_sub_alt;
                                }
                                if self.call_known_methods != 0 && is_known_methods_call_name(name)
                                {
                                    mask |= self.call_known_methods;
                                }
                            } else {
                                mask |= self.call_sub_alt | self.call_known_methods;
                            }
                        }
                        Token::CALL => {
                            mask |= self.call_sub_alt;
                        }
                        _ => {}
                    }
                }
                mask
            }
            Token::BLOCK => {
                let mut mask = self.block_always;
                if self.block_statement_fusion != 0 && is_statement_fusion_block_candidate(ast, n) {
                    mask |= self.block_statement_fusion;
                }
                mask
            }
            Token::ASSIGN => {
                let mut mask = self.assign_always;
                if (self.assign_fold_late | self.assign_remove_dead) != 0
                    && let Some(left) = n.get_first_child(ast)
                    && let Some(right) = left.get_next(ast)
                {
                    if self.assign_fold_late != 0 && is_foldable_assign_candidate(ast, left, right)
                    {
                        mask |= self.assign_fold_late;
                    }
                    if self.assign_remove_dead != 0 && is_dead_assign_candidate(ast, left, right) {
                        mask |= self.assign_remove_dead;
                    }
                }
                mask
            }
            Token::EXPR_RESULT => {
                let mut mask = self.expr_result_always;
                if self.expr_result_comma != 0
                    && n.get_first_child(ast).is_some_and(|c| c.is_comma(ast))
                {
                    mask |= self.expr_result_comma;
                }
                mask
            }
            Token::VAR => {
                let mut mask = self.var_always;
                if self.var_destructuring != 0
                    && n.get_first_child(ast)
                        .is_some_and(|c| c.is_destructuring_lhs(ast))
                {
                    mask |= self.var_destructuring;
                }
                mask
            }
            Token::RETURN => {
                let mut mask = self.return_always;
                if self.return_min_cond != 0 && (normalized || !n.has_children(ast)) {
                    mask |= self.return_min_cond;
                }
                mask
            }
            Token::THROW => {
                let mut mask = self.throw_always;
                if self.throw_min_cond != 0 && normalized {
                    mask |= self.throw_min_cond;
                }
                mask
            }
            _ => self
                .tokens
                .get(token as usize)
                .copied()
                .unwrap_or(self.unrestricted),
        }
    }
}

/// Rust-only (performance divergence): `CLOSURE_RS_PEEPHOLE_FIXPOINT=off` keeps no
/// `PeepholeFixpoint` records (every statement is traversed, as in Java); `=verify` takes the same
/// decisions as the default but also traverses each statement it skips and panics if that changes
/// anything. `CLOSURE_RS_PEEPHOLE_FIXPOINT_STATS=1` prints per traversal how many statements were
/// skipped.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FixpointMode {
    Off,
    On,
    Verify,
}

static FIXPOINT_MODE: LazyLock<FixpointMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_PEEPHOLE_FIXPOINT").as_deref() {
            Ok("off") => FixpointMode::Off,
            Ok("verify") => FixpointMode::Verify,
            _ => FixpointMode::On,
        },
    );

static FIXPOINT_STATS: LazyLock<bool> = LazyLock::new(|| {
    std::env::var("CLOSURE_RS_PEEPHOLE_FIXPOINT_STATS").is_ok_and(|value| value != "0")
});

/// Rust-only (performance divergence): `CLOSURE_RS_PEEPHOLE_FN_BODY_SKIP=off` disables recording
/// and skipping whole `FUNCTION` body `BLOCK`s in `PeepholeFixpoint` and parallel prescreening;
/// `=verify` takes the same decisions as the default and verifies every skipped function body
/// changes nothing when traversed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FnBodySkipMode {
    Off,
    On,
    Verify,
}

static FN_BODY_SKIP_MODE: LazyLock<FnBodySkipMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_PEEPHOLE_FN_BODY_SKIP").as_deref() {
            Ok("off") => FnBodySkipMode::Off,
            Ok("verify") => FnBodySkipMode::Verify,
            _ => FnBodySkipMode::On,
        },
    );

/// Rust-only (performance divergence): Java traverses every changed function again in each round
/// of the pass's fixed point loop and in each run of the pass, although most of its statements are
/// as they were when the last traversal changed nothing in them. A traversal records each
/// statement (a child of a BLOCK, SCRIPT or MODULE_BODY) whose visit, of the statement and of every
/// node below it, changed nothing; a later traversal of the same optimizations skips the
/// statement while it is unchanged, since each visit would read the same tree and change nothing
/// again (`AbstractPeepholeOptimization::fixpoint_context_tokens` states what the optimizations may
/// read; a skipped visit has no effect on anything else: no change report, no error, no feature,
/// no name).
///
/// A statement is unchanged while neither it nor a node below it in its change scope changed
/// since the record: the stamps of `SyntacticScopeCache` cover edits of the tree and, with
/// `Ast::track_data_changes`, every in-place change of node data a visit can read. A record is not
/// made for a statement that holds a nested function (whose body is another change scope, and
/// which `NodeUtil::is_equivalent_to`, the cost estimates, `references_own_receiver` and the
/// forward references of CollectPropertyAssignments read) or a node below it with a token an
/// optimization reads context at; a statement that has such a token itself is recorded with
/// `MARK_REVISIT`: when it is skipped, its own visit is done again (in the order of Java's
/// traversal it comes after the visits below it, which change nothing). Everything else a visit
/// reads is keyed per traversal (`FixpointContext`): the optimizations, the life cycle stage, the
/// accessor summary, `has_reg_exp_global_references`, the options the optimizations read, and the
/// stamp resets; the features of the script an optimization reads are part of each clock.
/// A statement is skipped only when no features wait to be added to the script: Java adds them
/// at the next scope exit, which may lie inside the statement.
#[derive(Default)]
pub(crate) struct PeepholeFixpoint {
    /// Per arena index of a statement: 0, or 1 + the index in `clocks` of the clock at the end of
    /// its last visit that changed nothing, plus `MARK_TRANSFERABLE` when that visit took no
    /// path of `peephole_normalized_reads`, plus `MARK_REVISIT` when the statement itself has a
    /// token of `fixpoint_context_tokens` (no node below it has).
    marks: StatementTable<u32>,
    /// Rust-only (performance divergence): `DeepFunctionStamp` captured when a clean `FUNCTION`
    /// body `BLOCK` was marked, allowing parallel prescreen workers to verify in O(1) that an
    /// already-marked function body is still unchanged without re-scanning its statements.
    fn_body_stamps: LookupMap<NodeId, DeepFunctionStamp>,
    clocks: Vec<FixpointClock>,
    contexts: Vec<FixpointContext>,
}

impl PeepholeFixpoint {
    /// The index of `context` in `contexts`, added if new.
    fn context_index(&mut self, context: FixpointContext) -> u32 {
        if let Some(index) = self.contexts.iter().rposition(|known| *known == context) {
            return index as u32;
        }
        if self.contexts.len() >= MAX_FIXPOINT_CONTEXTS || self.clocks.len() >= MAX_FIXPOINT_CLOCKS
        {
            *self = Self::default();
        }
        self.contexts.push(context);
        (self.contexts.len() - 1) as u32
    }
}

/// Rust-only (performance divergence): a value per statement, by arena index, in pages of
/// `STATEMENT_PAGE` indexes allocated when a value is first set in them: only the pages of the
/// user code's statements, not those of the bundled externs the peephole passes never visit, and
/// no copy of the whole table when it grows. An unset index reads as the default.
#[derive(Default)]
pub(crate) struct StatementTable<T> {
    pages: Vec<Option<Box<[T; STATEMENT_PAGE]>>>,
}

const STATEMENT_PAGE_BITS: u32 = 10;
const STATEMENT_PAGE: usize = 1 << STATEMENT_PAGE_BITS;

impl<T: Copy + Default + PartialEq> StatementTable<T> {
    #[inline]
    pub(crate) fn get(&self, n: NodeId) -> T {
        let index = n.arena_index();
        match self.pages.get(index >> STATEMENT_PAGE_BITS) {
            Some(Some(page)) => page[index & (STATEMENT_PAGE - 1)],
            _ => T::default(),
        }
    }

    #[inline]
    pub(crate) fn set(&mut self, n: NodeId, value: T) {
        let index = n.arena_index();
        let page = index >> STATEMENT_PAGE_BITS;
        if let Some(Some(values)) = self.pages.get_mut(page) {
            values[index & (STATEMENT_PAGE - 1)] = value;
        } else if value != T::default() {
            self.set_in_new_page(page, index & (STATEMENT_PAGE - 1), value);
        }
    }

    #[cold]
    fn set_in_new_page(&mut self, page: usize, offset: usize, value: T) {
        if self.pages.len() <= page {
            self.pages.resize_with(page + 1, || None);
        }
        let mut values = Box::new([T::default(); STATEMENT_PAGE]);
        values[offset] = value;
        self.pages[page] = Some(values);
    }

    pub(crate) fn clear(&mut self) {
        self.pages.clear();
    }
}

/// The most contexts and clocks `PeepholeFixpoint` keeps before it starts over.
const MAX_FIXPOINT_CONTEXTS: usize = 1 << 10;
const MAX_FIXPOINT_CLOCKS: usize = 1 << 20;

/// The bit of a mark that says its record also holds for a later context of the same pass on the
/// denormalized AST (`FixpointContext::donates_to`).
const MARK_TRANSFERABLE: u32 = 1 << 31;

/// The bit of a mark that says the statement itself must be visited again when it is skipped:
/// its own visit may read beyond it, the visits below it do not.
const MARK_REVISIT: u32 = 1 << 30;

/// The bit of a mark that says neither the statement nor any descendant contains a `late`-only
/// peephole trigger (`node_has_late_only_trigger`), so a clean record from
/// `peepholeOptimizations` (`late = false`) donates directly into `latePeepholeOptimizations`
/// (`late = true`).
const MARK_LATE_CLEAN: u32 = 1 << 29;

/// The bits of a mark that hold the clock.
const MARK_CLOCK: u32 = MARK_LATE_CLEAN - 1;

/// A point of the `SyntacticScopeCache` change clock in a traversal.
#[derive(Clone, Copy, PartialEq, Eq)]
struct FixpointClock {
    context: u32,
    /// `FixpointRun::features` of the statement's script.
    features: u32,
    round: u32,
    flag_round: u32,
}

/// What, besides the tree, the visits of a traversal may read.
#[derive(Clone)]
struct FixpointContext {
    /// Each optimization's class name and a signature of its `candidate_tokens` (distinguishing
    /// e.g. `late=false` vs `late=true` configurations of the same class).
    optimizations: Vec<(&'static str, u32)>,
    /// The script features read by the optimizations in this context.
    script_features: Vec<Feature>,
    /// Whether this pass runs `late` peephole rules (distinguishing `PeepholeMinimizeConditions`
    /// and `PeepholeReplaceKnownMethods` `late` vs non-`late`).
    is_late_pass: bool,
    normalized: bool,
    accessor_summary: Option<Arc<AccessorSummary>>,
    reg_exp_global_references: bool,
    use_types_for_local_optimization: bool,
    assume_getters_are_pure: bool,
    assume_properties_are_statically_analyzable: bool,
    treat_global_scope_as_isolated: bool,
    output_es5: bool,
    typed_node_equality: bool,
    resets: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DonorMode {
    None,
    /// Earlier context was normalized and current is not: only `MARK_TRANSFERABLE` marks hold.
    TransferableOnly,
    /// Same normalization stage and earlier rules are a superset of current rules: all marks hold.
    All,
    /// Earlier non-late context -> later late context, same normalization stage: only
    /// `MARK_LATE_CLEAN` marks hold.
    LateCleanOnly,
    /// Earlier normalized non-late context -> later unnormalized late context: requires both
    /// `MARK_TRANSFERABLE` and `MARK_LATE_CLEAN`.
    LateCleanTransferableOnly,
}

impl FixpointContext {
    /// Whether everything except `is_late_pass`, AST normalization, and optimizations matches.
    fn same_reads_except_late(&self, other: &Self) -> bool {
        // `AstAnalyzer::get_property_kind` asks the accessor summary only when getters are
        // not assumed pure; a summary gathered again is a new one, mostly with the same
        // content.
        (self.assume_getters_are_pure
            || match (&self.accessor_summary, &other.accessor_summary) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b) || **a == **b,
                _ => false,
            })
            && self.reg_exp_global_references == other.reg_exp_global_references
            && self.use_types_for_local_optimization == other.use_types_for_local_optimization
            && self.assume_getters_are_pure == other.assume_getters_are_pure
            && self.assume_properties_are_statically_analyzable
                == other.assume_properties_are_statically_analyzable
            && self.treat_global_scope_as_isolated == other.treat_global_scope_as_isolated
            && self.output_es5 == other.output_es5
            && self.typed_node_equality == other.typed_node_equality
            && self.resets == other.resets
    }

    /// Whether everything but the AST normalization and the optimizations is the same.
    fn same_reads(&self, other: &Self) -> bool {
        self.is_late_pass == other.is_late_pass && self.same_reads_except_late(other)
    }

    /// Whether a statement whose visit changed nothing in `self` changes nothing in `later`
    /// either: `later` runs a subset of the optimizations of `self`, all else equal. When
    /// `self.normalized && !later.normalized`, only marks without `peephole_normalized_reads`
    /// (`MARK_TRANSFERABLE`) hold (`is_ast_normalized` only allows changes, except for that one
    /// path in `PeepholeReplaceKnownMethods`). When `!self.is_late_pass && later.is_late_pass`,
    /// marks with `MARK_LATE_CLEAN` (zero `late`-only triggers anywhere in the statement) donate
    /// directly into `latePeepholeOptimizations`.
    fn donates_to(&self, later: &Self) -> DonorMode {
        if !self.same_reads_except_late(later) {
            return DonorMode::None;
        }
        if !later.script_features.is_empty() && self.script_features != later.script_features {
            return DonorMode::None;
        }
        if self.is_late_pass == later.is_late_pass {
            if !later
                .optimizations
                .iter()
                .all(|opt| self.optimizations.contains(opt))
            {
                return DonorMode::None;
            }
            if self.normalized == later.normalized {
                DonorMode::All
            } else if self.normalized && !later.normalized {
                DonorMode::TransferableOnly
            } else {
                DonorMode::None
            }
        } else if !self.is_late_pass && later.is_late_pass {
            let late_subset_ok = later.optimizations.iter().all(|&(name, _)| {
                name == CLASS_STATEMENT_FUSION
                    || (matches!(
                        name,
                        CLASS_REMOVE_DEAD_CODE
                            | CLASS_MINIMIZE_CONDITIONS
                            | CLASS_SUBSTITUTE_ALTERNATE_SYNTAX
                            | CLASS_REPLACE_KNOWN_METHODS
                            | CLASS_FOLD_CONSTANTS
                    ) && self.optimizations.iter().any(|&(src, _)| src == name))
            });
            if !late_subset_ok {
                return DonorMode::None;
            }
            if self.normalized == later.normalized {
                DonorMode::LateCleanOnly
            } else if self.normalized && !later.normalized {
                DonorMode::LateCleanTransferableOnly
            } else {
                DonorMode::None
            }
        } else {
            DonorMode::None
        }
    }
}

impl PartialEq for FixpointContext {
    fn eq(&self, other: &Self) -> bool {
        self.optimizations == other.optimizations
            && self.script_features == other.script_features
            && self.normalized == other.normalized
            && self.same_reads(other)
    }
}

fn candidate_tokens_signature(tokens: Option<&[Token]>) -> u32 {
    let Some(tokens) = tokens else {
        return u32::MAX;
    };
    let mut hash = 0x811c_9dc5u32 ^ (tokens.len() as u32);
    for &t in tokens {
        hash ^= t as u32;
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// What a pass's optimizations say about `PeepholeFixpoint` (`None` when one of them was not
/// audited for it).
struct FixpointRules {
    /// Per token, 1 for those a record must not hold: FUNCTION and every
    /// `fixpoint_context_tokens`.
    sensitive: [u8; 256],
    /// Every `script_features_read`.
    script_features: Vec<Feature>,
    optimizations: Vec<(&'static str, u32)>,
    is_late_pass: bool,
    /// Whether this non-late pass should record `MARK_LATE_CLEAN` bits for donation into
    /// `latePeepholeOptimizations`.
    track_late_clean: bool,
    /// Whether this pass should use a pass-local `PeepholeFixpoint` instead of overwriting
    /// `compiler.peephole_fixpoint` (used for narrow passes such as `postNormalizePeephole` that
    /// run between `peepholeOptimizations` and `latePeepholeOptimizations`).
    preserve_compiler_records: bool,
}

impl FixpointRules {
    fn new(
        pass_name: &str,
        optimizations: &[Box<dyn AbstractPeepholeOptimization>],
    ) -> Option<Box<Self>> {
        if *FIXPOINT_MODE == FixpointMode::Off {
            return None;
        }
        let mut is_late_pass = pass_name.contains("late") || pass_name.contains("Late");
        let mut has_remove_dead = false;
        let mut has_min_cond = false;
        let mut has_sub_alt = false;
        let mut has_known_methods = false;
        let mut has_fold_const = false;
        let mut has_narrow_only = false;
        let mut rules = Box::new(Self {
            sensitive: [0; 256],
            script_features: Vec::new(),
            optimizations: Vec::with_capacity(optimizations.len()),
            is_late_pass,
            track_late_clean: false,
            preserve_compiler_records: false,
        });
        rules.add_sensitive(Token::FUNCTION);
        for optimization in optimizations {
            for &token in optimization.fixpoint_context_tokens()? {
                rules.add_sensitive(token);
            }
            for &feature in optimization.script_features_read() {
                if !rules.script_features.contains(&feature) {
                    rules.script_features.push(feature);
                }
            }
            let name = optimization.get_class_name();
            let tokens = optimization.candidate_tokens();
            match name {
                CLASS_REMOVE_DEAD_CODE => has_remove_dead = true,
                CLASS_MINIMIZE_CONDITIONS => has_min_cond = true,
                CLASS_SUBSTITUTE_ALTERNATE_SYNTAX => {
                    has_sub_alt = true;
                    if tokens.is_some_and(|ts| ts.contains(&Token::TRUE)) {
                        is_late_pass = true;
                    }
                }
                CLASS_REPLACE_KNOWN_METHODS => has_known_methods = true,
                CLASS_FOLD_CONSTANTS => {
                    has_fold_const = true;
                    if tokens.is_some_and(|ts| ts.contains(&Token::ASSIGN)) {
                        is_late_pass = true;
                    }
                }
                CLASS_EXPLOIT_ASSIGNS | CLASS_OPTIMIZE_LET_AND_CONST => has_narrow_only = true,
                _ => {}
            }
            rules
                .optimizations
                .push((name, candidate_tokens_signature(tokens)));
        }
        rules.is_late_pass = is_late_pass;
        rules.track_late_clean = !is_late_pass
            && has_remove_dead
            && has_min_cond
            && has_sub_alt
            && has_known_methods
            && has_fold_const;
        rules.preserve_compiler_records = has_narrow_only
            && !has_remove_dead
            && !has_min_cond
            && !has_sub_alt
            && !has_known_methods
            && !has_fold_const;
        if rules.script_features.len() >= 31 {
            return None;
        }
        Some(rules)
    }

    fn add_sensitive(&mut self, token: Token) {
        const { assert!((Token::PLACEHOLDER3 as usize) < 256) };
        self.sensitive[token as usize] = 1;
    }
}

/// The state at the start of the visit of a statement (or function body `BLOCK`): change stamp,
/// errors reported, sensitive tokens met, nested functions met, `peephole_normalized_reads`,
/// late-only triggers met.
#[derive(Clone, Copy)]
struct FixpointBefore {
    change_stamp: i32,
    reports_made: u64,
    sensitive_met: u64,
    nested_fn_met: u64,
    normalized_reads: u64,
    late_triggers_met: u64,
}

/// What a traversal does with a node, for `PeepholeFixpoint`.
#[derive(Clone, Copy)]
enum FixpointEntry {
    /// Traverse it; it is no statement, or nothing is recorded now.
    Plain,
    /// Traverse it and record whether its visit changed nothing.
    Record(FixpointBefore),
    /// Skip it.
    Skip,
    /// Skip what is below it, then visit it.
    Revisit,
    /// `verify`: traverse what would be skipped, and check that it changes nothing (the
    /// statement's mark).
    Verify(FixpointBefore, u32),
}

/// `PeepholeFixpoint` during one traversal (inactive, the default, for a pass that keeps no
/// records).
struct FixpointRun {
    active: bool,
    records: PeepholeFixpoint,
    context: u32,
    /// Per context, whether its records hold in `context`.
    donors: Vec<DonorMode>,
    /// Whether `traverse_full` should check `holds()` (true when a donor context exists,
    /// `context` already has clocks, or parallel prescreening pre-populated marks).
    can_skip_full: bool,
    track_late_clean: bool,
    resets: u32,
    sensitive: [u8; 256],
    script_features: Vec<Feature>,
    verify: bool,
    /// Rust-only (performance divergence): whether clean `FUNCTION` body `BLOCK`s are recorded
    /// and skipped in `PeepholeFixpoint` and parallel prescreening.
    fn_body_skip: bool,
    /// `CLOSURE_RS_PEEPHOLE_FN_BODY_SKIP=verify`: traverse skipped function bodies and panic if
    /// any change occurs.
    verify_fn_body: bool,
    /// Above zero while a skipped statement is traversed for `verify`: nothing is decided or
    /// recorded then.
    verifying: u32,
    /// How many tokens of `sensitive` the traversal met.
    sensitive_met: u64,
    /// How many nested `Token::FUNCTION` scopes the traversal met.
    nested_fn_met: u64,
    /// How many `late`-only triggers the traversal met (used when `track_late_clean` is true).
    late_triggers_met: u64,
    /// A script and its `features`, while known.
    features_of: Option<(Option<NodeId>, u32)>,
    checked: u64,
    skipped: u64,
    recorded: u64,
    prescreened: u64,
}

impl Default for FixpointRun {
    fn default() -> Self {
        Self {
            active: false,
            records: PeepholeFixpoint::default(),
            context: 0,
            donors: Vec::new(),
            can_skip_full: false,
            track_late_clean: false,
            resets: 0,
            sensitive: [0; 256],
            script_features: Vec::new(),
            verify: false,
            fn_body_skip: false,
            verify_fn_body: false,
            verifying: 0,
            sensitive_met: 0,
            nested_fn_met: 0,
            late_triggers_met: 0,
            features_of: None,
            checked: 0,
            skipped: 0,
            recorded: 0,
            prescreened: 0,
        }
    }
}

impl FixpointRun {
    fn start(
        compiler: &mut AbstractCompiler,
        rules: &FixpointRules,
        local_records: Option<&mut PeepholeFixpoint>,
    ) -> Self {
        compiler.ast.track_data_changes();
        // Edits made since the last drain would otherwise get rounds after the clocks this
        // traversal records, and void its records needlessly.
        SyntacticScopeCache::drain_changes(compiler);
        let (_, _, resets) = SyntacticScopeCache::change_clock(compiler);
        let analyzer = compiler.get_ast_analyzer();
        compiler.statement_side_effects.begin(
            analyzer,
            resets,
            *FIXPOINT_MODE == FixpointMode::Verify
                || *PRESCREEN_MODE == PrescreenMode::Verify
                || *FN_BODY_SKIP_MODE == FnBodySkipMode::Verify,
        );
        let options = compiler.get_options();
        let context = FixpointContext {
            optimizations: rules.optimizations.clone(),
            script_features: rules.script_features.clone(),
            is_late_pass: rules.is_late_pass,
            normalized: compiler.get_life_cycle_stage().is_normalized(),
            accessor_summary: compiler.get_accessor_summary().cloned(),
            reg_exp_global_references: compiler.has_reg_exp_global_references(),
            use_types_for_local_optimization: options.should_use_types_for_local_optimization(),
            assume_getters_are_pure: options.get_assume_getters_are_pure(),
            assume_properties_are_statically_analyzable: options
                .get_assume_properties_are_statically_analyzable(),
            treat_global_scope_as_isolated: options.should_treat_global_scope_as_isolated(),
            output_es5: options.get_output_feature_set().contains(FeatureSet::ES5),
            typed_node_equality: options.should_ambiguate_properties()
                || options.should_disambiguate_properties(),
            resets,
        };
        let mut records = match local_records {
            Some(local) => std::mem::take(local),
            None => std::mem::take(&mut compiler.peephole_fixpoint),
        };
        let index = records.context_index(context);
        let current = &records.contexts[index as usize];
        let donors: Vec<DonorMode> = records
            .contexts
            .iter()
            .enumerate()
            .map(|(i, earlier)| {
                if i as u32 == index {
                    DonorMode::None
                } else {
                    earlier.donates_to(current)
                }
            })
            .collect();
        let has_donors = donors.iter().any(|&d| d != DonorMode::None);
        let has_self_clocks = records.clocks.iter().any(|c| c.context == index);
        Self {
            active: true,
            records,
            context: index,
            donors,
            can_skip_full: has_donors || has_self_clocks,
            track_late_clean: rules.track_late_clean,
            resets,
            sensitive: rules.sensitive,
            script_features: rules.script_features.clone(),
            verify: *FIXPOINT_MODE == FixpointMode::Verify,
            fn_body_skip: *FN_BODY_SKIP_MODE != FnBodySkipMode::Off,
            verify_fn_body: *FN_BODY_SKIP_MODE == FnBodySkipMode::Verify,
            verifying: 0,
            sensitive_met: 0,
            nested_fn_met: 0,
            late_triggers_met: 0,
            features_of: None,
            checked: 0,
            skipped: 0,
            recorded: 0,
            prescreened: 0,
        }
    }

    fn finish(
        self,
        compiler: &mut AbstractCompiler,
        pass_name: &str,
        full: bool,
        local_records: Option<&mut PeepholeFixpoint>,
    ) {
        if !self.active {
            return;
        }
        let (kept, computed) = compiler.statement_side_effects.end();
        if *FIXPOINT_STATS {
            eprintln!(
                "peephole fixpoint: {pass_name} {}: statements checked {}, skipped {}, recorded \
                 {}, prescreened {}; side effects of block statements kept {kept}, computed \
                 {computed}",
                if full {
                    "full traversal"
                } else {
                    "changed scopes"
                },
                self.checked,
                self.skipped,
                self.recorded,
                self.prescreened
            );
        }
        match local_records {
            Some(local) => *local = self.records,
            None => compiler.peephole_fixpoint = self.records,
        }
    }

    /// `PeepWalker::traverse_full` reaches a node with `token`.
    #[inline]
    fn enter_full(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        token: Token,
        in_block: bool,
    ) -> FixpointEntry {
        let entry = if in_block && self.verifying == 0 {
            FixpointEntry::Record(self.before(compiler))
        } else {
            FixpointEntry::Plain
        };
        self.note_node(compiler, n, token);
        entry
    }

    /// `PeepWalker::traverse_scope_root` reaches the node `n` with `token`.
    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn enter(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        token: Token,
        script: Option<NodeId>,
        in_block: bool,
        is_fn_body: bool,
        pending_features: bool,
    ) -> FixpointEntry {
        if !in_block || self.verifying != 0 {
            self.note_node(compiler, n, token);
            return FixpointEntry::Plain;
        }
        if !pending_features && self.holds(compiler, n, script) {
            self.skipped += 1;
            let mark = self.mark(n);
            let revisit = !is_fn_body && mark & MARK_REVISIT != 0;
            if revisit {
                // For the statement around this one.
                self.note_token(token);
            }
            if self.track_late_clean && mark & MARK_LATE_CLEAN == 0 {
                // Skipped statement was not proven late-clean, so enclosing statements are not
                // late-clean either.
                self.late_triggers_met += 1;
            }
            if !self.verify && !(is_fn_body && self.verify_fn_body) {
                return if revisit {
                    FixpointEntry::Revisit
                } else {
                    FixpointEntry::Skip
                };
            }
            let before = self.before(compiler);
            self.verifying += 1;
            compiler.statement_side_effects.set_suspended(true);
            return FixpointEntry::Verify(before, mark);
        }
        let before = self.before(compiler);
        self.note_node(compiler, n, token);
        FixpointEntry::Record(before)
    }

    #[inline]
    fn note_token(&mut self, token: Token) {
        self.sensitive_met += u64::from(self.sensitive[token as usize & 0xff]);
        self.nested_fn_met += u64::from(token == Token::FUNCTION);
    }

    #[inline]
    fn note_node(&mut self, ast: &Ast, n: NodeId, token: Token) {
        self.sensitive_met += u64::from(self.sensitive[token as usize & 0xff]);
        self.nested_fn_met += u64::from(token == Token::FUNCTION);
        if self.track_late_clean
            && LATE_TRIGGER_TOKEN_TABLE[token as usize & 0xff] != 0
            && node_has_late_only_trigger(ast, n, token)
        {
            self.late_triggers_met += 1;
        }
    }

    #[inline]
    fn before(&self, compiler: &mut AbstractCompiler) -> FixpointBefore {
        FixpointBefore {
            change_stamp: compiler.get_change_tracker().get_change_stamp(),
            reports_made: compiler.reports_made(),
            sensitive_met: self.sensitive_met,
            nested_fn_met: self.nested_fn_met,
            normalized_reads: compiler.peephole_normalized_reads,
            late_triggers_met: self.late_triggers_met,
        }
    }

    /// Of the features of `script` the optimizations read, which it has (bit `i` for
    /// `script_features[i]`), and whether it has features at all (bit 31).
    fn features(&mut self, compiler: &AbstractCompiler, script: Option<NodeId>) -> u32 {
        if self.script_features.is_empty() {
            return 0;
        }
        match self.features_of {
            Some((known, features)) if known == script => features,
            _ => {
                let mut features = 0;
                if let Some(set) =
                    script.and_then(|script| NodeUtil::get_feature_set_of_script(compiler, script))
                {
                    features |= 1 << 31;
                    for (i, &feature) in self.script_features.iter().enumerate() {
                        if set.has(feature) {
                            features |= 1 << i;
                        }
                    }
                }
                self.features_of = Some((script, features));
                features
            }
        }
    }

    #[inline]
    fn mark(&self, n: NodeId) -> u32 {
        self.records.marks.get(n)
    }

    /// Whether the statement `n` was recorded in this context and is unchanged since.
    #[inline]
    fn holds(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        script: Option<NodeId>,
    ) -> bool {
        self.checked += 1;
        let mark = self.mark(n);
        if mark == 0 {
            return false;
        }
        let clock = self.records.clocks[(mark & MARK_CLOCK) as usize - 1];
        let context_ok = clock.context == self.context
            || match self.donors[clock.context as usize] {
                DonorMode::All => true,
                DonorMode::TransferableOnly => mark & MARK_TRANSFERABLE != 0,
                DonorMode::LateCleanOnly => mark & MARK_LATE_CLEAN != 0,
                DonorMode::LateCleanTransferableOnly => {
                    (mark & (MARK_TRANSFERABLE | MARK_LATE_CLEAN))
                        == (MARK_TRANSFERABLE | MARK_LATE_CLEAN)
                }
                DonorMode::None => false,
            };
        context_ok
            && (self.script_features.is_empty()
                || clock.features == self.features(compiler, script))
            && SyntacticScopeCache::unchanged_since(
                compiler,
                n,
                (clock.round, clock.flag_round, self.resets),
            )
    }

    /// Records whether the visit of the statement (or function body `BLOCK`) `n` changed nothing.
    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn record(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        script: Option<NodeId>,
        unchanged: bool,
        transferable: bool,
        revisit: bool,
        late_clean: bool,
        is_fn_body: bool,
    ) {
        let mark = if unchanged {
            self.recorded += 1;
            // Without draining: an edit still pending (none is in `n`, whose visit changed
            // nothing, unless an earlier one) gets a later round and so voids the record.
            let (round, flag_round, _) = SyntacticScopeCache::change_clock(compiler);
            let clock = FixpointClock {
                context: self.context,
                features: self.features(compiler, script),
                round,
                flag_round,
            };
            if self.records.clocks.last() != Some(&clock) {
                self.records.clocks.push(clock);
            }
            if is_fn_body {
                let stamp = compiler.syntactic_scope_cache.recorded_deep_stamp(n);
                self.records.fn_body_stamps.insert(n, stamp);
            }
            self.records.clocks.len() as u32
                | if transferable { MARK_TRANSFERABLE } else { 0 }
                | if revisit { MARK_REVISIT } else { 0 }
                | if late_clean { MARK_LATE_CLEAN } else { 0 }
        } else {
            0
        };
        self.records.marks.set(n, mark);
    }

    /// `CLOSURE_RS_PEEPHOLE_FIXPOINT=verify`: the statement `n` the traversal would have skipped
    /// was traversed; it must have changed nothing.
    fn verify_unchanged(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        mark: u32,
        before: FixpointBefore,
        pending_features: bool,
    ) {
        let after = self.before(compiler);
        let clock = self.records.clocks[(mark & MARK_CLOCK) as usize - 1];
        let tree_unchanged = SyntacticScopeCache::unchanged_since(
            compiler,
            n,
            (clock.round, clock.flag_round, self.resets),
        );
        if after.change_stamp != before.change_stamp
            || after.reports_made != before.reports_made
            || pending_features
            || !tree_unchanged
        {
            panic!(
                "CLOSURE_RS_PEEPHOLE_FIXPOINT=verify: a skipped statement changed when traversed: \
                 change stamp {} -> {}, errors reported {} -> {}, features pending {}, tree \
                 unchanged since the record {}, statement {}",
                before.change_stamp,
                after.change_stamp,
                before.reports_made,
                after.reports_made,
                pending_features,
                tree_unchanged,
                n.to_string_tree(compiler)
            );
        }
    }
}

#[inline]
fn is_statement_container(token: Token) -> bool {
    matches!(token, Token::BLOCK | Token::SCRIPT | Token::MODULE_BODY)
}

fn find_enclosing_script(ast: &Ast, mut n: NodeId) -> Option<NodeId> {
    loop {
        if n.is_script(ast) {
            return Some(n);
        }
        n = n.get_parent(ast)?;
    }
}

#[inline]
fn is_scope_exit_token(token: Token) -> bool {
    matches!(
        token,
        Token::FUNCTION
            | Token::MODULE_BODY
            | Token::CLASS
            | Token::MEMBER_FIELD_DEF
            | Token::COMPUTED_FIELD_DEF
            | Token::BLOCK
            | Token::FOR
            | Token::FOR_IN
            | Token::FOR_OF
            | Token::FOR_AWAIT_OF
            | Token::SWITCH_BODY
    )
}

struct PeepWalker<'a> {
    candidates: Option<&'a CandidateRules>,
    peephole_optimizations: &'a mut [Box<dyn AbstractPeepholeOptimization>],
    normalized: bool,
    has_pending_features: bool,
    last_script: Option<NodeId>,
    last_node: Option<NodeId>,
    fixpoint: FixpointRun,
}

impl PeepWalker<'_> {
    /// `FIX`: whether the traversal keeps `PeepholeFixpoint` records (`self.fixpoint.active`);
    /// `in_block` then says whether `n` is a statement (parent is a BLOCK, SCRIPT or MODULE_BODY)
    /// or a `FUNCTION` body `BLOCK` (`is_fn_body == true`).
    fn traverse_full<const FIX: bool>(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        current_script: Option<NodeId>,
        in_block: bool,
        is_fn_body: bool,
    ) {
        let token = n.get_token(compiler);
        let script = if token == Token::SCRIPT {
            if Platform::is_thread_interrupted() {
                self.last_script = Some(n);
                self.last_node = Some(n);
                panic!("java.lang.InterruptedException");
            }
            Some(n)
        } else {
            current_script
        };
        let entry = if FIX {
            if self.fixpoint.can_skip_full {
                let pending_features = self.has_pending_features;
                let entry = self.fixpoint.enter(
                    compiler,
                    n,
                    token,
                    script,
                    in_block,
                    is_fn_body,
                    pending_features,
                );
                match entry {
                    FixpointEntry::Skip => return,
                    FixpointEntry::Revisit => {
                        // No features wait (`enter`), so no scope exit adds any before the visit.
                        self.visit_node(compiler, n, token, script);
                        return;
                    }
                    _ => {}
                }
                entry
            } else {
                self.fixpoint.enter_full(compiler, n, token, in_block)
            }
        } else {
            FixpointEntry::Plain
        };
        let child_in_block = FIX && is_statement_container(token);
        let is_fn = FIX && token == Token::FUNCTION && self.fixpoint.fn_body_skip;
        let mut child = n.get_first_child(compiler);
        while let Some(c) = child {
            let next = c.get_next(compiler);
            let child_fn_body = is_fn && next.is_none() && c.is_block(compiler);
            self.traverse_full::<FIX>(
                compiler,
                c,
                script,
                child_in_block || child_fn_body,
                child_fn_body,
            );
            child = next;
        }
        if self.has_pending_features && is_scope_exit_token(token) {
            self.flush_features(compiler, script);
        }
        if FIX
            && let FixpointEntry::Verify(before, mark) = entry
            && !is_fn_body
            && mark & MARK_REVISIT != 0
        {
            let pending_features = self.has_pending_features;
            self.fixpoint.verifying -= 1;
            self.fixpoint
                .verify_unchanged(compiler, n, mark, before, pending_features);
            self.fixpoint.verifying += 1;
            compiler.statement_side_effects.set_suspended(false);
        }
        let current_token = n.get_token(compiler);
        self.visit_node(compiler, n, current_token, script);
        if FIX {
            match entry {
                FixpointEntry::Plain | FixpointEntry::Skip | FixpointEntry::Revisit => {}
                FixpointEntry::Record(before) => {
                    self.fixpoint_record(compiler, n, token, script, before, is_fn_body)
                }
                FixpointEntry::Verify(before, mark) => {
                    self.fixpoint.verifying -= 1;
                    compiler.statement_side_effects.set_suspended(false);
                    if is_fn_body || mark & MARK_REVISIT == 0 {
                        let pending_features = self.has_pending_features;
                        self.fixpoint
                            .verify_unchanged(compiler, n, mark, before, pending_features);
                    }
                }
            }
        }
        if self.has_pending_features && token == Token::SCRIPT {
            self.flush_features(compiler, script);
        }
    }

    /// `FIX`, `in_block`, and `is_fn_body` as for `traverse_full`.
    fn traverse_scope_root<const FIX: bool>(
        &mut self,
        compiler: &mut AbstractCompiler,
        scope_node: NodeId,
        n: NodeId,
        current_script: Option<NodeId>,
        in_block: bool,
        is_fn_body: bool,
    ) {
        let token = n.get_token(compiler);
        // `ChangeTracker::is_change_scope_root` of the token read once.
        if n != scope_node && matches!(token, Token::SCRIPT | Token::FUNCTION) {
            if FIX {
                // The function's body is a change scope of its own, which the stamps of the
                // statements around it do not cover.
                self.fixpoint.note_token(Token::FUNCTION);
            }
            return;
        }
        let script = if token == Token::SCRIPT {
            if Platform::is_thread_interrupted() {
                self.last_script = Some(n);
                self.last_node = Some(n);
                panic!("java.lang.InterruptedException");
            }
            Some(n)
        } else {
            current_script
        };
        // Rust-only (performance divergence): skip a statement (or function body `BLOCK`) whose
        // last visit with this pass's optimizations changed nothing and which has not changed
        // since (`PeepholeFixpoint`).
        let entry = if FIX {
            let pending_features = self.has_pending_features;
            let entry = self.fixpoint.enter(
                compiler,
                n,
                token,
                script,
                in_block,
                is_fn_body,
                pending_features,
            );
            match entry {
                FixpointEntry::Skip => return,
                FixpointEntry::Revisit => {
                    // No features wait (`enter`), so no scope exit adds any before the visit.
                    self.visit_node(compiler, n, token, script);
                    return;
                }
                _ => {}
            }
            entry
        } else {
            FixpointEntry::Plain
        };
        let child_in_block = FIX && is_statement_container(token);
        let is_fn = FIX && token == Token::FUNCTION && self.fixpoint.fn_body_skip;
        let mut child = n.get_first_child(compiler);
        while let Some(c) = child {
            let next = c.get_next(compiler);
            let child_fn_body = is_fn && next.is_none() && c.is_block(compiler);
            self.traverse_scope_root::<FIX>(
                compiler,
                scope_node,
                c,
                script,
                child_in_block || child_fn_body,
                child_fn_body,
            );
            child = next;
        }
        if self.has_pending_features && is_scope_exit_token(token) {
            self.flush_features(compiler, script);
        }
        if FIX
            && let FixpointEntry::Verify(before, mark) = entry
            && !is_fn_body
            && mark & MARK_REVISIT != 0
        {
            // `verify` of a statement whose own visit is done again: what is below it must
            // change nothing; its own visit may.
            let pending_features = self.has_pending_features;
            self.fixpoint.verifying -= 1;
            self.fixpoint
                .verify_unchanged(compiler, n, mark, before, pending_features);
            self.fixpoint.verifying += 1;
            compiler.statement_side_effects.set_suspended(false);
        }
        let current_token = n.get_token(compiler);
        self.visit_node(compiler, n, current_token, script);
        if FIX {
            match entry {
                FixpointEntry::Plain | FixpointEntry::Skip | FixpointEntry::Revisit => {}
                FixpointEntry::Record(before) => {
                    self.fixpoint_record(compiler, n, token, script, before, is_fn_body)
                }
                FixpointEntry::Verify(before, mark) => {
                    self.fixpoint.verifying -= 1;
                    compiler.statement_side_effects.set_suspended(false);
                    if is_fn_body || mark & MARK_REVISIT == 0 {
                        let pending_features = self.has_pending_features;
                        self.fixpoint
                            .verify_unchanged(compiler, n, mark, before, pending_features);
                    }
                }
            }
        }
    }

    /// Records whether the visit of the statement (or function body `BLOCK`) `n` that began at
    /// `before` changed nothing.
    #[inline]
    fn fixpoint_record(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        token: Token,
        script: Option<NodeId>,
        before: FixpointBefore,
        is_fn_body: bool,
    ) {
        let pending_features = self.has_pending_features;
        let fixpoint = &mut self.fixpoint;
        let now = fixpoint.before(compiler);
        let (unchanged, revisit) = if is_fn_body {
            // Rust-only (performance divergence): every audited `fixpoint_context_tokens`
            // (RETURN/THROW/LABEL/SWITCH/LET/CONST) only reads up to the enclosing FUNCTION,
            // never outside a function body BLOCK. Only a nested FUNCTION creates an inner
            // change scope whose edits `body`'s change stamp does not cover.
            let ok = !pending_features
                && now.change_stamp == before.change_stamp
                && now.reports_made == before.reports_made
                && now.nested_fn_met == before.nested_fn_met;
            (ok, false)
        } else {
            // Context tokens met: none, or only the statement's own (`token`, met first).
            let own = u64::from(fixpoint.sensitive[token as usize & 0xff]);
            let met = now.sensitive_met - before.sensitive_met;
            let ok = !pending_features
                && now.change_stamp == before.change_stamp
                && now.reports_made == before.reports_made
                && (met == 0 || met == own);
            (ok, met != 0)
        };
        let late_clean =
            fixpoint.track_late_clean && now.late_triggers_met == before.late_triggers_met;
        fixpoint.record(
            compiler,
            n,
            script,
            unchanged,
            now.normalized_reads == before.normalized_reads,
            revisit,
            late_clean,
            is_fn_body,
        );
    }

    #[inline]
    fn visit_node(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        initial_token: Token,
        current_script: Option<NodeId>,
    ) {
        let mut current_node = n;
        let mut next = 0;
        if let Some(rules) = self.candidates {
            let mut candidates =
                rules.mask_for_node(compiler, current_node, initial_token, self.normalized);
            if candidates == 0 {
                return;
            }
            self.last_script = current_script;
            self.last_node = Some(n);
            loop {
                let i = candidates.trailing_zeros() as usize;
                let stamp_before = compiler.get_change_tracker().get_change_stamp();
                let optim = &mut self.peephole_optimizations[i];
                let result = optim.optimize_subtree(compiler, current_node);
                if rules.adds_features & (1 << i) != 0 && optim.has_new_features() {
                    self.has_pending_features = true;
                }
                let Some(result) = result else {
                    return;
                };
                next = i + 1;
                if next >= self.peephole_optimizations.len() {
                    return;
                }
                let remaining = (u16::MAX << i) << 1;
                // Rust-only (performance divergence): when the optimization made no change and
                // returned the same node, reuse the already-computed candidate mask instead of
                // calling `token_if_present` and `mask_for_node` again.
                if result == current_node
                    && compiler.get_change_tracker().get_change_stamp() == stamp_before
                {
                    candidates &= remaining;
                    if candidates == 0 {
                        return;
                    }
                    continue;
                }
                current_node = result;
                let Some(token) = current_node.token_if_present(compiler) else {
                    break;
                };
                candidates =
                    rules.mask_for_node(compiler, current_node, token, self.normalized) & remaining;
                if candidates == 0 {
                    return;
                }
            }
        }
        self.last_script = current_script;
        self.last_node = Some(n);
        for optim in &mut self.peephole_optimizations[next..] {
            match optim.optimize_subtree(compiler, current_node) {
                Some(node) => {
                    if optim.has_new_features() {
                        self.has_pending_features = true;
                    }
                    current_node = node;
                }
                None => {
                    if optim.has_new_features() {
                        self.has_pending_features = true;
                    }
                    return;
                }
            }
        }
    }

    // port: PeepholeOptimizationsPass.PeepCallback#updateFeatures
    fn flush_features(&mut self, compiler: &mut AbstractCompiler, current_script: Option<NodeId>) {
        if !self.has_pending_features {
            return;
        }
        self.has_pending_features = false;
        self.fixpoint.features_of = None;
        for optim in self.peephole_optimizations.iter_mut() {
            let new_features = optim.get_new_features();
            if !new_features.is_empty()
                && let Some(script) = current_script
            {
                NodeUtil::add_features_to_script(
                    compiler,
                    script,
                    FeatureSet::BARE_MINIMUM.with_set(&new_features),
                );
            }
            optim.clear_new_features();
        }
    }
}

const CLASS_FOLD_CONSTANTS: &str = "com.google.javascript.jscomp.PeepholeFoldConstants";
const CLASS_REPLACE_KNOWN_METHODS: &str =
    "com.google.javascript.jscomp.PeepholeReplaceKnownMethods";
const CLASS_SUBSTITUTE_ALTERNATE_SYNTAX: &str =
    "com.google.javascript.jscomp.PeepholeSubstituteAlternateSyntax";
const CLASS_STATEMENT_FUSION: &str = "com.google.javascript.jscomp.StatementFusion";
const CLASS_REMOVE_DEAD_CODE: &str = "com.google.javascript.jscomp.PeepholeRemoveDeadCode";
const CLASS_MINIMIZE_CONDITIONS: &str = "com.google.javascript.jscomp.PeepholeMinimizeConditions";
const CLASS_COLLECT_PROPERTY_ASSIGNMENTS: &str =
    "com.google.javascript.jscomp.PeepholeCollectPropertyAssignments";
const CLASS_MINIMIZE_EXIT_POINTS: &str = "com.google.javascript.jscomp.MinimizeExitPoints";
const CLASS_EXPLOIT_ASSIGNS: &str = "com.google.javascript.jscomp.ExploitAssigns";
const CLASS_OPTIMIZE_LET_AND_CONST: &str =
    "com.google.javascript.jscomp.OptimizeLetAndConstPeephole";
const CLASS_J2CL_EQUALITY: &str = "com.google.javascript.jscomp.J2clEqualitySameRewriterPass";
const CLASS_J2CL_STRING_VALUE_OF: &str =
    "com.google.javascript.jscomp.J2clStringValueOfRewriterPass";
const CLASS_J2CL_UNDEFINED: &str = "com.google.javascript.jscomp.J2clUndefinedChecksRewriterPass";

#[inline]
fn is_slice_like_method(s: &JsString) -> bool {
    let u = s.as_units();
    matches!(u.len(), 5 | 6 | 9)
        && u[0] == b's' as u16
        && (*s == "slice" || *s == "substr" || *s == "substring")
}

#[inline]
fn is_known_string_method(s: &JsString) -> bool {
    let u = s.as_units();
    if u.is_empty() {
        return false;
    }
    match u[0] as u8 {
        b'a' => *s == "at",
        b'c' => *s == "charAt" || *s == "charCodeAt",
        b'e' => *s == "endsWith",
        b'i' => *s == "indexOf" || *s == "includes",
        b'l' => *s == "lastIndexOf",
        b'r' => *s == "replace" || *s == "replaceAll",
        b's' => {
            *s == "split"
                || *s == "startsWith"
                || *s == "substr"
                || *s == "substring"
                || *s == "slice"
        }
        b't' => {
            *s == "toLowerCase"
                || *s == "toUpperCase"
                || *s == "trim"
                || *s == "trimStart"
                || *s == "trimEnd"
                || *s == "trimLeft"
                || *s == "trimRight"
        }
        _ => false,
    }
}

#[inline]
fn is_known_math_method(s: &JsString) -> bool {
    let u = s.as_units();
    if u.is_empty() {
        return false;
    }
    match u[0] as u8 {
        b'a' => *s == "abs",
        b'c' => *s == "ceil" || *s == "clz32",
        b'f' => *s == "floor" || *s == "fround",
        b'i' => *s == "imul",
        b'm' => *s == "max" || *s == "min",
        b'p' => *s == "pow",
        b'r' => *s == "round",
        b's' => *s == "sign",
        b't' => *s == "trunc",
        _ => false,
    }
}

#[inline]
fn is_known_number_method(s: &JsString) -> bool {
    let u = s.as_units();
    if u.is_empty() {
        return false;
    }
    match u[0] as u8 {
        b'i' => *s == "isFinite" || *s == "isNaN" || *s == "isSafeInteger",
        b'p' => *s == "parseInt" || *s == "parseFloat",
        _ => false,
    }
}

/// Rust-only (performance divergence): inline `CALL(GETPROP(...))` pre-filter for
/// `PeepholeReplaceKnownMethods`, rejecting ordinary method calls before virtual dispatch.
#[inline]
fn is_known_methods_getprop_target(ast: &Ast, target: NodeId, prop: &JsString) -> bool {
    if is_slice_like_method(prop) {
        return true;
    }
    let Some(recv) = target.get_first_child(ast) else {
        return true;
    };
    match recv.get_token(ast) {
        Token::STRINGLIT => is_known_string_method(prop),
        Token::ARRAYLIT => *prop == "join" || *prop == "concat",
        Token::CALL => *prop == "concat",
        Token::NAME => match recv.string_payload(ast) {
            Some(recv_name) => {
                let u = recv_name.as_units();
                if u.is_empty() {
                    return false;
                }
                match u[0] as u8 {
                    b'A' => *recv_name == "Array" && (*prop == "of" || *prop == "isArray"),
                    b'M' => *recv_name == "Math" && is_known_math_method(prop),
                    b'N' => *recv_name == "Number" && is_known_number_method(prop),
                    b'g' => *recv_name == "goog" && *prop == "weakUsage",
                    _ => false,
                }
            }
            None => true,
        },
        _ => false,
    }
}

#[inline]
fn is_known_methods_call_name(name: &JsString) -> bool {
    let u = name.as_units();
    !u.is_empty()
        && match u[0] as u8 {
            b'p' => *name == "parseInt" || *name == "parseFloat",
            b'g' => *name == "goog$weakUsage",
            _ => false,
        }
}

#[inline]
fn is_sub_alt_call_name(name: &JsString) -> bool {
    let u = name.as_units();
    !u.is_empty()
        && match u[0] as u8 {
            b'O' => *name == "Object",
            b'A' => *name == "Array",
            b'B' => *name == "Boolean",
            b'S' => *name == "String",
            _ => false,
        }
}

#[inline]
fn is_statement_fusion_block_candidate(ast: &Ast, block: NodeId) -> bool {
    if block.get_parent(ast).is_some_and(|p| p.is_function(ast)) {
        return false;
    }
    let Some(first) = block.get_first_child(ast) else {
        return false;
    };
    let Some(last) = block.get_last_child(ast) else {
        return false;
    };
    if first == last || !first.is_expr_result(ast) {
        return false;
    }
    matches!(
        last.get_token(ast),
        Token::IF
            | Token::THROW
            | Token::SWITCH
            | Token::EXPR_RESULT
            | Token::FOR_IN
            | Token::LABEL
            | Token::BLOCK
            | Token::RETURN
            | Token::FOR
    )
}

#[inline]
fn is_foldable_assign_rhs(token: Token) -> bool {
    matches!(
        token,
        Token::ADD
            | Token::BITAND
            | Token::BITOR
            | Token::BITXOR
            | Token::DIV
            | Token::LSH
            | Token::MOD
            | Token::MUL
            | Token::RSH
            | Token::SUB
            | Token::URSH
            | Token::EXPONENT
    )
}

#[inline]
fn is_dead_assign_candidate(ast: &Ast, left: NodeId, right: NodeId) -> bool {
    match left.get_token(ast) {
        Token::NAME => right.is_name(ast) && left.string_payload(ast) == right.string_payload(ast),
        Token::ARRAY_PATTERN | Token::OBJECT_PATTERN => !left.has_children(ast),
        _ => false,
    }
}

/// Rust-only (performance divergence): `CLOSURE_RS_PEEPHOLE_PRESCREEN=off` disables parallel
/// read-only statement pre-screening; `=verify` runs pre-screening even on small/single-threaded
/// passes and verifies every pre-screened statement via `PeepholeFixpoint::verify_unchanged`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PrescreenMode {
    Off,
    On,
    Verify,
}

static PRESCREEN_MODE: LazyLock<PrescreenMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_PEEPHOLE_PRESCREEN").as_deref() {
            Ok("off") => PrescreenMode::Off,
            Ok("verify") => PrescreenMode::Verify,
            _ => PrescreenMode::On,
        },
    );

/// Minimum number of changed scope roots to trigger parallel pre-screening in `On` mode.
const PRESCREEN_MIN_CHANGED_SCOPES: usize = 256;
/// Chunk size of sibling statements per parallel work unit when splitting scripts/giant IIFEs.
const PRESCREEN_STMT_CHUNK: usize = 64;
/// Chunk size of changed scope roots per parallel work unit.
const PRESCREEN_SCOPE_CHUNK: usize = 32;

const RULE_REMOVE_DEAD_CODE: u16 = 1 << 0;
const RULE_MINIMIZE_CONDITIONS: u16 = 1 << 1;
const RULE_SUBSTITUTE_ALT_EARLY: u16 = 1 << 2;
const RULE_SUBSTITUTE_ALT_LATE: u16 = 1 << 3;
const RULE_REPLACE_KNOWN_METHODS: u16 = 1 << 4;
const RULE_FOLD_CONSTANTS_EARLY: u16 = 1 << 5;
const RULE_FOLD_CONSTANTS_LATE: u16 = 1 << 6;
const RULE_COLLECT_PROP_ASSIGNS: u16 = 1 << 7;
const RULE_MINIMIZE_EXIT_POINTS: u16 = 1 << 8;
const RULE_STATEMENT_FUSION: u16 = 1 << 9;
const RULE_EXPLOIT_ASSIGNS: u16 = 1 << 10;
const RULE_OPTIMIZE_LET_CONST: u16 = 1 << 11;
const RULE_MINIMIZE_CONDITIONS_EARLY: u16 = 1 << 12;

const RULES_SUBSTITUTE_ALT: u16 = RULE_SUBSTITUTE_ALT_EARLY | RULE_SUBSTITUTE_ALT_LATE;
const RULES_FOLD_CONSTANTS: u16 = RULE_FOLD_CONSTANTS_EARLY | RULE_FOLD_CONSTANTS_LATE;

#[derive(Clone, Copy)]
struct PrescreenRules {
    flags: u16,
}

impl PrescreenRules {
    fn new(
        pass_name: &str,
        optimizations: &[Box<dyn AbstractPeepholeOptimization>],
    ) -> Option<Self> {
        if *PRESCREEN_MODE == PrescreenMode::Off || optimizations.is_empty() {
            return None;
        }
        let mut flags = 0u16;
        for optim in optimizations {
            let tokens = optim.candidate_tokens()?;
            match optim.get_class_name() {
                CLASS_REMOVE_DEAD_CODE => flags |= RULE_REMOVE_DEAD_CODE,
                CLASS_MINIMIZE_CONDITIONS => flags |= RULE_MINIMIZE_CONDITIONS,
                CLASS_SUBSTITUTE_ALTERNATE_SYNTAX => {
                    if tokens.contains(&Token::TRUE) {
                        flags |= RULE_SUBSTITUTE_ALT_LATE;
                    } else {
                        flags |= RULE_SUBSTITUTE_ALT_EARLY;
                    }
                }
                CLASS_REPLACE_KNOWN_METHODS => flags |= RULE_REPLACE_KNOWN_METHODS,
                CLASS_FOLD_CONSTANTS => {
                    if tokens.contains(&Token::ASSIGN) {
                        flags |= RULE_FOLD_CONSTANTS_LATE;
                    } else {
                        flags |= RULE_FOLD_CONSTANTS_EARLY;
                    }
                }
                CLASS_COLLECT_PROPERTY_ASSIGNMENTS => flags |= RULE_COLLECT_PROP_ASSIGNS,
                CLASS_MINIMIZE_EXIT_POINTS => flags |= RULE_MINIMIZE_EXIT_POINTS,
                CLASS_STATEMENT_FUSION => flags |= RULE_STATEMENT_FUSION,
                CLASS_EXPLOIT_ASSIGNS => flags |= RULE_EXPLOIT_ASSIGNS,
                CLASS_OPTIMIZE_LET_AND_CONST => flags |= RULE_OPTIMIZE_LET_CONST,
                CLASS_J2CL_EQUALITY | CLASS_J2CL_STRING_VALUE_OF | CLASS_J2CL_UNDEFINED
                    if tokens.is_empty() => {}
                _ => return None,
            }
        }
        if pass_name == "peepholeOptimizations"
            && (flags & RULE_MINIMIZE_CONDITIONS) != 0
            && (flags & RULE_SUBSTITUTE_ALT_EARLY) != 0
            && (flags & RULE_FOLD_CONSTANTS_EARLY) != 0
            && (flags
                & (RULE_SUBSTITUTE_ALT_LATE | RULE_FOLD_CONSTANTS_LATE | RULE_STATEMENT_FUSION))
                == 0
        {
            flags |= RULE_MINIMIZE_CONDITIONS_EARLY;
        }
        Some(Self { flags })
    }
}

enum PrescreenUnit {
    /// Walk `count` sibling statements starting at `first` during a full traversal (recursing into
    /// nested `FUNCTION`s so their body statements are also pre-screened).
    FullRange {
        first: NodeId,
        count: usize,
        features: u32,
    },
    /// Walk a slice of `changed_scope_nodes` (stopping at nested `FUNCTION`/`SCRIPT` boundaries).
    ScopeBatch { start: usize, end: usize },
    /// Walk `count` sibling statements of a large changed scope root (e.g. a top-level IIFE body),
    /// stopping at nested `FUNCTION`/`SCRIPT` boundaries.
    ScopeRange {
        first: NodeId,
        count: usize,
        features: u32,
    },
}

#[derive(Clone, Copy)]
struct CleanStmt {
    stmt: NodeId,
    features: u32,
    revisit: bool,
    transferable: bool,
    late_clean: bool,
    is_fn_body: bool,
}

const TF_SENSITIVE: u8 = 1 << 0;
const TF_MAY_CHANGE: u8 = 1 << 1;
const TF_LATE_TRIGGER: u8 = 1 << 2;
const TF_STMT_CONTAINER: u8 = 1 << 3;
const TF_NESTED_SCOPE: u8 = 1 << 4;
const TF_MAY_HOLD_STMT: u8 = 1 << 5;

const LATE_TRIGGER_TOKEN_TABLE: [u8; 256] = {
    let mut table = [0u8; 256];
    table[Token::TRUE as usize] = 1;
    table[Token::FALSE as usize] = 1;
    table[Token::ASSIGN as usize] = 1;
    table[Token::BLOCK as usize] = 1;
    table[Token::IF as usize] = 1;
    table[Token::FOR as usize] = 1;
    table[Token::ARRAYLIT as usize] = 1;
    table[Token::AND as usize] = 1;
    table[Token::OR as usize] = 1;
    table[Token::COALESCE as usize] = 1;
    table[Token::BITOR as usize] = 1;
    table[Token::BITXOR as usize] = 1;
    table[Token::BITAND as usize] = 1;
    table[Token::MUL as usize] = 1;
    table[Token::CALL as usize] = 1;
    table
};

/// Rust-only (performance divergence): precomputes per-token prescreen flags for `(rules,
/// normalized, track_late_clean)` so `prescreen_expr_or_subnode` skips `node_may_change` and
/// `node_has_late_only_trigger` via a single 256-byte table lookup.
fn build_prescreen_token_flags(
    rules: u16,
    normalized: bool,
    track_late_clean: bool,
    sensitive: &[u8; 256],
) -> [u8; 256] {
    let mut flags = [TF_MAY_CHANGE; 256];
    let clear = |flags: &mut [u8; 256], tokens: &[Token]| {
        for &t in tokens {
            flags[t as usize] &= !TF_MAY_CHANGE;
        }
    };
    clear(
        &mut flags,
        &[
            Token::NUMBER,
            Token::STRINGLIT,
            Token::NULL,
            Token::THIS,
            Token::SUPER,
            Token::BIGINT,
            Token::REGEXP,
            Token::STRING_KEY,
            Token::PARAM_LIST,
            Token::LABEL_NAME,
            Token::BREAK,
            Token::CONTINUE,
            Token::EMPTY,
            Token::DEBUGGER,
            Token::CATCH,
            Token::CASE,
            Token::DEFAULT_CASE,
            Token::SWITCH_BODY,
            Token::CLASS,
            Token::CLASS_MEMBERS,
            Token::MEMBER_FUNCTION_DEF,
            Token::GETTER_DEF,
            Token::SETTER_DEF,
            Token::MEMBER_FIELD_DEF,
            Token::COMPUTED_FIELD_DEF,
            Token::COMPUTED_PROP,
            Token::AWAIT,
            Token::YIELD,
            Token::IN,
            Token::DELPROP,
            Token::INC,
            Token::DEC,
            Token::OBJECT_REST,
            Token::OBJECT_SPREAD,
            Token::ITER_REST,
            Token::TEMPLATELIT_STRING,
            Token::TEMPLATELIT_SUB,
            Token::TAGGED_TEMPLATELIT,
            Token::DYNAMIC_IMPORT,
            Token::IMPORT,
            Token::IMPORT_SPECS,
            Token::IMPORT_SPEC,
            Token::IMPORT_STAR,
            Token::EXPORT,
            Token::EXPORT_SPECS,
            Token::EXPORT_SPEC,
        ],
    );
    if !((rules & RULES_SUBSTITUTE_ALT) != 0 && normalized) {
        flags[Token::NAME as usize] &= !TF_MAY_CHANGE;
    }
    if (rules & (RULES_SUBSTITUTE_ALT | RULES_FOLD_CONSTANTS)) == 0 {
        flags[Token::GETPROP as usize] &= !TF_MAY_CHANGE;
        flags[Token::TEMPLATELIT as usize] &= !TF_MAY_CHANGE;
    }
    if (rules & (RULES_FOLD_CONSTANTS | RULE_REPLACE_KNOWN_METHODS | RULES_SUBSTITUTE_ALT)) == 0 {
        flags[Token::CALL as usize] &= !TF_MAY_CHANGE;
    }
    if (rules & RULES_FOLD_CONSTANTS) == 0 && !((rules & RULES_SUBSTITUTE_ALT) != 0 && normalized) {
        flags[Token::NEW as usize] &= !TF_MAY_CHANGE;
    }
    if (rules & RULE_SUBSTITUTE_ALT_LATE) == 0 {
        clear(&mut flags, &[Token::TRUE, Token::FALSE]);
    }
    if (rules & (RULE_REMOVE_DEAD_CODE | RULE_FOLD_CONSTANTS_LATE)) == 0 {
        flags[Token::ASSIGN as usize] &= !TF_MAY_CHANGE;
    }
    if (rules & (RULES_SUBSTITUTE_ALT | RULES_FOLD_CONSTANTS)) == 0 {
        flags[Token::ASSIGN_SUB as usize] &= !TF_MAY_CHANGE;
    }
    if (rules & RULE_FOLD_CONSTANTS_EARLY) == 0 {
        clear(&mut flags, &[Token::ASSIGN_ADD, Token::ASSIGN_EXPONENT]);
    }
    if (rules & RULES_FOLD_CONSTANTS) == 0 {
        clear(
            &mut flags,
            &[
                Token::ASSIGN_BITOR,
                Token::ASSIGN_BITXOR,
                Token::ASSIGN_BITAND,
                Token::ASSIGN_LSH,
                Token::ASSIGN_RSH,
                Token::ASSIGN_URSH,
                Token::ASSIGN_MUL,
                Token::ASSIGN_DIV,
                Token::ASSIGN_MOD,
                Token::GETELEM,
                Token::VOID,
                Token::TYPEOF,
                Token::OBJECTLIT,
                Token::POS,
                Token::NEG,
                Token::BITNOT,
                Token::EQ,
                Token::NE,
                Token::SHEQ,
                Token::SHNE,
                Token::LT,
                Token::GT,
                Token::LE,
                Token::GE,
                Token::ADD,
                Token::SUB,
                Token::DIV,
                Token::MOD,
                Token::EXPONENT,
                Token::LSH,
                Token::RSH,
                Token::URSH,
                Token::ITER_SPREAD,
                Token::INSTANCEOF,
            ],
        );
    }
    if (rules & (RULES_FOLD_CONSTANTS | RULE_SUBSTITUTE_ALT_LATE)) == 0 {
        clear(
            &mut flags,
            &[
                Token::ARRAYLIT,
                Token::MUL,
                Token::BITAND,
                Token::BITOR,
                Token::BITXOR,
                Token::AND,
                Token::OR,
                Token::COALESCE,
            ],
        );
    }
    if (rules & (RULES_FOLD_CONSTANTS | RULE_MINIMIZE_CONDITIONS)) == 0 {
        flags[Token::NOT as usize] &= !TF_MAY_CHANGE;
    }
    if (rules & (RULE_REMOVE_DEAD_CODE | RULE_MINIMIZE_CONDITIONS | RULE_SUBSTITUTE_ALT_EARLY)) == 0
    {
        flags[Token::EXPR_RESULT as usize] &= !TF_MAY_CHANGE;
    }
    if (rules & RULE_REMOVE_DEAD_CODE) == 0 {
        clear(
            &mut flags,
            &[
                Token::VAR,
                Token::TRY,
                Token::ARRAY_PATTERN,
                Token::OBJECT_PATTERN,
                Token::DEFAULT_VALUE,
                Token::COMMA,
            ],
        );
    }
    if (rules & (RULE_OPTIMIZE_LET_CONST | RULE_REMOVE_DEAD_CODE)) == 0 {
        clear(&mut flags, &[Token::LET, Token::CONST]);
    }
    if (rules & (RULE_MINIMIZE_CONDITIONS | RULES_SUBSTITUTE_ALT)) == 0 {
        flags[Token::RETURN as usize] &= !TF_MAY_CHANGE;
    }
    if (rules & RULE_MINIMIZE_CONDITIONS) == 0 || !normalized {
        flags[Token::THROW as usize] &= !TF_MAY_CHANGE;
    }
    if (rules & (RULE_REMOVE_DEAD_CODE | RULE_MINIMIZE_CONDITIONS)) == 0 {
        clear(&mut flags, &[Token::IF, Token::HOOK]);
    }
    if (rules & (RULE_REMOVE_DEAD_CODE | RULE_MINIMIZE_CONDITIONS | RULE_MINIMIZE_EXIT_POINTS)) == 0
    {
        clear(&mut flags, &[Token::FOR, Token::DO]);
    }
    if (rules & (RULE_MINIMIZE_CONDITIONS | RULE_MINIMIZE_EXIT_POINTS)) == 0 {
        flags[Token::WHILE as usize] &= !TF_MAY_CHANGE;
    }
    if (rules & RULE_MINIMIZE_EXIT_POINTS) == 0 {
        clear(
            &mut flags,
            &[Token::FOR_IN, Token::FOR_OF, Token::FOR_AWAIT_OF],
        );
    }
    if (rules & (RULE_REMOVE_DEAD_CODE | RULE_MINIMIZE_EXIT_POINTS)) == 0 {
        clear(&mut flags, &[Token::SWITCH, Token::LABEL]);
    }
    if (rules & (RULE_REMOVE_DEAD_CODE | RULES_FOLD_CONSTANTS)) == 0 {
        clear(
            &mut flags,
            &[
                Token::OPTCHAIN_CALL,
                Token::OPTCHAIN_GETPROP,
                Token::OPTCHAIN_GETELEM,
            ],
        );
    }
    if (rules
        & (RULE_MINIMIZE_EXIT_POINTS
            | RULE_REMOVE_DEAD_CODE
            | RULE_STATEMENT_FUSION
            | RULE_MINIMIZE_CONDITIONS
            | RULE_COLLECT_PROP_ASSIGNS
            | RULE_EXPLOIT_ASSIGNS))
        == 0
    {
        flags[Token::BLOCK as usize] &= !TF_MAY_CHANGE;
    }
    if (rules
        & (RULE_REMOVE_DEAD_CODE
            | RULE_COLLECT_PROP_ASSIGNS
            | RULE_MINIMIZE_EXIT_POINTS
            | RULE_EXPLOIT_ASSIGNS))
        == 0
    {
        clear(&mut flags, &[Token::SCRIPT, Token::MODULE_BODY]);
    }

    for i in 0..256 {
        if sensitive[i] != 0 {
            flags[i] |= TF_SENSITIVE;
        }
        if track_late_clean && LATE_TRIGGER_TOKEN_TABLE[i] != 0 {
            flags[i] |= TF_LATE_TRIGGER;
        }
    }
    for &t in &[Token::BLOCK, Token::SCRIPT, Token::MODULE_BODY] {
        flags[t as usize] |= TF_STMT_CONTAINER;
    }
    for &t in &[Token::FUNCTION, Token::SCRIPT] {
        flags[t as usize] |= TF_NESTED_SCOPE;
    }
    for &t in &[
        Token::ROOT,
        Token::SCRIPT,
        Token::MODULE_BODY,
        Token::BLOCK,
        Token::IF,
        Token::FOR,
        Token::WHILE,
        Token::DO,
        Token::FOR_IN,
        Token::FOR_OF,
        Token::FOR_AWAIT_OF,
        Token::SWITCH,
        Token::SWITCH_BODY,
        Token::CASE,
        Token::DEFAULT_CASE,
        Token::TRY,
        Token::CATCH,
        Token::LABEL,
        Token::WITH,
        Token::CLASS,
        Token::CLASS_MEMBERS,
    ] {
        flags[t as usize] |= TF_MAY_HOLD_STMT;
    }
    flags
}

struct PrescreenCtx<'a> {
    ast: &'a Ast,
    scope_cache: &'a SyntacticScopeCache,
    rules: u16,
    normalized: bool,
    track_late_clean: bool,
    fn_body_skip: bool,
    token_flags: [u8; 256],
    has_script_features: bool,
    script_features: &'a LookupMap<NodeId, u32>,
    /// On Round 2 (`skip_marked_top_level`), top-level statements with non-zero marks already hold
    /// from Round 1, so workers skip re-scanning those statements.
    skip_marked_top_level: bool,
    /// Existing `PeepholeFixpoint` state (when `!force_verify` and marks may already hold from
    /// an earlier round or donor context) so workers skip re-scanning unchanged function bodies
    /// that `FixpointRun::holds()` will already accept.
    existing_marks: Option<&'a StatementTable<u32>>,
    fn_body_stamps: &'a LookupMap<NodeId, DeepFunctionStamp>,
    clocks: &'a [FixpointClock],
    donors: &'a [DonorMode],
    context: u32,
}

impl PrescreenCtx<'_> {
    /// Rust-only (performance divergence): read-only check guaranteeing `FixpointRun::holds()`
    /// will accept `body` in the current traversal (valid because `FixpointRun::start` already
    /// drained pending changes and `fn_body_stamps` captured `recorded_deep_stamp` at record time).
    #[inline]
    fn existing_valid_fn_body(&self, body: NodeId, features: u32) -> bool {
        let Some(marks) = self.existing_marks else {
            return false;
        };
        let mark = marks.get(body);
        if mark == 0 || (mark & MARK_REVISIT) != 0 {
            return false;
        }
        let clock = self.clocks[(mark & MARK_CLOCK) as usize - 1];
        let context_ok = clock.context == self.context
            || match self.donors[clock.context as usize] {
                DonorMode::All => true,
                DonorMode::TransferableOnly => mark & MARK_TRANSFERABLE != 0,
                DonorMode::LateCleanOnly => mark & MARK_LATE_CLEAN != 0,
                DonorMode::LateCleanTransferableOnly => {
                    (mark & (MARK_TRANSFERABLE | MARK_LATE_CLEAN))
                        == (MARK_TRANSFERABLE | MARK_LATE_CLEAN)
                }
                DonorMode::None => false,
            };
        if !context_ok || (self.has_script_features && clock.features != features) {
            return false;
        }
        self.fn_body_stamps
            .get(&body)
            .is_some_and(|&saved| self.scope_cache.recorded_deep_stamp(body) == saved)
    }
}

impl FixpointRun {
    /// Rust-only (performance divergence): scans statements read-only in parallel across `&Ast`
    /// workers before `traverse_full` or large `changed_scope_nodes` batches (`>= 256`), marking
    /// statements proven to trigger zero peephole changes in `PeepholeFixpoint::marks` so the
    /// main-thread traversal skips them in O(1) and Round 2+ reuses the marks directly.
    fn prescreen_parallel(
        &mut self,
        compiler: &mut AbstractCompiler,
        prescreen: PrescreenRules,
        root: NodeId,
        changed_scope_nodes: Option<&[NodeId]>,
        skip_marked_top_level: bool,
    ) {
        let mode = *PRESCREEN_MODE;
        if mode == PrescreenMode::Off {
            return;
        }
        let normalized = compiler.get_life_cycle_stage().is_normalized();
        if (prescreen.flags & RULE_MINIMIZE_EXIT_POINTS) != 0 && !normalized {
            // Let the normal traversal fire MinimizeExitPoints's normalization precondition check.
            return;
        }
        let force_verify = mode == PrescreenMode::Verify || self.verify_fn_body;
        if let Some(nodes) = changed_scope_nodes {
            let min_scopes = if force_verify {
                1
            } else {
                PRESCREEN_MIN_CHANGED_SCOPES
            };
            if nodes.len() < min_scopes {
                return;
            }
        }

        // Precompute per-script feature bitmasks once on the main thread when needed.
        let has_script_features = !self.script_features.is_empty();
        let mut script_features_map: LookupMap<NodeId, u32> = LookupMap::default();
        if has_script_features {
            if root.is_script(compiler) {
                let f = self.features(compiler, Some(root));
                script_features_map.insert(root, f);
            } else {
                let mut child = root.get_first_child(compiler);
                while let Some(c) = child {
                    if c.is_script(compiler) {
                        let f = self.features(compiler, Some(c));
                        script_features_map.insert(c, f);
                    }
                    child = c.get_next(compiler);
                }
            }
        }

        let ast: &Ast = &compiler.ast;
        let mut units: Vec<PrescreenUnit> = Vec::new();
        match changed_scope_nodes {
            None => {
                collect_full_prescreen_units(
                    ast,
                    root,
                    has_script_features,
                    &script_features_map,
                    &mut units,
                );
            }
            Some(nodes) => {
                collect_scope_prescreen_units(
                    ast,
                    nodes,
                    has_script_features,
                    &script_features_map,
                    &mut units,
                );
            }
        }
        if units.is_empty() {
            return;
        }

        let threads = if force_verify {
            parallel_thread_count(units.len(), 2, 8).max(1)
        } else {
            if units.len() < 4 {
                return;
            }
            let t = parallel_thread_count_for_chars(
                units.len(),
                2,
                root_source_chars(ast, root),
                500_000,
                8,
            );
            if t < 2 {
                // On 1 thread, a separate pre-screen pass would double-scan the AST.
                return;
            }
            t
        };

        let token_flags = build_prescreen_token_flags(
            prescreen.flags,
            normalized,
            self.track_late_clean,
            &self.sensitive,
        );
        let scope_cache: &SyntacticScopeCache = &compiler.syntactic_scope_cache;
        let can_reuse_marks = !force_verify && (skip_marked_top_level || self.can_skip_full);
        let ctx = PrescreenCtx {
            ast,
            scope_cache,
            rules: prescreen.flags,
            normalized,
            track_late_clean: self.track_late_clean,
            fn_body_skip: self.fn_body_skip,
            token_flags,
            has_script_features,
            script_features: &script_features_map,
            skip_marked_top_level: skip_marked_top_level && !force_verify,
            existing_marks: can_reuse_marks.then_some(&self.records.marks),
            fn_body_stamps: &self.records.fn_body_stamps,
            clocks: &self.records.clocks,
            donors: &self.donors,
            context: self.context,
        };
        let scope_slice = changed_scope_nodes.unwrap_or(&[]);
        let batches = run_scoped_indexed("peephole-prescreen", threads, &units, |_, unit| {
            let mut out = Vec::new();
            match *unit {
                PrescreenUnit::FullRange {
                    first,
                    count,
                    features,
                } => {
                    let mut cur = Some(first);
                    let mut rem = count;
                    while rem > 0
                        && let Some(stmt) = cur
                    {
                        prescreen_statement::<false>(&ctx, stmt, features, &mut out);
                        cur = stmt.get_next(ctx.ast);
                        rem -= 1;
                    }
                }
                PrescreenUnit::ScopeRange {
                    first,
                    count,
                    features,
                } => {
                    let mut cur = Some(first);
                    let mut rem = count;
                    while rem > 0
                        && let Some(stmt) = cur
                    {
                        if !(ctx.skip_marked_top_level
                            && ctx.existing_marks.is_some_and(|marks| marks.get(stmt) != 0))
                        {
                            prescreen_statement::<true>(&ctx, stmt, features, &mut out);
                        }
                        cur = stmt.get_next(ctx.ast);
                        rem -= 1;
                    }
                }
                PrescreenUnit::ScopeBatch { start, end } => {
                    for &scope_node in &scope_slice[start..end] {
                        let features = if ctx.has_script_features {
                            find_enclosing_script(ctx.ast, scope_node)
                                .and_then(|s| ctx.script_features.get(&s).copied())
                                .unwrap_or(0)
                        } else {
                            0
                        };
                        prescreen_scope_root(&ctx, scope_node, features, &mut out);
                    }
                }
            }
            (!out.is_empty()).then_some(out)
        });

        let (round, flag_round, _) = SyntacticScopeCache::change_clock(compiler);
        let mut last_features = u32::MAX;
        let mut last_clock_idx = 0u32;
        let mut clock_for_features: [(u32, u32); 4] = [(u32::MAX, 0); 4];
        let mut cached_clocks = 0usize;
        let mut total_prescreened = 0u64;
        for worker_results in batches {
            for (_, stmts) in worker_results {
                for item in stmts {
                    let clock_idx = if item.features == last_features {
                        last_clock_idx
                    } else {
                        let mut found = 0u32;
                        for &(f, idx) in &clock_for_features[..cached_clocks] {
                            if f == item.features {
                                found = idx;
                                break;
                            }
                        }
                        let idx = if found != 0 {
                            found
                        } else {
                            let clock = FixpointClock {
                                context: self.context,
                                features: item.features,
                                round,
                                flag_round,
                            };
                            if self.records.clocks.last() != Some(&clock) {
                                if self.records.clocks.len() >= MAX_FIXPOINT_CLOCKS {
                                    break;
                                }
                                self.records.clocks.push(clock);
                            }
                            let idx = self.records.clocks.len() as u32;
                            if cached_clocks < clock_for_features.len() {
                                clock_for_features[cached_clocks] = (item.features, idx);
                                cached_clocks += 1;
                            }
                            idx
                        };
                        last_features = item.features;
                        last_clock_idx = idx;
                        idx
                    };
                    let mark = clock_idx
                        | if item.transferable {
                            MARK_TRANSFERABLE
                        } else {
                            0
                        }
                        | if item.revisit { MARK_REVISIT } else { 0 }
                        | if item.late_clean { MARK_LATE_CLEAN } else { 0 };
                    self.records.marks.set(item.stmt, mark);
                    if item.is_fn_body {
                        let stamp = compiler
                            .syntactic_scope_cache
                            .recorded_deep_stamp(item.stmt);
                        self.records.fn_body_stamps.insert(item.stmt, stamp);
                    }
                    total_prescreened += 1;
                }
            }
        }
        if total_prescreened > 0 {
            self.prescreened += total_prescreened;
            self.can_skip_full = true;
            if mode == PrescreenMode::Verify {
                self.verify = true;
            }
        }
    }
}

/// Source-length threshold for descending into an outer IIFE or wrapper function that may contain
/// nested large IIFEs/functions even when its own top-level statement count is small.
const LARGE_IIFE_SPLIT_CHARS: usize = 16_000;

/// Unwraps unary/assignment wrappers around an IIFE call or large function expression, matching
/// `remove_unused_code/parallel_leaf.rs` patterns (`(function(){})()`, `!function(){}()`,
/// `var x = (function(){})()`, `x = (function(){})()`, `(function(){}).call(...)`, etc.).
fn unwrap_iife_expr(ast: &Ast, mut expr: NodeId) -> NodeId {
    for _ in 0..4 {
        match expr.get_token(ast) {
            Token::NOT | Token::POS | Token::NEG | Token::VOID | Token::BITNOT => {
                let Some(inner) = expr.get_first_child(ast) else {
                    break;
                };
                expr = inner;
            }
            Token::ASSIGN => {
                let Some(rhs) = expr.get_last_child(ast) else {
                    break;
                };
                expr = rhs;
            }
            _ => break,
        }
    }
    expr
}

fn callee_iife_function(ast: &Ast, callee: NodeId) -> Option<NodeId> {
    if callee.is_function(ast) {
        Some(callee)
    } else if callee.is_get_prop(ast) {
        let prop = callee.string_payload(ast)?;
        if *prop == "call" || *prop == "apply" {
            callee.get_first_child(ast).filter(|r| r.is_function(ast))
        } else {
            None
        }
    } else if callee.is_call(ast) {
        callee.get_first_child(ast).filter(|r| r.is_function(ast))
    } else {
        None
    }
}

fn is_large_fn_body(ast: &Ast, f: NodeId, nested: bool) -> Option<NodeId> {
    if !f.is_function(ast) {
        return None;
    }
    let len = f.get_length(ast);
    if len >= LARGE_IIFE_SPLIT_CHARS as i32 {
        return f
            .get_last_child(ast)
            .filter(|b| b.is_block(ast) && b.has_children(ast));
    }
    // Rust-only (performance divergence): inside an already-split IIFE body (`nested == true`),
    // only split nested wrappers >= 16 KB instead of walking 64 statements of tens of thousands
    // of methods serially on the main thread.
    if nested || (len > 0 && len < 2_048) {
        return None;
    }
    let body = f.get_last_child(ast).filter(|b| b.is_block(ast))?;
    if !body.has_children(ast) {
        return None;
    }
    let mut count = 0usize;
    let mut cur = body.get_first_child(ast);
    while let Some(c) = cur {
        count += 1;
        if count > PRESCREEN_STMT_CHUNK {
            return Some(body);
        }
        cur = c.get_next(ast);
    }
    None
}

/// Collects body `BLOCK`s of large IIFEs / UMD factories / top-level functions inside `stmt` so
/// `push_statement_chunks` can split them (including nested large IIFEs) across parallel workers.
/// Returns `true` iff `stmt` contains at least one large function body and was split.
fn collect_large_iife_bodies(ast: &Ast, stmt: NodeId, nested: bool, out: &mut Vec<NodeId>) -> bool {
    let expr = match stmt.get_token(ast) {
        Token::FUNCTION => {
            if let Some(body) = is_large_fn_body(ast, stmt, nested) {
                out.push(body);
                return true;
            }
            return false;
        }
        Token::EXPR_RESULT | Token::RETURN => {
            let Some(e) = stmt.get_first_child(ast) else {
                return false;
            };
            e
        }
        Token::VAR | Token::LET | Token::CONST => {
            let Some(name) = stmt.get_first_child(ast) else {
                return false;
            };
            if name.get_next(ast).is_some() || !name.is_name(ast) {
                return false;
            }
            let Some(init) = name.get_first_child(ast) else {
                return false;
            };
            init
        }
        _ => return false,
    };

    let expr = unwrap_iife_expr(ast, expr);
    if expr.is_function(ast) {
        if let Some(body) = is_large_fn_body(ast, expr, nested) {
            out.push(body);
            return true;
        }
        return false;
    }
    if !expr.is_call(ast) {
        return false;
    }
    let Some(callee) = expr.get_first_child(ast) else {
        return false;
    };
    let callee_fn = callee_iife_function(ast, callee);
    let mut has_large = callee_fn.is_some_and(|f| is_large_fn_body(ast, f, nested).is_some());
    if !has_large {
        let mut arg = callee.get_next(ast);
        while let Some(a) = arg {
            if a.is_function(ast) && is_large_fn_body(ast, a, nested).is_some() {
                has_large = true;
                break;
            }
            arg = a.get_next(ast);
        }
    }
    if !has_large {
        return false;
    }
    // Split every function body inside this IIFE/UMD call (both the large body and any small
    // sibling wrapper function so its statements still get pre-screened).
    if let Some(f) = callee_fn
        && let Some(body) = f.get_last_child(ast).filter(|b| b.is_block(ast))
        && body.has_children(ast)
    {
        out.push(body);
    }
    let mut arg = callee.get_next(ast);
    while let Some(a) = arg {
        if a.is_function(ast)
            && let Some(body) = a.get_last_child(ast).filter(|b| b.is_block(ast))
            && body.has_children(ast)
        {
            out.push(body);
        }
        arg = a.get_next(ast);
    }
    !out.is_empty()
}

fn push_statement_chunks(
    ast: &Ast,
    container: NodeId,
    features: u32,
    full: bool,
    depth: u8,
    units: &mut Vec<PrescreenUnit>,
) {
    let mut chunk_first: Option<NodeId> = None;
    let mut chunk_count = 0usize;
    let mut split_bodies: Vec<NodeId> = Vec::new();
    let flush = |first: &mut Option<NodeId>, count: &mut usize, units: &mut Vec<PrescreenUnit>| {
        if let Some(f) = first.take() {
            units.push(if full {
                PrescreenUnit::FullRange {
                    first: f,
                    count: *count,
                    features,
                }
            } else {
                PrescreenUnit::ScopeRange {
                    first: f,
                    count: *count,
                    features,
                }
            });
            *count = 0;
        }
    };

    let mut cur = container.get_first_child(ast);
    let nested = depth > 0;
    while let Some(node) = cur {
        let next = node.get_next(ast);
        if full && depth < 8 {
            let len = node.get_length(ast);
            if !nested || len <= 0 || len >= LARGE_IIFE_SPLIT_CHARS as i32 {
                split_bodies.clear();
                if collect_large_iife_bodies(ast, node, nested, &mut split_bodies) {
                    flush(&mut chunk_first, &mut chunk_count, units);
                    for &body in &split_bodies {
                        push_statement_chunks(ast, body, features, true, depth + 1, units);
                    }
                    cur = next;
                    continue;
                }
            }
        }
        if chunk_first.is_none() {
            chunk_first = Some(node);
        }
        chunk_count += 1;
        if chunk_count >= PRESCREEN_STMT_CHUNK {
            flush(&mut chunk_first, &mut chunk_count, units);
        }
        cur = next;
    }
    flush(&mut chunk_first, &mut chunk_count, units);
}

fn collect_full_prescreen_units(
    ast: &Ast,
    root: NodeId,
    has_script_features: bool,
    script_features: &LookupMap<NodeId, u32>,
    units: &mut Vec<PrescreenUnit>,
) {
    if is_statement_container(root.get_token(ast)) {
        let features = if has_script_features {
            script_features.get(&root).copied().unwrap_or(0)
        } else {
            0
        };
        push_statement_chunks(ast, root, features, true, 0, units);
        return;
    }
    let mut child = root.get_first_child(ast);
    while let Some(c) = child {
        if is_statement_container(c.get_token(ast)) {
            let features = if has_script_features {
                script_features.get(&c).copied().unwrap_or(0)
            } else {
                0
            };
            push_statement_chunks(ast, c, features, true, 0, units);
        }
        child = c.get_next(ast);
    }
}

fn collect_scope_prescreen_units(
    ast: &Ast,
    nodes: &[NodeId],
    has_script_features: bool,
    script_features: &LookupMap<NodeId, u32>,
    units: &mut Vec<PrescreenUnit>,
) {
    let mut batch_start = 0usize;
    let mut i = 0usize;
    while i < nodes.len() {
        let scope_node = nodes[i];
        let body = if scope_node.is_function(ast) {
            scope_node.get_last_child(ast).filter(|b| b.is_block(ast))
        } else if is_statement_container(scope_node.get_token(ast)) {
            Some(scope_node)
        } else {
            None
        };
        let is_large = body.is_some_and(|b| {
            let len = scope_node.get_length(ast);
            if scope_node.is_function(ast) && len > 0 && len < 2_048 {
                return false;
            }
            let mut count = 0usize;
            let mut c = b.get_first_child(ast);
            while let Some(n) = c {
                count += 1;
                if count > PRESCREEN_STMT_CHUNK {
                    return true;
                }
                c = n.get_next(ast);
            }
            false
        });
        if is_large {
            if batch_start < i {
                push_scope_batches(batch_start, i, units);
            }
            let features = if has_script_features {
                find_enclosing_script(ast, scope_node)
                    .and_then(|s| script_features.get(&s).copied())
                    .unwrap_or(0)
            } else {
                0
            };
            push_statement_chunks(ast, body.unwrap(), features, false, 0, units);
            i += 1;
            batch_start = i;
        } else {
            i += 1;
        }
    }
    if batch_start < nodes.len() {
        push_scope_batches(batch_start, nodes.len(), units);
    }
}

fn push_scope_batches(mut start: usize, end: usize, units: &mut Vec<PrescreenUnit>) {
    while start < end {
        let next = (start + PRESCREEN_SCOPE_CHUNK).min(end);
        units.push(PrescreenUnit::ScopeBatch { start, end: next });
        start = next;
    }
}

fn prescreen_scope_root(
    ctx: &PrescreenCtx<'_>,
    scope_node: NodeId,
    features: u32,
    out: &mut Vec<CleanStmt>,
) {
    match scope_node.get_token(ctx.ast) {
        Token::FUNCTION => {
            let Some(body) = scope_node
                .get_last_child(ctx.ast)
                .filter(|b| b.is_block(ctx.ast))
            else {
                return;
            };
            if ctx.fn_body_skip && !ctx.skip_marked_top_level {
                prescreen_function_body::<true>(ctx, body, features, out);
                return;
            }
            let mut cur = body.get_first_child(ctx.ast);
            while let Some(stmt) = cur {
                if !(ctx.skip_marked_top_level
                    && ctx.existing_marks.is_some_and(|marks| marks.get(stmt) != 0))
                {
                    prescreen_statement::<true>(ctx, stmt, features, out);
                }
                cur = stmt.get_next(ctx.ast);
            }
        }
        t if is_statement_container(t) => {
            let mut cur = scope_node.get_first_child(ctx.ast);
            while let Some(stmt) = cur {
                if !(ctx.skip_marked_top_level
                    && ctx.existing_marks.is_some_and(|marks| marks.get(stmt) != 0))
                {
                    prescreen_statement::<true>(ctx, stmt, features, out);
                }
                cur = stmt.get_next(ctx.ast);
            }
        }
        _ => {}
    }
}

/// Rust-only (performance divergence): prescreens a `FUNCTION` body `BLOCK` and records a
/// `CleanStmt` for `body` itself when it contains no nested `FUNCTION`, every child statement is
/// clean, and `body` itself triggers no block-level optimization (`node_may_change`).
fn prescreen_function_body<const STOP_AT_NESTED_SCOPE: bool>(
    ctx: &PrescreenCtx<'_>,
    body: NodeId,
    features: u32,
    out: &mut Vec<CleanStmt>,
) {
    if ctx.fn_body_skip && ctx.existing_valid_fn_body(body, features) {
        return;
    }
    let start_len = out.len();
    let mut clean_below = true;
    let mut nested_fn_below = false;
    let mut late_clean = true;
    let mut cur = body.get_first_child(ctx.ast);
    while let Some(stmt) = cur {
        let status = prescreen_statement::<STOP_AT_NESTED_SCOPE>(ctx, stmt, features, out);
        clean_below &= status.clean;
        nested_fn_below |= status.has_nested_fn;
        late_clean &= status.late_clean;
        cur = stmt.get_next(ctx.ast);
    }
    if ctx.fn_body_skip
        && !nested_fn_below
        && clean_below
        && !node_may_change(ctx, body, Token::BLOCK)
    {
        // Truncate redundant inner statement marks: `body` itself will be skipped in O(1) on
        // the main thread, avoiding unnecessary per-statement merge writes.
        out.truncate(start_len);
        out.push(CleanStmt {
            stmt: body,
            features,
            revisit: false,
            transferable: true,
            late_clean: ctx.track_late_clean && late_clean,
            is_fn_body: true,
        });
    }
}

/// Prescreens a `Token::FUNCTION` node during a full traversal (`STOP_AT_NESTED_SCOPE == false`):
/// walks `NAME`/`PARAM_LIST` (in case a default parameter holds a nested function) and prescreens
/// its body `BLOCK` via `prescreen_function_body`.
fn prescreen_function_node(
    ctx: &PrescreenCtx<'_>,
    fn_node: NodeId,
    features: u32,
    out: &mut Vec<CleanStmt>,
) {
    let mut child = fn_node.get_first_child(ctx.ast);
    while let Some(c) = child {
        let next = c.get_next(ctx.ast);
        if next.is_none() && c.is_block(ctx.ast) {
            prescreen_function_body::<false>(ctx, c, features, out);
        } else if c.has_children(ctx.ast) {
            prescreen_expr_or_subnode::<false>(ctx, c, features, out);
        }
        child = next;
    }
}

#[derive(Clone, Copy)]
struct SubtreeStatus {
    /// True iff no node in this subtree may trigger an AST change, diagnostic, or script feature.
    clean: bool,
    /// True iff this subtree contains any `fixpoint_context_tokens` or `FUNCTION`.
    sensitive: bool,
    /// True iff this subtree contains a nested `FUNCTION` or `SCRIPT` change scope.
    has_nested_fn: bool,
    /// True iff this subtree contains no `late`-only peephole triggers.
    late_clean: bool,
}

fn prescreen_statement<const STOP_AT_NESTED_SCOPE: bool>(
    ctx: &PrescreenCtx<'_>,
    stmt: NodeId,
    features: u32,
    out: &mut Vec<CleanStmt>,
) -> SubtreeStatus {
    let token = stmt.get_token(ctx.ast);
    let flags = ctx.token_flags[token as usize & 0xff];
    if (flags & TF_NESTED_SCOPE) != 0 {
        if !STOP_AT_NESTED_SCOPE && token == Token::FUNCTION {
            prescreen_function_node(ctx, stmt, features, out);
        }
        return SubtreeStatus {
            clean: false,
            sensitive: true,
            has_nested_fn: true,
            late_clean: false,
        };
    }
    let self_sensitive = (flags & TF_SENSITIVE) != 0;
    let child_in_block = (flags & TF_STMT_CONTAINER) != 0;

    let mut clean_below = true;
    let mut sensitive_below = false;
    let mut nested_fn_below = false;
    let mut late_clean =
        (flags & TF_LATE_TRIGGER) == 0 || !node_has_late_only_trigger(ctx.ast, stmt, token);

    let mut child = stmt.get_first_child(ctx.ast);
    while let Some(c) = child {
        let next = c.get_next(ctx.ast);
        if !child_in_block && !c.has_children(ctx.ast) {
            let c_flags = ctx.token_flags[c.get_token(ctx.ast) as usize & 0xff];
            if (c_flags & (TF_SENSITIVE | TF_MAY_CHANGE | TF_LATE_TRIGGER | TF_NESTED_SCOPE)) == 0 {
                child = next;
                continue;
            }
        }
        let status = if child_in_block {
            prescreen_statement::<STOP_AT_NESTED_SCOPE>(ctx, c, features, out)
        } else {
            prescreen_expr_or_subnode::<STOP_AT_NESTED_SCOPE>(ctx, c, features, out)
        };
        clean_below &= status.clean;
        sensitive_below |= status.sensitive;
        nested_fn_below |= status.has_nested_fn;
        late_clean &= status.late_clean;
        child = next;
    }

    if clean_below {
        if !sensitive_below {
            if self_sensitive {
                // Every node below `stmt` is clean and non-sensitive; `MARK_REVISIT` skips
                // traversing the children and still visits `stmt` itself on the main thread.
                out.push(CleanStmt {
                    stmt,
                    features,
                    revisit: true,
                    transferable: true,
                    late_clean: ctx.track_late_clean && late_clean,
                    is_fn_body: false,
                });
                let self_clean = ctx.fn_body_skip
                    && ((flags & TF_MAY_CHANGE) == 0 || !node_may_change(ctx, stmt, token));
                return SubtreeStatus {
                    clean: self_clean,
                    sensitive: true,
                    has_nested_fn: false,
                    late_clean,
                };
            }
            let self_may_change = (flags & TF_MAY_CHANGE) != 0 && node_may_change(ctx, stmt, token);
            if !self_may_change {
                // Keep inner statement marks so later rounds/passes skip unchanged statements even
                // if a sibling inside this compound statement is later edited.
                out.push(CleanStmt {
                    stmt,
                    features,
                    revisit: false,
                    transferable: true,
                    late_clean: ctx.track_late_clean && late_clean,
                    is_fn_body: false,
                });
                return SubtreeStatus {
                    clean: true,
                    sensitive: false,
                    has_nested_fn: false,
                    late_clean,
                };
            }
        } else if ctx.fn_body_skip && !nested_fn_below {
            // `sensitive_below` blocks marking `stmt` itself, but an enclosing function body
            // `BLOCK` seals intra-function context tokens (RETURN/THROW/LABEL/SWITCH/LET/CONST),
            // so propagate `clean` up to `prescreen_function_body`.
            let self_clean = (flags & TF_MAY_CHANGE) == 0 || !node_may_change(ctx, stmt, token);
            return SubtreeStatus {
                clean: self_clean,
                sensitive: true,
                has_nested_fn: false,
                late_clean,
            };
        }
    }

    SubtreeStatus {
        clean: false,
        sensitive: self_sensitive || sensitive_below,
        has_nested_fn: nested_fn_below,
        late_clean,
    }
}

fn prescreen_expr_or_subnode<const STOP_AT_NESTED_SCOPE: bool>(
    ctx: &PrescreenCtx<'_>,
    n: NodeId,
    features: u32,
    out: &mut Vec<CleanStmt>,
) -> SubtreeStatus {
    let token = n.get_token(ctx.ast);
    let flags = ctx.token_flags[token as usize & 0xff];
    if (flags & TF_NESTED_SCOPE) != 0 {
        if !STOP_AT_NESTED_SCOPE && token == Token::FUNCTION {
            prescreen_function_node(ctx, n, features, out);
        }
        return SubtreeStatus {
            clean: false,
            sensitive: true,
            has_nested_fn: true,
            late_clean: false,
        };
    }

    let first_child = n.get_first_child(ctx.ast);
    if first_child.is_none() {
        if (flags & (TF_SENSITIVE | TF_MAY_CHANGE | TF_LATE_TRIGGER)) == 0 {
            return SubtreeStatus {
                clean: true,
                sensitive: false,
                has_nested_fn: false,
                late_clean: true,
            };
        }
        let sensitive = (flags & TF_SENSITIVE) != 0;
        let late_clean =
            (flags & TF_LATE_TRIGGER) == 0 || !node_has_late_only_trigger(ctx.ast, n, token);
        let clean = (flags & TF_MAY_CHANGE) == 0 || !node_may_change(ctx, n, token);
        return SubtreeStatus {
            clean,
            sensitive,
            has_nested_fn: false,
            late_clean,
        };
    }

    let self_sensitive = (flags & TF_SENSITIVE) != 0;
    let can_abort = STOP_AT_NESTED_SCOPE && (flags & TF_MAY_HOLD_STMT) == 0;
    if can_abort
        && (self_sensitive || ((flags & TF_MAY_CHANGE) != 0 && node_may_change(ctx, n, token)))
    {
        return SubtreeStatus {
            clean: false,
            sensitive: true,
            has_nested_fn: true,
            late_clean: false,
        };
    }

    let child_in_block = (flags & TF_STMT_CONTAINER) != 0;
    let mut clean_below = true;
    let mut sensitive = self_sensitive;
    let mut has_nested_fn = false;
    let mut late_clean =
        (flags & TF_LATE_TRIGGER) == 0 || !node_has_late_only_trigger(ctx.ast, n, token);

    let mut child = first_child;
    while let Some(c) = child {
        let next = c.get_next(ctx.ast);
        if !child_in_block && !c.has_children(ctx.ast) {
            let c_flags = ctx.token_flags[c.get_token(ctx.ast) as usize & 0xff];
            if (c_flags & (TF_SENSITIVE | TF_MAY_CHANGE | TF_LATE_TRIGGER | TF_NESTED_SCOPE)) == 0 {
                child = next;
                continue;
            }
        }
        let status = if child_in_block {
            prescreen_statement::<STOP_AT_NESTED_SCOPE>(ctx, c, features, out)
        } else {
            prescreen_expr_or_subnode::<STOP_AT_NESTED_SCOPE>(ctx, c, features, out)
        };
        if can_abort && (!status.clean || status.sensitive) {
            return SubtreeStatus {
                clean: false,
                sensitive: true,
                has_nested_fn: true,
                late_clean: false,
            };
        }
        clean_below &= status.clean;
        sensitive |= status.sensitive;
        has_nested_fn |= status.has_nested_fn;
        late_clean &= status.late_clean;
        child = next;
    }

    let clean = !has_nested_fn
        && (!sensitive || ctx.fn_body_skip)
        && clean_below
        && (can_abort || (flags & TF_MAY_CHANGE) == 0 || !node_may_change(ctx, n, token));
    SubtreeStatus {
        clean,
        sensitive,
        has_nested_fn,
        late_clean,
    }
}

/// Returns `true` iff `n` is guaranteed to have `ValueType::UNDETERMINED`, no known number/string/
/// bigint/boolean value, `NodeUtil::is_nan == false`, and is not a literal or compound operator.
#[inline]
fn is_opaque_expr(ast: &Ast, n: NodeId) -> bool {
    match n.get_token(ast) {
        Token::NAME => n.string_payload(ast).is_some_and(|s| {
            let u = s.as_units();
            if u.is_empty() {
                return true;
            }
            match u[0] as u8 {
                b'u' => *s != "undefined",
                b'N' => *s != "NaN",
                b'I' => *s != "Infinity",
                _ => true,
            }
        }),
        Token::GETPROP => n
            .string_payload(ast)
            .is_some_and(|p| p.as_units().first() != Some(&(b'N' as u16)) || *p != "NaN"),
        Token::GETELEM | Token::CALL | Token::THIS => true,
        _ => false,
    }
}

/// `Ast::new_number` / `NodeId::set_double` enforce `!x.is_nan()` and `JSCompDoubles::is_positive(x)`
/// on every `Token::NUMBER` node, so checking `is_number` avoids a `HashMap` lookup in `get_double`.
#[inline]
fn is_non_nan_number(ast: &Ast, n: NodeId) -> bool {
    n.is_number(ast)
}

#[inline]
fn is_neg_non_nan_number(ast: &Ast, n: NodeId) -> bool {
    n.is_neg(ast) && n.get_first_child(ast).is_some_and(|c| c.is_number(ast))
}

/// Returns `true` iff `n` is `-k` with finite `k > 0.0`, so `NodeUtil::number_node(-k)` builds an
/// equivalent `NEG(NUMBER(k))` node and `try_convert_to_number` leaves `n` untouched.
#[inline]
fn is_neg_positive_finite_number(ast: &Ast, n: NodeId) -> bool {
    n.is_neg(ast)
        && n.get_first_child(ast).is_some_and(|c| {
            c.is_number(ast) && {
                let v = c.get_double(ast);
                v > 0.0 && v.is_finite()
            }
        })
}

#[inline]
fn is_const_number_no_convert(ast: &Ast, n: NodeId) -> bool {
    n.is_number(ast) || is_neg_positive_finite_number(ast, n)
}

#[inline]
fn is_non_zero_const_number(ast: &Ast, n: NodeId) -> bool {
    (n.is_number(ast) && n.get_double(ast) != 0.0) || is_neg_positive_finite_number(ast, n)
}

#[inline]
fn is_non_one_const_number(ast: &Ast, n: NodeId) -> bool {
    (n.is_number(ast) && n.get_double(ast) != 1.0) || is_neg_positive_finite_number(ast, n)
}

/// Returns `true` iff `n` is an opaque expression whose `PeepholeFoldConstants::is_numeric` is
/// guaranteed `false` regardless of `PeepholeFoldConstants::should_use_types`, so `0`/`1`
/// algebraic identities (`x + 0`, `x - 0`, `x * 1`, `x / 1`) cannot fire and `NodeId::get_double`
/// need not be queried on the constant operand.
#[inline]
fn is_non_numeric_opaque_expr(ast: &Ast, n: NodeId) -> bool {
    is_opaque_expr(ast, n) && !n.has_color(ast)
}

/// Returns `true` iff `n` is a non-constant numeric/bitwise operator expression with
/// `ValueType::NUMBER`, `NodeUtil::is_nan == false`, and `None`/`UNKNOWN` static value.
#[inline]
fn is_non_const_arith_expr(ast: &Ast, n: NodeId) -> bool {
    match n.get_token(ast) {
        Token::SUB
        | Token::MUL
        | Token::MOD
        | Token::BITAND
        | Token::BITOR
        | Token::BITXOR
        | Token::LSH
        | Token::RSH
        | Token::URSH
        | Token::EXPONENT
        | Token::INC
        | Token::DEC => true,
        // Exclude `0 / 0` which `NodeUtil::is_nan` recognizes as NaN.
        Token::DIV => !n
            .get_first_child(ast)
            .is_some_and(|l| l.is_number(ast) && l.get_double(ast) == 0.0),
        _ => false,
    }
}

#[inline]
fn is_arith_operand_unknown(ast: &Ast, n: NodeId) -> bool {
    is_opaque_expr(ast, n) || is_non_const_arith_expr(ast, n) || n.is_add(ast)
}

#[inline]
fn is_non_nan_primitive(ast: &Ast, n: NodeId) -> bool {
    match n.get_token(ast) {
        Token::NUMBER | Token::STRINGLIT | Token::NULL | Token::TRUE | Token::FALSE => true,
        Token::VOID => n
            .get_first_child(ast)
            .is_some_and(|c| c.is_number(ast) && c.get_double(ast) == 0.0),
        Token::NOT => n
            .get_first_child(ast)
            .is_some_and(|c| c.is_number(ast) && matches!(c.get_double(ast), 0.0 | 1.0)),
        Token::NEG => is_neg_non_nan_number(ast, n),
        _ => false,
    }
}

/// Pure `&Ast` conservative check guaranteeing `AstAnalyzer::check_assignment_for_change_state`
/// returns `true`: rejects property writes on local/literal roots such as `(new PureCtor()).p = x`
/// or `({}).p = x`, which `AstAnalyzer::may_have_side_effects` considers side-effect-free.
#[inline]
fn assign_definitely_has_side_effects(ast: &Ast, n: NodeId) -> bool {
    if !NodeUtil::is_assignment_op(ast, n) {
        return false;
    }
    let Some(target) = n.get_first_child(ast) else {
        return false;
    };
    match target.get_token(ast) {
        Token::NAME => true,
        Token::GETPROP | Token::GETELEM => {
            let mut cur = target.get_first_child(ast);
            while let Some(c) = cur {
                match c.get_token(ast) {
                    Token::THIS => return true,
                    Token::NAME => {
                        return c.string_payload(ast).is_some_and(|s| {
                            let first = s.as_units().first().copied().unwrap_or(0) as u8;
                            match first {
                                b'u' => *s != "undefined",
                                b'N' => *s != "NaN",
                                b'I' => *s != "Infinity",
                                _ => true,
                            }
                        });
                    }
                    Token::CALL => return call_definitely_has_side_effects(ast, c),
                    Token::GETPROP | Token::GETELEM => cur = c.get_first_child(ast),
                    _ => return false,
                }
            }
            false
        }
        _ => false,
    }
}

/// Pure `&Ast` conservative check guaranteeing `AstAnalyzer::function_call_has_side_effects == true`.
#[inline]
fn call_definitely_has_side_effects(ast: &Ast, call: NodeId) -> bool {
    // Rust-only (performance divergence): read `SIDE_EFFECT_FLAGS` once instead of up to three
    // separate property lookups.
    let se_flags = call.get_side_effect_flags(ast);
    if se_flags == SideEffectFlags::NO_SIDE_EFFECTS {
        return false;
    }
    if (se_flags & !SideEffectFlags::MUTATES_ARGUMENTS) == SideEffectFlags::NO_SIDE_EFFECTS
        && NodeUtil::all_args_unescaped_local(ast, call)
    {
        return false;
    }
    let Some(callee) = call.get_first_child(ast) else {
        return false;
    };
    match callee.get_token(ast) {
        Token::NAME => callee.string_payload(ast).is_some_and(|s| {
            !matches!(
                s.as_units().first().copied().unwrap_or(0) as u8,
                b'O' | b'A' | b'S' | b'N' | b'B' | b'R' | b'E'
            ) || (*s != "Object"
                && *s != "Array"
                && *s != "String"
                && *s != "Number"
                && *s != "BigInt"
                && *s != "Boolean"
                && *s != "RegExp"
                && *s != "Error"
                && *s != "Symbol")
        }),
        Token::GETPROP | Token::OPTCHAIN_GETPROP => {
            let Some(method) = callee.string_payload(ast) else {
                return false;
            };
            if matches!(
                method.as_units().first().copied().unwrap_or(0) as u8,
                b'e' | b'm' | b'r' | b's' | b't' | b'v'
            ) && (*method == "valueOf"
                || *method == "toString"
                || *method == "test"
                || *method == "exec"
                || *method == "match"
                || *method == "replace"
                || *method == "search"
                || *method == "split")
            {
                return false;
            }
            let Some(recv) = callee.get_first_child(ast) else {
                return false;
            };
            if (se_flags & !SideEffectFlags::MUTATES_THIS) == SideEffectFlags::NO_SIDE_EFFECTS
                && NodeUtil::evaluates_to_local_value(ast, recv)
            {
                return false;
            }
            !(recv.is_name(ast) && recv.string_payload(ast).is_some_and(|s| *s == "Math"))
        }
        _ => true,
    }
}

/// Pure `&Ast` conservative check guaranteeing `AstAnalyzer::constructor_call_has_side_effects == true`.
#[inline]
fn new_definitely_has_side_effects(ast: &Ast, new_node: NodeId) -> bool {
    let se_flags = new_node.get_side_effect_flags(ast);
    if se_flags == SideEffectFlags::NO_SIDE_EFFECTS {
        return false;
    }
    if (se_flags & !SideEffectFlags::MUTATES_ARGUMENTS) == SideEffectFlags::NO_SIDE_EFFECTS
        && NodeUtil::all_args_unescaped_local(ast, new_node)
    {
        return false;
    }
    let Some(callee) = new_node.get_first_child(ast) else {
        return false;
    };
    if !callee.is_name(ast) {
        return true;
    }
    callee.string_payload(ast).is_some_and(|s| {
        *s != "Array"
            && *s != "Date"
            && *s != "Error"
            && *s != "Object"
            && *s != "RegExp"
            && *s != "XMLHttpRequest"
    })
}

/// Fast conservative check guaranteeing `!compiler.are_nodes_equal_for_inlining(a, b)`
/// (since `is_equivalent_to_typed` is strictly stricter than `is_equivalent_to`).
#[inline]
fn nodes_definitely_not_equal(ast: &Ast, a: NodeId, b: NodeId) -> bool {
    let ta = a.get_token(ast);
    if ta != b.get_token(ast) {
        return true;
    }
    match ta {
        Token::NUMBER => a.get_double(ast).to_bits() != b.get_double(ast).to_bits(),
        Token::NAME | Token::STRINGLIT | Token::GETPROP => {
            a.string_payload(ast) != b.string_payload(ast) || !a.is_equivalent_to(ast, b)
        }
        _ => !a.is_equivalent_to(ast, b),
    }
}

/// Pure `&Ast` conservative check guaranteeing both `AstAnalyzer::node_type_may_have_side_effects`
/// and `AstAnalyzer::may_have_side_effects` return `true` for expression `n`.
#[inline]
fn is_definitely_side_effectful_leaf(ast: &Ast, n: NodeId) -> bool {
    let t = n.get_token(ast);
    assign_definitely_has_side_effects(ast, n)
        || matches!(
            t,
            Token::INC
                | Token::DEC
                | Token::DELPROP
                | Token::AWAIT
                | Token::YIELD
                | Token::THROW
                | Token::DYNAMIC_IMPORT
        )
        || (t == Token::CALL && call_definitely_has_side_effects(ast, n))
        || (t == Token::NEW && new_definitely_has_side_effects(ast, n))
}

/// Pure `&Ast` conservative check guaranteeing both:
/// 1. `PeepholeRemoveDeadCode::try_simplify_unused_result` leaves `n` at a fixed point (assuming
///    `has_fixed_point_parent(n)` is true), and
/// 2. `AstAnalyzer::may_have_side_effects(n)` returns `true`.
///
/// When `rdc_active` is `true` and `n` is in a bottom-up `clean_below` subtree, any `Token::COMMA`
/// node already proved its left operand satisfies this predicate in `node_may_change(COMMA)`, so
/// left-leaning `StatementFusion` comma chains are verified in O(1) per node with unbounded depth.
fn is_fixed_point_unused_expr(ast: &Ast, n: NodeId, depth: u8, rdc_active: bool) -> bool {
    if is_definitely_side_effectful_leaf(ast, n) {
        return true;
    }
    if depth == 0 {
        return false;
    }
    match n.get_token(ast) {
        Token::COMMA => {
            let Some(left) = n.get_first_child(ast) else {
                return false;
            };
            let Some(right) = left.get_next(ast) else {
                return false;
            };
            if rdc_active {
                is_fixed_point_unused_expr(ast, right, depth - 1, true)
            } else {
                is_fixed_point_unused_expr(ast, left, depth - 1, false)
                    && is_fixed_point_unused_expr(ast, right, depth - 1, false)
            }
        }
        Token::AND | Token::OR => {
            let Some(right) = n.get_last_child(ast) else {
                return false;
            };
            is_fixed_point_unused_expr(ast, right, depth - 1, rdc_active)
        }
        Token::HOOK => {
            let Some(cond) = n.get_first_child(ast) else {
                return false;
            };
            let Some(then_node) = cond.get_next(ast) else {
                return false;
            };
            let Some(else_node) = then_node.get_next(ast) else {
                return false;
            };
            is_fixed_point_unused_expr(ast, then_node, depth - 1, rdc_active)
                && is_fixed_point_unused_expr(ast, else_node, depth - 1, rdc_active)
        }
        _ => false,
    }
}

/// Pure `&Ast` conservative check guaranteeing `AstAnalyzer::may_have_side_effects(stmt) == true`
/// (independent of `assume_getters_are_pure` or `accessor_summary`).
/// When `rdc_active` is `true` inside a `clean_below` subtree, any child `EXPR_RESULT` or `IF`
/// already passed `node_may_change` under `RULE_REMOVE_DEAD_CODE`, proving it has side effects.
fn stmt_definitely_has_side_effects(ast: &Ast, stmt: NodeId, depth: u8, rdc_active: bool) -> bool {
    match stmt.get_token(ast) {
        Token::THROW
        | Token::VAR
        | Token::LET
        | Token::CONST
        | Token::EXPORT
        | Token::FOR_IN
        | Token::FOR_OF
        | Token::FOR_AWAIT_OF
        | Token::RETURN
        | Token::BREAK
        | Token::CONTINUE
        | Token::DEBUGGER
        | Token::WITH
        | Token::WHILE
        | Token::DO
        | Token::FOR
        | Token::LABEL => true,
        Token::FUNCTION => NodeUtil::is_function_declaration(ast, stmt),
        Token::CLASS => NodeUtil::is_class_declaration(ast, stmt),
        Token::EXPR_RESULT => {
            rdc_active
                || stmt
                    .get_first_child(ast)
                    .is_some_and(|e| expr_definitely_has_side_effects(ast, e, depth))
        }
        Token::BLOCK => {
            if depth == 0 {
                return false;
            }
            let mut c = stmt.get_first_child(ast);
            while let Some(child) = c {
                if stmt_definitely_has_side_effects(ast, child, depth - 1, rdc_active) {
                    return true;
                }
                c = child.get_next(ast);
            }
            false
        }
        Token::IF => {
            if rdc_active {
                return true;
            }
            if depth == 0 {
                return false;
            }
            let Some(cond) = stmt.get_first_child(ast) else {
                return false;
            };
            let Some(then_body) = cond.get_next(ast) else {
                return false;
            };
            if stmt_definitely_has_side_effects(ast, then_body, depth - 1, rdc_active) {
                return true;
            }
            if let Some(else_body) = then_body.get_next(ast)
                && stmt_definitely_has_side_effects(ast, else_body, depth - 1, rdc_active)
            {
                return true;
            }
            expr_definitely_has_side_effects(ast, cond, depth - 1)
        }
        _ => false,
    }
}

fn expr_definitely_has_side_effects(ast: &Ast, expr: NodeId, depth: u8) -> bool {
    if is_definitely_side_effectful_leaf(ast, expr) {
        return true;
    }
    if depth == 0 {
        return false;
    }
    match expr.get_token(ast) {
        Token::AND | Token::OR | Token::COMMA | Token::COALESCE | Token::HOOK => {
            let mut c = expr.get_first_child(ast);
            while let Some(child) = c {
                if expr_definitely_has_side_effects(ast, child, depth - 1) {
                    return true;
                }
                c = child.get_next(ast);
            }
            false
        }
        _ => false,
    }
}

/// Like `is_clean_condition_leaf`, but excludes `EQ`/`NE`/`SHEQ`/`SHNE` whose negation has cost 0
/// (`!=`, `==`, `!==`, `===`), so `NOT(n)` has `positive.length == 1 <= negative.length` and is
/// left unchanged by `MinimizedCondition` under `PREFER_UNNEGATED`.
#[inline]
fn is_clean_non_complementable_condition_leaf(ast: &Ast, n: NodeId) -> bool {
    is_opaque_expr(ast, n)
        || matches!(
            n.get_token(ast),
            Token::LT
                | Token::GT
                | Token::LE
                | Token::GE
                | Token::IN
                | Token::INSTANCEOF
                | Token::BITAND
                | Token::BITOR
                | Token::BITXOR
                | Token::ADD
                | Token::SUB
                | Token::MUL
                | Token::DIV
                | Token::MOD
                | Token::LSH
                | Token::RSH
                | Token::URSH
                | Token::OPTCHAIN_GETPROP
                | Token::OPTCHAIN_GETELEM
                | Token::OPTCHAIN_CALL
                | Token::INC
                | Token::DEC
        )
}

/// Pure `&Ast` predicate guaranteeing that `n` as a condition expression:
/// 1. has `NodeUtil::get_boolean_value(ast, n) == Tri::UNKNOWN`,
/// 2. has `NodeUtil::is_literal_value(ast, n, true) == false`,
/// 3. is left untouched by `PeepholeMinimizeConditions::perform_condition_substitutions`, and
/// 4. produces an unchanged non-`NOT` `MeasuredNode` (with `positive.length == 0`) under both
///    `PREFER_UNNEGATED` and `ALLOW_LEADING_NOT` in `MinimizedCondition`.
#[inline]
fn is_clean_condition_leaf(ast: &Ast, n: NodeId) -> bool {
    is_clean_non_complementable_condition_leaf(ast, n)
        || matches!(
            n.get_token(ast),
            Token::EQ | Token::NE | Token::SHEQ | Token::SHNE
        )
}

fn is_clean_condition(ast: &Ast, n: NodeId, depth: u8) -> bool {
    if is_clean_condition_leaf(ast, n) {
        return true;
    }
    if depth == 0 {
        return false;
    }
    match n.get_token(ast) {
        Token::AND => {
            let Some(left) = n.get_first_child(ast) else {
                return false;
            };
            let Some(right) = left.get_next(ast) else {
                return false;
            };
            !left.is_or(ast)
                && !right.is_or(ast)
                && is_clean_condition(ast, left, depth - 1)
                && is_clean_condition(ast, right, depth - 1)
        }
        Token::OR => {
            let Some(left) = n.get_first_child(ast) else {
                return false;
            };
            let Some(right) = left.get_next(ast) else {
                return false;
            };
            is_clean_condition(ast, left, depth - 1) && is_clean_condition(ast, right, depth - 1)
        }
        _ => false,
    }
}

/// Like `is_clean_condition`, but also accepts `!x` where `x` is non-complementable: valid in
/// `PREFER_UNNEGATED` contexts (`WHILE`, `FOR`, `DO`, `IF` without `else`, or when
/// `RULE_MINIMIZE_CONDITIONS` is inactive).
#[inline]
fn is_clean_condition_allow_not(ast: &Ast, n: NodeId, depth: u8) -> bool {
    is_clean_condition(ast, n, depth)
        || (n.is_not(ast)
            && n.get_first_child(ast)
                .is_some_and(|inner| is_clean_non_complementable_condition_leaf(ast, inner)))
}

/// Pure `&Ast` conservative check guaranteeing `NodeUtil::get_boolean_value(ast, n) == Tri::UNKNOWN`.
fn has_unknown_boolean_value(ast: &Ast, n: NodeId, depth: u8) -> bool {
    if is_clean_condition_leaf(ast, n) {
        return true;
    }
    if depth == 0 {
        return false;
    }
    match n.get_token(ast) {
        Token::NOT => n
            .get_first_child(ast)
            .is_some_and(|c| has_unknown_boolean_value(ast, c, depth - 1)),
        Token::AND | Token::OR | Token::COALESCE => {
            let Some(left) = n.get_first_child(ast) else {
                return false;
            };
            let Some(right) = left.get_next(ast) else {
                return false;
            };
            has_unknown_boolean_value(ast, left, depth - 1)
                && has_unknown_boolean_value(ast, right, depth - 1)
        }
        Token::HOOK => {
            let Some(cond) = n.get_first_child(ast) else {
                return false;
            };
            let Some(then_node) = cond.get_next(ast) else {
                return false;
            };
            let Some(else_node) = then_node.get_next(ast) else {
                return false;
            };
            has_unknown_boolean_value(ast, then_node, depth - 1)
                || has_unknown_boolean_value(ast, else_node, depth - 1)
        }
        Token::ASSIGN | Token::COMMA => n
            .get_last_child(ast)
            .is_some_and(|r| has_unknown_boolean_value(ast, r, depth - 1)),
        Token::BITNOT | Token::POS | Token::NEG => n
            .get_first_child(ast)
            .is_some_and(|c| is_arith_operand_unknown(ast, c)),
        Token::ASSIGN_ADD
        | Token::ASSIGN_SUB
        | Token::ASSIGN_MUL
        | Token::ASSIGN_DIV
        | Token::ASSIGN_MOD
        | Token::ASSIGN_BITAND
        | Token::ASSIGN_BITOR
        | Token::ASSIGN_BITXOR
        | Token::ASSIGN_LSH
        | Token::ASSIGN_RSH
        | Token::ASSIGN_URSH
        | Token::ASSIGN_EXPONENT => true,
        _ => false,
    }
}

/// Pure `&Ast` conservative check guaranteeing that `EXPR_RESULT(expr)` is left untouched by both
/// `PeepholeMinimizeConditions::perform_condition_substitutions` and `try_minimize_expr_result`
/// (producing a non-`NOT`, unchanged `MeasuredNode` with `positive.length <= negative.length`).
fn is_safe_expr_result_for_min_cond(ast: &Ast, expr: NodeId, depth: u8, rdc_active: bool) -> bool {
    if is_definitely_side_effectful_leaf(ast, expr) {
        return true;
    }
    if depth == 0 {
        return false;
    }
    match expr.get_token(ast) {
        Token::COMMA => {
            let Some(right) = expr.get_last_child(ast) else {
                return false;
            };
            (rdc_active || is_fixed_point_unused_expr(ast, expr, 8, false))
                && is_safe_expr_result_for_min_cond(ast, right, depth - 1, rdc_active)
        }
        Token::HOOK => {
            let Some(cond) = expr.get_first_child(ast) else {
                return false;
            };
            let Some(then_node) = cond.get_next(ast) else {
                return false;
            };
            let Some(else_node) = then_node.get_next(ast) else {
                return false;
            };
            (rdc_active
                || (is_fixed_point_unused_expr(ast, then_node, 4, false)
                    && is_fixed_point_unused_expr(ast, else_node, 4, false)))
                && is_safe_expr_result_for_min_cond(ast, then_node, depth - 1, rdc_active)
                && is_safe_expr_result_for_min_cond(ast, else_node, depth - 1, rdc_active)
        }
        Token::AND | Token::OR => {
            let Some(left) = expr.get_first_child(ast) else {
                return false;
            };
            let Some(rhs) = left.get_next(ast) else {
                return false;
            };
            if (expr.is_or(ast) || !left.is_or(ast)) && is_clean_condition(ast, left, 2) {
                if is_definitely_side_effectful_leaf(ast, rhs) {
                    return true;
                }
                matches!(rhs.get_token(ast), Token::COMMA | Token::HOOK)
                    && (rdc_active || is_fixed_point_unused_expr(ast, rhs, 4, false))
                    && is_safe_expr_result_for_min_cond(ast, rhs, depth - 1, rdc_active)
            } else if left.is_not(ast)
                && left
                    .get_first_child(ast)
                    .is_some_and(|inner| is_clean_non_complementable_condition_leaf(ast, inner))
            {
                if is_definitely_side_effectful_leaf(ast, rhs) {
                    return true;
                }
                matches!(rhs.get_token(ast), Token::COMMA | Token::HOOK)
                    && (rdc_active || is_fixed_point_unused_expr(ast, rhs, 4, false))
                    && is_safe_expr_result_for_min_cond(ast, rhs, depth - 1, rdc_active)
            } else {
                false
            }
        }
        _ => false,
    }
}

#[inline]
fn is_single_expr_result_block(ast: &Ast, n: NodeId) -> bool {
    n.is_block(ast)
        && n.has_one_child(ast)
        && n.get_first_child(ast)
            .is_some_and(|c| c.is_expr_result(ast))
}

#[inline]
fn is_single_var_block(ast: &Ast, n: NodeId) -> bool {
    n.is_block(ast)
        && n.has_one_child(ast)
        && n.get_first_child(ast)
            .is_some_and(|c| c.is_var(ast) && c.has_one_child(ast))
}

#[inline]
fn is_single_return_block(ast: &Ast, n: NodeId) -> bool {
    n.is_block(ast)
        && n.has_one_child(ast)
        && n.get_first_child(ast).is_some_and(|c| c.is_return(ast))
}

/// Exact match with `PeepholeMinimizeConditions::statement_must_exit_parent`.
fn statement_must_exit_parent(ast: &Ast, mut n: NodeId) -> bool {
    loop {
        match n.get_token(ast) {
            Token::THROW | Token::RETURN => return true,
            Token::BLOCK => {
                let Some(last) = n.get_last_child(ast) else {
                    return false;
                };
                n = last;
            }
            _ => return false,
        }
    }
}

/// Exact match with `PeepholeMinimizeConditions::try_join_for_condition` trigger.
#[inline]
fn is_joinable_for_condition(ast: &Ast, for_node: NodeId) -> bool {
    let Some(block) = for_node.get_last_child(ast) else {
        return true;
    };
    let Some(maybe_if) = block.get_first_child(ast) else {
        return false;
    };
    if !maybe_if.is_if(ast) {
        return false;
    }
    let Some(then_block) = maybe_if.get_second_child(ast) else {
        return true;
    };
    let Some(maybe_break) = then_block.get_first_child(ast) else {
        return false;
    };
    maybe_break.is_break(ast) && !maybe_break.has_children(ast)
}

/// Conservative match with `PeepholeFoldConstants::try_fold_assign` (late-only).
#[inline]
fn is_foldable_assign_candidate(ast: &Ast, left: NodeId, right: NodeId) -> bool {
    let op = right.get_token(ast);
    if !is_foldable_assign_rhs(op) {
        return false;
    }
    let Some(right_first) = right.get_first_child(ast) else {
        return false;
    };
    let Some(right_last) = right.get_last_child(ast) else {
        return false;
    };
    if right_first.get_next(ast) != Some(right_last) {
        return false;
    }
    if !nodes_definitely_not_equal(ast, left, right_first) {
        return true;
    }
    if NodeUtil::is_commutative(op) && !nodes_definitely_not_equal(ast, left, right_last) {
        return true;
    }
    if NodeUtil::is_associative(op)
        && right_first.get_token(ast) == op
        && right_first
            .get_first_child(ast)
            .is_some_and(|ff| !nodes_definitely_not_equal(ast, left, ff))
    {
        return true;
    }
    false
}

/// Conservative match with `StatementFusion::can_fuse_into_one_statement` (late-only).
#[inline]
fn is_statement_fusion_block_candidate_exact(ast: &Ast, block: NodeId) -> bool {
    if block.get_parent(ast).is_some_and(|p| p.is_function(ast)) {
        return false;
    }
    let Some(first) = block.get_first_child(ast) else {
        return false;
    };
    let Some(last) = block.get_last_child(ast) else {
        return false;
    };
    if first == last || !first.is_expr_result(ast) {
        return false;
    }
    let last_fusable = match last.get_token(ast) {
        Token::IF
        | Token::THROW
        | Token::SWITCH
        | Token::EXPR_RESULT
        | Token::FOR_IN
        | Token::LABEL
        | Token::BLOCK => true,
        Token::RETURN => last.has_children(ast),
        Token::FOR => !NodeUtil::is_name_declaration(ast, last.get_first_child(ast)),
        _ => false,
    };
    if !last_fusable {
        return false;
    }
    let mut cur = first.get_next(ast);
    while let Some(c) = cur {
        if c == last {
            return true;
        }
        if !c.is_expr_result(ast) {
            return false;
        }
        cur = c.get_next(ast);
    }
    false
}

/// Conservative match with `PeepholeSubstituteAlternateSyntax::try_minimize_string_array_literal`
/// (late-only; `saving = num_elements * 2 - 11 > 0` requires at least 6 string elements).
#[inline]
fn is_late_string_array_candidate(ast: &Ast, n: NodeId) -> bool {
    let mut count = 0usize;
    let mut c = n.get_first_child(ast);
    while let Some(elem) = c {
        if !elem.is_string_lit(ast) {
            return false;
        }
        count += 1;
        if count >= 6 {
            return true;
        }
        c = elem.get_next(ast);
    }
    false
}

/// Conservative match with `MinimizeExitPoints::try_minimize_exits` for an unlabeled exit token
/// (`Token::CONTINUE` for loops). Never descends into nested loops, functions, or expressions.
fn stmt_may_have_unlabeled_exit(ast: &Ast, n: NodeId, exit_type: Token, budget: &mut u32) -> bool {
    if *budget == 0 {
        return true;
    }
    *budget -= 1;
    let t = n.get_token(ast);
    if t == exit_type {
        return !n.has_children(ast);
    }
    match t {
        Token::BLOCK => {
            let mut c = n.get_first_child(ast);
            while let Some(child) = c {
                if stmt_may_have_unlabeled_exit(ast, child, exit_type, budget) {
                    return true;
                }
                c = child.get_next(ast);
            }
            false
        }
        Token::IF => {
            let Some(then_block) = n.get_second_child(ast) else {
                return true;
            };
            if stmt_may_have_unlabeled_exit(ast, then_block, exit_type, budget) {
                return true;
            }
            then_block
                .get_next(ast)
                .is_some_and(|eb| stmt_may_have_unlabeled_exit(ast, eb, exit_type, budget))
        }
        Token::TRY => {
            let Some(try_block) = n.get_first_child(ast) else {
                return true;
            };
            if stmt_may_have_unlabeled_exit(ast, try_block, exit_type, budget) {
                return true;
            }
            if let Some(catches) = try_block.get_next(ast)
                && let Some(catch_node) = catches.get_first_child(ast)
                && let Some(catch_body) = catch_node.get_last_child(ast)
                && stmt_may_have_unlabeled_exit(ast, catch_body, exit_type, budget)
            {
                return true;
            }
            false
        }
        Token::LABEL => n
            .get_last_child(ast)
            .is_none_or(|b| stmt_may_have_unlabeled_exit(ast, b, exit_type, budget)),
        Token::SWITCH => {
            let Some(body) = n.get_second_child(ast) else {
                return true;
            };
            let mut case = body.get_first_child(ast);
            while let Some(c) = case {
                if c.get_last_child(ast)
                    .is_none_or(|b| stmt_may_have_unlabeled_exit(ast, b, exit_type, budget))
                {
                    return true;
                }
                case = c.get_next(ast);
            }
            false
        }
        _ => false,
    }
}

#[inline]
fn stmt_may_be_dead_code_exit(ast: &Ast, cur: NodeId) -> bool {
    match cur.get_token(ast) {
        Token::BREAK | Token::CONTINUE | Token::RETURN | Token::THROW | Token::SWITCH => true,
        Token::TRY => {
            let Some(try_block) = cur.get_first_child(ast) else {
                return true;
            };
            let block_ends_exit = |b: NodeId| {
                b.get_last_child(ast).is_some_and(|last| {
                    matches!(
                        last.get_token(ast),
                        Token::RETURN | Token::THROW | Token::BREAK
                    )
                })
            };
            if block_ends_exit(try_block) {
                return true;
            }
            if let Some(catches) = try_block.get_next(ast)
                && let Some(finally_block) = catches.get_next(ast)
                && block_ends_exit(finally_block)
            {
                return true;
            }
            false
        }
        _ => false,
    }
}

#[inline]
fn block_has_conditional_after_assign(ast: &Ast, cur: NodeId, next: NodeId) -> bool {
    let lhs_name = if NodeUtil::is_expr_assign(ast, cur) {
        match cur.get_first_first_child(ast) {
            Some(lhs) if lhs.is_name(ast) => lhs,
            _ => return false,
        }
    } else if NodeUtil::is_name_declaration(ast, Some(cur)) && cur.has_one_child(ast) {
        let Some(first) = cur.get_first_child(ast) else {
            return false;
        };
        if !first.has_children(ast) || !first.is_name(ast) {
            return false;
        }
        first
    } else {
        return false;
    };
    let cond = if next.is_if(ast) {
        next.get_first_child(ast)
    } else if next.is_expr_result(ast) {
        match next.get_first_child(ast) {
            Some(c)
                if matches!(
                    c.get_token(ast),
                    Token::HOOK | Token::AND | Token::OR | Token::COALESCE
                ) =>
            {
                c.get_first_child(ast)
            }
            _ => None,
        }
    } else {
        None
    };
    cond.is_some_and(|c| lhs_name.matches_name_node(ast, c))
}

#[inline]
fn block_has_collect_prop_assign(ast: &Ast, cur: NodeId, next: NodeId) -> bool {
    if !NodeUtil::is_expr_assign(ast, next) {
        return false;
    }
    let Some(next_lhs) = next.get_first_first_child(ast) else {
        return false;
    };
    if !NodeUtil::is_normal_get(ast, next_lhs) {
        return false;
    }
    let Some(next_obj) = next_lhs.get_first_child(ast) else {
        return false;
    };
    if !next_obj.is_name(ast) {
        return false;
    }
    let (assigned_name, assigned_val) = if NodeUtil::is_name_declaration(ast, Some(cur)) {
        if !cur.has_one_child(ast) {
            return false;
        }
        let Some(name) = cur.get_first_child(ast) else {
            return false;
        };
        (name, name.get_first_child(ast))
    } else if NodeUtil::is_expr_assign(ast, cur) {
        let Some(assign) = cur.get_first_child(ast) else {
            return false;
        };
        let Some(lhs) = assign.get_first_child(ast) else {
            return false;
        };
        (lhs, assign.get_last_child(ast))
    } else {
        return false;
    };
    assigned_name.is_name(ast)
        && assigned_val.is_some_and(|v| v.is_object_lit(ast) || v.is_array_lit(ast))
        && assigned_name.string_payload(ast) == next_obj.string_payload(ast)
}

#[inline]
fn block_has_replace_if(ast: &Ast, cur: NodeId, next: Option<NodeId>) -> bool {
    if !cur.is_if(ast) {
        return false;
    }
    let Some(then_branch) = cur.get_second_child(ast) else {
        return true;
    };
    if let Some(_else_branch) = then_branch.get_next(ast) {
        statement_must_exit_parent(ast, then_branch)
    } else {
        is_single_return_block(ast, then_branch)
            && next.is_some_and(|nx| nx.is_if(ast) || (nx.is_return(ast) && nx.has_one_child(ast)))
    }
}

#[inline]
fn is_exploit_assign_collapsible_value(ast: &Ast, value: NodeId, is_l_value: bool) -> bool {
    match value.get_token(ast) {
        Token::GETPROP | Token::OPTCHAIN_GETPROP => {
            !is_l_value || value.get_first_child(ast).is_some_and(|c| c.is_this(ast))
        }
        Token::NAME => true,
        _ => NodeUtil::is_immutable_value(ast, value),
    }
}

#[inline]
fn block_has_exploit_assign(ast: &Ast, cur: NodeId, next: NodeId) -> bool {
    if !NodeUtil::is_expr_assign(ast, cur) {
        return false;
    }
    // Walk the exact left spine of `next` that `ExploitAssigns::collapse_assign_equal_to` walks.
    let mut target = next;
    loop {
        match target.get_token(ast) {
            Token::AND
            | Token::OR
            | Token::HOOK
            | Token::IF
            | Token::RETURN
            | Token::EXPR_RESULT
            | Token::COALESCE => {
                let Some(c) = target.get_first_child(ast) else {
                    return false;
                };
                target = c;
            }
            Token::CONST | Token::LET | Token::VAR => {
                let Some(first) = target.get_first_child(ast) else {
                    return false;
                };
                let Some(init) = first.get_first_child(ast) else {
                    return false;
                };
                target = init;
            }
            Token::OPTCHAIN_GETPROP => return false,
            Token::GETPROP | Token::NAME => break,
            Token::ASSIGN => {
                let Some(ls) = target.get_first_child(ast) else {
                    return false;
                };
                if ls.is_name(ast)
                    || (ls.is_get_prop(ast)
                        && ls.get_first_child(ast).is_some_and(|c| c.is_this(ast)))
                {
                    let Some(rs) = ls.get_next(ast) else {
                        return false;
                    };
                    target = rs;
                } else {
                    return false;
                }
            }
            _ => {
                if NodeUtil::is_immutable_value(ast, target) {
                    break;
                }
                return false;
            }
        }
    }
    let target_tok = target.get_token(ast);
    let target_is_name_or_prop = matches!(target_tok, Token::NAME | Token::GETPROP);
    let matches_target = |value: NodeId| -> bool {
        if target_is_name_or_prop {
            target_tok == value.get_token(ast)
                && target.string_payload(ast) == value.string_payload(ast)
                && (target_tok == Token::NAME
                    || (target.is_qualified_name(ast)
                        && value.is_qualified_name(ast)
                        && target.matches_qualified_name_node(ast, value)))
        } else {
            target.is_equivalent_to(ast, value)
        }
    };
    let Some(mut assign) = cur.get_first_child(ast) else {
        return true;
    };
    loop {
        let Some(lhs) = assign.get_first_child(ast) else {
            return true;
        };
        let Some(rhs) = lhs.get_next(ast) else {
            return true;
        };
        if lhs.is_destructuring_pattern(ast) {
            return false;
        }
        if is_exploit_assign_collapsible_value(ast, lhs, true) && matches_target(lhs) {
            return true;
        }
        if is_exploit_assign_collapsible_value(ast, rhs, false) && matches_target(rhs) {
            return true;
        }
        if rhs.is_assign(ast) {
            assign = rhs;
        } else {
            return false;
        }
    }
}

/// Conservative check guaranteeing `PeepholeMinimizeConditions` is a no-op on a value-bearing
/// `RETURN` or `THROW` node `n` inside a normalized function body `BLOCK`.
#[inline]
fn is_safe_normalized_exit_in_fn_body(ast: &Ast, n: NodeId) -> bool {
    if n.get_next(ast).is_some() {
        return false;
    }
    let Some(parent) = n.get_parent(ast) else {
        return false;
    };
    if !parent.is_block(ast) {
        return false;
    }
    let Some(gp) = parent.get_parent(ast) else {
        return false;
    };
    if gp.is_function(ast) {
        return true;
    }
    if gp.is_if(ast)
        && gp.get_parent(ast).is_some_and(|fn_body| {
            fn_body.is_block(ast) && fn_body.get_parent(ast).is_some_and(|f| f.is_function(ast))
        })
    {
        return match gp.get_next(ast) {
            None => true,
            Some(nx) => matches!(
                nx.get_token(ast),
                Token::EXPR_RESULT
                    | Token::VAR
                    | Token::LET
                    | Token::CONST
                    | Token::IF
                    | Token::WHILE
                    | Token::SWITCH
                    | Token::TRY
                    | Token::BLOCK
            ),
        };
    }
    false
}

#[inline]
fn is_goog_weak_usage_call_fast(ast: &Ast, call: NodeId) -> bool {
    let Some(target) = call.get_first_child(ast) else {
        return false;
    };
    match target.get_token(ast) {
        Token::NAME => target.string_payload(ast).is_some_and(|s| {
            s.as_units().first() == Some(&(b'g' as u16)) && *s == "goog$weakUsage"
        }),
        Token::GETPROP => target.string_payload(ast).is_some_and(|prop| {
            prop.as_units().first() == Some(&(b'w' as u16))
                && *prop == "weakUsage"
                && target.get_first_child(ast).is_some_and(|recv| {
                    recv.is_name(ast) && recv.string_payload(ast).is_some_and(|r| *r == "goog")
                })
        }),
        _ => false,
    }
}

/// Exhaustive read-only predicate for `MARK_LATE_CLEAN`: returns `true` iff `n` (with token
/// `token`) could trigger ANY optimization that runs in `latePeepholeOptimizations` (`late = true`,
/// plus `StatementFusion`) but does NOT run in `peepholeOptimizations` (`late = false`).
///
/// Audited against every `self.late` check across all 6 passes of `latePeepholeOptimizations`:
/// - `StatementFusion`: multi-statement non-function `BLOCK`s (`is_statement_fusion_block_candidate_exact`)
/// - `PeepholeRemoveDeadCode`: identical in early and late
/// - `PeepholeMinimizeConditions`: `try_join_for_condition` (`FOR`) and single-expr `IF` with prop assign
/// - `PeepholeSubstituteAlternateSyntax`: `TRUE`/`FALSE`, string `ARRAYLIT` (>= 6 elems),
///   associative/commutative rotation (`AND`/`OR`/`COALESCE`/`BITOR`/`BITXOR`/`BITAND`/`MUL`)
/// - `PeepholeReplaceKnownMethods`: `goog.weakUsage` / `goog$weakUsage` (`CALL`)
/// - `PeepholeFoldConstants`: `try_fold_assign` (`ASSIGN`)
#[inline]
fn node_has_late_only_trigger(ast: &Ast, n: NodeId, token: Token) -> bool {
    match token {
        Token::TRUE | Token::FALSE => true,
        Token::ASSIGN => {
            let Some(left) = n.get_first_child(ast) else {
                return true;
            };
            let Some(right) = left.get_next(ast) else {
                return true;
            };
            is_foldable_assign_candidate(ast, left, right)
        }
        Token::BLOCK => is_statement_fusion_block_candidate_exact(ast, n),
        Token::IF => {
            n.has_two_children(ast)
                && n.get_second_child(ast)
                    .is_some_and(|tb| is_single_expr_result_block(ast, tb))
        }
        Token::FOR => is_joinable_for_condition(ast, n),
        Token::ARRAYLIT => is_late_string_array_candidate(ast, n),
        Token::AND | Token::OR | Token::COALESCE | Token::BITOR | Token::BITXOR | Token::BITAND => {
            n.get_last_child(ast)
                .is_none_or(|rhs| rhs.get_token(ast) == token)
        }
        Token::MUL => n
            .get_last_child(ast)
            .is_none_or(|rhs| matches!(rhs.get_token(ast), Token::MUL | Token::DIV | Token::MOD)),
        Token::CALL => is_goog_weak_usage_call_fast(ast, n),
        _ => false,
    }
}

/// Conservative read-only predicate: returns `false` ONLY when `n` (with token `token`) is
/// mathematically guaranteed to produce zero AST changes, zero diagnostics, and zero new script
/// features under all rules in `ctx.rules`.
#[inline]
fn node_may_change(ctx: &PrescreenCtx<'_>, n: NodeId, token: Token) -> bool {
    let ast = ctx.ast;
    let rules = ctx.rules;

    match token {
        Token::NAME => {
            (rules & RULES_SUBSTITUTE_ALT) != 0
                && ctx.normalized
                && n.string_payload(ast).is_some_and(|s| *s == "undefined")
        }
        Token::NUMBER
        | Token::STRINGLIT
        | Token::NULL
        | Token::THIS
        | Token::SUPER
        | Token::BIGINT
        | Token::REGEXP
        | Token::STRING_KEY
        | Token::PARAM_LIST
        | Token::LABEL_NAME
        | Token::BREAK
        | Token::CONTINUE
        | Token::EMPTY
        | Token::DEBUGGER
        | Token::CATCH
        | Token::CASE
        | Token::DEFAULT_CASE
        | Token::SWITCH_BODY
        | Token::CLASS
        | Token::CLASS_MEMBERS
        | Token::MEMBER_FUNCTION_DEF
        | Token::GETTER_DEF
        | Token::SETTER_DEF
        | Token::MEMBER_FIELD_DEF
        | Token::COMPUTED_FIELD_DEF
        | Token::COMPUTED_PROP
        | Token::AWAIT
        | Token::YIELD
        | Token::IN
        | Token::DELPROP
        | Token::INC
        | Token::DEC
        | Token::OBJECT_REST
        | Token::OBJECT_SPREAD
        | Token::ITER_REST
        | Token::TEMPLATELIT_STRING
        | Token::TEMPLATELIT_SUB
        | Token::TAGGED_TEMPLATELIT
        | Token::DYNAMIC_IMPORT
        | Token::IMPORT
        | Token::IMPORT_SPECS
        | Token::IMPORT_SPEC
        | Token::IMPORT_STAR
        | Token::EXPORT
        | Token::EXPORT_SPECS
        | Token::EXPORT_SPEC => false,

        Token::GETPROP => {
            if (rules & (RULES_SUBSTITUTE_ALT | RULES_FOLD_CONSTANTS)) == 0 {
                return false;
            }
            let Some(left) = n.get_first_child(ast) else {
                return true;
            };
            match left.get_token(ast) {
                Token::NAME => {
                    (rules & RULES_SUBSTITUTE_ALT) != 0
                        && ctx.normalized
                        && left.string_payload(ast).is_some_and(|s| *s == "window")
                        && n.string_payload(ast).is_some_and(|p| {
                            *p == "Object"
                                || *p == "Array"
                                || *p == "Error"
                                || *p == "RegExp"
                                || *p == "Math"
                        })
                }
                Token::OBJECTLIT | Token::ARRAYLIT | Token::STRINGLIT => {
                    (rules & RULES_FOLD_CONSTANTS) != 0
                }
                _ => false,
            }
        }

        Token::CALL => {
            if (rules & (RULES_FOLD_CONSTANTS | RULE_REPLACE_KNOWN_METHODS | RULES_SUBSTITUTE_ALT))
                == 0
            {
                return false;
            }
            let Some(target) = n.get_first_child(ast) else {
                return true;
            };
            match target.get_token(ast) {
                Token::GETPROP => {
                    let Some(prop) = target.string_payload(ast) else {
                        return true;
                    };
                    if (rules & RULES_FOLD_CONSTANTS) != 0 && *prop == "defineProperties" {
                        return true;
                    }
                    if (rules & RULE_REPLACE_KNOWN_METHODS) == 0
                        || !is_known_methods_getprop_target(ast, target, prop)
                    {
                        return false;
                    }
                    let Some(recv) = target.get_first_child(ast) else {
                        return true;
                    };
                    if is_slice_like_method(prop) && !recv.is_string_lit(ast) {
                        // Non-string-literal `.slice`/`.substr`/`.substring` only folds when there
                        // are exactly 2 arguments and both have a known numeric value.
                        if !n.has_x_children(ast, 3) {
                            return false;
                        }
                        if let Some(arg1) = target.get_next(ast)
                            && let Some(arg2) = arg1.get_next(ast)
                            && (is_arith_operand_unknown(ast, arg1)
                                || is_arith_operand_unknown(ast, arg2))
                        {
                            return false;
                        }
                        return true;
                    }
                    if recv.is_name(ast)
                        && recv.string_payload(ast).is_some_and(|s| *s == "Math")
                        && is_known_math_method(prop)
                    {
                        // `try_fold_known_math_methods` bails immediately if any arg has no known
                        // numeric value.
                        let mut arg = target.get_next(ast);
                        while let Some(a) = arg {
                            if is_arith_operand_unknown(ast, a) {
                                return false;
                            }
                            arg = a.get_next(ast);
                        }
                    }
                    true
                }
                Token::NAME => {
                    let Some(name) = target.string_payload(ast) else {
                        return true;
                    };
                    ((rules & RULES_SUBSTITUTE_ALT) != 0 && is_sub_alt_call_name(name))
                        || ((rules & RULE_REPLACE_KNOWN_METHODS) != 0
                            && is_known_methods_call_name(name))
                }
                Token::CALL => (rules & RULES_SUBSTITUTE_ALT) != 0,
                _ => false,
            }
        }

        Token::NEW => {
            if (rules & RULES_SUBSTITUTE_ALT) != 0
                && ctx.normalized
                && let Some(first) = n.get_first_child(ast)
                && first.is_name(ast)
                && first.string_payload(ast).is_some_and(|s| {
                    *s == "Object" || *s == "Array" || *s == "Error" || *s == "RegExp"
                })
            {
                return true;
            }
            if (rules & RULES_FOLD_CONSTANTS) != 0
                && let Some(parent) = n.get_parent(ast)
                && (parent.is_add(ast)
                    || (parent.is_get_elem(ast) && parent.get_last_child(ast) == Some(n)))
            {
                return true;
            }
            false
        }

        Token::TRUE | Token::FALSE => (rules & RULE_SUBSTITUTE_ALT_LATE) != 0,

        Token::ASSIGN => {
            if (rules & (RULE_REMOVE_DEAD_CODE | RULE_FOLD_CONSTANTS_LATE)) == 0 {
                return false;
            }
            let (Some(left), Some(right)) = (
                n.get_first_child(ast),
                n.get_first_child(ast).and_then(|l| l.get_next(ast)),
            ) else {
                return true;
            };
            if (rules & RULE_FOLD_CONSTANTS_LATE) != 0
                && is_foldable_assign_candidate(ast, left, right)
            {
                return true;
            }
            (rules & RULE_REMOVE_DEAD_CODE) != 0 && is_dead_assign_candidate(ast, left, right)
        }

        Token::ASSIGN_SUB => {
            if (rules & RULE_FOLD_CONSTANTS_EARLY) != 0 {
                return true;
            }
            if (rules & (RULES_SUBSTITUTE_ALT | RULE_FOLD_CONSTANTS_LATE)) == 0 {
                return false;
            }
            let Some(right) = n.get_last_child(ast) else {
                return true;
            };
            if (rules & RULES_SUBSTITUTE_ALT) != 0 {
                let target = if right.is_neg(ast) {
                    right.get_first_child(ast)
                } else {
                    Some(right)
                };
                if target.is_none_or(|t| t.is_number(ast) && t.get_double(ast) == 1.0) {
                    return true;
                }
            }
            (rules & RULE_FOLD_CONSTANTS_LATE) != 0
                && !right.is_number(ast)
                && !is_neg_positive_finite_number(ast, right)
                && !is_arith_operand_unknown(ast, right)
        }

        Token::ASSIGN_ADD | Token::ASSIGN_EXPONENT => (rules & RULE_FOLD_CONSTANTS_EARLY) != 0,

        Token::ASSIGN_BITOR
        | Token::ASSIGN_BITXOR
        | Token::ASSIGN_BITAND
        | Token::ASSIGN_LSH
        | Token::ASSIGN_RSH
        | Token::ASSIGN_URSH
        | Token::ASSIGN_MUL
        | Token::ASSIGN_DIV
        | Token::ASSIGN_MOD => {
            if (rules & RULE_FOLD_CONSTANTS_EARLY) != 0 {
                return true;
            }
            if (rules & RULE_FOLD_CONSTANTS_LATE) != 0 {
                let Some(right) = n.get_last_child(ast) else {
                    return true;
                };
                return !right.is_number(ast)
                    && !is_neg_positive_finite_number(ast, right)
                    && !is_arith_operand_unknown(ast, right);
            }
            false
        }

        Token::EXPR_RESULT => {
            if (rules
                & (RULE_REMOVE_DEAD_CODE | RULE_MINIMIZE_CONDITIONS | RULE_SUBSTITUTE_ALT_EARLY))
                == 0
            {
                return false;
            }
            let Some(first) = n.get_first_child(ast) else {
                return true;
            };
            if (rules & RULE_SUBSTITUTE_ALT_EARLY) != 0 && first.is_comma(ast) {
                return true;
            }
            let rdc_active = (rules & RULE_REMOVE_DEAD_CODE) != 0;
            if rdc_active && !is_fixed_point_unused_expr(ast, first, 8, true) {
                return true;
            }
            if (rules & RULE_MINIMIZE_CONDITIONS) != 0
                && !is_safe_expr_result_for_min_cond(ast, first, 4, rdc_active)
            {
                return true;
            }
            false
        }

        Token::VAR => {
            (rules & RULE_REMOVE_DEAD_CODE) != 0
                && n.get_first_child(ast)
                    .is_some_and(|c| c.is_destructuring_lhs(ast))
        }

        Token::LET | Token::CONST => {
            (rules & RULE_OPTIMIZE_LET_CONST) != 0
                || ((rules & RULE_REMOVE_DEAD_CODE) != 0
                    && n.get_first_child(ast)
                        .is_some_and(|c| c.is_destructuring_lhs(ast)))
        }

        Token::RETURN => {
            if (rules & RULES_SUBSTITUTE_ALT) != 0
                && let Some(first) = n.get_first_child(ast)
                && (first.is_void(ast)
                    || (first.is_name(ast)
                        && first.string_payload(ast).is_some_and(|s| *s == "undefined")))
            {
                return true;
            }
            if (rules & RULE_MINIMIZE_CONDITIONS) != 0 {
                if !n.has_children(ast) {
                    return true;
                }
                if !ctx.normalized {
                    return false;
                }
                return !is_safe_normalized_exit_in_fn_body(ast, n);
            }
            false
        }

        Token::THROW => {
            (rules & RULE_MINIMIZE_CONDITIONS) != 0
                && ctx.normalized
                && !is_safe_normalized_exit_in_fn_body(ast, n)
        }

        Token::GETELEM => {
            (rules & RULES_FOLD_CONSTANTS) != 0
                && n.get_first_child(ast).is_none_or(|left| {
                    matches!(
                        left.get_token(ast),
                        Token::ARRAYLIT | Token::STRINGLIT | Token::OBJECTLIT
                    )
                })
        }

        Token::VOID => {
            (rules & RULES_FOLD_CONSTANTS) != 0
                && !n
                    .get_first_child(ast)
                    .is_some_and(|c| c.is_number(ast) && c.get_double(ast) == 0.0)
        }

        Token::TYPEOF => {
            (rules & RULES_FOLD_CONSTANTS) != 0
                && !n
                    .get_first_child(ast)
                    .is_some_and(|c| is_opaque_expr(ast, c))
        }

        Token::ARRAYLIT => {
            if (rules & RULES_FOLD_CONSTANTS) != 0 {
                let mut c = n.get_first_child(ast);
                while let Some(elem) = c {
                    if elem.is_spread(ast) {
                        return true;
                    }
                    c = elem.get_next(ast);
                }
            }
            (rules & RULE_SUBSTITUTE_ALT_LATE) != 0 && is_late_string_array_candidate(ast, n)
        }

        Token::OBJECTLIT => {
            if (rules & RULES_FOLD_CONSTANTS) != 0 {
                let mut c = n.get_first_child(ast);
                while let Some(elem) = c {
                    if elem.is_spread(ast) {
                        return true;
                    }
                    c = elem.get_next(ast);
                }
            }
            false
        }

        Token::NOT => {
            if (rules & (RULES_FOLD_CONSTANTS | RULE_MINIMIZE_CONDITIONS)) == 0 {
                return false;
            }
            let Some(first) = n.get_first_child(ast) else {
                return true;
            };
            if is_opaque_expr(ast, first) {
                return false;
            }
            // `!0` and `!1` are left untouched in late mode (and by PeepholeMinimizeConditions).
            if (rules & RULE_FOLD_CONSTANTS_EARLY) == 0
                && first.is_number(ast)
                && matches!(first.get_double(ast), 0.0 | 1.0)
            {
                return false;
            }
            // `!(a < b)`, `!(a & b)`, etc.: unknown boolean value and not complemented by
            // `try_minimize_not` (only EQ/NE/SHEQ/SHNE/NOT are complemented).
            if matches!(
                first.get_token(ast),
                Token::LT
                    | Token::GT
                    | Token::LE
                    | Token::GE
                    | Token::IN
                    | Token::INSTANCEOF
                    | Token::BITAND
                    | Token::BITOR
                    | Token::BITXOR
                    | Token::ADD
                    | Token::SUB
                    | Token::MUL
                    | Token::DIV
                    | Token::MOD
                    | Token::LSH
                    | Token::RSH
                    | Token::URSH
                    | Token::OPTCHAIN_GETPROP
                    | Token::OPTCHAIN_GETELEM
                    | Token::OPTCHAIN_CALL
                    | Token::INC
                    | Token::DEC
            ) {
                return false;
            }
            // `!!x` for an opaque (non-boolean-result) expression `x`.
            if first.is_not(ast)
                && first
                    .get_first_child(ast)
                    .is_some_and(|inner| is_opaque_expr(ast, inner))
            {
                return false;
            }
            true
        }

        Token::POS => {
            (rules & RULES_FOLD_CONSTANTS) != 0
                && !n
                    .get_first_child(ast)
                    .is_some_and(|c| is_opaque_expr(ast, c))
        }

        Token::NEG => {
            (rules & RULES_FOLD_CONSTANTS) != 0
                && !n
                    .get_first_child(ast)
                    .is_some_and(|c| c.is_number(ast) || is_arith_operand_unknown(ast, c))
        }

        Token::BITNOT => {
            (rules & RULES_FOLD_CONSTANTS) != 0
                && !n
                    .get_first_child(ast)
                    .is_some_and(|c| is_arith_operand_unknown(ast, c))
        }

        Token::EQ | Token::NE | Token::SHEQ | Token::SHNE => {
            if (rules & RULES_FOLD_CONSTANTS) == 0 {
                return false;
            }
            let (Some(left), Some(right)) = (
                n.get_first_child(ast),
                n.get_first_child(ast).and_then(|l| l.get_next(ast)),
            ) else {
                return true;
            };
            let l_op = is_opaque_expr(ast, left);
            let r_op = is_opaque_expr(ast, right);
            if (l_op && (r_op || is_non_nan_primitive(ast, right)))
                || (r_op && is_non_nan_primitive(ast, left))
            {
                return false;
            }
            let is_opaque_typeof = |x: NodeId| {
                x.is_type_of(ast)
                    && x.get_first_child(ast)
                        .is_some_and(|inner| is_opaque_expr(ast, inner))
            };
            if (is_opaque_typeof(left) && (right.is_string_lit(ast) || r_op))
                || (is_opaque_typeof(right) && (left.is_string_lit(ast) || l_op))
            {
                return false;
            }
            let l_num_unk = is_non_const_arith_expr(ast, left);
            let r_num_unk = is_non_const_arith_expr(ast, right);
            let is_num_prim =
                |x: NodeId| is_non_nan_number(ast, x) || is_neg_non_nan_number(ast, x);
            !((l_num_unk && (r_num_unk || r_op || is_num_prim(right)))
                || (r_num_unk && (l_op || is_num_prim(left))))
        }

        Token::LT | Token::GT | Token::LE | Token::GE => {
            if (rules & RULES_FOLD_CONSTANTS) == 0 {
                return false;
            }
            let (Some(left), Some(right)) = (
                n.get_first_child(ast),
                n.get_first_child(ast).and_then(|l| l.get_next(ast)),
            ) else {
                return true;
            };
            let l_op = is_opaque_expr(ast, left);
            let r_op = is_opaque_expr(ast, right);
            if l_op && r_op {
                return left.is_name(ast)
                    && right.is_name(ast)
                    && left.string_payload(ast) == right.string_payload(ast);
            }
            if (l_op && is_non_nan_primitive(ast, right))
                || (r_op && is_non_nan_primitive(ast, left))
            {
                return false;
            }
            let l_arith = is_non_const_arith_expr(ast, left) || left.is_add(ast);
            let r_arith = is_non_const_arith_expr(ast, right) || right.is_add(ast);
            !((l_arith && (r_arith || r_op || is_non_nan_primitive(ast, right)))
                || (r_arith && (l_op || is_non_nan_primitive(ast, left))))
        }

        Token::ADD => {
            if (rules & RULES_FOLD_CONSTANTS) == 0 {
                return false;
            }
            let (Some(left), Some(right)) = (
                n.get_first_child(ast),
                n.get_first_child(ast).and_then(|l| l.get_next(ast)),
            ) else {
                return true;
            };
            if (is_non_numeric_opaque_expr(ast, left) && right.is_number(ast))
                || (is_non_numeric_opaque_expr(ast, right) && left.is_number(ast))
            {
                return false;
            }
            let l_unk = is_opaque_expr(ast, left) || is_non_const_arith_expr(ast, left);
            let r_unk = is_opaque_expr(ast, right) || is_non_const_arith_expr(ast, right);
            if l_unk && r_unk {
                return false;
            }
            let is_non_zero_num_or_non_empty_str = |x: NodeId| {
                is_non_zero_const_number(ast, x)
                    || (x.is_string_lit(ast)
                        && x.string_payload(ast).is_some_and(|s| !s.is_empty()))
            };
            if (l_unk && is_non_zero_num_or_non_empty_str(right))
                || (r_unk && is_non_zero_num_or_non_empty_str(left))
            {
                return false;
            }
            if left.is_add(ast) {
                if r_unk {
                    return false;
                }
                if is_non_zero_num_or_non_empty_str(right) {
                    let mut lm = left;
                    let mut steps = 0u8;
                    while lm.is_add(ast) && steps < 8 {
                        let Some(sec) = lm.get_second_child(ast) else {
                            break;
                        };
                        lm = sec;
                        steps += 1;
                    }
                    if !lm.is_add(ast) && !lm.is_string_lit(ast) {
                        return false;
                    }
                }
            }
            true
        }

        Token::SUB => {
            if (rules & RULES_FOLD_CONSTANTS) == 0 {
                return false;
            }
            let (Some(left), Some(right)) = (
                n.get_first_child(ast),
                n.get_first_child(ast).and_then(|l| l.get_next(ast)),
            ) else {
                return true;
            };
            if (is_non_numeric_opaque_expr(ast, left) && right.is_number(ast))
                || (is_non_numeric_opaque_expr(ast, right) && left.is_number(ast))
            {
                return false;
            }
            let l_unk = is_arith_operand_unknown(ast, left);
            let r_unk = is_arith_operand_unknown(ast, right);
            !((l_unk && (r_unk || is_non_zero_const_number(ast, right)))
                || (r_unk && is_non_zero_const_number(ast, left)))
        }

        Token::MUL => {
            if (rules & (RULES_FOLD_CONSTANTS | RULE_SUBSTITUTE_ALT_LATE)) == 0 {
                return false;
            }
            let (Some(left), Some(right)) = (
                n.get_first_child(ast),
                n.get_first_child(ast).and_then(|l| l.get_next(ast)),
            ) else {
                return true;
            };
            if (rules & RULE_SUBSTITUTE_ALT_LATE) != 0
                && matches!(right.get_token(ast), Token::MUL | Token::DIV | Token::MOD)
            {
                return true;
            }
            if (is_non_numeric_opaque_expr(ast, left) && right.is_number(ast))
                || (is_non_numeric_opaque_expr(ast, right) && left.is_number(ast))
            {
                return false;
            }
            let l_unk = is_arith_operand_unknown(ast, left);
            let r_unk = is_arith_operand_unknown(ast, right);
            !((l_unk && (r_unk || is_non_one_const_number(ast, right)))
                || (r_unk && is_non_one_const_number(ast, left)))
        }

        Token::DIV => {
            if (rules & RULES_FOLD_CONSTANTS) == 0 {
                return false;
            }
            let (Some(left), Some(right)) = (
                n.get_first_child(ast),
                n.get_first_child(ast).and_then(|l| l.get_next(ast)),
            ) else {
                return true;
            };
            if (is_non_numeric_opaque_expr(ast, left) && right.is_number(ast))
                || (is_non_numeric_opaque_expr(ast, right) && left.is_number(ast))
            {
                return false;
            }
            let l_unk = is_arith_operand_unknown(ast, left);
            let r_unk = is_arith_operand_unknown(ast, right);
            !((l_unk && (r_unk || is_non_one_const_number(ast, right)))
                || (r_unk && is_const_number_no_convert(ast, left)))
        }

        Token::MOD | Token::EXPONENT | Token::LSH | Token::RSH | Token::URSH => {
            if (rules & RULES_FOLD_CONSTANTS) == 0 {
                return false;
            }
            let (Some(left), Some(right)) = (
                n.get_first_child(ast),
                n.get_first_child(ast).and_then(|l| l.get_next(ast)),
            ) else {
                return true;
            };
            let l_unk = is_arith_operand_unknown(ast, left);
            let r_unk = is_arith_operand_unknown(ast, right);
            !((l_unk && (r_unk || is_const_number_no_convert(ast, right)))
                || (r_unk && is_const_number_no_convert(ast, left)))
        }

        Token::BITAND | Token::BITOR | Token::BITXOR => {
            if (rules & (RULES_FOLD_CONSTANTS | RULE_SUBSTITUTE_ALT_LATE)) == 0 {
                return false;
            }
            let (Some(left), Some(right)) = (
                n.get_first_child(ast),
                n.get_first_child(ast).and_then(|l| l.get_next(ast)),
            ) else {
                return true;
            };
            if (rules & RULE_SUBSTITUTE_ALT_LATE) != 0 && right.get_token(ast) == token {
                return true;
            }
            let l_unk = is_arith_operand_unknown(ast, left);
            let r_unk = is_arith_operand_unknown(ast, right);
            // `try_fold_left_child_op` folds `(x & c1) & c2` when `left.token == token` and
            // `right` has a constant numeric value.
            if (rules & RULES_FOLD_CONSTANTS) != 0 && left.get_token(ast) == token && !r_unk {
                return true;
            }
            !((l_unk && (r_unk || is_const_number_no_convert(ast, right)))
                || (r_unk && is_const_number_no_convert(ast, left)))
        }

        Token::AND | Token::OR => {
            if (rules & (RULES_FOLD_CONSTANTS | RULE_SUBSTITUTE_ALT_LATE)) == 0 {
                return false;
            }
            let (Some(left), Some(right)) = (
                n.get_first_child(ast),
                n.get_first_child(ast).and_then(|l| l.get_next(ast)),
            ) else {
                return true;
            };
            if (rules & RULE_SUBSTITUTE_ALT_LATE) != 0 && right.get_token(ast) == token {
                return true;
            }
            if (rules & RULES_FOLD_CONSTANTS) != 0 {
                if !has_unknown_boolean_value(ast, left, 4) {
                    return true;
                }
                if n.get_parent(ast)
                    .is_some_and(|p| p.get_token(ast) == token && p.get_first_child(ast) == Some(n))
                    && !has_unknown_boolean_value(ast, right, 4)
                    && !is_definitely_side_effectful_leaf(ast, right)
                {
                    return true;
                }
            }
            false
        }

        Token::BLOCK => {
            let parent = n.get_parent(ast);
            if (rules & RULE_MINIMIZE_EXIT_POINTS) != 0 && parent.is_none_or(|p| p.is_function(ast))
            {
                let mut budget = 64u32;
                if stmt_may_have_unlabeled_exit(ast, n, Token::RETURN, &mut budget) {
                    return true;
                }
            }
            if (rules & RULE_REMOVE_DEAD_CODE) != 0 && !n.is_synthetic_block(ast) {
                let Some(parent) = parent else {
                    return true;
                };
                if NodeUtil::is_statement_block(ast, parent)
                    && (ctx.normalized || NodeUtil::can_merge_block(ast, n))
                {
                    return true;
                }
                if parent.is_class_members(ast) && !n.has_children(ast) {
                    return true;
                }
            }
            let check_fusion =
                (rules & RULE_STATEMENT_FUSION) != 0 && !parent.is_some_and(|p| p.is_function(ast));
            let check_rdc = (rules & RULE_REMOVE_DEAD_CODE) != 0;
            let check_min_cond = (rules & RULE_MINIMIZE_CONDITIONS) != 0;
            let check_collect = (rules & RULE_COLLECT_PROP_ASSIGNS) != 0;
            let check_exploit = (rules & RULE_EXPLOIT_ASSIGNS) != 0;
            if check_fusion || check_rdc || check_min_cond || check_collect || check_exploit {
                let mut cur = n.get_first_child(ast);
                let mut count = 0usize;
                let mut all_prev_expr_result = true;
                let mut last_node = None;
                while let Some(c) = cur {
                    let next = c.get_next(ast);
                    if check_fusion {
                        count += 1;
                        if next.is_some() {
                            if !c.is_expr_result(ast) {
                                all_prev_expr_result = false;
                            }
                        } else {
                            last_node = Some(c);
                        }
                    }
                    if check_rdc {
                        let unremovable =
                            (c.is_block(ast) && c.is_synthetic_block(ast)) || c.is_script(ast);
                        if !unremovable && !stmt_definitely_has_side_effects(ast, c, 3, true) {
                            return true;
                        }
                        if next.is_some() && stmt_may_be_dead_code_exit(ast, c) {
                            return true;
                        }
                        if let Some(nx) = next
                            && block_has_conditional_after_assign(ast, c, nx)
                        {
                            return true;
                        }
                    }
                    if check_min_cond && block_has_replace_if(ast, c, next) {
                        return true;
                    }
                    if check_collect
                        && let Some(nx) = next
                        && block_has_collect_prop_assign(ast, c, nx)
                    {
                        return true;
                    }
                    if check_exploit
                        && let Some(nx) = next
                        && block_has_exploit_assign(ast, c, nx)
                    {
                        return true;
                    }
                    cur = next;
                }
                if check_fusion
                    && count >= 2
                    && all_prev_expr_result
                    && let Some(last) = last_node
                {
                    let last_fusable = match last.get_token(ast) {
                        Token::IF
                        | Token::THROW
                        | Token::SWITCH
                        | Token::EXPR_RESULT
                        | Token::FOR_IN
                        | Token::LABEL
                        | Token::BLOCK => true,
                        Token::RETURN => last.has_children(ast),
                        Token::FOR => {
                            !NodeUtil::is_name_declaration(ast, last.get_first_child(ast))
                        }
                        _ => false,
                    };
                    if last_fusable {
                        return true;
                    }
                }
            }
            false
        }

        Token::SCRIPT | Token::MODULE_BODY => {
            (rules
                & (RULE_REMOVE_DEAD_CODE
                    | RULE_COLLECT_PROP_ASSIGNS
                    | RULE_MINIMIZE_EXIT_POINTS
                    | RULE_EXPLOIT_ASSIGNS))
                != 0
        }

        Token::IF => {
            if (rules & (RULE_REMOVE_DEAD_CODE | RULE_MINIMIZE_CONDITIONS)) == 0 {
                return false;
            }
            let Some(cond) = n.get_first_child(ast) else {
                return true;
            };
            let Some(then_branch) = cond.get_next(ast) else {
                return true;
            };
            let else_branch = then_branch.get_next(ast);
            let min_cond = (rules & RULE_MINIMIZE_CONDITIONS) != 0;
            let cond_ok = if !min_cond {
                has_unknown_boolean_value(ast, cond, 4)
            } else if else_branch.is_none() {
                is_clean_condition_allow_not(ast, cond, 3)
            } else {
                is_clean_condition(ast, cond, 3)
            };
            if !cond_ok {
                return true;
            }
            if (rules & RULE_REMOVE_DEAD_CODE) != 0 {
                if !stmt_definitely_has_side_effects(ast, then_branch, 3, true) {
                    return true;
                }
                if let Some(eb) = else_branch
                    && !stmt_definitely_has_side_effects(ast, eb, 3, true)
                {
                    return true;
                }
            }
            if min_cond {
                match else_branch {
                    None => {
                        if then_branch.is_block(ast)
                            && then_branch.has_one_child(ast)
                            && let Some(only) = then_branch.get_first_child(ast)
                        {
                            if only.is_expr_result(ast) {
                                let expr = only.get_first_child(ast);
                                // Non-late `PeepholeMinimizeConditions` deliberately skips folding
                                // single-expression `if (x) a.b = c;` for `CollapseProperties`.
                                let blocked_by_early_prop_assign =
                                    (rules & RULE_MINIMIZE_CONDITIONS_EARLY) != 0
                                        && expr.is_some_and(|e| {
                                            e.is_assign(ast)
                                                && e.get_first_child(ast)
                                                    .is_some_and(|lhs| lhs.is_get_prop(ast))
                                        });
                                // `if (a || b) { s1, s2; }` / `if (a || b) x = 1;`: when `cond`
                                // is non-`NOT` and both `cond` and `expr` have lower precedence
                                // than `&&`, `try_minimize_if` leaves `IF` unchanged.
                                let blocked_by_precedence = !cond.is_not(ast)
                                    && NodeUtil::precedence(cond.get_token(ast))
                                        < NodeUtil::precedence(Token::AND)
                                    && expr.is_some_and(|e| {
                                        NodeUtil::precedence(e.get_token(ast))
                                            < NodeUtil::precedence(Token::AND)
                                    });
                                // IE event handler guard in `is_foldable_express_block`.
                                let blocked_by_ie_event = expr.is_some_and(|e| {
                                    (e.is_call(ast) || e.is_opt_chain_call(ast))
                                        && e.get_first_child(ast).is_some_and(|called| {
                                            called.is_get_elem(ast)
                                                || called.is_opt_chain_get_elem(ast)
                                                || ((called.is_get_prop(ast)
                                                    || called.is_opt_chain_get_prop(ast))
                                                    && called
                                                        .string_payload(ast)
                                                        .is_some_and(|s| s.starts_with("on")))
                                        })
                                });
                                if !blocked_by_early_prop_assign
                                    && !blocked_by_precedence
                                    && !blocked_by_ie_event
                                {
                                    return true;
                                }
                            } else if only.is_if(ast) && only.has_two_children(ast) {
                                return true;
                            }
                        }
                    }
                    Some(eb) => {
                        if ctx.normalized {
                            if !then_branch.is_block(ast) || !eb.is_block(ast) {
                                return true;
                            }
                            if let (Some(lt), Some(lf)) =
                                (then_branch.get_last_child(ast), eb.get_last_child(ast))
                                && !nodes_definitely_not_equal(ast, lt, lf)
                            {
                                return true;
                            }
                        }
                        if is_single_return_block(ast, then_branch)
                            && is_single_return_block(ast, eb)
                        {
                            return true;
                        }
                        let then_expr = is_single_expr_result_block(ast, then_branch);
                        let else_expr = is_single_expr_result_block(ast, eb);
                        if then_expr && else_expr {
                            return true;
                        }
                        if (is_single_var_block(ast, then_branch) && else_expr)
                            || (is_single_var_block(ast, eb) && then_expr)
                        {
                            return true;
                        }
                    }
                }
            }
            false
        }

        Token::FOR => {
            if (rules
                & (RULE_REMOVE_DEAD_CODE | RULE_MINIMIZE_CONDITIONS | RULE_MINIMIZE_EXIT_POINTS))
                == 0
            {
                return false;
            }
            let Some(init) = n.get_first_child(ast) else {
                return true;
            };
            let Some(cond) = init.get_next(ast) else {
                return true;
            };
            let Some(incr) = cond.get_next(ast) else {
                return true;
            };
            let Some(body) = incr.get_next(ast) else {
                return true;
            };
            let cond_ok = cond.is_empty(ast)
                || if (rules & RULE_MINIMIZE_CONDITIONS) == 0 {
                    has_unknown_boolean_value(ast, cond, 4)
                } else {
                    is_clean_condition_allow_not(ast, cond, 3)
                };
            if !cond_ok {
                return true;
            }
            if (rules & RULE_REMOVE_DEAD_CODE) != 0 {
                if !init.is_empty(ast)
                    && !NodeUtil::is_name_declaration(ast, Some(init))
                    && !is_fixed_point_unused_expr(ast, init, 4, true)
                {
                    return true;
                }
                if !incr.is_empty(ast) && !is_fixed_point_unused_expr(ast, incr, 4, true) {
                    return true;
                }
            }
            if (rules & RULE_MINIMIZE_CONDITIONS) != 0 && is_joinable_for_condition(ast, n) {
                return true;
            }
            if (rules & RULE_MINIMIZE_EXIT_POINTS) != 0 {
                let mut budget = 64u32;
                if stmt_may_have_unlabeled_exit(ast, body, Token::CONTINUE, &mut budget) {
                    return true;
                }
            }
            false
        }

        Token::WHILE => {
            if (rules & (RULE_MINIMIZE_CONDITIONS | RULE_MINIMIZE_EXIT_POINTS)) == 0 {
                return false;
            }
            let Some(cond) = n.get_first_child(ast) else {
                return true;
            };
            let Some(body) = cond.get_next(ast) else {
                return true;
            };
            if (rules & RULE_MINIMIZE_CONDITIONS) != 0
                && !is_clean_condition_allow_not(ast, cond, 3)
            {
                return true;
            }
            if (rules & RULE_MINIMIZE_EXIT_POINTS) != 0 {
                let mut budget = 64u32;
                if stmt_may_have_unlabeled_exit(ast, body, Token::CONTINUE, &mut budget) {
                    return true;
                }
            }
            false
        }

        Token::DO => {
            if (rules
                & (RULE_REMOVE_DEAD_CODE | RULE_MINIMIZE_CONDITIONS | RULE_MINIMIZE_EXIT_POINTS))
                == 0
            {
                return false;
            }
            let Some(body) = n.get_first_child(ast) else {
                return true;
            };
            let Some(cond) = body.get_next(ast) else {
                return true;
            };
            let cond_ok = if (rules & RULE_MINIMIZE_CONDITIONS) == 0 {
                has_unknown_boolean_value(ast, cond, 4)
            } else {
                is_clean_condition_allow_not(ast, cond, 3)
            };
            if !cond_ok {
                return true;
            }
            if (rules & RULE_REMOVE_DEAD_CODE) != 0
                && (!body.is_block(ast) || !body.has_children(ast))
            {
                return true;
            }
            if (rules & RULE_MINIMIZE_EXIT_POINTS) != 0 {
                let mut budget = 64u32;
                if stmt_may_have_unlabeled_exit(ast, body, Token::CONTINUE, &mut budget) {
                    return true;
                }
            }
            false
        }

        Token::FOR_IN | Token::FOR_OF | Token::FOR_AWAIT_OF => {
            if (rules & RULE_MINIMIZE_EXIT_POINTS) == 0 {
                return false;
            }
            let Some(body) = n.get_last_child(ast) else {
                return true;
            };
            let mut budget = 64u32;
            stmt_may_have_unlabeled_exit(ast, body, Token::CONTINUE, &mut budget)
        }

        Token::SWITCH | Token::LABEL => {
            (rules & (RULE_REMOVE_DEAD_CODE | RULE_MINIMIZE_EXIT_POINTS)) != 0
        }

        Token::TRY => {
            if (rules & RULE_REMOVE_DEAD_CODE) == 0 {
                return false;
            }
            let Some(body) = n.get_first_child(ast) else {
                return true;
            };
            let Some(catch_block) = body.get_next(ast) else {
                return true;
            };
            let finally_block = catch_block.get_next(ast);
            !body.has_children(ast)
                || (!catch_block.has_children(ast)
                    && finally_block.is_none_or(|f| !f.has_children(ast)))
        }

        Token::ARRAY_PATTERN | Token::OBJECT_PATTERN | Token::DEFAULT_VALUE => {
            (rules & RULE_REMOVE_DEAD_CODE) != 0
        }

        Token::HOOK => {
            if (rules & (RULE_REMOVE_DEAD_CODE | RULE_MINIMIZE_CONDITIONS)) == 0 {
                return false;
            }
            let Some(cond) = n.get_first_child(ast) else {
                return true;
            };
            let Some(then_node) = cond.get_next(ast) else {
                return true;
            };
            let Some(else_node) = then_node.get_next(ast) else {
                return true;
            };
            let cond_ok = if (rules & RULE_MINIMIZE_CONDITIONS) == 0 {
                has_unknown_boolean_value(ast, cond, 4)
            } else {
                is_clean_condition(ast, cond, 3)
            };
            if !cond_ok {
                return true;
            }
            if (rules & RULE_REMOVE_DEAD_CODE) != 0
                && !nodes_definitely_not_equal(ast, then_node, else_node)
            {
                return true;
            }
            if (rules & RULE_MINIMIZE_CONDITIONS) != 0
                && NodeUtil::is_boolean_result(ast, then_node)
                && NodeUtil::is_boolean_result(ast, else_node)
                && NodeUtil::get_boolean_value(ast, then_node) != Tri::UNKNOWN
                && NodeUtil::get_boolean_value(ast, else_node) != Tri::UNKNOWN
            {
                return true;
            }
            false
        }

        Token::COMMA => {
            if (rules & RULE_REMOVE_DEAD_CODE) == 0 {
                return false;
            }
            let Some(left) = n.get_first_child(ast) else {
                return true;
            };
            !is_fixed_point_unused_expr(ast, left, 8, true)
        }

        Token::COALESCE => (rules & (RULES_FOLD_CONSTANTS | RULE_SUBSTITUTE_ALT_LATE)) != 0,
        Token::TEMPLATELIT => (rules & (RULES_FOLD_CONSTANTS | RULES_SUBSTITUTE_ALT)) != 0,
        Token::ITER_SPREAD => (rules & RULES_FOLD_CONSTANTS) != 0,
        Token::INSTANCEOF => {
            (rules & RULES_FOLD_CONSTANTS) != 0
                && !n
                    .get_first_child(ast)
                    .is_some_and(|left| is_arith_operand_unknown(ast, left))
        }
        Token::OPTCHAIN_CALL | Token::OPTCHAIN_GETPROP | Token::OPTCHAIN_GETELEM => {
            if (rules & (RULE_REMOVE_DEAD_CODE | RULES_FOLD_CONSTANTS)) == 0 {
                return false;
            }
            !n.get_first_child(ast)
                .is_some_and(|left| is_opaque_expr(ast, left))
        }
        _ => true,
    }
}
