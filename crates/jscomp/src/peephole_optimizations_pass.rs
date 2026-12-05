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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 89e9466:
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
    syntactic_scope_cache::SyntacticScopeCache,
};
use closure_parsing::parser::feature_set::{Feature, FeatureSet};
use closure_rhino::{
    fast_hash::LookupMap,
    js_string::JsString,
    node::{Ast, NodeId},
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
        let prescreen_rules = PrescreenRules::new(&optimizations);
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
        let mut round_idx = 0usize;
        while changed_scope_nodes
            .as_ref()
            .is_none_or(|nodes| !nodes.is_empty())
        {
            // Rust-only (performance divergence): walk the AST directly in post-order instead of
            // building a `NodeTraversal` / `MemoizedScopeCreator` for every changed scope root,
            // filter high-frequency tokens inline before virtual dispatch, and pre-screen
            // provably-clean statements in parallel across `&Ast` workers into `PeepholeFixpoint`
            // on the first round (subsequent fixpoint rounds already have fresh marks).
            let mut fixpoint = match self.fixpoint_rules.as_deref() {
                Some(rules) => FixpointRun::start(compiler, rules),
                None => FixpointRun::default(),
            };
            if fixpoint.active
                && (round_idx == 0 || *PRESCREEN_MODE == PrescreenMode::Verify)
                && let Some(prescreen) = self.prescreen_rules
            {
                fixpoint.prescreen_parallel(
                    compiler,
                    prescreen,
                    root,
                    changed_scope_nodes.as_deref(),
                );
            }
            round_idx += 1;
            let mut walker = PeepWalker {
                candidates: self.candidates.as_deref(),
                peephole_optimizations: &mut self.peephole_optimizations,
                has_pending_features: false,
                last_script: None,
                last_node: None,
                fixpoint,
            };
            let result = catch_unwind(AssertUnwindSafe(|| match &changed_scope_nodes {
                None => {
                    if walker.fixpoint.active {
                        walker.traverse_full::<true>(compiler, root, None, false);
                    } else {
                        walker.traverse_full::<false>(compiler, root, None, false);
                    }
                    walker.flush_features(compiler, None);
                }
                Some(nodes) => {
                    for &scope_node in nodes {
                        let script = find_enclosing_script(compiler, scope_node);
                        if walker.fixpoint.active {
                            walker.traverse_scope_root::<true>(
                                compiler, scope_node, scope_node, script, false,
                            );
                        } else {
                            walker.traverse_scope_root::<false>(
                                compiler, scope_node, scope_node, script, false,
                            );
                        }
                        walker.flush_features(compiler, script);
                    }
                }
            }));
            let (last_script, last_node) = (walker.last_script, walker.last_node);
            walker
                .fixpoint
                .finish(compiler, &self.pass_name, changed_scope_nodes.is_none());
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
    fn mask_for_node(&self, ast: &Ast, n: NodeId, token: Token) -> u16 {
        match token {
            Token::NAME => {
                let mut mask = self.name_always;
                if self.name_undefined != 0
                    && n.string_payload(ast).is_some_and(|s| s == "undefined")
                {
                    mask |= self.name_undefined;
                }
                mask
            }
            Token::GETPROP => {
                let mut mask = self.getprop_always;
                if (self.getprop_window | self.getprop_literal) != 0
                    && let Some(left) = n.get_first_child(ast)
                {
                    match left.get_token(ast) {
                        Token::NAME
                            if self.getprop_window != 0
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
                    if self.assign_fold_late != 0 && is_foldable_assign_rhs(right.get_token(ast)) {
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

/// The bits of a mark that hold the clock.
const MARK_CLOCK: u32 = MARK_REVISIT - 1;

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
}

impl FixpointContext {
    /// Whether everything but the AST normalization and the optimizations is the same.
    fn same_reads(&self, other: &Self) -> bool {
        self.is_late_pass == other.is_late_pass
            // `AstAnalyzer::get_property_kind` asks the accessor summary only when getters are
            // not assumed pure; a summary gathered again is a new one, mostly with the same
            // content.
            && (self.assume_getters_are_pure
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

    /// Whether a statement whose visit changed nothing in `self` changes nothing in `later`
    /// either: `later` runs a subset of the optimizations of `self`, all else equal. When
    /// `self.normalized && !later.normalized`, only marks without `peephole_normalized_reads`
    /// (`MARK_TRANSFERABLE`) hold (`is_ast_normalized` only allows changes, except for that one
    /// path in `PeepholeReplaceKnownMethods`).
    fn donates_to(&self, later: &Self) -> DonorMode {
        if !self.same_reads(later)
            || !later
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
    }
}

impl PartialEq for FixpointContext {
    fn eq(&self, other: &Self) -> bool {
        self.optimizations == other.optimizations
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
        let mut rules = Box::new(Self {
            sensitive: [0; 256],
            script_features: Vec::new(),
            optimizations: Vec::with_capacity(optimizations.len()),
            is_late_pass,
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
            if (name == CLASS_SUBSTITUTE_ALTERNATE_SYNTAX
                && tokens.is_some_and(|ts| ts.contains(&Token::TRUE)))
                || (name == CLASS_FOLD_CONSTANTS
                    && tokens.is_some_and(|ts| ts.contains(&Token::ASSIGN)))
            {
                is_late_pass = true;
            }
            rules
                .optimizations
                .push((name, candidate_tokens_signature(tokens)));
        }
        rules.is_late_pass = is_late_pass;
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

/// The state at the start of the visit of a statement: change stamp, errors reported, sensitive
/// tokens met, `peephole_normalized_reads`.
type FixpointBefore = (i32, u64, u64, u64);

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
    resets: u32,
    sensitive: [u8; 256],
    script_features: Vec<Feature>,
    verify: bool,
    /// Above zero while a skipped statement is traversed for `verify`: nothing is decided or
    /// recorded then.
    verifying: u32,
    /// How many tokens of `sensitive` the traversal met.
    sensitive_met: u64,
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
            resets: 0,
            sensitive: [0; 256],
            script_features: Vec::new(),
            verify: false,
            verifying: 0,
            sensitive_met: 0,
            features_of: None,
            checked: 0,
            skipped: 0,
            recorded: 0,
            prescreened: 0,
        }
    }
}

impl FixpointRun {
    fn start(compiler: &mut AbstractCompiler, rules: &FixpointRules) -> Self {
        compiler.ast.track_data_changes();
        // Edits made since the last drain would otherwise get rounds after the clocks this
        // traversal records, and void its records needlessly.
        SyntacticScopeCache::drain_changes(compiler);
        let (_, _, resets) = SyntacticScopeCache::change_clock(compiler);
        let analyzer = compiler.get_ast_analyzer();
        compiler.statement_side_effects.begin(
            analyzer,
            resets,
            *FIXPOINT_MODE == FixpointMode::Verify || *PRESCREEN_MODE == PrescreenMode::Verify,
        );
        let options = compiler.get_options();
        let context = FixpointContext {
            optimizations: rules.optimizations.clone(),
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
        let mut records = std::mem::take(&mut compiler.peephole_fixpoint);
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
            resets,
            sensitive: rules.sensitive,
            script_features: rules.script_features.clone(),
            verify: *FIXPOINT_MODE == FixpointMode::Verify,
            verifying: 0,
            sensitive_met: 0,
            features_of: None,
            checked: 0,
            skipped: 0,
            recorded: 0,
            prescreened: 0,
        }
    }

    fn finish(self, compiler: &mut AbstractCompiler, pass_name: &str, full: bool) {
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
        compiler.peephole_fixpoint = self.records;
    }

    /// `PeepWalker::traverse_full` reaches a node with `token`.
    #[inline]
    fn enter_full(
        &mut self,
        compiler: &mut AbstractCompiler,
        token: Token,
        in_block: bool,
    ) -> FixpointEntry {
        let entry = if in_block && self.verifying == 0 {
            FixpointEntry::Record(self.before(compiler))
        } else {
            FixpointEntry::Plain
        };
        self.note_token(token);
        entry
    }

    /// `PeepWalker::traverse_scope_root` reaches the node `n` with `token`.
    #[inline]
    fn enter(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        token: Token,
        script: Option<NodeId>,
        in_block: bool,
        pending_features: bool,
    ) -> FixpointEntry {
        if !in_block || self.verifying != 0 {
            self.note_token(token);
            return FixpointEntry::Plain;
        }
        if !pending_features && self.holds(compiler, n, script) {
            self.skipped += 1;
            let mark = self.mark(n);
            let revisit = mark & MARK_REVISIT != 0;
            if revisit {
                // For the statement around this one.
                self.note_token(token);
            }
            if !self.verify {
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
        self.note_token(token);
        FixpointEntry::Record(before)
    }

    #[inline]
    fn note_token(&mut self, token: Token) {
        self.sensitive_met += u64::from(self.sensitive[token as usize & 0xff]);
    }

    #[inline]
    fn before(&self, compiler: &mut AbstractCompiler) -> FixpointBefore {
        (
            compiler.get_change_tracker().get_change_stamp(),
            compiler.reports_made(),
            self.sensitive_met,
            compiler.peephole_normalized_reads,
        )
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
                DonorMode::None => false,
            };
        context_ok
            && clock.features == self.features(compiler, script)
            && SyntacticScopeCache::unchanged_since(
                compiler,
                n,
                (clock.round, clock.flag_round, self.resets),
            )
    }

    /// Records whether the visit of the statement `n` changed nothing.
    #[inline]
    fn record(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        script: Option<NodeId>,
        unchanged: bool,
        transferable: bool,
        revisit: bool,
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
            self.records.clocks.len() as u32
                | if transferable { MARK_TRANSFERABLE } else { 0 }
                | if revisit { MARK_REVISIT } else { 0 }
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
        if after.0 != before.0 || after.1 != before.1 || pending_features || !tree_unchanged {
            panic!(
                "CLOSURE_RS_PEEPHOLE_FIXPOINT=verify: a skipped statement changed when traversed: \
                 change stamp {} -> {}, errors reported {} -> {}, features pending {}, tree \
                 unchanged since the record {}, statement {}",
                before.0,
                after.0,
                before.1,
                after.1,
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
    has_pending_features: bool,
    last_script: Option<NodeId>,
    last_node: Option<NodeId>,
    fixpoint: FixpointRun,
}

impl PeepWalker<'_> {
    /// `FIX`: whether the traversal keeps `PeepholeFixpoint` records (`self.fixpoint.active`);
    /// `in_block` then says whether the parent of `n` is a BLOCK, SCRIPT or MODULE_BODY, so that
    /// `n` is a statement.
    fn traverse_full<const FIX: bool>(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        current_script: Option<NodeId>,
        in_block: bool,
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
                let entry =
                    self.fixpoint
                        .enter(compiler, n, token, script, in_block, pending_features);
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
                self.fixpoint.enter_full(compiler, token, in_block)
            }
        } else {
            FixpointEntry::Plain
        };
        let child_in_block = FIX && is_statement_container(token);
        let mut child = n.get_first_child(compiler);
        while let Some(c) = child {
            let next = c.get_next(compiler);
            self.traverse_full::<FIX>(compiler, c, script, child_in_block);
            child = next;
        }
        if self.has_pending_features && is_scope_exit_token(token) {
            self.flush_features(compiler, script);
        }
        if FIX
            && let FixpointEntry::Verify(before, mark) = entry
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
                    self.fixpoint_record(compiler, n, token, script, before)
                }
                FixpointEntry::Verify(before, mark) => {
                    self.fixpoint.verifying -= 1;
                    compiler.statement_side_effects.set_suspended(false);
                    if mark & MARK_REVISIT == 0 {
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

    /// `FIX` and `in_block` as for `traverse_full`.
    fn traverse_scope_root<const FIX: bool>(
        &mut self,
        compiler: &mut AbstractCompiler,
        scope_node: NodeId,
        n: NodeId,
        current_script: Option<NodeId>,
        in_block: bool,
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
        // Rust-only (performance divergence): skip a statement whose last visit with this pass's
        // optimizations changed nothing and which has not changed since (`PeepholeFixpoint`).
        let entry = if FIX {
            let pending_features = self.has_pending_features;
            let entry = self
                .fixpoint
                .enter(compiler, n, token, script, in_block, pending_features);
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
        let mut child = n.get_first_child(compiler);
        while let Some(c) = child {
            let next = c.get_next(compiler);
            self.traverse_scope_root::<FIX>(compiler, scope_node, c, script, child_in_block);
            child = next;
        }
        if self.has_pending_features && is_scope_exit_token(token) {
            self.flush_features(compiler, script);
        }
        if FIX
            && let FixpointEntry::Verify(before, mark) = entry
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
                    self.fixpoint_record(compiler, n, token, script, before)
                }
                FixpointEntry::Verify(before, mark) => {
                    self.fixpoint.verifying -= 1;
                    compiler.statement_side_effects.set_suspended(false);
                    if mark & MARK_REVISIT == 0 {
                        let pending_features = self.has_pending_features;
                        self.fixpoint
                            .verify_unchanged(compiler, n, mark, before, pending_features);
                    }
                }
            }
        }
    }

    /// Records whether the visit of the statement `n` that began at `before` changed nothing.
    #[inline]
    fn fixpoint_record(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        token: Token,
        script: Option<NodeId>,
        before: FixpointBefore,
    ) {
        let pending_features = self.has_pending_features;
        let fixpoint = &mut self.fixpoint;
        let now = fixpoint.before(compiler);
        // Context tokens met: none, or only the statement's own (`token`, met first).
        let own = u64::from(fixpoint.sensitive[token as usize & 0xff]);
        let met = now.2 - before.2;
        let unchanged =
            !pending_features && now.0 == before.0 && now.1 == before.1 && (met == 0 || met == own);
        fixpoint.record(compiler, n, script, unchanged, now.3 == before.3, met != 0);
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
            let mut candidates = rules.mask_for_node(compiler, current_node, initial_token);
            if candidates == 0 {
                return;
            }
            self.last_script = current_script;
            self.last_node = Some(n);
            loop {
                let i = candidates.trailing_zeros() as usize;
                let optim = &mut self.peephole_optimizations[i];
                let result = optim.optimize_subtree(compiler, current_node);
                if rules.adds_features & (1 << i) != 0 && optim.has_new_features() {
                    self.has_pending_features = true;
                }
                let Some(result) = result else {
                    return;
                };
                current_node = result;
                next = i + 1;
                if next >= self.peephole_optimizations.len() {
                    return;
                }
                let remaining = (u16::MAX << i) << 1;
                let Some(token) = current_node.token_if_present(compiler) else {
                    break;
                };
                candidates = rules.mask_for_node(compiler, current_node, token) & remaining;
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
    first.is_expr_result(ast) && first.get_next(ast).is_some()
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

const RULES_SUBSTITUTE_ALT: u16 = RULE_SUBSTITUTE_ALT_EARLY | RULE_SUBSTITUTE_ALT_LATE;
const RULES_FOLD_CONSTANTS: u16 = RULE_FOLD_CONSTANTS_EARLY | RULE_FOLD_CONSTANTS_LATE;

#[derive(Clone, Copy)]
struct PrescreenRules {
    flags: u16,
}

impl PrescreenRules {
    fn new(optimizations: &[Box<dyn AbstractPeepholeOptimization>]) -> Option<Self> {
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
}

struct PrescreenCtx<'a> {
    ast: &'a Ast,
    rules: u16,
    normalized: bool,
    sensitive: [u8; 256],
    has_script_features: bool,
    script_features: &'a LookupMap<NodeId, u32>,
}

impl FixpointRun {
    /// Rust-only (performance divergence): scans statements read-only in parallel across `&Ast`
    /// workers before `traverse_full` or large `changed_scope_nodes` batches (`>= 128`), marking
    /// statements proven to trigger zero peephole changes in `PeepholeFixpoint::marks` so the
    /// main-thread traversal skips them in O(1) and Round 2+ reuses the marks directly.
    fn prescreen_parallel(
        &mut self,
        compiler: &mut AbstractCompiler,
        prescreen: PrescreenRules,
        root: NodeId,
        changed_scope_nodes: Option<&[NodeId]>,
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
        if let Some(nodes) = changed_scope_nodes {
            let min_scopes = if mode == PrescreenMode::Verify {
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

        let threads = if mode == PrescreenMode::Verify {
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

        let ctx = PrescreenCtx {
            ast,
            rules: prescreen.flags,
            normalized,
            sensitive: self.sensitive,
            has_script_features,
            script_features: &script_features_map,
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
                        prescreen_statement::<true>(&ctx, stmt, features, &mut out);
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
        let mut clock_for_features: [(u32, u32); 4] = [(u32::MAX, 0); 4];
        let mut cached_clocks = 0usize;
        let mut total_prescreened = 0u64;
        for worker_results in batches {
            for (_, stmts) in worker_results {
                for item in stmts {
                    let clock_idx = {
                        let mut found = 0u32;
                        for &(f, idx) in &clock_for_features[..cached_clocks] {
                            if f == item.features {
                                found = idx;
                                break;
                            }
                        }
                        if found != 0 {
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
                        }
                    };
                    let mark = clock_idx
                        | if item.transferable {
                            MARK_TRANSFERABLE
                        } else {
                            0
                        }
                        | if item.revisit { MARK_REVISIT } else { 0 };
                    self.records.marks.set(item.stmt, mark);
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

/// Returns the body `BLOCK` if `stmt` is a top-level IIFE (`(function(){...})()` or
/// `!function(){...}()`) whose body has more than `PRESCREEN_STMT_CHUNK` statements.
fn large_iife_body(ast: &Ast, stmt: NodeId) -> Option<NodeId> {
    if !stmt.is_expr_result(ast) {
        return None;
    }
    let mut expr = stmt.get_first_child(ast)?;
    if matches!(
        expr.get_token(ast),
        Token::NOT | Token::POS | Token::NEG | Token::VOID | Token::BITNOT
    ) {
        expr = expr.get_first_child(ast)?;
    }
    if !expr.is_call(ast) {
        return None;
    }
    let callee = expr.get_first_child(ast)?;
    if !callee.is_function(ast) {
        return None;
    }
    let body = callee.get_last_child(ast)?;
    if !body.is_block(ast) {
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

fn push_statement_chunks(
    ast: &Ast,
    container: NodeId,
    features: u32,
    full: bool,
    units: &mut Vec<PrescreenUnit>,
) {
    let mut cur = container.get_first_child(ast);
    while let Some(first) = cur {
        let mut count = 0usize;
        let mut c = Some(first);
        while let Some(node) = c {
            if full && large_iife_body(ast, node).is_some() {
                if count > 0 {
                    units.push(PrescreenUnit::FullRange {
                        first,
                        count,
                        features,
                    });
                }
                let body = large_iife_body(ast, node).unwrap();
                push_statement_chunks(ast, body, features, true, units);
                cur = node.get_next(ast);
                count = 0;
                break;
            }
            count += 1;
            c = node.get_next(ast);
            if count >= PRESCREEN_STMT_CHUNK {
                units.push(if full {
                    PrescreenUnit::FullRange {
                        first,
                        count,
                        features,
                    }
                } else {
                    PrescreenUnit::ScopeRange {
                        first,
                        count,
                        features,
                    }
                });
                cur = c;
                count = 0;
                break;
            }
        }
        if count > 0 {
            units.push(if full {
                PrescreenUnit::FullRange {
                    first,
                    count,
                    features,
                }
            } else {
                PrescreenUnit::ScopeRange {
                    first,
                    count,
                    features,
                }
            });
            break;
        }
        if c.is_none() && cur == Some(first) {
            break;
        }
    }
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
        push_statement_chunks(ast, root, features, true, units);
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
            push_statement_chunks(ast, c, features, true, units);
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
            let mut count = 0usize;
            let mut c = b.get_first_child(ast);
            while let Some(n) = c {
                count += 1;
                if count > PRESCREEN_STMT_CHUNK * 2 {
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
            push_statement_chunks(ast, body.unwrap(), features, false, units);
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
    let container = match scope_node.get_token(ctx.ast) {
        Token::FUNCTION => match scope_node.get_last_child(ctx.ast) {
            Some(body) if body.is_block(ctx.ast) => body,
            _ => return,
        },
        t if is_statement_container(t) => scope_node,
        _ => return,
    };
    let mut cur = container.get_first_child(ctx.ast);
    while let Some(stmt) = cur {
        prescreen_statement::<true>(ctx, stmt, features, out);
        cur = stmt.get_next(ctx.ast);
    }
}

#[derive(Clone, Copy)]
struct SubtreeStatus {
    clean: bool,
    sensitive: bool,
    transferable: bool,
}

fn prescreen_statement<const STOP_AT_NESTED_SCOPE: bool>(
    ctx: &PrescreenCtx<'_>,
    stmt: NodeId,
    features: u32,
    out: &mut Vec<CleanStmt>,
) -> SubtreeStatus {
    let token = stmt.get_token(ctx.ast);
    if STOP_AT_NESTED_SCOPE && matches!(token, Token::FUNCTION | Token::SCRIPT) {
        return SubtreeStatus {
            clean: false,
            sensitive: true,
            transferable: false,
        };
    }
    let self_sensitive = ctx.sensitive[token as usize & 0xff] != 0;
    let child_in_block = is_statement_container(token);

    let out_start = out.len();
    let mut clean_below = true;
    let mut sensitive_below = false;
    let mut transferable = true;

    let mut child = stmt.get_first_child(ctx.ast);
    while let Some(c) = child {
        let status = if child_in_block {
            prescreen_statement::<STOP_AT_NESTED_SCOPE>(ctx, c, features, out)
        } else {
            prescreen_expr_or_subnode::<STOP_AT_NESTED_SCOPE>(ctx, c, features, out)
        };
        clean_below &= status.clean;
        sensitive_below |= status.sensitive;
        transferable &= status.transferable;
        child = c.get_next(ctx.ast);
    }

    if !sensitive_below && clean_below {
        if self_sensitive {
            // Every node below `stmt` is clean and non-sensitive; `MARK_REVISIT` skips traversing
            // the children and still visits `stmt` itself on the main thread. Drop redundant inner
            // statement marks since `stmt` skips its entire subtree.
            out.truncate(out_start);
            out.push(CleanStmt {
                stmt,
                features,
                revisit: true,
                transferable,
            });
            return SubtreeStatus {
                clean: false,
                sensitive: true,
                transferable,
            };
        }
        let self_may_change = node_may_change(ctx, stmt, token);
        if !self_may_change {
            // Drop redundant inner statement marks since `stmt` skips its entire subtree.
            out.truncate(out_start);
            out.push(CleanStmt {
                stmt,
                features,
                revisit: false,
                transferable,
            });
            return SubtreeStatus {
                clean: true,
                sensitive: false,
                transferable,
            };
        }
    }

    SubtreeStatus {
        clean: false,
        sensitive: self_sensitive || sensitive_below,
        transferable,
    }
}

fn prescreen_expr_or_subnode<const STOP_AT_NESTED_SCOPE: bool>(
    ctx: &PrescreenCtx<'_>,
    n: NodeId,
    features: u32,
    out: &mut Vec<CleanStmt>,
) -> SubtreeStatus {
    let token = n.get_token(ctx.ast);
    if STOP_AT_NESTED_SCOPE && matches!(token, Token::FUNCTION | Token::SCRIPT) {
        return SubtreeStatus {
            clean: false,
            sensitive: true,
            transferable: false,
        };
    }
    let self_sensitive = ctx.sensitive[token as usize & 0xff] != 0;
    let child_in_block = is_statement_container(token);

    let mut clean = !self_sensitive && !node_may_change(ctx, n, token);
    let mut sensitive = self_sensitive;
    let mut transferable = true;

    let mut child = n.get_first_child(ctx.ast);
    while let Some(c) = child {
        let status = if child_in_block {
            prescreen_statement::<STOP_AT_NESTED_SCOPE>(ctx, c, features, out)
        } else {
            prescreen_expr_or_subnode::<STOP_AT_NESTED_SCOPE>(ctx, c, features, out)
        };
        clean &= status.clean;
        sensitive |= status.sensitive;
        transferable &= status.transferable;
        child = c.get_next(ctx.ast);
    }

    SubtreeStatus {
        clean,
        sensitive,
        transferable,
    }
}

/// Returns `true` iff `n` is guaranteed to have `ValueType::UNDETERMINED`, no known number/string/
/// bigint/boolean value, and is not a literal or compound operator.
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
        Token::GETPROP | Token::GETELEM | Token::CALL | Token::THIS => true,
        _ => false,
    }
}

#[inline]
fn is_non_nan_number(ast: &Ast, n: NodeId) -> bool {
    n.is_number(ast) && !n.get_double(ast).is_nan()
}

#[inline]
fn is_non_nan_primitive(ast: &Ast, n: NodeId) -> bool {
    match n.get_token(ast) {
        Token::NUMBER => !n.get_double(ast).is_nan(),
        Token::STRINGLIT | Token::NULL | Token::TRUE | Token::FALSE => true,
        Token::VOID => n
            .get_first_child(ast)
            .is_some_and(|c| c.is_number(ast) && c.get_double(ast) == 0.0),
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
    if target.is_name(ast) {
        return true;
    }
    if !NodeUtil::is_normal_get(ast, target) {
        return false;
    }
    let mut cur = target.get_first_child(ast);
    while let Some(c) = cur {
        if NodeUtil::is_normal_get(ast, c) {
            cur = c.get_first_child(ast);
        } else {
            return c.is_this(ast) || (c.is_name(ast) && !NodeUtil::is_immutable_value(ast, c));
        }
    }
    false
}

/// Pure `&Ast` conservative check guaranteeing `AstAnalyzer::function_call_has_side_effects == true`.
#[inline]
fn call_definitely_has_side_effects(ast: &Ast, call: NodeId) -> bool {
    if call.is_no_side_effects_call(ast)
        || call.is_only_modifies_arguments_call(ast)
        || call.is_only_modifies_this_call(ast)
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
            if *method == "valueOf"
                || *method == "toString"
                || *method == "test"
                || *method == "exec"
                || *method == "match"
                || *method == "replace"
                || *method == "search"
                || *method == "split"
            {
                return false;
            }
            let Some(recv) = callee.get_first_child(ast) else {
                return false;
            };
            !(recv.is_name(ast) && recv.string_payload(ast).is_some_and(|s| *s == "Math"))
        }
        _ => true,
    }
}

/// Pure `&Ast` conservative check guaranteeing `AstAnalyzer::constructor_call_has_side_effects == true`.
#[inline]
fn new_definitely_has_side_effects(ast: &Ast, new_node: NodeId) -> bool {
    if new_node.is_no_side_effects_call(ast) || new_node.is_only_modifies_arguments_call(ast) {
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
                    (rules & RULE_REPLACE_KNOWN_METHODS) != 0
                        && is_known_methods_getprop_target(ast, target, prop)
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
                && is_foldable_assign_rhs(right.get_token(ast))
            {
                return true;
            }
            (rules & RULE_REMOVE_DEAD_CODE) != 0 && is_dead_assign_candidate(ast, left, right)
        }

        Token::ASSIGN_SUB => (rules & (RULES_SUBSTITUTE_ALT | RULES_FOLD_CONSTANTS)) != 0,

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
                return !right.is_number(ast) && !is_opaque_expr(ast, right);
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
            let ft = first.get_token(ast);
            if (rules & RULE_SUBSTITUTE_ALT_EARLY) != 0 && ft == Token::COMMA {
                return true;
            }
            if (rules & RULE_REMOVE_DEAD_CODE) != 0 {
                let definitely_side_effectful = assign_definitely_has_side_effects(ast, first)
                    || matches!(
                        ft,
                        Token::INC
                            | Token::DEC
                            | Token::DELPROP
                            | Token::AWAIT
                            | Token::YIELD
                            | Token::THROW
                            | Token::DYNAMIC_IMPORT
                    )
                    || (ft == Token::CALL && call_definitely_has_side_effects(ast, first))
                    || (ft == Token::NEW && new_definitely_has_side_effects(ast, first));
                if !definitely_side_effectful {
                    return true;
                }
            }
            if (rules & RULE_MINIMIZE_CONDITIONS) != 0 {
                let safe_for_min_cond = assign_definitely_has_side_effects(ast, first)
                    || matches!(
                        ft,
                        Token::CALL
                            | Token::INC
                            | Token::DEC
                            | Token::DELPROP
                            | Token::AWAIT
                            | Token::YIELD
                    );
                if !safe_for_min_cond {
                    return true;
                }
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
            if (rules & RULE_MINIMIZE_CONDITIONS) != 0 {
                return true;
            }
            if (rules & RULES_SUBSTITUTE_ALT) != 0
                && let Some(first) = n.get_first_child(ast)
            {
                return first.is_void(ast)
                    || (first.is_name(ast)
                        && first.string_payload(ast).is_some_and(|s| *s == "undefined"));
            }
            false
        }

        Token::THROW => (rules & RULE_MINIMIZE_CONDITIONS) != 0,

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
            if (rules & RULE_SUBSTITUTE_ALT_LATE) != 0
                && let Some(first) = n.get_first_child(ast)
                && first.is_string_lit(ast)
                && first.get_next(ast).is_some()
            {
                return true;
            }
            false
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
            true
        }

        Token::POS | Token::NEG | Token::BITNOT => {
            (rules & RULES_FOLD_CONSTANTS) != 0
                && !n
                    .get_first_child(ast)
                    .is_some_and(|c| is_opaque_expr(ast, c))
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
            !((l_op && (r_op || is_non_nan_primitive(ast, right)))
                || (r_op && is_non_nan_primitive(ast, left)))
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
            !((l_op && is_non_nan_primitive(ast, right))
                || (r_op && is_non_nan_primitive(ast, left)))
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
            let l_op = is_opaque_expr(ast, left);
            let r_op = is_opaque_expr(ast, right);
            if l_op && r_op {
                return false;
            }
            let is_non_zero_num_or_non_empty_str = |x: NodeId| {
                (x.is_number(ast) && {
                    let v = x.get_double(ast);
                    v != 0.0 && !v.is_nan()
                }) || (x.is_string_lit(ast) && x.string_payload(ast).is_some_and(|s| !s.is_empty()))
            };
            !((l_op && is_non_zero_num_or_non_empty_str(right))
                || (r_op && is_non_zero_num_or_non_empty_str(left)))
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
            let l_op = is_opaque_expr(ast, left);
            let r_op = is_opaque_expr(ast, right);
            let is_non_zero = |x: NodeId| {
                x.is_number(ast) && {
                    let v = x.get_double(ast);
                    v != 0.0 && !v.is_nan()
                }
            };
            !((l_op && (r_op || is_non_zero(right))) || (r_op && is_non_zero(left)))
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
            let l_op = is_opaque_expr(ast, left);
            let r_op = is_opaque_expr(ast, right);
            let is_non_one = |x: NodeId| {
                x.is_number(ast) && {
                    let v = x.get_double(ast);
                    v != 1.0 && !v.is_nan()
                }
            };
            // Opaque/number operands have higher precedence than MUL so neither associative nor
            // commutative rotation triggers in SubstituteAlternateSyntax(late).
            !((l_op && (r_op || is_non_one(right))) || (r_op && is_non_one(left)))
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
            let l_op = is_opaque_expr(ast, left);
            let r_op = is_opaque_expr(ast, right);
            let is_non_one = |x: NodeId| {
                x.is_number(ast) && {
                    let v = x.get_double(ast);
                    v != 1.0 && !v.is_nan()
                }
            };
            !((l_op && (r_op || is_non_one(right))) || (r_op && is_non_nan_number(ast, left)))
        }

        Token::MOD
        | Token::EXPONENT
        | Token::BITAND
        | Token::BITOR
        | Token::BITXOR
        | Token::LSH
        | Token::RSH
        | Token::URSH => {
            if (rules & (RULES_FOLD_CONSTANTS | RULE_SUBSTITUTE_ALT_LATE)) == 0 {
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
            !((l_op && (r_op || is_non_nan_number(ast, right)))
                || (r_op && is_non_nan_number(ast, left)))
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
                if !is_opaque_expr(ast, left) {
                    return true;
                }
                if n.get_parent(ast)
                    .is_some_and(|p| p.get_token(ast) == token && p.get_first_child(ast) == Some(n))
                    && !is_opaque_expr(ast, right)
                {
                    return true;
                }
            }
            false
        }

        Token::BLOCK => {
            if (rules
                & (RULE_REMOVE_DEAD_CODE
                    | RULE_MINIMIZE_CONDITIONS
                    | RULE_COLLECT_PROP_ASSIGNS
                    | RULE_MINIMIZE_EXIT_POINTS))
                != 0
            {
                return true;
            }
            if (rules & RULE_STATEMENT_FUSION) != 0 && is_statement_fusion_block_candidate(ast, n) {
                return true;
            }
            if (rules & RULE_EXPLOIT_ASSIGNS) != 0 {
                let mut cur = n.get_first_child(ast);
                while let Some(c) = cur {
                    if NodeUtil::is_expr_assign(ast, c) && c.get_next(ast).is_some() {
                        return true;
                    }
                    cur = c.get_next(ast);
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

        Token::IF => (rules & (RULE_REMOVE_DEAD_CODE | RULE_MINIMIZE_CONDITIONS)) != 0,
        Token::FOR | Token::WHILE | Token::DO => {
            (rules & (RULE_REMOVE_DEAD_CODE | RULE_MINIMIZE_CONDITIONS | RULE_MINIMIZE_EXIT_POINTS))
                != 0
        }
        Token::FOR_IN | Token::FOR_OF | Token::FOR_AWAIT_OF => {
            (rules & RULE_MINIMIZE_EXIT_POINTS) != 0
        }
        Token::SWITCH | Token::LABEL => {
            (rules & (RULE_REMOVE_DEAD_CODE | RULE_MINIMIZE_EXIT_POINTS)) != 0
        }
        Token::TRY | Token::ARRAY_PATTERN | Token::OBJECT_PATTERN | Token::DEFAULT_VALUE => {
            (rules & RULE_REMOVE_DEAD_CODE) != 0
        }
        Token::HOOK => (rules & (RULE_REMOVE_DEAD_CODE | RULE_MINIMIZE_CONDITIONS)) != 0,
        Token::COMMA => (rules & RULE_REMOVE_DEAD_CODE) != 0,
        Token::COALESCE => (rules & (RULES_FOLD_CONSTANTS | RULE_SUBSTITUTE_ALT_LATE)) != 0,
        Token::TEMPLATELIT => (rules & (RULES_FOLD_CONSTANTS | RULES_SUBSTITUTE_ALT)) != 0,
        Token::ITER_SPREAD | Token::INSTANCEOF => (rules & RULES_FOLD_CONSTANTS) != 0,
        Token::OPTCHAIN_CALL | Token::OPTCHAIN_GETPROP | Token::OPTCHAIN_GETELEM => {
            (rules & (RULE_REMOVE_DEAD_CODE | RULES_FOLD_CONSTANTS)) != 0
        }
        _ => true,
    }
}
