/*
 * Copyright 2009 The Closure Compiler Authors.
 * Copyright 2018 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/AbstractScope.java,
//   src/com/google/javascript/jscomp/FlowSensitiveInlineVariables.java.

//! Port of `FlowSensitiveInlineVariables.java`.
//!
//! Inline variables when possible. Using the information from [`MaybeReachingVariableUse`] and
//! [`MustBeReachingVariableDef`], this pass attempts to inline a variable by placing the value at
//! the definition where the variable is used. The basic requirements for inlining are the
//! following:
//!
//! - There is exactly one reaching definition at the use of that variable
//! - There is exactly one use for that definition of the variable
//!
//! Other requirements can be found in `Candidate::can_inline`. Currently this pass does not
//! operate on the global scope due to compilation time.
//!
//! Rust shape: Java's per-function fields `cfg`, `candidates`, `reachingDef` and `reachingUses`
//! ("persistent in the whole execution of enter scope") are locals of `enter_scope`. The CFG is
//! owned by the analysis that annotates it: `MustBeReachingVariableDef` while candidates are
//! gathered, then `MaybeReachingVariableUse` (Java shares one graph object, and the second
//! analysis re-initializes its annotations in the same order).

use crate::abstract_compiler::AbstractCompiler;
use crate::accessor_summary::AccessorSummary;
use crate::ast_analyzer::{AstAnalyzer, TypedAstAnalyzerContext};
use crate::check_unreachable_code::needs_no_graph;
use crate::compiler_pass::CompilerPass;
use crate::control_flow_analysis::ControlFlowAnalysis;
use crate::control_flow_graph::ControlFlowGraph;
use crate::data_flow_analysis::{DataFlowAnalysis, compute_escaped};
use crate::evaluation_order::EvaluationOrder;
use crate::function_vars::{
    CollectedVars, FunctionVars, IIFE_SPLIT_MAX_DEPTH, IIFE_SPLIT_MIN_CHARS, callee_iife_function,
    lpt_char_runs, lpt_indices, should_split_cached_iife, splittable_iife_body, unwrap_iife_call,
};
use crate::graph::adjacency_graph::AdjacencyGraph;
use crate::graph::check_paths_between_nodes::CheckPathsBetweenNodes;
use crate::live_variables_analysis;
use crate::maybe_reaching_variable_use::MaybeReachingVariableUse;
use crate::must_be_reaching_variable_def::{
    BorrowedMustDef, Definition, DenseVarSet, MustBeReachingVariableDef, PreparedMustDef,
};
use crate::node_traversal::{Callback, NodeTraversal, ScopedCallback};
use crate::node_util::NodeUtil;
use crate::parallel_parse::ParallelAnalysisMode;
use crate::scope::ScopeId;
use crate::scope_creator::ScopeCreator;
use crate::syntactic_scope_cache::{DeepFunctionStamp, SyntacticScopeCache};
use crate::syntactic_scope_creator::{SyntacticScopeCreator, ensure_ancestor_scope};
use crate::var::VarId;
use closure_rhino::fast_hash::{IndexMap, IndexSet, LookupMap, LookupSet};
use closure_rhino::js_string::JsString;
use closure_rhino::node::{Ast, NodeId};
use closure_rhino::token::Token;
use closure_rhino::{check_argument, check_not_null, check_state};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::sync::{Arc, LazyLock};

#[derive(Clone, Copy, PartialEq, Eq)]
enum FsivParallelMode {
    Off,
    On,
    Verify,
}

/// `CLOSURE_RS_FSIV_PARALLEL=off` disables parallel single-pass `&Ast` candidate analysis and
/// direct apply; `=verify` runs both the worker plan and serial `inline_function_body` and
/// asserts exact parity on every function.
static FSIV_PARALLEL_MODE: LazyLock<FsivParallelMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_FSIV_PARALLEL").as_deref() {
            Ok("off") => FsivParallelMode::Off,
            Ok("verify") => FsivParallelMode::Verify,
            _ => FsivParallelMode::On,
        },
    );

static USE_CLEAN_CACHE: LazyLock<bool> =
    LazyLock::new(|| std::env::var("CLOSURE_RS_FSIV_CACHE").as_deref() != Ok("off"));

/// `CLOSURE_RS_FSIV_CACHE=verify`: a function the clean records would skip is inlined into
/// anyway, and must inline nothing.
static VERIFY_CLEAN_CACHE: LazyLock<bool> =
    LazyLock::new(|| std::env::var("CLOSURE_RS_FSIV_CACHE").as_deref() == Ok("verify"));

/// Rust-only (performance divergence): the stamp a function's clean record is taken under
/// (`FlowInlineCleanCache`).
#[derive(Clone)]
enum CleanKey {
    /// No record is taken (the cache is off).
    None,
    /// A leaf function: `SyntacticScopeCache::subtree_stamp_with_flags`.
    Leaf((u32, u32)),
    /// A function with functions in it: their stamps too (`DeepFunctionStamp`), as which of
    /// its variables they use decides what may be inlined (`computeEscaped`).
    Deep(DeepFunctionStamp),
}

/// Rust-only (performance divergence): compiler-owned cache of unchanged leaf functions known to
/// produce zero flow-sensitive inlines under the current purity environment (`AccessorSummary`,
/// `has_reg_exp_global_references`, `assume_getters_are_pure` and
/// `assume_private_reads_are_pure`). Per-function `SIDE_EFFECT_FLAGS`
/// updates are tracked per subtree via `SyntacticScopeCache::subtree_stamp_with_flags`.
#[derive(Default)]
pub(crate) struct FlowInlineCleanCache {
    accessor_summary: Option<Arc<AccessorSummary>>,
    has_reg_exp_global_references: bool,
    assume_getters_are_pure: bool,
    assume_private_reads_are_pure: bool,
    clean_leaves: LookupMap<NodeId, (u32, u32)>,
    /// The same for functions with functions in them, under their `DeepFunctionStamp`.
    clean_deep: LookupMap<NodeId, DeepFunctionStamp>,
}

impl FlowInlineCleanCache {
    fn sync_environment(
        &mut self,
        accessor_summary: Option<&Arc<AccessorSummary>>,
        has_reg_exp_global_references: bool,
        assume_getters_are_pure: bool,
        assume_private_reads_are_pure: bool,
    ) {
        let accessor_same = match (&self.accessor_summary, accessor_summary) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b) || a == b,
            (None, None) => true,
            _ => false,
        };
        if !accessor_same
            || self.has_reg_exp_global_references != has_reg_exp_global_references
            || self.assume_getters_are_pure != assume_getters_are_pure
            || self.assume_private_reads_are_pure != assume_private_reads_are_pure
        {
            self.clean_leaves.clear();
            self.clean_deep.clear();
        }
        self.accessor_summary = accessor_summary.cloned();
        self.has_reg_exp_global_references = has_reg_exp_global_references;
        self.assume_getters_are_pure = assume_getters_are_pure;
        self.assume_private_reads_are_pure = assume_private_reads_are_pure;
    }

    /// Whether `fn_node` has a clean record that still holds: it would inline nothing.
    fn is_clean(compiler: &mut AbstractCompiler, fn_node: NodeId, is_leaf: bool) -> bool {
        if is_leaf {
            let own = SyntacticScopeCache::subtree_stamp_with_flags(compiler, fn_node);
            compiler.flow_inline_clean_cache.clean_leaves.get(&fn_node) == Some(&own)
        } else {
            let Some(&kept) = compiler.flow_inline_clean_cache.clean_deep.get(&fn_node) else {
                return false;
            };
            SyntacticScopeCache::deep_function_stamp_is_current(compiler, fn_node, kept)
        }
    }

    /// The stamp to take `fn_node`'s clean record under, before its work.
    fn key_now(compiler: &mut AbstractCompiler, fn_node: NodeId, is_leaf: bool) -> CleanKey {
        if is_leaf {
            CleanKey::Leaf(SyntacticScopeCache::subtree_stamp_with_flags(
                compiler, fn_node,
            ))
        } else {
            CleanKey::Deep(SyntacticScopeCache::deep_function_stamp(compiler, fn_node))
        }
    }

    /// Records `fn_node` as clean (it inlined nothing and no inlining was refused for a name of
    /// an outer scope) under `key`, unless it changed since the key was taken (`worked`: its work
    /// ran in between).
    fn record(compiler: &mut AbstractCompiler, fn_node: NodeId, key: &CleanKey, worked: bool) {
        match *key {
            CleanKey::None => {}
            CleanKey::Leaf(stamp) => {
                if !worked
                    || SyntacticScopeCache::subtree_stamp_with_flags(compiler, fn_node) == stamp
                {
                    compiler
                        .flow_inline_clean_cache
                        .clean_leaves
                        .insert(fn_node, stamp);
                }
            }
            CleanKey::Deep(stamp) => {
                if !worked
                    || SyntacticScopeCache::deep_function_stamp_is_current(compiler, fn_node, stamp)
                {
                    compiler
                        .flow_inline_clean_cache
                        .clean_deep
                        .insert(fn_node, stamp);
                }
            }
        }
    }
}

pub struct FlowSensitiveInlineVariables {
    side_effect_predicate: SideEffectPredicate,
}

struct SideEffectPredicate {
    // Check if there are side effects affecting the value of any of these names
    // (but not properties defined on that name)
    names_to_check: Option<LookupSet<JsString>>,
}

impl SideEffectPredicate {
    // port: FlowSensitiveInlineVariables.SideEffectPredicate#SideEffectPredicate()
    fn new() -> Self {
        Self {
            names_to_check: None,
        }
    }

    // port: FlowSensitiveInlineVariables.SideEffectPredicate#SideEffectPredicate(Set)
    fn new_with_names(names: LookupSet<JsString>) -> Self {
        Self {
            names_to_check: Some(names),
        }
    }

    // port: FlowSensitiveInlineVariables.SideEffectPredicate#apply
    fn apply(
        &self,
        compiler: &mut AbstractCompiler,
        ast_analyzer: &AstAnalyzer,
        n: Option<NodeId>,
    ) -> bool {
        // When the node is null it means, we reached the implicit return
        // where the function returns (possibly without an return statement)
        let Some(n) = n else {
            return false;
        };

        if let Some(names_to_check) = &self.names_to_check
            && n.is_name(compiler)
            && names_to_check.contains(n.get_string_ref(compiler))
            && NodeUtil::is_l_value(compiler, n)
        {
            // the name is being written to. this is a problem, unless it is part of a top-level
            // assign chain and the write will take place after all CFG node subexpressions are
            // evaluated
            return !is_top_level_assign_target(compiler, n);
        }

        // TODO(user): We only care about calls to functions that
        // passes one of the dependent variable to a non-side-effect free
        // function.
        if (n.is_call(compiler)
            || n.is_opt_chain_call(compiler)
            || n.is_tagged_template_lit(compiler))
            && ast_analyzer.function_call_has_side_effects(compiler, n)
        {
            return true;
        }

        if n.is_new(compiler) && ast_analyzer.constructor_call_has_side_effects(compiler, n) {
            return true;
        }

        if n.is_del_prop(compiler) {
            return true;
        }

        if (n.is_get_prop(compiler) || n.is_get_elem(compiler)) && NodeUtil::is_l_value(compiler, n)
        {
            return self.names_to_check.is_none() || !is_top_level_assign_target(compiler, n);
        }

        match n.get_token(compiler) {
            token if ControlFlowGraph::children_start_new_cfg_nodes(token) => false,
            Token::FUNCTION | Token::FOR => n
                .get_second_child(compiler)
                .is_some_and(|cur| self.apply(compiler, ast_analyzer, Some(cur))),
            Token::WHILE
            | Token::IF
            | Token::FOR_IN
            | Token::FOR_OF
            | Token::FOR_AWAIT_OF
            | Token::CASE
            | Token::CATCH
            | Token::WITH => n
                .get_first_child(compiler)
                .is_some_and(|cur| self.apply(compiler, ast_analyzer, Some(cur))),
            Token::DO => n
                .get_last_child(compiler)
                .is_some_and(|cur| self.apply(compiler, ast_analyzer, Some(cur))),
            _ => {
                let mut c = n.get_first_child(compiler);
                while let Some(cur) = c {
                    if self.apply(compiler, ast_analyzer, Some(cur)) {
                        return true;
                    }
                    c = cur.get_next(compiler);
                }
                false
            }
        }
    }
}

/// Rust-only: returns whether `call_node`'s `GETPROP`/`OPTCHAIN_GETPROP` receiver carries an
/// uncolored `JSType` (which would require `&mut JSTypeRegistry` in `AstAnalyzer::is_typed_as_string`).
fn call_receiver_has_uncolored_jstype(ast: &Ast, call_node: NodeId) -> bool {
    let Some(callee) = call_node.get_first_child(ast) else {
        return false;
    };
    if callee.is_get_prop(ast) || callee.is_opt_chain_get_prop(ast) {
        callee
            .get_first_child(ast)
            .is_some_and(|r| r.has_jstype(ast))
    } else {
        false
    }
}

/// Rust-only: returns whether any node in `root`'s subtree has an uncolored `JSType`.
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

/// Rust-only (performance divergence): read-only `&Ast` version of `SideEffectPredicate::apply`,
/// returning `None` if a call requires `&mut JSTypeRegistry` to resolve an uncolored `JSType`.
fn side_effect_predicate_readonly(
    ast: &Ast,
    ast_analyzer: &AstAnalyzer,
    deps_to_check: Option<(&PreparedMustDef<'_>, &DenseVarSet)>,
    n: Option<NodeId>,
) -> Option<bool> {
    let Some(n) = n else {
        return Some(false);
    };

    if let Some((prepared, deps)) = deps_to_check
        && !deps.is_empty()
        && n.is_name(ast)
        && let Some(slot) = prepared.lookup_slot(n.get_string_ref(ast))
        && deps.contains(slot)
        && NodeUtil::is_l_value(ast, n)
    {
        return Some(!is_top_level_assign_target(ast, n));
    }

    if n.is_call(ast) || n.is_opt_chain_call(ast) || n.is_tagged_template_lit(ast) {
        if ast_analyzer.uses_types_for_local_optimization()
            && call_receiver_has_uncolored_jstype(ast, n)
        {
            return None;
        }
        let mut cx = TypedAstAnalyzerContext {
            ast,
            type_registry: None,
        };
        if ast_analyzer.function_call_has_side_effects(&mut cx, n) {
            return Some(true);
        }
    }

    if n.is_new(ast) && ast_analyzer.constructor_call_has_side_effects(ast, n) {
        return Some(true);
    }

    if n.is_del_prop(ast) {
        return Some(true);
    }

    if (n.is_get_prop(ast) || n.is_get_elem(ast)) && NodeUtil::is_l_value(ast, n) {
        return Some(deps_to_check.is_none() || !is_top_level_assign_target(ast, n));
    }

    ControlFlowGraph::try_any_same_cfg_child(ast, n, |cur| {
        side_effect_predicate_readonly(ast, ast_analyzer, deps_to_check, Some(cur))
    })
}

/// Rust-only (performance divergence): `(fn_node, body, analysis, is_leaf)` of
/// `collect_candidate_functions`.
pub(crate) type CollectedCandidate = (NodeId, NodeId, InlineAnalysis, bool);

/// Rust-only (performance divergence): the candidate functions a walk finds in a top-level unit
/// of a script that is no externs, in walk order (`collect_candidate_functions_in`): a function of
/// the subtree alone.
pub(crate) type FsivUnitRecord = Box<[CollectedCandidate]>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum UnitCacheMode {
    Off,
    On,
    Verify,
}

/// `CLOSURE_RS_FSIV_UNIT_CACHE=off` walks the whole program for candidates in every run
/// (`FsivUnitRecord`); `=verify` walks every unit and compares with the kept record.
static UNIT_CACHE_MODE: LazyLock<UnitCacheMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_FSIV_UNIT_CACHE").as_deref() {
            Ok("off") => UnitCacheMode::Off,
            Ok("verify") => UnitCacheMode::Verify,
            _ => UnitCacheMode::On,
        },
    );

/// A function can be ruled out before allocating a control-flow graph. A surviving
/// replacement needs a definition and a non-loop read with the same spelling. Collisions
/// in the two name masks only admit additional functions to the ordinary analysis.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum InlineAnalysis {
    NoCandidate,
    DeferUses,
    Full,
}

impl InlineAnalysis {
    // Keep the lookahead's call stack bounded even on a single deeply nested expression.
    const MAX_DEPTH: u8 = 128;

    fn for_body(ast: &Ast, body: NodeId, node_budget: usize) -> Self {
        struct Search {
            remaining: usize,
            definitions: u64,
            reads: u64,
        }
        impl Search {
            // Return whether this subtree contains a forbidden RHS node. Each AST node
            // is inspected once even when initializers contain nested assignments.
            fn visit(&mut self, ast: &Ast, n: NodeId, in_loop: bool, depth: u8) -> Option<bool> {
                if self.remaining == 0
                    || depth == 0
                    || n.is_class(ast)
                    || (NodeUtil::is_logical_assignment_op(ast, n)
                        && n.get_first_child(ast).is_some_and(|lhs| lhs.is_name(ast)))
                {
                    // The backwards analysis checks that logical assignment to a name
                    // has already been lowered. Keep its eager schedule for that case.
                    return None;
                }
                self.remaining -= 1;
                if n.is_function(ast) {
                    // An outer CFG can visit the parameter list of a nested function, but
                    // never its body. Leave complex defaults and patterns to the full pass.
                    let params = n.get_second_child(ast)?;
                    for param in params.children(ast) {
                        if self.remaining == 0 || !param.is_name(ast) || param.has_children(ast) {
                            return None;
                        }
                        self.remaining -= 1;
                    }
                    return Some(false);
                }
                let in_loop = in_loop || NodeUtil::is_loop_structure(ast, n);
                let mut forbidden = Candidate::forbidden_rhs_node(ast, n);
                let mut last_child_forbidden = false;
                for child in n.children(ast) {
                    last_child_forbidden = self.visit(ast, child, in_loop, depth - 1)?;
                    forbidden |= last_child_forbidden;
                }

                if self.definitions & self.reads == 0 {
                    if n.is_name(ast) {
                        let bit = Self::name_bit(ast, n)?;
                        let parent = n.get_parent(ast)?;
                        if n.has_children(ast) && !last_child_forbidden {
                            self.definitions |= bit;
                        }
                        let assignment_target = parent.get_first_child(ast) == Some(n)
                            && NodeUtil::is_assignment_op(ast, parent);
                        if !in_loop
                            && !assignment_target
                            && !NodeUtil::is_name_declaration(ast, Some(parent))
                            && !matches!(
                                parent.get_token(ast),
                                Token::PARAM_LIST | Token::CATCH | Token::INC | Token::DEC
                            )
                        {
                            self.reads |= bit;
                        }
                    } else if n.is_assign(ast)
                        && !last_child_forbidden
                        && n.get_parent(ast)
                            .is_some_and(|p| NodeUtil::is_expr_assign(ast, p))
                        && let Some(target) = n.get_first_child(ast)
                        && target.is_name(ast)
                    {
                        self.definitions |= Self::name_bit(ast, target)?;
                    }
                }
                Some(forbidden)
            }

            fn name_bit(ast: &Ast, n: NodeId) -> Option<u64> {
                Some(1 << (n.string_payload(ast)?.hash_bits_u32() & 63))
            }
        }

        let mut search = Search {
            remaining: node_budget,
            definitions: 0,
            reads: 0,
        };
        if search.visit(ast, body, false, Self::MAX_DEPTH).is_none() {
            Self::Full
        } else if search.reads & search.definitions == 0 {
            Self::NoCandidate
        } else {
            Self::DeferUses
        }
    }
}

/// Whether the given node is the target of a (possibly chained) assignment
// port: FlowSensitiveInlineVariables#isTopLevelAssignTarget
fn is_top_level_assign_target(ast: &Ast, n: NodeId) -> bool {
    let mut ancestor = n.get_parent(ast).unwrap();
    while ancestor.is_assign(ast) {
        ancestor = ancestor.get_parent(ast).unwrap();
    }
    ancestor.is_expr_result(ast)
}

impl Default for FlowSensitiveInlineVariables {
    fn default() -> Self {
        Self::new()
    }
}

impl FlowSensitiveInlineVariables {
    /// Java's constructor also takes the compiler, which a pass does not store (DESIGN §6).
    // port: FlowSensitiveInlineVariables#FlowSensitiveInlineVariables
    pub fn new() -> Self {
        Self {
            side_effect_predicate: SideEffectPredicate::new(),
        }
    }

    // port: FlowSensitiveInlineVariables#isCandidateFunction
    fn is_candidate_function(ast: &Ast, fn_: NodeId) -> bool {
        let fn_body = fn_.get_last_child(ast).unwrap();
        Self::contains_candidate_expressions(ast, fn_body)
    }

    // port: FlowSensitiveInlineVariables#containsCandidateExpressions
    fn contains_candidate_expressions(ast: &Ast, n: NodeId) -> bool {
        if n.is_function(ast) {
            // don't recurse into inner functions or into expressions the can't contain
            // declarations.
            return false;
        }

        if (NodeUtil::is_name_declaration(ast, Some(n)) || Self::is_assignment_to_name(ast, n))
            // if it is a simple assignment
            && n.get_first_child(ast).unwrap().is_name(ast)
        {
            return true;
        }

        let mut c = n.get_first_child(ast);
        while let Some(cur) = c {
            if Self::contains_candidate_expressions(ast, cur) {
                return true;
            }
            c = cur.get_next(ast);
        }
        false
    }

    // port: FlowSensitiveInlineVariables#isAssignmentToName
    fn is_assignment_to_name(ast: &Ast, n: NodeId) -> bool {
        if NodeUtil::is_assignment_op(ast, n) || n.is_dec(ast) || n.is_inc(ast) {
            // if it is a simple assignment
            return n.get_first_child(ast).unwrap().is_name(ast);
        }
        false
    }

    /// Rust-only (performance divergence): collects candidate `(fn_node, body, analysis, is_leaf)`
    /// in exact `NodeTraversal` `enterScope` preorder while skipping extern scripts and functions
    /// ruled out by `is_candidate_function` or `InlineAnalysis::for_body`. Returns whether `n` or
    /// any descendant contains a `FUNCTION` or `CLASS`.
    fn collect_candidate_functions(
        compiler: &AbstractCompiler,
        n: NodeId,
        out: &mut Vec<CollectedCandidate>,
    ) -> bool {
        Self::collect_candidate_functions_in(
            &compiler.ast,
            &|script| Self::is_extern_script(compiler, script),
            n,
            out,
        )
    }

    fn is_extern_script(compiler: &AbstractCompiler, script: NodeId) -> bool {
        script.get_input_id(compiler).is_some_and(|input_id| {
            compiler
                .get_input(&input_id)
                .is_some_and(|input| input.is_extern())
        })
    }

    /// `collect_candidate_functions` with the extern test of a SCRIPT as `is_extern_script`.
    fn collect_candidate_functions_in(
        ast: &Ast,
        is_extern_script: &dyn Fn(NodeId) -> bool,
        n: NodeId,
        out: &mut Vec<CollectedCandidate>,
    ) -> bool {
        Self::collect_candidate_functions_listing(ast, is_extern_script, n, out, &mut None)
    }

    /// `collect_candidate_functions_in`, also listing every function it reaches in `functions`
    /// when given (for `UnitStamps`).
    fn collect_candidate_functions_listing(
        ast: &Ast,
        is_extern_script: &dyn Fn(NodeId) -> bool,
        n: NodeId,
        out: &mut Vec<CollectedCandidate>,
        functions: &mut Option<&mut Vec<NodeId>>,
    ) -> bool {
        if !n.subtree_tokens(ast).may_have_function_or_class()
            || n.is_script(ast) && is_extern_script(n)
        {
            return false;
        }
        match n.get_token(ast) {
            Token::FUNCTION => {
                if let Some(functions) = functions {
                    functions.push(n);
                }
                let fn_name = n.get_first_child(ast).unwrap();
                let params = fn_name.get_next(ast).unwrap();
                let body = params.get_next(ast).unwrap();
                let params_has_nested = Self::collect_candidate_functions_listing(
                    ast,
                    is_extern_script,
                    params,
                    out,
                    functions,
                );
                if body.is_block(ast) {
                    // Rust-only (performance divergence): fuse `is_candidate_function`,
                    // `InlineAnalysis::for_body`, and nested-function collection into a single
                    // traversal of `body` instead of walking every function body three times.
                    struct BodyScan {
                        has_candidate_expr: bool,
                        has_nested: bool,
                        force_full: bool,
                        definitions: u64,
                        reads: u64,
                    }
                    impl BodyScan {
                        #[allow(clippy::too_many_arguments)]
                        fn walk(
                            &mut self,
                            ast: &Ast,
                            is_extern_script: &dyn Fn(NodeId) -> bool,
                            n: NodeId,
                            in_loop: bool,
                            depth: u8,
                            out: &mut Vec<CollectedCandidate>,
                            functions: &mut Option<&mut Vec<NodeId>>,
                        ) -> bool {
                            if depth == 0 {
                                self.force_full = true;
                            }
                            let token = n.get_token(ast);
                            match token {
                                Token::NUMBER
                                | Token::STRINGLIT
                                | Token::THIS
                                | Token::TRUE
                                | Token::FALSE
                                | Token::NULL
                                | Token::EMPTY
                                | Token::TEMPLATELIT_STRING
                                | Token::BIGINT
                                | Token::BREAK
                                | Token::CONTINUE
                                | Token::DEBUGGER => false,
                                Token::REGEXP => true,
                                Token::GETPROP | Token::OPTCHAIN_GETPROP => {
                                    if let Some(c) = n.get_first_child(ast) {
                                        self.walk(
                                            ast,
                                            is_extern_script,
                                            c,
                                            in_loop,
                                            depth.saturating_sub(1),
                                            out,
                                            functions,
                                        );
                                    }
                                    true
                                }
                                Token::NAME => {
                                    let mut last_child_forbidden = false;
                                    let mut forbidden = false;
                                    if let Some(mut c) = n.get_first_child(ast) {
                                        let next_depth = depth.saturating_sub(1);
                                        loop {
                                            last_child_forbidden = self.walk(
                                                ast,
                                                is_extern_script,
                                                c,
                                                in_loop,
                                                next_depth,
                                                out,
                                                functions,
                                            );
                                            forbidden |= last_child_forbidden;
                                            let Some(next) = c.get_next(ast) else {
                                                break;
                                            };
                                            c = next;
                                        }
                                    }
                                    if !self.force_full && (self.definitions & self.reads) == 0 {
                                        if let Some(s) = n.string_payload(ast)
                                            && let Some(parent) = n.get_parent(ast)
                                        {
                                            let bit = 1u64 << (s.hash_bits_u32() & 63);
                                            if n.has_children(ast) && !last_child_forbidden {
                                                self.definitions |= bit;
                                            }
                                            if !in_loop {
                                                let ptok = parent.get_token(ast);
                                                let skip_read = matches!(
                                                    ptok,
                                                    Token::VAR
                                                        | Token::LET
                                                        | Token::CONST
                                                        | Token::PARAM_LIST
                                                        | Token::CATCH
                                                        | Token::INC
                                                        | Token::DEC
                                                ) || (parent.get_first_child(ast)
                                                    == Some(n)
                                                    && NodeUtil::is_assignment_op(ast, parent));
                                                if !skip_read {
                                                    self.reads |= bit;
                                                }
                                            }
                                        } else {
                                            self.force_full = true;
                                        }
                                    }
                                    forbidden
                                }
                                Token::ASSIGN => {
                                    let first = n.get_first_child(ast);
                                    if !self.has_candidate_expr
                                        && first.is_some_and(|lhs| lhs.is_name(ast))
                                    {
                                        self.has_candidate_expr = true;
                                    }
                                    let mut forbidden = false;
                                    let mut last_child_forbidden = false;
                                    let next_depth = depth.saturating_sub(1);
                                    let mut child = first;
                                    while let Some(c) = child {
                                        let next = c.get_next(ast);
                                        last_child_forbidden = self.walk(
                                            ast,
                                            is_extern_script,
                                            c,
                                            in_loop,
                                            next_depth,
                                            out,
                                            functions,
                                        );
                                        forbidden |= last_child_forbidden;
                                        child = next;
                                    }
                                    if !self.force_full
                                        && (self.definitions & self.reads) == 0
                                        && !last_child_forbidden
                                        && n.get_parent(ast)
                                            .is_some_and(|p| NodeUtil::is_expr_assign(ast, p))
                                        && let Some(target) = first
                                        && target.is_name(ast)
                                    {
                                        if let Some(s) = target.string_payload(ast) {
                                            self.definitions |= 1u64 << (s.hash_bits_u32() & 63);
                                        } else {
                                            self.force_full = true;
                                        }
                                    }
                                    forbidden
                                }
                                Token::VAR | Token::LET | Token::CONST => {
                                    let first = n.get_first_child(ast);
                                    if !self.has_candidate_expr
                                        && first.is_some_and(|c| c.is_name(ast))
                                    {
                                        self.has_candidate_expr = true;
                                    }
                                    let mut forbidden = false;
                                    let next_depth = depth.saturating_sub(1);
                                    let mut child = first;
                                    while let Some(c) = child {
                                        let next = c.get_next(ast);
                                        forbidden |= self.walk(
                                            ast,
                                            is_extern_script,
                                            c,
                                            in_loop,
                                            next_depth,
                                            out,
                                            functions,
                                        );
                                        child = next;
                                    }
                                    forbidden
                                }
                                Token::FOR
                                | Token::FOR_IN
                                | Token::FOR_OF
                                | Token::FOR_AWAIT_OF
                                | Token::DO
                                | Token::WHILE => {
                                    let mut forbidden = false;
                                    let next_depth = depth.saturating_sub(1);
                                    let mut child = n.get_first_child(ast);
                                    while let Some(c) = child {
                                        let next = c.get_next(ast);
                                        forbidden |= self.walk(
                                            ast,
                                            is_extern_script,
                                            c,
                                            true,
                                            next_depth,
                                            out,
                                            functions,
                                        );
                                        child = next;
                                    }
                                    forbidden
                                }
                                Token::GETELEM
                                | Token::OPTCHAIN_GETELEM
                                | Token::ARRAYLIT
                                | Token::OBJECTLIT
                                | Token::NEW => {
                                    let next_depth = depth.saturating_sub(1);
                                    let mut child = n.get_first_child(ast);
                                    while let Some(c) = child {
                                        let next = c.get_next(ast);
                                        self.walk(
                                            ast,
                                            is_extern_script,
                                            c,
                                            in_loop,
                                            next_depth,
                                            out,
                                            functions,
                                        );
                                        child = next;
                                    }
                                    true
                                }
                                Token::ASSIGN_OR | Token::ASSIGN_AND | Token::ASSIGN_COALESCE => {
                                    let first = n.get_first_child(ast);
                                    if first.is_some_and(|lhs| lhs.is_name(ast)) {
                                        self.force_full = true;
                                        self.has_candidate_expr = true;
                                    }
                                    let mut forbidden = false;
                                    let next_depth = depth.saturating_sub(1);
                                    let mut child = first;
                                    while let Some(c) = child {
                                        let next = c.get_next(ast);
                                        forbidden |= self.walk(
                                            ast,
                                            is_extern_script,
                                            c,
                                            in_loop,
                                            next_depth,
                                            out,
                                            functions,
                                        );
                                        child = next;
                                    }
                                    forbidden
                                }
                                Token::INC
                                | Token::DEC
                                | Token::ASSIGN_BITOR
                                | Token::ASSIGN_BITXOR
                                | Token::ASSIGN_BITAND
                                | Token::ASSIGN_LSH
                                | Token::ASSIGN_RSH
                                | Token::ASSIGN_URSH
                                | Token::ASSIGN_ADD
                                | Token::ASSIGN_SUB
                                | Token::ASSIGN_MUL
                                | Token::ASSIGN_DIV
                                | Token::ASSIGN_MOD
                                | Token::ASSIGN_EXPONENT => {
                                    let first = n.get_first_child(ast);
                                    if !self.has_candidate_expr
                                        && first.is_some_and(|lhs| lhs.is_name(ast))
                                    {
                                        self.has_candidate_expr = true;
                                    }
                                    let mut forbidden = false;
                                    let next_depth = depth.saturating_sub(1);
                                    let mut child = first;
                                    while let Some(c) = child {
                                        let next = c.get_next(ast);
                                        forbidden |= self.walk(
                                            ast,
                                            is_extern_script,
                                            c,
                                            in_loop,
                                            next_depth,
                                            out,
                                            functions,
                                        );
                                        child = next;
                                    }
                                    forbidden
                                }
                                Token::FUNCTION => {
                                    self.has_nested = true;
                                    if !self.force_full {
                                        if let Some(params) = n.get_second_child(ast) {
                                            for param in params.children(ast) {
                                                if !param.is_name(ast) || param.has_children(ast) {
                                                    self.force_full = true;
                                                    break;
                                                }
                                            }
                                        } else {
                                            self.force_full = true;
                                        }
                                    }
                                    FlowSensitiveInlineVariables::collect_candidate_functions_listing(
                                        ast,
                                        is_extern_script,
                                        n,
                                        out,
                                        functions,
                                    );
                                    false
                                }
                                Token::CLASS => {
                                    self.has_nested = true;
                                    self.force_full = true;
                                    if !self.has_candidate_expr {
                                        self.has_candidate_expr =
                                            FlowSensitiveInlineVariables::contains_candidate_expressions(
                                                ast, n,
                                            );
                                    }
                                    let class_name = n.get_first_child(ast).unwrap();
                                    let extends_clause = class_name.get_next(ast).unwrap();
                                    let class_body = extends_clause.get_next(ast).unwrap();
                                    FlowSensitiveInlineVariables::collect_candidate_functions_listing(
                                        ast,
                                        is_extern_script,
                                        extends_clause,
                                        out,
                                        functions,
                                    );
                                    FlowSensitiveInlineVariables::collect_candidate_functions_listing(
                                        ast,
                                        is_extern_script,
                                        class_name,
                                        out,
                                        functions,
                                    );
                                    FlowSensitiveInlineVariables::collect_candidate_functions_listing(
                                        ast,
                                        is_extern_script,
                                        class_body,
                                        out,
                                        functions,
                                    );
                                    false
                                }
                                _ => {
                                    let mut forbidden = false;
                                    let next_depth = depth.saturating_sub(1);
                                    let mut child = n.get_first_child(ast);
                                    while let Some(c) = child {
                                        let next = c.get_next(ast);
                                        forbidden |= self.walk(
                                            ast,
                                            is_extern_script,
                                            c,
                                            in_loop,
                                            next_depth,
                                            out,
                                            functions,
                                        );
                                        child = next;
                                    }
                                    forbidden
                                }
                            }
                        }
                    }
                    // The parameters were scanned above. With no nested scope or potential
                    // definition in the body, BodyScan would find no candidates.
                    let tokens = body.subtree_tokens(ast);
                    if !tokens.may_have_function_or_class()
                        && !tokens.may_have_assignment()
                        && !tokens.may_have_declaration()
                    {
                        return true;
                    }
                    let slot = out.len();
                    out.push((n, body, InlineAnalysis::NoCandidate, false));
                    let mut scan = BodyScan {
                        has_candidate_expr: false,
                        has_nested: false,
                        force_full: false,
                        definitions: 0,
                        reads: 0,
                    };
                    scan.walk(
                        ast,
                        is_extern_script,
                        body,
                        false,
                        InlineAnalysis::MAX_DEPTH,
                        out,
                        functions,
                    );
                    let analysis = if !scan.has_candidate_expr {
                        InlineAnalysis::NoCandidate
                    } else if scan.force_full {
                        InlineAnalysis::Full
                    } else if scan.reads & scan.definitions == 0 {
                        InlineAnalysis::NoCandidate
                    } else {
                        InlineAnalysis::DeferUses
                    };
                    if matches!(analysis, InlineAnalysis::NoCandidate) {
                        out.remove(slot);
                    } else {
                        out[slot].2 = analysis;
                        out[slot].3 = !params_has_nested && !scan.has_nested;
                    }
                } else {
                    Self::collect_candidate_functions_listing(
                        ast,
                        is_extern_script,
                        body,
                        out,
                        functions,
                    );
                }
                true
            }
            Token::CLASS => {
                let class_name = n.get_first_child(ast).unwrap();
                let extends_clause = class_name.get_next(ast).unwrap();
                let body = extends_clause.get_next(ast).unwrap();
                Self::collect_candidate_functions_listing(
                    ast,
                    is_extern_script,
                    extends_clause,
                    out,
                    functions,
                );
                Self::collect_candidate_functions_listing(
                    ast,
                    is_extern_script,
                    class_name,
                    out,
                    functions,
                );
                Self::collect_candidate_functions_listing(
                    ast,
                    is_extern_script,
                    body,
                    out,
                    functions,
                );
                true
            }
            _ => {
                let mut has_nested = false;
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    let next = c.get_next(ast);
                    has_nested |= Self::collect_candidate_functions_listing(
                        ast,
                        is_extern_script,
                        c,
                        out,
                        functions,
                    );
                    child = next;
                }
                has_nested
            }
        }
    }

    /// Rust-only (performance divergence): returns whether `block` contains any nested `FUNCTION`
    /// or `CLASS` node (used to guarantee `is_leaf = false` before splitting a giant IIFE).
    fn block_has_fn_or_class(ast: &Ast, block: NodeId) -> bool {
        let mut stack = Vec::new();
        let mut child = block.get_first_child(ast);
        while let Some(c) = child {
            if matches!(c.get_token(ast), Token::FUNCTION | Token::CLASS) {
                return true;
            }
            stack.push(c);
            child = c.get_next(ast);
        }
        while let Some(n) = stack.pop() {
            let mut c = n.get_first_child(ast);
            while let Some(cur) = c {
                if matches!(cur.get_token(ast), Token::FUNCTION | Token::CLASS) {
                    return true;
                }
                stack.push(cur);
                c = cur.get_next(ast);
            }
        }
        false
    }

    /// Rust-only (performance divergence): splits giant top-level IIFE statements into cached
    /// sub-units in exact `NodeTraversal` pre-order so worker threads and `UnitCache` operate at
    /// per-statement granularity inside giant bundle wrappers.
    fn push_split_units(ast: &Ast, stmt: NodeId, depth: u8, out: &mut Vec<FsivWalkUnit>) {
        if depth < IIFE_SPLIT_MAX_DEPTH
            && (stmt.get_length(ast).max(0) as usize) >= IIFE_SPLIT_MIN_CHARS
            && let Some((call, assign_lhs)) = unwrap_iife_call(ast, stmt)
            && let Some(callee) = call.get_first_child(ast)
        {
            let callee_fn = callee_iife_function(ast, callee).and_then(|f| {
                let body = splittable_iife_body(ast, f)?;
                Self::block_has_fn_or_class(ast, body).then_some((f, body))
            });
            let mut any_splittable_arg = false;
            if callee_fn.is_none() {
                let mut arg = callee.get_next(ast);
                while let Some(a) = arg {
                    if a.is_function(ast)
                        && let Some(body) = splittable_iife_body(ast, a)
                        && Self::block_has_fn_or_class(ast, body)
                    {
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
                    out.push(FsivWalkUnit::Cached(lhs));
                }
                if let Some((f, body)) = callee_fn {
                    if let Some(params) = f.get_second_child(ast)
                        && params.has_children(ast)
                    {
                        out.push(FsivWalkUnit::Cached(params));
                    }
                    out.push(FsivWalkUnit::IifeHeader(f, body));
                    let mut s = body.get_first_child(ast);
                    while let Some(cur) = s {
                        Self::push_split_units(ast, cur, depth + 1, out);
                        s = cur.get_next(ast);
                    }
                } else {
                    out.push(FsivWalkUnit::Cached(callee));
                }
                let mut arg = callee.get_next(ast);
                while let Some(a) = arg {
                    if a.is_function(ast)
                        && let Some(body) = splittable_iife_body(ast, a)
                        && Self::block_has_fn_or_class(ast, body)
                    {
                        if let Some(params) = a.get_second_child(ast)
                            && params.has_children(ast)
                        {
                            out.push(FsivWalkUnit::Cached(params));
                        }
                        out.push(FsivWalkUnit::IifeHeader(a, body));
                        let mut s = body.get_first_child(ast);
                        while let Some(cur) = s {
                            Self::push_split_units(ast, cur, depth + 1, out);
                            s = cur.get_next(ast);
                        }
                    } else {
                        out.push(FsivWalkUnit::Cached(a));
                    }
                    arg = a.get_next(ast);
                }
                return;
            }
        }
        out.push(FsivWalkUnit::Cached(stmt));
    }

    fn eval_iife_header(ast: &Ast, fn_node: NodeId, body: NodeId) -> Option<CollectedCandidate> {
        if Self::is_candidate_function(ast, fn_node) {
            let analysis = InlineAnalysis::for_body(ast, body, usize::MAX);
            if !matches!(analysis, InlineAnalysis::NoCandidate) {
                return Some((fn_node, body, analysis, false));
            }
        }
        None
    }

    /// Rust-only (performance divergence): `collect_candidate_functions` of `root`, on worker
    /// threads for a large tree. The statements of the scripts that are no externs (with giant
    /// IIFEs split) are walked in runs and concatenated in exact walk order.
    fn collect_candidates(compiler: &AbstractCompiler, root: NodeId) -> Vec<CollectedCandidate> {
        let ast = &compiler.ast;
        let root_chars = crate::parallel_parse::root_source_chars(ast, root);
        if *crate::parallel_parse::PARALLEL_ANALYSIS != ParallelAnalysisMode::Off
            && root.is_root(ast)
            && crate::parallel_parse::parallel_thread_count_for_long_pass(usize::MAX, 2, root_chars)
                > 1
        {
            let mut units = Vec::new();
            let mut script = root.get_first_child(ast);
            while let Some(s) = script {
                if !s.is_script(ast) {
                    Self::push_split_units(ast, s, 0, &mut units);
                } else if !Self::is_extern_script(compiler, s) {
                    for stmt in crate::parallel_parse::statement_units(ast, s) {
                        Self::push_split_units(ast, stmt, 0, &mut units);
                    }
                }
                script = s.get_next(ast);
            }
            let threads = crate::parallel_parse::parallel_thread_count_for_long_pass(
                units.len(),
                2,
                root_chars,
            );
            if threads > 1 {
                let runs: Vec<&[FsivWalkUnit]> = units
                    .chunks(units.len().div_ceil((threads * 4).max(1)).max(1))
                    .collect();
                let mut outputs: Vec<Option<Vec<CollectedCandidate>>> =
                    (0..runs.len()).map(|_| None).collect();
                let batches = crate::parallel_parse::run_scoped_indexed(
                    "closure-fsiv",
                    threads,
                    &runs,
                    |_, run| {
                        Some(crate::parallel_parse::catch_unwind_quietly(|| {
                            let mut out = Vec::new();
                            for &unit in *run {
                                match unit {
                                    FsivWalkUnit::Cached(node) => {
                                        Self::collect_candidate_functions_in(
                                            ast,
                                            &|_| false,
                                            node,
                                            &mut out,
                                        );
                                    }
                                    FsivWalkUnit::IifeHeader(fn_node, body) => {
                                        if let Some(cand) =
                                            Self::eval_iife_header(ast, fn_node, body)
                                        {
                                            out.push(cand);
                                        }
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
        let mut candidates = Vec::new();
        Self::collect_candidate_functions(compiler, root, &mut candidates);
        candidates
    }

    /// Rust-only (performance divergence): what follows the work on `fn_node`: its clean record
    /// when it inlined nothing and no inlining was refused for a name of an outer scope (and, for
    /// `CLOSURE_RS_FSIV_CACHE=verify`, the check that a function a clean record skips inlined
    /// nothing).
    fn after_work(
        compiler: &mut AbstractCompiler,
        fn_node: NodeId,
        key: &CleanKey,
        did_inline: bool,
        rejected_by_outer: bool,
        verify_clean: &IndexSet<NodeId>,
    ) {
        check_state!(
            !(did_inline && verify_clean.contains(&fn_node)),
            "CLOSURE_RS_FSIV_CACHE=verify: FlowSensitiveInlineVariables inlined into %s, which its clean record skips",
            fn_node.to_string(&compiler.ast)
        );
        if !did_inline && !rejected_by_outer {
            FlowInlineCleanCache::record(compiler, fn_node, key, true);
        }
    }

    /// Rust-only (performance divergence): `collect_candidates` with the candidates of the units
    /// unchanged since the last run taken from their records (`FsivUnitRecord`); the others are
    /// walked (on worker threads when user-code volume justifies it). Giant top-level IIFEs are
    /// split into per-statement units so edits in one statement do not invalidate the whole IIFE.
    fn collect_candidates_with_unit_cache(
        compiler: &mut AbstractCompiler,
        root: NodeId,
    ) -> Vec<CollectedCandidate> {
        use crate::unit_cache::UnitStamps;
        if !root.is_root(&compiler.ast) {
            return Self::collect_candidates(compiler, root);
        }
        let mut scripts = Vec::new();
        let mut total_chars = 0usize;
        let mut script = root.get_first_child(&compiler.ast);
        while let Some(s) = script {
            if !s.is_script(&compiler.ast) {
                let ch = s.get_length(&compiler.ast).max(0) as usize;
                total_chars = total_chars.saturating_add(ch);
                scripts.push((s, false, ch));
            } else if !Self::is_extern_script(compiler, s) {
                let ch = s.get_length(&compiler.ast).max(0) as usize;
                total_chars = total_chars.saturating_add(ch);
                scripts.push((s, true, ch));
            }
            script = s.get_next(&compiler.ast);
        }
        // Rust-only (performance divergence): on multi-script compilations (32+ non-extern
        // scripts), cache non-dominant scripts as whole-script `UnitCache` entries instead of
        // exploding them into tens of thousands of individual statement entries.
        let many_scripts = scripts.len() >= 32;
        let mut units = Vec::with_capacity(scripts.len());
        for (s, is_script, ch) in scripts {
            if is_script {
                if many_scripts && ch.saturating_mul(8) < total_chars {
                    if s.get_first_child(&compiler.ast).is_some() {
                        units.push(FsivWalkUnit::Cached(s));
                    }
                } else {
                    let stmts = crate::parallel_parse::statement_units(&compiler.ast, s);
                    let raw_len = stmts.len();
                    for stmt in stmts {
                        let stmt_chars = stmt.get_length(&compiler.ast).max(0) as usize;
                        if should_split_cached_iife(stmt_chars, raw_len, total_chars) {
                            Self::push_split_units(&compiler.ast, stmt, 0, &mut units);
                        } else {
                            units.push(FsivWalkUnit::Cached(stmt));
                        }
                    }
                }
            } else {
                units.push(FsivWalkUnit::Cached(s));
            }
        }
        UnitStamps::refresh(compiler, root);
        let mut cache = std::mem::take(&mut compiler.fsiv_unit_cache);
        let verify = *UNIT_CACHE_MODE == UnitCacheMode::Verify;
        let kept: Vec<Option<(UnitStamps, FsivUnitRecord)>> = units
            .iter()
            .map(|&unit| match unit {
                FsivWalkUnit::Cached(node) => {
                    let current = cache.get(compiler, node).is_some();
                    cache.take(node).filter(|_| current)
                }
                FsivWalkUnit::IifeHeader(_, _) => None,
            })
            .collect();
        let stale: Vec<FsivWalkUnit> = units
            .iter()
            .zip(&kept)
            .filter(|(unit, kept)| match unit {
                FsivWalkUnit::IifeHeader(_, _) => true,
                FsivWalkUnit::Cached(_) => verify || kept.is_none(),
            })
            .map(|(&unit, _)| unit)
            .collect();
        let stale_chars: usize = stale
            .iter()
            .map(|&unit| match unit {
                FsivWalkUnit::Cached(node) | FsivWalkUnit::IifeHeader(node, _) => {
                    node.get_length(&compiler.ast).max(0) as usize
                }
            })
            .sum();
        let threads = if *crate::parallel_parse::PARALLEL_ANALYSIS != ParallelAnalysisMode::Off {
            crate::parallel_parse::parallel_thread_count_for_long_pass(stale.len(), 2, stale_chars)
        } else {
            1
        };
        let walk_one = |ast: &Ast, unit: FsivWalkUnit| match unit {
            FsivWalkUnit::Cached(node) => {
                let mut found = Vec::new();
                let mut functions = Vec::new();
                Self::collect_candidate_functions_listing(
                    ast,
                    &|_| false,
                    node,
                    &mut found,
                    &mut Some(&mut functions),
                );
                (found.into_boxed_slice(), functions)
            }
            FsivWalkUnit::IifeHeader(fn_node, body) => {
                let found: FsivUnitRecord = Self::eval_iife_header(ast, fn_node, body)
                    .into_iter()
                    .collect();
                (found, Vec::new())
            }
        };
        let mut walked: Vec<(FsivUnitRecord, Vec<NodeId>)> = Vec::with_capacity(stale.len());
        if threads < 2 {
            let ast = &compiler.ast;
            for &unit in &stale {
                walked.push(walk_one(ast, unit));
            }
        } else {
            let ast = &compiler.ast;
            let max_items = stale.len().div_ceil((threads * 8).max(1)).clamp(1, 256);
            let max_chars = (stale_chars / (threads * 8).max(1)).clamp(64_000, 250_000);
            let runs = lpt_char_runs(stale.len(), max_items, max_chars, |i| match stale[i] {
                FsivWalkUnit::Cached(node) | FsivWalkUnit::IifeHeader(node, _) => {
                    node.get_length(ast).max(0) as usize
                }
            });
            type WalkedRun = Vec<(FsivUnitRecord, Vec<NodeId>)>;
            let mut run_outs: Vec<Option<WalkedRun>> = (0..runs.len()).map(|_| None).collect();
            for batch in crate::parallel_parse::run_scoped_indexed(
                "closure-fsiv",
                threads,
                &runs,
                |_, &(run_idx, start, end)| {
                    let mut out = Vec::with_capacity(end - start);
                    for &unit in &stale[start..end] {
                        out.push(walk_one(ast, unit));
                    }
                    Some((run_idx, out))
                },
            ) {
                for (_, (run_idx, out)) in batch {
                    run_outs[run_idx] = Some(out);
                }
            }
            for out in run_outs {
                walked.extend(out.unwrap());
            }
        }
        let mut walked = walked.into_iter();
        let mut records = Vec::with_capacity(units.len());
        let mut candidates = Vec::new();
        for (&unit, kept) in units.iter().zip(kept) {
            match unit {
                FsivWalkUnit::IifeHeader(_, _) => {
                    let (found, _) = walked.next().unwrap();
                    candidates.extend(found.iter().copied());
                }
                FsivWalkUnit::Cached(node) => {
                    let entry = match kept {
                        Some(kept) if !verify => kept,
                        kept => {
                            let (found, functions) = walked.next().unwrap();
                            if let Some((_, kept)) = &kept {
                                assert!(
                                    *kept == found,
                                    "CLOSURE_RS_FSIV_UNIT_CACHE=verify: the kept candidates of {} differ from \
                                     a new walk\nkept {:?}\nnew  {:?}",
                                    node.to_string(&compiler.ast),
                                    kept,
                                    found
                                );
                            }
                            (UnitStamps::of(compiler, node, &functions), found)
                        }
                    };
                    candidates.extend(entry.1.iter().copied());
                    records.push((node, entry.0, entry.1));
                }
            }
        }
        if verify {
            let mut fresh = Vec::new();
            Self::collect_candidate_functions(compiler, root, &mut fresh);
            assert!(
                candidates == fresh,
                "CLOSURE_RS_FSIV_UNIT_CACHE=verify: split unit candidates differ from unsplit walk"
            );
        }
        cache.replace(records);
        compiler.fsiv_unit_cache = cache;
        candidates
    }

    /// Runs full flow-sensitive inlining on one function body. Returns `(did_inline,
    /// rejected_by_outer_scope)` so unchanged leaf functions with zero inlines and no outer-scope
    /// slot rejections can be cached across optimization rounds.
    #[allow(clippy::too_many_arguments)]
    fn inline_function_body(
        &mut self,
        compiler: &mut AbstractCompiler,
        ast_analyzer: &AstAnalyzer,
        scope_creator: &mut dyn ScopeCreator,
        function_scope_root: NodeId,
        scope_root: NodeId,
        scope: ScopeId,
        analysis: InlineAnalysis,
        mut recorded_inlines: Option<&mut Vec<(NodeId, NodeId)>>,
    ) -> (bool, bool) {
        // Compute the forward reaching definition.
        let cfg = ControlFlowAnalysis::compute_cfg_readonly(
            &compiler.ast,
            compiler.get_options().can_continue_after_errors(),
            function_scope_root,
            false,
            true,
        );

        let mut escaped: IndexSet<VarId> = IndexSet::<_>::default();
        let scope_parent = scope.get_parent(compiler).unwrap();
        let all_vars_declared_in_function =
            NodeUtil::get_all_vars_declared_in_function(compiler, scope_creator, scope_parent);
        let (all_vars_in_fn, _) = all_vars_declared_in_function.into_parts();
        compute_escaped(
            compiler,
            scope_parent,
            &mut escaped,
            scope_creator,
            &all_vars_in_fn,
        );

        let mut reaching_def =
            MustBeReachingVariableDef::new(compiler, cfg, escaped, all_vars_in_fn);
        reaching_def.analyze_indexed(compiler);
        let mut candidates: VecDeque<Candidate> = VecDeque::new();

        gather_candidates_shallow(compiler, &reaching_def, &mut candidates, scope_root, None);
        if candidates.is_empty() {
            return (false, false);
        }

        // Compute the backward reaching use. The CFG and per-function variable info can be
        // reused.
        let mut reaching_uses = reaching_def.into_use_analysis();
        let mut uses_ready = matches!(analysis, InlineAnalysis::Full);
        if uses_ready {
            reaching_uses.analyze_indexed(compiler);
        }
        let mut did_inline = false;
        let mut rejected_by_outer_scope = false;
        while let Some(mut c) = candidates.pop_front() {
            let candidate_var = check_not_null!(reaching_uses.variable(&c.var_name));
            let candidate_scope = candidate_var.get_scope(compiler);
            if !c.find_definition_and_single_read(compiler, ast_analyzer) {
                continue;
            }
            if !uses_ready {
                reaching_uses.analyze_indexed(compiler);
                uses_ready = true;
            }
            if c.can_inline(
                compiler,
                ast_analyzer,
                &mut reaching_uses,
                &self.side_effect_predicate,
                candidate_scope,
                &mut rejected_by_outer_scope,
            ) {
                if let Some(log) = recorded_inlines.as_deref_mut() {
                    log.push((c.def.unwrap(), c.use_));
                }
                c.inline_variable(compiler);
                did_inline = true;
                if !c.def_metadata.depends.is_empty() {
                    candidates.retain(|other| {
                        let c_var = scope.get_var(compiler, c.var_name.clone());
                        let remove = var_set_contains(compiler, &other.def_metadata.depends, c_var)
                            && !var_set_contains_all(
                                compiler,
                                &other.def_metadata.depends,
                                &c.def_metadata.depends,
                            );
                        !remove
                    });
                }
            }
        }
        (did_inline, rejected_by_outer_scope)
    }
}

#[derive(Clone, Copy)]
enum FsivWalkUnit {
    Cached(NodeId),
    IifeHeader(NodeId, NodeId),
}

/// Rust-only (performance divergence): exact single-pass worker plan computed from `&Ast` and
/// immutable `AstAnalyzer` without allocating compiler scopes.
enum FsivPlan {
    TooManyVars,
    Clean,
    /// Zero inlines, but at least one candidate had an outer-scope RHS reference so clean-cache
    /// recording is skipped (preserving exact `rejected_by_outer` semantics).
    CleanUncached,
    Apply(Vec<(NodeId, NodeId)>),
    /// Single-candidate inline whose RHS references outer-scope/global names that only need a
    /// `usage_scope.has_slot` check on the main thread (avoiding CFG/MustDef/MaybeUse re-runs).
    ApplyIfVisible {
        def: NodeId,
        use_: NodeId,
        usage_scope_root: NodeId,
        outer_names: Vec<JsString>,
    },
    NeedsSerial,
}

fn is_same_or_ancestor_within(ast: &Ast, anc: NodeId, desc: NodeId, stop_at: NodeId) -> bool {
    let mut cur = desc;
    loop {
        if cur == anc {
            return true;
        }
        if cur == stop_at {
            return false;
        }
        let Some(parent) = cur.get_parent(ast) else {
            return false;
        };
        cur = parent;
    }
}

/// Collects non-empty `NAME`s in `rhs` (including inside nested `FUNCTION`s) that are NOT
/// guaranteed visible in `usage_scope_root` from `fn_node`'s own declarations (or implicit
/// `arguments` of a non-arrow `fn_node`). Returns an empty `Vec` when all names are locally visible.
fn collect_outer_rhs_names(
    ast: &Ast,
    vars: &FunctionVars,
    fn_node: NodeId,
    is_non_arrow_fn: bool,
    usage_scope_root: NodeId,
    rhs: NodeId,
) -> Vec<JsString> {
    fn walk(
        ast: &Ast,
        vars: &FunctionVars,
        fn_node: NodeId,
        is_non_arrow_fn: bool,
        usage_scope_root: NodeId,
        n: NodeId,
        out: &mut Vec<JsString>,
    ) {
        if n.is_name(ast) {
            let name = n.get_string_ref(ast);
            if !name.is_empty() && !(is_non_arrow_fn && *name == "arguments") {
                let visible = vars.ordered.iter().any(|v| {
                    v.name == *name
                        && is_same_or_ancestor_within(
                            ast,
                            vars.scopes[v.scope],
                            usage_scope_root,
                            fn_node,
                        )
                });
                if !visible && !out.iter().any(|existing| existing == name) {
                    out.push(name.clone());
                }
            }
        }
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            walk(
                ast,
                vars,
                fn_node,
                is_non_arrow_fn,
                usage_scope_root,
                c,
                out,
            );
            child = c.get_next(ast);
        }
    }
    let mut out = Vec::new();
    walk(
        ast,
        vars,
        fn_node,
        is_non_arrow_fn,
        usage_scope_root,
        rhs,
        &mut out,
    );
    out
}

/// Rust-only (performance divergence): whether the analysis of `fn_node` can find anything to
/// inline. Java builds the graph of every function with an assignment and analyzes it twice; most
/// functions have no variable that could be inlined whatever the analyses find. A candidate takes
/// a definition `find_definition_in_cfg_node` accepts (a declaration with a value, or an assignment
/// that is a statement) whose value has no `forbidden_rhs_node` and no side effects, and a read of
/// the same name outside of loops. Of the variables with such a definition, those are out that
/// surely have two uses the definition reaches: nothing else writes the variable, two reads lie in
/// later statements of the definition's own statement list, and `needs_no_graph` holds. Such a
/// read does not count where `MaybeReachingVariableUse#computeMayUse` passes over it: in the
/// second or a later variable of a declaration, which only the head of a `for` has, and in what a
/// `for`-`in` or `for`-`of` assigns to, unless that is a pattern. A
/// statement of a list is then entered only from the one before it, so that every statement after
/// the definition is reached from it, and `has_single_use` finds two graph nodes or, when both
/// reads belong to one, `count_uses_in_use_cfg_node_capped` finds two uses there.
///
/// Only asked for functions of `InlineAnalysis::DeferUses`, whose analysis for uses may be left
/// out. `CLOSURE_RS_FSIV_SCREEN=off` analyzes every function; `CLOSURE_RS_FSIV_PARALLEL=verify`
/// checks that nothing is inlined into those ruled out here.
struct CandidateScreen<'a> {
    ast: &'a Ast,
    ast_analyzer: &'a AstAnalyzer,
    names: Vec<ScreenedName<'a>>,
    /// A bit for the hash of each name.
    mask: u64,
    /// Declared local names of `fn_node` (params + local `var`/`let`/`const`/`function`/`catch`
    /// bindings) so `EXPR_RESULT` assignments to undeclared outer/global names are ignored.
    declared_mask: u64,
    declared_names: Vec<(&'a JsString, Option<u32>)>,
    /// Deferred `EXPR_RESULT` assignments checked against `declared_names` once all declarations
    /// (including hoisted `var`/`function` below the assignment) have been collected.
    expr_assigns: Vec<(NodeId, NodeId, NodeId)>,
    /// Whether the walk is in a part of a loop's head whose reads the analysis passes over.
    in_ignored_head: bool,
}

struct ScreenedName<'a> {
    name: &'a JsString,
    pool_id: Option<u32>,
    /// The statement of its definition that is the child of a statement list.
    definition: Option<NodeId>,
    /// Whether the walk is past `definition` in its list.
    after_definition: bool,
    /// Whether the walk is still in the uninterrupted straight-line run immediately following
    /// `definition` in its `BLOCK` (no branches/jumps/loops/switches/try in between).
    in_straight_line: bool,
    /// Writes, and names whose role is not looked into.
    writes: u32,
    reads_outside_loops: u32,
    reads_after_definition: u32,
    reads_in_straight_line: u32,
}

static USE_SCREEN: LazyLock<bool> =
    LazyLock::new(|| std::env::var("CLOSURE_RS_FSIV_SCREEN").as_deref() != Ok("off"));

/// Outcome of `CandidateScreen::screen`: either definitively clean, or a conservative keep
/// (optionally narrowed to the exact set of candidate variable names that survived screening).
enum ScreenOutcome<'a> {
    Clean,
    KeepAll,
    KeepNames(Vec<&'a JsString>),
}

impl<'a> CandidateScreen<'a> {
    #[cfg(test)]
    fn may_have_candidate(ast: &'a Ast, ast_analyzer: &'a AstAnalyzer, fn_node: NodeId) -> bool {
        !matches!(
            Self::screen(ast, ast_analyzer, fn_node),
            ScreenOutcome::Clean
        )
    }

    fn screen(ast: &'a Ast, ast_analyzer: &'a AstAnalyzer, fn_node: NodeId) -> ScreenOutcome<'a> {
        let Some(body) = fn_node.get_last_child(ast) else {
            return ScreenOutcome::KeepAll;
        };
        let body_toks = body.subtree_tokens(ast);
        if !body_toks.may_have_declaration() && !body_toks.may_have_assignment() {
            return ScreenOutcome::Clean;
        }
        let mut screen = Self {
            ast,
            ast_analyzer,
            names: Vec::new(),
            mask: 0,
            declared_mask: 0,
            declared_names: Vec::new(),
            expr_assigns: Vec::new(),
            in_ignored_head: false,
        };
        if let Some(fn_name) = fn_node.get_first_child(ast) {
            if !fn_name.get_string_ref(ast).is_empty()
                && NodeUtil::is_function_expression(ast, fn_node)
            {
                screen.add_declared(fn_name);
            }
            if let Some(params) = fn_name.get_next(ast) {
                NodeUtil::visit_lhs_nodes_in_node_readonly(ast, params, &mut |lhs| {
                    if lhs.is_name(ast) {
                        screen.add_declared(lhs);
                    }
                });
            }
        }
        if !screen.find_definitions(body) {
            return ScreenOutcome::KeepAll;
        }
        let expr_assigns = std::mem::take(&mut screen.expr_assigns);
        for (name_node, value, stmt) in expr_assigns {
            if screen.is_declared(name_node.get_string_ref(ast)) {
                screen.add_definition(name_node, value, stmt);
            }
        }
        if screen.names.is_empty() {
            return ScreenOutcome::Clean;
        }
        screen.walk(body, false);
        let mut surviving: Vec<&'a JsString> = Vec::new();
        let mut graph_checked_surviving: Vec<&'a JsString> = Vec::new();
        for name in &screen.names {
            if name.reads_outside_loops == 0 {
                continue;
            }
            if name.writes != 1 {
                surviving.push(name.name);
                continue;
            }
            if name.reads_in_straight_line >= 2 {
                // Guaranteed >= 2 reaching uses on the uninterrupted straight-line path from the
                // sole definition (even if earlier statements in the function had returns/switches).
                continue;
            }
            if name.reads_after_definition < 2 {
                surviving.push(name.name);
                continue;
            }
            graph_checked_surviving.push(name.name);
        }
        if !graph_checked_surviving.is_empty() && !needs_no_graph(ast, fn_node) {
            surviving.extend(graph_checked_surviving);
        }
        if surviving.is_empty() {
            ScreenOutcome::Clean
        } else {
            ScreenOutcome::KeepNames(surviving)
        }
    }

    #[inline]
    fn add_declared(&mut self, name_node: NodeId) {
        let name = name_node.get_string_ref(self.ast);
        if name.is_empty() {
            return;
        }
        let bit = Self::bit(name);
        let pid = name.interned_pool_id();
        if self.declared_mask & bit != 0
            && self
                .declared_names
                .iter()
                .any(|&(k, k_pid)| match (k_pid, pid) {
                    (Some(a), Some(b)) => a == b,
                    _ => k == name,
                })
        {
            return;
        }
        self.declared_mask |= bit;
        self.declared_names.push((name, pid));
    }

    #[inline]
    fn is_declared(&self, name: &JsString) -> bool {
        let bit = Self::bit(name);
        if self.declared_mask & bit == 0 {
            return false;
        }
        let pid = name.interned_pool_id();
        self.declared_names
            .iter()
            .any(|&(k, k_pid)| match (k_pid, pid) {
                (Some(a), Some(b)) => a == b,
                _ => k == name,
            })
    }

    /// Finds the definitions that could be inlined in the statement `n` and the statements in it.
    /// Returns false at a statement it does not know.
    fn find_definitions(&mut self, n: NodeId) -> bool {
        let ast = self.ast;
        match n.get_token(ast) {
            Token::BLOCK
            | Token::IF
            | Token::FOR
            | Token::FOR_IN
            | Token::FOR_OF
            | Token::FOR_AWAIT_OF
            | Token::WHILE
            | Token::DO
            | Token::SWITCH
            | Token::SWITCH_BODY
            | Token::CASE
            | Token::DEFAULT_CASE
            | Token::TRY
            | Token::LABEL
            | Token::WITH => {
                let toks = n.subtree_tokens(ast);
                if !toks.may_have_declaration()
                    && !toks.may_have_assignment()
                    && !toks.may_have_function_or_class()
                {
                    return true;
                }
                n.children(ast).all(|child| {
                    !(child.is_function(ast) && NodeUtil::is_loop_structure(ast, n))
                        && self.find_definitions(child)
                })
            }
            Token::CATCH => {
                NodeUtil::visit_lhs_nodes_in_node_readonly(ast, n, &mut |lhs| {
                    if lhs.is_name(ast) {
                        self.add_declared(lhs);
                    }
                });
                if let Some(block) = n.get_second_child(ast) {
                    self.find_definitions(block)
                } else {
                    true
                }
            }
            Token::VAR | Token::LET | Token::CONST => {
                for child in n.children(ast) {
                    if child.is_name(ast) {
                        self.add_declared(child);
                        if let Some(value) = child.get_last_child(ast) {
                            self.add_definition(child, value, n);
                        }
                    } else {
                        NodeUtil::visit_lhs_nodes_in_node_readonly(ast, child, &mut |lhs| {
                            if lhs.is_name(ast) {
                                self.add_declared(lhs);
                            }
                        });
                    }
                }
                true
            }
            Token::EXPR_RESULT => {
                if let Some(assign) = n.get_first_child(ast)
                    && assign.is_assign(ast)
                    && let Some(name) = assign.get_first_child(ast)
                    && name.is_name(ast)
                    && let Some(value) = assign.get_last_child(ast)
                {
                    self.expr_assigns.push((name, value, n));
                }
                true
            }
            Token::FUNCTION => {
                if NodeUtil::is_function_declaration(ast, n)
                    && let Some(fn_name) = n.get_first_child(ast)
                {
                    self.add_declared(fn_name);
                }
                true
            }
            Token::RETURN
            | Token::THROW
            | Token::BREAK
            | Token::CONTINUE
            | Token::DEBUGGER
            | Token::EMPTY => true,
            // An expression, such as the condition of an `if`, has no statements in it but those
            // of functions and classes.
            _ => n
                .get_parent(ast)
                .is_some_and(|parent| !NodeUtil::is_statement_parent(ast, parent)),
        }
    }

    fn add_definition(&mut self, name: NodeId, value: NodeId, statement: NodeId) {
        let ast = self.ast;
        if NodeUtil::has(ast, value, &Candidate::forbidden_rhs_node, &|ast, n| {
            !n.is_function(ast)
        }) {
            return;
        }
        // The analysis leaves a value with types to the ordinary path.
        if !(self.ast_analyzer.uses_types_for_local_optimization()
            && subtree_has_uncolored_jstype(ast, value))
            && self.ast_analyzer.may_have_side_effects(
                &mut TypedAstAnalyzerContext {
                    ast,
                    type_registry: None,
                },
                value,
            )
        {
            return;
        }
        let name = name.get_string_ref(ast);
        let pool_id = name.interned_pool_id();
        let in_list = statement
            .get_parent(ast)
            .is_some_and(|parent| parent.is_block(ast));
        self.mask |= Self::bit(name);
        if let Some(known) = self
            .names
            .iter_mut()
            .find(|known| match (known.pool_id, pool_id) {
                (Some(a), Some(b)) => a == b,
                _ => known.name == name,
            })
        {
            // Two definitions.
            known.definition = None;
            return;
        }
        self.names.push(ScreenedName {
            name,
            pool_id,
            definition: in_list.then_some(statement),
            after_definition: false,
            in_straight_line: false,
            writes: 0,
            reads_outside_loops: 0,
            reads_after_definition: 0,
            reads_in_straight_line: 0,
        });
    }

    #[inline]
    fn bit(name: &JsString) -> u64 {
        1 << (name.hash_bits_u32() & 63)
    }

    /// Counts the reads and writes of the names in `n`, but not those in functions in it.
    fn walk(&mut self, n: NodeId, in_loop: bool) {
        let ast = self.ast;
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
            | Token::DEBUGGER => (),
            Token::GETPROP | Token::OPTCHAIN_GETPROP => {
                if let Some(c) = n.get_first_child(ast) {
                    self.walk(c, in_loop);
                }
            }
            Token::NAME => {
                if let Some(value) = n.get_first_child(ast) {
                    self.walk(value, in_loop);
                }
                self.count(n, in_loop);
            }
            Token::FUNCTION => {
                if let Some(name) = n.get_first_child(ast) {
                    self.count(name, in_loop);
                }
            }
            Token::BLOCK => {
                let mut passed = false;
                for statement in n.children(ast) {
                    let st_tok = statement.get_token(ast);
                    let straight_continues = match st_tok {
                        Token::FUNCTION => true,
                        Token::EXPR_RESULT
                        | Token::VAR
                        | Token::LET
                        | Token::CONST
                        | Token::EMPTY
                        | Token::DEBUGGER => !statement.children(ast).any(|c| c.is_try(ast)),
                        _ => false,
                    };
                    let straight_terminal = matches!(st_tok, Token::RETURN | Token::THROW)
                        && !statement.children(ast).any(|c| c.is_try(ast));
                    // If this statement is NOT straight-line (and not a terminal RETURN/THROW
                    // whose expression runs before exiting), terminate active straight-line runs
                    // BEFORE walking this statement.
                    if passed && !straight_continues && !straight_terminal {
                        for name in &mut self.names {
                            if name.in_straight_line
                                && name
                                    .definition
                                    .is_some_and(|st| st.get_parent(ast) == Some(n))
                            {
                                name.in_straight_line = false;
                            }
                        }
                    }
                    self.walk(statement, in_loop);
                    if passed && straight_terminal {
                        for name in &mut self.names {
                            if name.in_straight_line
                                && name
                                    .definition
                                    .is_some_and(|st| st.get_parent(ast) == Some(n))
                            {
                                name.in_straight_line = false;
                            }
                        }
                    }
                    if matches!(
                        st_tok,
                        Token::VAR | Token::LET | Token::CONST | Token::EXPR_RESULT
                    ) {
                        for name in &mut self.names {
                            if name.definition == Some(statement) {
                                name.after_definition = true;
                                name.in_straight_line = straight_continues;
                                passed = true;
                            }
                        }
                    }
                }
                if passed {
                    for name in &mut self.names {
                        if name
                            .definition
                            .is_some_and(|statement| statement.get_parent(ast) == Some(n))
                        {
                            name.after_definition = false;
                            name.in_straight_line = false;
                        }
                    }
                }
            }
            _ => {
                let in_loop = in_loop || NodeUtil::is_loop_structure(ast, n);
                let first = n.get_first_child(ast);
                let ignored = self.in_ignored_head;
                let mut child = first;
                while let Some(c) = child {
                    self.in_ignored_head = ignored
                        || match token {
                            Token::VAR | Token::LET | Token::CONST => Some(c) != first,
                            Token::FOR_IN | Token::FOR_OF | Token::FOR_AWAIT_OF => {
                                Some(c) == first
                                    && !c.is_destructuring_pattern(ast)
                                    && !NodeUtil::is_name_declaration(ast, first)
                            }
                            _ => false,
                        };
                    self.walk(c, in_loop);
                    child = c.get_next(ast);
                }
                self.in_ignored_head = ignored;
            }
        }
    }

    fn count(&mut self, n: NodeId, in_loop: bool) {
        let ast = self.ast;
        let name = n.get_string_ref(ast);
        if self.mask & Self::bit(name) == 0 {
            return;
        }
        let pool_id = name.interned_pool_id();
        let Some(known) = self
            .names
            .iter_mut()
            .find(|known| match (known.pool_id, pool_id) {
                (Some(a), Some(b)) => a == b,
                _ => known.name == name,
            })
        else {
            return;
        };
        let parent = n.get_parent(ast).expect("a name in a function");
        let parent_token = parent.get_token(ast);
        let is_first = parent.get_first_child(ast) == Some(n);
        match parent_token {
            Token::VAR | Token::LET | Token::CONST => {
                // A declaration without a value writes nothing, except as the head of a loop.
                if n.has_children(ast)
                    || !parent
                        .get_parent(ast)
                        .is_some_and(|list| list.is_block(ast))
                {
                    known.writes += 1;
                }
            }
            Token::INC | Token::DEC | Token::CATCH | Token::PARAM_LIST => known.writes += 1,
            _ if is_first && NodeUtil::is_assignment_op(ast, parent) => known.writes += 1,
            _ => {
                if !in_loop {
                    known.reads_outside_loops += 1;
                }
                if (is_first
                    && matches!(
                        parent_token,
                        Token::FOR_IN | Token::FOR_OF | Token::FOR_AWAIT_OF | Token::FUNCTION
                    ))
                    || NodeUtil::is_lhs_by_destructuring(ast, n)
                {
                    known.writes += 1;
                } else if known.after_definition && !self.in_ignored_head {
                    known.reads_after_definition += 1;
                    if known.in_straight_line {
                        known.reads_in_straight_line += 1;
                    }
                }
            }
        }
    }
}

fn analyze_function_readonly(
    ast: &Ast,
    convention: &dyn crate::coding_convention::CodingConvention,
    ast_analyzer: &AstAnalyzer,
    can_continue_after_errors: bool,
    fn_node: NodeId,
    body: NodeId,
    analysis: InlineAnalysis,
) -> FsivPlan {
    let screened_names = if matches!(analysis, InlineAnalysis::DeferUses) && *USE_SCREEN {
        match CandidateScreen::screen(ast, ast_analyzer, fn_node) {
            ScreenOutcome::Clean => return FsivPlan::Clean,
            ScreenOutcome::KeepAll => None,
            ScreenOutcome::KeepNames(names) => Some(names),
        }
    } else {
        None
    };
    let vars = match FunctionVars::collect_for_fsiv(ast, fn_node) {
        Some(CollectedVars::Vars(vars)) => vars,
        Some(CollectedVars::TooManyVars) => return FsivPlan::TooManyVars,
        Some(CollectedVars::NoMerge) | None => return FsivPlan::NeedsSerial,
    };
    let escaped = vars.escaped(convention);
    let mut catch_slots = DenseVarSet::default();
    let mut exported_slots = DenseVarSet::default();
    let mut escaped_slots = DenseVarSet::default();
    for &idx in &escaped {
        if let Some(slot) = vars.all.get_index_of(&vars.ordered[idx].name) {
            escaped_slots.insert(slot);
        }
    }
    for (slot, (name, &index)) in vars.all.iter().enumerate() {
        let scope_root = vars.scope_root(index);
        // port: AbstractScope#isCatchScope
        if scope_root.is_block(ast) && scope_root.has_one_child(ast) {
            let Some(first) = scope_root.get_first_child(ast) else {
                return FsivPlan::NeedsSerial;
            };
            if first.is_catch(ast) {
                catch_slots.insert(slot);
            }
        }
        if convention.is_exported(name, /* local= */ true) {
            exported_slots.insert(slot);
        }
    }
    if let Some(names) = screened_names {
        let any_eligible = names.iter().any(|&name| {
            vars.all.get_index_of(name).is_some_and(|slot| {
                !escaped_slots.contains(slot)
                    && !catch_slots.contains(slot)
                    && !exported_slots.contains(slot)
            })
        });
        if !any_eligible {
            return FsivPlan::Clean;
        }
    }
    let prepared = PreparedMustDef::from_function_vars(&vars, &escaped);
    let cfg = ControlFlowAnalysis::compute_cfg_readonly(
        ast,
        can_continue_after_errors,
        fn_node,
        false,
        true,
    );
    let reaching_def = prepared.run_borrowed(ast, cfg);
    let mut candidates: Vec<ReadonlyCandidate<'_>> = Vec::new();
    gather_candidates_shallow_readonly(
        ast,
        &reaching_def,
        &catch_slots,
        &exported_slots,
        &mut candidates,
        body,
        None,
    );
    if candidates.is_empty() {
        return FsivPlan::Clean;
    }

    enum LazyUses<'a> {
        Uncomputed(Option<ControlFlowGraph<NodeId>>),
        Computed(crate::maybe_reaching_variable_use::BorrowedReachingUses<'a>),
    }

    impl<'a> LazyUses<'a> {
        fn ensure(&mut self, ast: &Ast, prepared: &'a PreparedMustDef<'a>) {
            if let Self::Uncomputed(cfg_slot) = self {
                let cfg = cfg_slot.take().unwrap();
                *self = Self::Computed(MaybeReachingVariableUse::run_borrowed(ast, cfg, prepared));
            }
        }

        fn has_single_use_slot(&self, slot: usize, def_node: NodeId) -> bool {
            match self {
                Self::Computed(ru) => ru.has_single_use_slot(slot, def_node),
                Self::Uncomputed(_) => unreachable!(),
            }
        }

        fn cfg(&self) -> &ControlFlowGraph<NodeId> {
            match self {
                Self::Computed(ru) => ru.cfg(),
                Self::Uncomputed(_) => unreachable!(),
            }
        }
    }

    let mut reaching_uses = LazyUses::Uncomputed(Some(reaching_def.into_cfg()));
    if matches!(analysis, InlineAnalysis::Full) {
        reaching_uses.ensure(ast, &prepared);
    }

    let is_non_arrow_fn = !fn_node.is_arrow_function(ast);
    let mut applied: Vec<(NodeId, NodeId)> = Vec::new();
    let mut deferred_outer: Option<(NodeId, NodeId, NodeId, Vec<JsString>)> = None;
    let mut saw_outer_rejected = false;
    let mut applied_def_cfg_nodes: LookupSet<NodeId> = LookupSet::default();
    let mut applied_use_cfg_nodes: LookupSet<NodeId> = LookupSet::default();
    let mut applied_rhs_name_bits: u64 = 0;
    let mut applied_rhs_names: Vec<&JsString> = Vec::new();
    let mut applied_has_fn_rhs = false;
    let mut applied_vars_with_deps = DenseVarSet::default();

    for c in candidates {
        if c.def_cfg_node.is_function(ast) {
            continue;
        }
        if NodeUtil::is_within_loop(ast, c.use_) {
            continue;
        }
        let has_prior_edit = !applied.is_empty() || deferred_outer.is_some();
        if has_prior_edit {
            // Cheap, mutation-invariant rejections first (safe whenever `def_cfg_node` was not
            // modified by an earlier edit).
            if !applied_def_cfg_nodes.contains(&c.def_cfg_node)
                && !applied_use_cfg_nodes.contains(&c.def_cfg_node)
            {
                let Some(def) = find_definition_in_cfg_node(ast, c.var_name, c.def_cfg_node) else {
                    continue;
                };
                if def.is_assign(ast)
                    && !NodeUtil::is_expr_assign(ast, def.get_parent(ast).unwrap())
                {
                    continue;
                }
                let rhs = def.get_last_child(ast).unwrap();
                if Candidate::forbidden_rhs_node(ast, rhs)
                    || NodeUtil::has(ast, rhs, &Candidate::forbidden_rhs_node, &|ast, n| {
                        !n.is_function(ast)
                    })
                {
                    continue;
                }
                if !(ast_analyzer.uses_types_for_local_optimization()
                    && subtree_has_uncolored_jstype(ast, rhs))
                {
                    let mut cx = TypedAstAnalyzerContext {
                        ast,
                        type_registry: None,
                    };
                    if ast_analyzer.may_have_side_effects(&mut cx, rhs) {
                        continue;
                    }
                }
            }
            if !reaching_uses.has_single_use_slot(c.var_slot, c.def_cfg_node) {
                continue;
            }
            let var_in_applied_rhs = (applied_rhs_name_bits & CandidateScreen::bit(c.var_name))
                != 0
                && applied_rhs_names.contains(&c.var_name);
            if deferred_outer.is_some()
                || applied_has_fn_rhs
                || applied_def_cfg_nodes.contains(&c.def_cfg_node)
                || applied_def_cfg_nodes.contains(&c.use_cfg_node)
                || applied_use_cfg_nodes.contains(&c.def_cfg_node)
                || var_in_applied_rhs
                || c.def_depends.intersects(&applied_vars_with_deps)
            {
                return FsivPlan::NeedsSerial;
            }
        }

        let Some(def) = find_definition_in_cfg_node(ast, c.var_name, c.def_cfg_node) else {
            continue;
        };
        if def.is_assign(ast) && !NodeUtil::is_expr_assign(ast, def.get_parent(ast).unwrap()) {
            continue;
        }
        let rhs = def.get_last_child(ast).unwrap();
        if Candidate::forbidden_rhs_node(ast, rhs) {
            continue;
        }
        if count_uses_in_use_cfg_node_capped(ast, c.var_name, c.use_cfg_node) != 1 {
            continue;
        }

        // Note: checking full-subtree `forbidden_rhs_node` early avoids `AstAnalyzer` and
        // `MaybeReachingVariableUse` when a candidate is guaranteed rejected before the outer-scope
        // slot check in `is_rhs_safe_to_inline`.
        if NodeUtil::has(ast, rhs, &Candidate::forbidden_rhs_node, &|ast, n| {
            !n.is_function(ast)
        }) {
            continue;
        }

        match check_post_expressions_readonly(
            ast,
            ast_analyzer,
            def,
            c.def_cfg_node,
            (&prepared, &c.def_depends),
        ) {
            None => return FsivPlan::NeedsSerial,
            Some(true) => continue,
            Some(false) => {}
        }
        match check_pre_expressions_readonly(
            ast,
            ast_analyzer,
            c.use_,
            c.use_cfg_node,
            (&prepared, &c.def_depends),
        ) {
            None => return FsivPlan::NeedsSerial,
            Some(true) => continue,
            Some(false) => {}
        }

        if ast_analyzer.uses_types_for_local_optimization()
            && subtree_has_uncolored_jstype(ast, rhs)
        {
            return FsivPlan::NeedsSerial;
        }
        let mut cx = TypedAstAnalyzerContext {
            ast,
            type_registry: None,
        };
        if ast_analyzer.may_have_side_effects(&mut cx, rhs) {
            continue;
        }

        reaching_uses.ensure(ast, &prepared);

        if !reaching_uses.has_single_use_slot(c.var_slot, c.def_cfg_node) {
            continue;
        }

        let var_idx = prepared.slot_ordered_index(c.var_slot);
        let usage_scope_root = vars.scope_root(var_idx);
        let outer_names =
            collect_outer_rhs_names(ast, &vars, fn_node, is_non_arrow_fn, usage_scope_root, rhs);

        if NodeUtil::is_statement_block(ast, c.def_cfg_node.get_parent(ast).unwrap())
            && c.def_cfg_node.get_next(ast) != Some(c.use_cfg_node)
        {
            let cfg = reaching_uses.cfg();
            let def_graph_node = cfg.get_node(&Some(c.def_cfg_node)).unwrap();
            let use_graph_node = cfg.get_node(&Some(c.use_cfg_node)).unwrap();
            let bailed = Cell::new(false);
            let path_check = CheckPathsBetweenNodes::with_inclusive(
                def_graph_node,
                use_graph_node,
                |n: &Option<NodeId>| match side_effect_predicate_readonly(
                    ast,
                    ast_analyzer,
                    None,
                    *n,
                ) {
                    Some(has_se) => has_se,
                    None => {
                        bailed.set(true);
                        true
                    }
                },
                |_: &ControlFlowGraph<NodeId>, _| true,
                false,
            );
            let has_se = path_check.some_paths_satisfy_predicate_cfg(cfg);
            if bailed.get() {
                return FsivPlan::NeedsSerial;
            }
            if has_se {
                // Serial `can_inline` runs `is_rhs_safe_to_inline` before `CheckPathsBetweenNodes`,
                // so a candidate with outer-scope names may set `rejected_by_outer_scope = true`
                // even though the path check would also reject it.
                if !outer_names.is_empty() {
                    saw_outer_rejected = true;
                }
                continue;
            }
        }

        if !outer_names.is_empty() {
            if !applied.is_empty() || saw_outer_rejected {
                return FsivPlan::NeedsSerial;
            }
            deferred_outer = Some((def, c.use_, usage_scope_root, outer_names));
            applied_def_cfg_nodes.insert(c.def_cfg_node);
            applied_use_cfg_nodes.insert(c.use_cfg_node);
            continue;
        }

        applied.push((def, c.use_));
        applied_def_cfg_nodes.insert(c.def_cfg_node);
        applied_use_cfg_nodes.insert(c.use_cfg_node);
        fn collect_rhs_names<'a>(
            ast: &'a Ast,
            n: NodeId,
            bits: &mut u64,
            names: &mut Vec<&'a JsString>,
            has_fn: &mut bool,
        ) {
            match n.get_token(ast) {
                Token::FUNCTION => *has_fn = true,
                Token::NAME => {
                    let s = n.get_string_ref(ast);
                    if !s.is_empty() {
                        *bits |= CandidateScreen::bit(s);
                        names.push(s);
                    }
                }
                _ => {}
            }
            let mut c = n.get_first_child(ast);
            while let Some(child) = c {
                collect_rhs_names(ast, child, bits, names, has_fn);
                c = child.get_next(ast);
            }
        }
        collect_rhs_names(
            ast,
            rhs,
            &mut applied_rhs_name_bits,
            &mut applied_rhs_names,
            &mut applied_has_fn_rhs,
        );
        if !c.def_depends.is_empty() {
            applied_vars_with_deps.insert(c.var_slot);
        }
    }

    if let Some((def, use_, usage_scope_root, outer_names)) = deferred_outer {
        FsivPlan::ApplyIfVisible {
            def,
            use_,
            usage_scope_root,
            outer_names,
        }
    } else if applied.is_empty() {
        if saw_outer_rejected {
            FsivPlan::CleanUncached
        } else {
            FsivPlan::Clean
        }
    } else if saw_outer_rejected {
        FsivPlan::NeedsSerial
    } else {
        FsivPlan::Apply(applied)
    }
}

impl CompilerPass for FlowSensitiveInlineVariables {
    // port: FlowSensitiveInlineVariables#process
    fn process(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, root: NodeId) {
        check_state!(compiler.get_life_cycle_stage().is_normalized());
        if compiler.get_life_cycle_stage().is_normalized()
            && compiler.get_coding_convention().export_tests_are_pure()
        {
            // Rust-only (performance divergence): walk candidate functions directly without
            // creating scopes for externs or non-candidates, skip unchanged functions known to
            // have zero inlines from an earlier round, and compute exact surviving inline plans
            // on `&Ast` workers (gated by user-code size), applying edits serially in exact order.
            let use_cache = *USE_CLEAN_CACHE;
            if use_cache {
                let accessor = compiler.get_accessor_summary().cloned();
                let has_regexp_globals = compiler.has_reg_exp_global_references();
                let assume_getters_pure = compiler.get_options().get_assume_getters_are_pure();
                let assume_private_reads_pure =
                    compiler.get_options().get_assume_private_reads_are_pure();
                compiler.flow_inline_clean_cache.sync_environment(
                    accessor.as_ref(),
                    has_regexp_globals,
                    assume_getters_pure,
                    assume_private_reads_pure,
                );
            }
            let raw_candidates = if *UNIT_CACHE_MODE == UnitCacheMode::Off {
                Self::collect_candidates(compiler, root)
            } else {
                Self::collect_candidates_with_unit_cache(compiler, root)
            };
            if raw_candidates.is_empty() {
                return;
            }
            let mut candidates = Vec::with_capacity(raw_candidates.len());
            // Rust-only: with `CLOSURE_RS_FSIV_CACHE=verify`, the functions a clean record skips.
            let mut verify_clean = IndexSet::<NodeId>::default();
            for (fn_node, body, analysis, is_leaf) in raw_candidates {
                let start_stamp = if use_cache {
                    if FlowInlineCleanCache::is_clean(compiler, fn_node, is_leaf) {
                        if !*VERIFY_CLEAN_CACHE {
                            continue;
                        }
                        verify_clean.insert(fn_node);
                    }
                    FlowInlineCleanCache::key_now(compiler, fn_node, is_leaf)
                } else {
                    CleanKey::None
                };
                candidates.push((fn_node, body, analysis, is_leaf, start_stamp));
            }
            if candidates.is_empty() {
                return;
            }
            let can_continue_after_errors = compiler.get_options().can_continue_after_errors();
            let ast_analyzer = compiler.get_ast_analyzer();
            // Match `NodeTraversal::traverse_roots(externs, root)` by rooting the global scope at
            // `externs.get_parent()` so extern globals (e.g. `window`) are visible to
            // `Candidate::is_rhs_safe_to_inline` (`usage_scope.has_slot`).
            let global_scope_root = externs
                .get_parent(compiler)
                .filter(|&p| root.get_parent(compiler) == Some(p))
                .unwrap_or(root);
            let mut scope_creator = SyntacticScopeCreator::new();
            let mut scope_memo = IndexMap::default();
            let global_mode = *crate::parallel_parse::PARALLEL_ANALYSIS;
            let fsiv_mode = *FSIV_PARALLEL_MODE;
            if global_mode == ParallelAnalysisMode::Off || fsiv_mode == FsivParallelMode::Off {
                for (fn_node, body, analysis, _, start_stamp) in candidates {
                    let fn_scope = ensure_ancestor_scope(
                        compiler,
                        &mut scope_creator,
                        &mut scope_memo,
                        global_scope_root,
                        fn_node,
                    );
                    let block_scope = scope_creator.create_scope(compiler, body, Some(fn_scope));
                    if live_variables_analysis::MAX_VARIABLES_TO_ANALYZE
                        < block_scope.get_var_count(compiler)
                    {
                        FlowInlineCleanCache::record(compiler, fn_node, &start_stamp, false);
                        continue;
                    }
                    let (did_inline, rejected_by_outer) = self.inline_function_body(
                        compiler,
                        &ast_analyzer,
                        &mut scope_creator,
                        fn_node,
                        body,
                        block_scope,
                        analysis,
                        None,
                    );
                    Self::after_work(
                        compiler,
                        fn_node,
                        &start_stamp,
                        did_inline,
                        rejected_by_outer,
                        &verify_clean,
                    );
                }
                return;
            }
            let verify_fsiv = fsiv_mode == FsivParallelMode::Verify;
            let verify_global = global_mode == ParallelAnalysisMode::Verify;
            let verify = verify_fsiv || verify_global;

            let work_chars: usize = candidates
                .iter()
                .map(|(fn_node, _, _, _, _)| fn_node.get_length(&compiler.ast).max(0) as usize)
                .sum();
            let threads = crate::parallel_parse::parallel_thread_count_for_chars(
                candidates.len(),
                64,
                work_chars,
                100_000,
                8,
            );
            let mut plans: Vec<FsivPlan> = (0..candidates.len())
                .map(|_| FsivPlan::NeedsSerial)
                .collect();
            {
                let ast = &compiler.ast;
                let convention = compiler.get_coding_convention();
                if threads < 2 {
                    for (idx, &(fn_node, body, analysis, _, _)) in candidates.iter().enumerate() {
                        plans[idx] = crate::parallel_parse::catch_unwind_quietly(|| {
                            analyze_function_readonly(
                                ast,
                                convention,
                                &ast_analyzer,
                                can_continue_after_errors,
                                fn_node,
                                body,
                                analysis,
                            )
                        })
                        .unwrap_or(FsivPlan::NeedsSerial);
                    }
                } else {
                    let order = lpt_indices(candidates.len(), |i| {
                        candidates[i].0.get_length(ast).max(0) as usize
                    });
                    for batch in crate::parallel_parse::run_scoped_indexed(
                        "closure-fsiv",
                        threads,
                        &order,
                        |_, &cand_idx| {
                            let (fn_node, body, analysis, _, _) = candidates[cand_idx];
                            let plan = crate::parallel_parse::catch_unwind_quietly(|| {
                                analyze_function_readonly(
                                    ast,
                                    convention,
                                    &ast_analyzer,
                                    can_continue_after_errors,
                                    fn_node,
                                    body,
                                    analysis,
                                )
                            })
                            .unwrap_or(FsivPlan::NeedsSerial);
                            Some((cand_idx, plan))
                        },
                    ) {
                        for (_, (cand_idx, plan)) in batch {
                            plans[cand_idx] = plan;
                        }
                    }
                }
            }

            if verify {
                for ((fn_node, body, analysis, _, start_stamp), plan) in
                    candidates.into_iter().zip(plans)
                {
                    let fn_scope = ensure_ancestor_scope(
                        compiler,
                        &mut scope_creator,
                        &mut scope_memo,
                        global_scope_root,
                        fn_node,
                    );
                    let block_scope = scope_creator.create_scope(compiler, body, Some(fn_scope));
                    if verify_global
                        && !matches!(plan, FsivPlan::NeedsSerial | FsivPlan::TooManyVars)
                    {
                        let all_vars = NodeUtil::get_all_vars_declared_in_function(
                            compiler,
                            &mut scope_creator,
                            fn_scope,
                        );
                        let mut escaped = IndexSet::default();
                        crate::data_flow_analysis::compute_escaped(
                            compiler,
                            fn_scope,
                            &mut escaped,
                            &mut scope_creator,
                            all_vars.get_all_variables(),
                        );
                        // `CandidateScreen` settles functions that this gives up on.
                        if let Some(vars) = FunctionVars::collect(&compiler.ast, fn_node) {
                            vars.verify(
                                compiler,
                                &all_vars,
                                Some((
                                    fn_scope.get_var_count(compiler),
                                    block_scope.get_var_count(compiler),
                                )),
                                &escaped,
                            );
                        }
                    }
                    let too_many = live_variables_analysis::MAX_VARIABLES_TO_ANALYZE
                        < block_scope.get_var_count(compiler);
                    if too_many {
                        check_state!(
                            !matches!(plan, FsivPlan::Apply(_) | FsivPlan::ApplyIfVisible { .. }),
                            "CLOSURE_RS_FSIV_PARALLEL=verify: expected TooManyVars for %s",
                            fn_node.to_string(&compiler.ast)
                        );
                        FlowInlineCleanCache::record(compiler, fn_node, &start_stamp, false);
                        continue;
                    }
                    check_state!(
                        !matches!(plan, FsivPlan::TooManyVars),
                        "CLOSURE_RS_FSIV_PARALLEL=verify: unexpected TooManyVars for %s",
                        fn_node.to_string(&compiler.ast)
                    );
                    let mut recorded = Vec::new();
                    let (did_inline, rejected_by_outer) = self.inline_function_body(
                        compiler,
                        &ast_analyzer,
                        &mut scope_creator,
                        fn_node,
                        body,
                        block_scope,
                        analysis,
                        Some(&mut recorded),
                    );
                    match plan {
                        FsivPlan::Clean => {
                            check_state!(
                                !did_inline && recorded.is_empty() && !rejected_by_outer,
                                "CLOSURE_RS_FSIV_PARALLEL=verify: worker marked %s Clean but serial did_inline=%s rejected_by_outer=%s",
                                fn_node.to_string(&compiler.ast),
                                did_inline,
                                rejected_by_outer
                            );
                        }
                        FsivPlan::CleanUncached => {
                            check_state!(
                                !did_inline && recorded.is_empty(),
                                "CLOSURE_RS_FSIV_PARALLEL=verify: worker marked %s CleanUncached but serial did_inline=%s",
                                fn_node.to_string(&compiler.ast),
                                did_inline
                            );
                        }
                        FsivPlan::Apply(planned) => {
                            check_state!(
                                recorded == planned && !rejected_by_outer,
                                "CLOSURE_RS_FSIV_PARALLEL=verify: worker plan differed from serial inlines for %s",
                                fn_node.to_string(&compiler.ast)
                            );
                        }
                        FsivPlan::ApplyIfVisible {
                            def,
                            use_,
                            usage_scope_root,
                            outer_names,
                        } => {
                            let usage_scope = ensure_ancestor_scope(
                                compiler,
                                &mut scope_creator,
                                &mut scope_memo,
                                global_scope_root,
                                usage_scope_root,
                            );
                            let all_visible = outer_names
                                .iter()
                                .all(|name| usage_scope.has_slot(compiler, name.clone()));
                            let expected: Vec<(NodeId, NodeId)> = if all_visible {
                                vec![(def, use_)]
                            } else {
                                Vec::new()
                            };
                            check_state!(
                                recorded == expected && rejected_by_outer == !all_visible,
                                "CLOSURE_RS_FSIV_PARALLEL=verify: ApplyIfVisible differed from serial for %s",
                                fn_node.to_string(&compiler.ast)
                            );
                        }
                        FsivPlan::TooManyVars | FsivPlan::NeedsSerial => {}
                    }
                    Self::after_work(
                        compiler,
                        fn_node,
                        &start_stamp,
                        did_inline,
                        rejected_by_outer,
                        &verify_clean,
                    );
                }
                return;
            }

            for ((fn_node, body, analysis, _, start_stamp), plan) in
                candidates.into_iter().zip(plans)
            {
                match plan {
                    FsivPlan::TooManyVars => {
                        FlowInlineCleanCache::record(compiler, fn_node, &start_stamp, false);
                    }
                    FsivPlan::Clean => {
                        FlowInlineCleanCache::record(compiler, fn_node, &start_stamp, true);
                    }
                    FsivPlan::CleanUncached => {}
                    FsivPlan::Apply(edits) => {
                        for (def, use_) in edits {
                            Candidate::inline_variable_nodes(compiler, def, use_);
                        }
                        Self::after_work(
                            compiler,
                            fn_node,
                            &start_stamp,
                            true,
                            false,
                            &verify_clean,
                        );
                    }
                    FsivPlan::ApplyIfVisible {
                        def,
                        use_,
                        usage_scope_root,
                        outer_names,
                    } => {
                        let usage_scope = ensure_ancestor_scope(
                            compiler,
                            &mut scope_creator,
                            &mut scope_memo,
                            global_scope_root,
                            usage_scope_root,
                        );
                        let all_visible = outer_names
                            .iter()
                            .all(|name| usage_scope.has_slot(compiler, name.clone()));
                        if all_visible {
                            Candidate::inline_variable_nodes(compiler, def, use_);
                            Self::after_work(
                                compiler,
                                fn_node,
                                &start_stamp,
                                true,
                                false,
                                &verify_clean,
                            );
                        } else {
                            Self::after_work(
                                compiler,
                                fn_node,
                                &start_stamp,
                                false,
                                true,
                                &verify_clean,
                            );
                        }
                    }
                    FsivPlan::NeedsSerial => {
                        let fn_scope = ensure_ancestor_scope(
                            compiler,
                            &mut scope_creator,
                            &mut scope_memo,
                            global_scope_root,
                            fn_node,
                        );
                        let block_scope =
                            scope_creator.create_scope(compiler, body, Some(fn_scope));
                        if live_variables_analysis::MAX_VARIABLES_TO_ANALYZE
                            < block_scope.get_var_count(compiler)
                        {
                            FlowInlineCleanCache::record(compiler, fn_node, &start_stamp, false);
                            continue;
                        }
                        let (did_inline, rejected_by_outer) = self.inline_function_body(
                            compiler,
                            &ast_analyzer,
                            &mut scope_creator,
                            fn_node,
                            body,
                            block_scope,
                            analysis,
                            None,
                        );
                        Self::after_work(
                            compiler,
                            fn_node,
                            &start_stamp,
                            did_inline,
                            rejected_by_outer,
                            &verify_clean,
                        );
                    }
                }
            }
            return;
        }
        NodeTraversal::builder()
            .set_compiler(compiler)
            .set_callback(self)
            .traverse_roots(externs, root);
    }
}

impl Callback for FlowSensitiveInlineVariables {
    // port: FlowSensitiveInlineVariables#shouldTraverse
    fn should_traverse(
        &mut self,
        t: &mut NodeTraversal<'_>,
        n: NodeId,
        _parent: Option<NodeId>,
    ) -> bool {
        !n.is_script(t) || !t.get_input().unwrap().is_extern()
    }

    // port: FlowSensitiveInlineVariables#visit
    fn visit(&mut self, _t: &mut NodeTraversal<'_>, _n: NodeId, _parent: Option<NodeId>) {
        // TODO(user): While the helpers do a subtree traversal on the AST, the
        // compiler pass itself only traverse the AST to look for function
        // declarations to perform dataflow analysis on. We could combine
        // the traversal in DataFlowAnalysis's computeEscaped later to save some
        // time.
    }

    fn as_scoped_callback(&mut self) -> Option<&mut dyn ScopedCallback> {
        Some(self)
    }
}

impl ScopedCallback for FlowSensitiveInlineVariables {
    // port: FlowSensitiveInlineVariables#enterScope
    fn enter_scope(&mut self, t: &mut NodeTraversal<'_>) {
        if t.in_global_scope() {
            return; // Don't even brother. All global variables are likely escaped.
        }

        if !t.in_function_block_scope() {
            return; // Only want to do the following if its a function block scope.
        }

        let scope = t.get_scope();

        if live_variables_analysis::MAX_VARIABLES_TO_ANALYZE < scope.get_var_count(t.get_compiler())
        {
            return;
        }

        let function_scope_root = t.get_scope_root().unwrap().get_parent(t).unwrap();

        if !Self::is_candidate_function(t, function_scope_root) {
            return;
        }
        let compiler = t.get_compiler();
        // A normalized function can be wide without making the lookahead recursive calls
        // deeper. Keep the original small scan for callers that can observe export queries
        // or supply a tree before normalization.
        let node_budget = if compiler.get_life_cycle_stage().is_normalized()
            && compiler.get_coding_convention().export_tests_are_pure()
        {
            usize::MAX
        } else {
            128
        };
        let analysis = InlineAnalysis::for_body(t, t.get_scope_root().unwrap(), node_budget);
        if matches!(analysis, InlineAnalysis::NoCandidate) {
            return;
        }

        let scope_root = t.get_scope_root().unwrap();
        let (compiler, scope_creator) = t.get_compiler_and_scope_creator();

        // Compute the forward reaching definition.
        let cfg = ControlFlowAnalysis::builder()
            .set_compiler(compiler)
            .set_cfg_root(function_scope_root)
            .set_include_edge_annotations(true)
            .compute_cfg(compiler);

        let mut escaped: IndexSet<VarId> = IndexSet::<_>::default();
        let scope_parent = scope.get_parent(compiler).unwrap();
        let all_vars_declared_in_function =
            NodeUtil::get_all_vars_declared_in_function(compiler, scope_creator, scope_parent);
        let (all_vars_in_fn, _) = all_vars_declared_in_function.into_parts();
        compute_escaped(
            compiler,
            scope_parent,
            &mut escaped,
            scope_creator,
            &all_vars_in_fn,
        );

        let mut reaching_def =
            MustBeReachingVariableDef::new(compiler, cfg, escaped, all_vars_in_fn);
        reaching_def.analyze_indexed(compiler);
        let mut candidates: VecDeque<Candidate> = VecDeque::new();

        // Using the forward reaching definition search to find all the inline
        // candidates.
        // Rust-only (performance divergence): walk directly over `&AbstractCompiler` instead of
        // allocating a `NodeTraversal` per function and per CFG node.
        gather_candidates_shallow(compiler, &reaching_def, &mut candidates, scope_root, None);
        if candidates.is_empty() {
            return;
        }

        let ast_analyzer = compiler.get_ast_analyzer();
        // Compute the backward reaching use. The CFG and per-function variable info can be
        // reused.
        let mut reaching_uses = reaching_def.into_use_analysis();
        let mut uses_ready = matches!(analysis, InlineAnalysis::Full);
        if uses_ready {
            reaching_uses.analyze_indexed(compiler);
        }
        while let Some(mut c) = candidates.pop_front() {
            let candidate_var = check_not_null!(reaching_uses.variable(&c.var_name));
            let candidate_scope = candidate_var.get_scope(compiler);
            if !c.find_definition_and_single_read(compiler, &ast_analyzer) {
                continue;
            }
            // Every replacement asks for reaching uses first, so the analysis still sees the
            // original AST and graph even when earlier candidates failed a local check.
            if !uses_ready {
                reaching_uses.analyze_indexed(compiler);
                uses_ready = true;
            }
            let mut _rejected = false;
            if c.can_inline(
                compiler,
                &ast_analyzer,
                &mut reaching_uses,
                &self.side_effect_predicate,
                candidate_scope,
                &mut _rejected,
            ) {
                c.inline_variable(compiler);

                // If candidate "c" has dependencies, then inlining it may have introduced new
                // dependencies for our other inlining candidates. MustBeReachingVariableDef uses
                // a dependency graph in its analysis. Generating a new dependency graph will need
                // another CFG computation. Ideally we should iterate to a fixed point, but that
                // can be costly. Therefore, we use a conservative heuristic here: For each
                // candidate "other", we back off if its set of dependencies cannot contain all of
                // "c"'s dependencies.
                if !c.def_metadata.depends.is_empty() {
                    candidates.retain(|other| {
                        let c_var = scope.get_var(compiler, c.var_name.clone());
                        let remove = var_set_contains(compiler, &other.def_metadata.depends, c_var)
                            && !var_set_contains_all(
                                compiler,
                                &other.def_metadata.depends,
                                &c.def_metadata.depends,
                            );
                        !remove
                    });
                }
            }
        }
    }

    // port: FlowSensitiveInlineVariables#exitScope
    fn exit_scope(&mut self, _t: &mut NodeTraversal<'_>) {}
}

/// Java's `Set<Var>#contains`: `Var` inherits `ScopedName#equals` (name and scope root).
fn var_set_contains(
    compiler: &AbstractCompiler,
    set: &IndexSet<VarId>,
    var: Option<VarId>,
) -> bool {
    var.is_some_and(|var| set.iter().any(|&element| element.equals(compiler, var)))
}

/// Java's `Set<Var>#containsAll` with `ScopedName#equals`.
fn var_set_contains_all(
    compiler: &AbstractCompiler,
    set: &IndexSet<VarId>,
    other: &IndexSet<VarId>,
) -> bool {
    other
        .iter()
        .all(|&var| var_set_contains(compiler, set, Some(var)))
}

// port: FlowSensitiveInlineVariables.GatherCandidatesCfgNodeCallback#visit
fn gather_candidates_in_cfg_node(
    compiler: &AbstractCompiler,
    reaching_def: &MustBeReachingVariableDef,
    candidates: &mut VecDeque<Candidate>,
    cfg_node: NodeId,
    n: NodeId,
    parent: NodeId,
) {
    ControlFlowGraph::for_each_same_cfg_child(compiler, n, |c| {
        gather_candidates_in_cfg_node(compiler, reaching_def, candidates, cfg_node, c, n);
    });
    if n.is_name(compiler) {
        // Make sure that the name node is purely a read.
        if (NodeUtil::is_assignment_op(compiler, parent)
            && parent.get_first_child(compiler) == Some(n))
            || NodeUtil::is_name_declaration(compiler, Some(parent))
            || parent.is_inc(compiler)
            || parent.is_dec(compiler)
            || parent.is_param_list(compiler)
            || parent.is_catch(compiler)
            || NodeUtil::is_lhs_by_destructuring(compiler, n)
        {
            return;
        }

        let name = n.get_string_ref(compiler);
        // This pass only runs on local scopes.
        if compiler
            .get_coding_convention()
            .is_exported(name, /* local= */ true)
        {
            return;
        }

        let def = reaching_def.get_def(name, cfg_node);
        // TODO(nicksantos): We need to add some notion of @const outer
        // scope vars. We can inline those just fine.
        if let Some(def) = def
            && !reaching_def.depends_on_outer_scope_vars(compiler, &def)
        {
            candidates.push_back(Candidate::new(compiler, name.clone(), def, n, cfg_node));
        }
    }
}

/// Gathers a list of possible candidates for inlining based only on information from
/// [`MustBeReachingVariableDef`]. The list will be stored in `candidates` and the validity of
/// each inlining Candidate should be later verified with `Candidate::can_inline` when
/// [`MaybeReachingVariableUse`] has been performed.
// port: FlowSensitiveInlineVariables.GatherCandidates#visit
fn gather_candidates_shallow(
    compiler: &AbstractCompiler,
    reaching_def: &MustBeReachingVariableDef,
    candidates: &mut VecDeque<Candidate>,
    n: NodeId,
    parent: Option<NodeId>,
) {
    if let Some(p) = parent
        && p.is_function(compiler)
        && Some(n) != p.get_first_child(compiler)
    {
        return;
    }
    let mut child = n.get_first_child(compiler);
    while let Some(c) = child {
        gather_candidates_shallow(compiler, reaching_def, candidates, c, Some(n));
        child = c.get_next(compiler);
    }
    // The root itself is never a candidate read: its callback receives no parent.
    // A container whose children all start new CFG nodes has no other visits.
    if !n.has_children(compiler)
        || ControlFlowGraph::<NodeId>::children_start_new_cfg_nodes(n.get_token(compiler))
    {
        return;
    }
    if reaching_def.get_cfg().get_node(&Some(n)).is_none() {
        // Not a CFG node.
        return;
    }
    ControlFlowGraph::for_each_same_cfg_child(compiler, n, |c| {
        gather_candidates_in_cfg_node(compiler, reaching_def, candidates, n, c, n);
    });
}

/// Rust-only (performance divergence): lightweight candidate for `&Ast` worker analysis,
/// avoiding `Arc<Definition>`, `IndexSet<VarId>`, and `JsString` cloning.
struct ReadonlyCandidate<'a> {
    var_slot: usize,
    var_name: &'a JsString,
    def_cfg_node: NodeId,
    def_depends: DenseVarSet,
    use_: NodeId,
    use_cfg_node: NodeId,
}

#[allow(clippy::too_many_arguments)]
fn gather_candidates_in_cfg_node_readonly<'a>(
    ast: &'a Ast,
    reaching_def: &BorrowedMustDef<'_>,
    catch_slots: &DenseVarSet,
    exported_slots: &DenseVarSet,
    candidates: &mut Vec<ReadonlyCandidate<'a>>,
    cfg_node: NodeId,
    n: NodeId,
    parent: NodeId,
) {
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
        Token::GETPROP | Token::OPTCHAIN_GETPROP => {
            if let Some(c) = n.get_first_child(ast) {
                gather_candidates_in_cfg_node_readonly(
                    ast,
                    reaching_def,
                    catch_slots,
                    exported_slots,
                    candidates,
                    cfg_node,
                    c,
                    n,
                );
            }
            return;
        }
        Token::NAME => {
            if let Some(mut c) = n.get_first_child(ast) {
                loop {
                    gather_candidates_in_cfg_node_readonly(
                        ast,
                        reaching_def,
                        catch_slots,
                        exported_slots,
                        candidates,
                        cfg_node,
                        c,
                        n,
                    );
                    let Some(next) = c.get_next(ast) else {
                        break;
                    };
                    c = next;
                }
            }
            let ptok = parent.get_token(ast);
            if matches!(
                ptok,
                Token::VAR
                    | Token::LET
                    | Token::CONST
                    | Token::INC
                    | Token::DEC
                    | Token::PARAM_LIST
                    | Token::CATCH
            ) || (parent.get_first_child(ast) == Some(n)
                && NodeUtil::is_assignment_op(ast, parent))
                || NodeUtil::is_lhs_by_destructuring(ast, n)
            {
                return;
            }
            let name = n.get_string_ref(ast);
            if let Some((slot, def)) = reaching_def.get_candidate_def(name, cfg_node, catch_slots)
                && !exported_slots.contains(slot)
            {
                candidates.push(ReadonlyCandidate {
                    var_slot: slot,
                    var_name: name,
                    def_cfg_node: def.node,
                    def_depends: def.depends,
                    use_: n,
                    use_cfg_node: cfg_node,
                });
            }
            return;
        }
        _ => {}
    }
    ControlFlowGraph::for_each_same_cfg_child(ast, n, |c| {
        gather_candidates_in_cfg_node_readonly(
            ast,
            reaching_def,
            catch_slots,
            exported_slots,
            candidates,
            cfg_node,
            c,
            n,
        );
    });
}

fn gather_candidates_shallow_readonly<'a>(
    ast: &'a Ast,
    reaching_def: &BorrowedMustDef<'_>,
    catch_slots: &DenseVarSet,
    exported_slots: &DenseVarSet,
    candidates: &mut Vec<ReadonlyCandidate<'a>>,
    n: NodeId,
    parent: Option<NodeId>,
) {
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
        | Token::DEBUGGER => return,
        Token::FUNCTION => {
            if let Some(p) = parent
                && p.is_function(ast)
                && Some(n) != p.get_first_child(ast)
            {
                return;
            }
            // Only the function name (first child) is visited under a nested FUNCTION;
            // `params` and `body` are skipped by the parent check, and `FUNCTION` itself is checked.
            if let Some(fn_name) = n.get_first_child(ast) {
                gather_candidates_shallow_readonly(
                    ast,
                    reaching_def,
                    catch_slots,
                    exported_slots,
                    candidates,
                    fn_name,
                    Some(n),
                );
            }
            if !n.has_children(ast)
                || ControlFlowGraph::<NodeId>::children_start_new_cfg_nodes(token)
            {
                return;
            }
            if reaching_def.cfg().get_node(&Some(n)).is_none() {
                return;
            }
            ControlFlowGraph::for_each_same_cfg_child(ast, n, |c| {
                gather_candidates_in_cfg_node_readonly(
                    ast,
                    reaching_def,
                    catch_slots,
                    exported_slots,
                    candidates,
                    n,
                    c,
                    n,
                );
            });
            return;
        }
        _ => {}
    }
    if let Some(p) = parent
        && p.is_function(ast)
        && Some(n) != p.get_first_child(ast)
    {
        return;
    }
    let mut child = n.get_first_child(ast);
    if child.is_none() {
        return;
    }
    while let Some(c) = child {
        gather_candidates_shallow_readonly(
            ast,
            reaching_def,
            catch_slots,
            exported_slots,
            candidates,
            c,
            Some(n),
        );
        child = c.get_next(ast);
    }
    if ControlFlowGraph::<NodeId>::children_start_new_cfg_nodes(token) {
        return;
    }
    if reaching_def.cfg().get_node(&Some(n)).is_none() {
        return;
    }
    ControlFlowGraph::for_each_same_cfg_child(ast, n, |c| {
        gather_candidates_in_cfg_node_readonly(
            ast,
            reaching_def,
            catch_slots,
            exported_slots,
            candidates,
            n,
            c,
            n,
        );
    });
}

/// Models the connection between a definition and a use of that definition.
struct Candidate {
    // Name of the variable.
    var_name: JsString,

    // Nodes related to the definition.
    def: Option<NodeId>,
    def_metadata: Arc<Definition>,

    // Nodes related to the use.
    use_: NodeId,
    use_cfg_node: NodeId,

    // Number of uses of the variable within the current CFG node.
    num_uses_within_cfg_node: i32,
}

impl Candidate {
    // port: FlowSensitiveInlineVariables.Candidate#Candidate
    fn new(
        ast: &Ast,
        var_name: JsString,
        def_metadata: Arc<Definition>,
        use_: NodeId,
        use_cfg_node: NodeId,
    ) -> Self {
        check_argument!(use_.is_name(ast));
        Self {
            var_name,
            def: None,
            def_metadata,
            use_,
            use_cfg_node,
            num_uses_within_cfg_node: 0,
        }
    }

    // port: FlowSensitiveInlineVariables.Candidate#getDefCfgNode
    fn get_def_cfg_node(&self) -> NodeId {
        self.def_metadata.node
    }

    /// The part of canInline that only needs the definition and the use's own CFG node.
    fn find_definition_and_single_read(
        &mut self,
        compiler: &mut AbstractCompiler,
        ast_analyzer: &AstAnalyzer,
    ) -> bool {
        // Cannot inline a parameter.
        if self.get_def_cfg_node().is_function(compiler) {
            return false;
        }

        if NodeUtil::is_within_loop(compiler, self.use_) {
            return false;
        }
        self.get_definition(compiler, self.get_def_cfg_node());

        // Definition was not found.
        let Some(def) = self.def else {
            return false;
        };

        // Check that the assignment isn't used as a R-Value.
        // TODO(user): Certain cases we can still inline.
        if def.is_assign(compiler)
            && !NodeUtil::is_expr_assign(compiler, def.get_parent(compiler).unwrap())
        {
            return false;
        }

        let rhs = def.get_last_child(compiler).unwrap();
        if Self::forbidden_rhs_node(compiler, rhs) {
            return false;
        }
        self.get_num_use_in_use_cfg_node(compiler, self.use_cfg_node);
        if self.num_uses_within_cfg_node != 1 {
            return false;
        }

        let mut names_to_check: LookupSet<JsString> =
            LookupSet::with_capacity(self.def_metadata.depends.len());
        for &var in &self.def_metadata.depends {
            names_to_check.insert(var.get_name(compiler));
        }

        let side_effect_predicate_with_names = SideEffectPredicate::new_with_names(names_to_check);

        // A subexpression evaluated after the variable has a side effect.
        // Example, for x:
        // x = readProp(b), modifyProp(b); print(x);
        if check_post_expressions(
            compiler,
            ast_analyzer,
            def,
            self.get_def_cfg_node(),
            &side_effect_predicate_with_names,
        ) {
            return false;
        }

        // Similar check as the above but this time, all the sub-expressions
        // evaluated before the variable.
        // x = readProp(b); modifyProp(b), print(x);
        if check_pre_expressions(
            compiler,
            ast_analyzer,
            self.use_,
            self.use_cfg_node,
            &side_effect_predicate_with_names,
        ) {
            return false;
        }

        // TODO(user): Side-effect is OK sometimes. As long as there are no
        // side-effect function down all paths to the use. Once we have all the
        // side-effect analysis tool.
        !ast_analyzer.may_have_side_effects(compiler, rhs)
    }

    // port: FlowSensitiveInlineVariables.Candidate#canInline
    fn can_inline(
        &mut self,
        compiler: &mut AbstractCompiler,
        ast_analyzer: &AstAnalyzer,
        reaching_uses: &mut MaybeReachingVariableUse,
        side_effect_predicate: &SideEffectPredicate,
        scope: ScopeId,
        rejected_by_outer_scope: &mut bool,
    ) -> bool {
        if !reaching_uses.has_single_use(&self.var_name, self.get_def_cfg_node()) {
            return false;
        }

        if !self.is_rhs_safe_to_inline(compiler, scope, rejected_by_outer_scope) {
            return false;
        }

        // We can skip the side effect check along the paths of two nodes if
        // they are just next to each other.
        if NodeUtil::is_statement_block(
            compiler,
            self.get_def_cfg_node().get_parent(compiler).unwrap(),
        ) && self.get_def_cfg_node().get_next(compiler) != Some(self.use_cfg_node)
        {
            // Similar side effect check as above but this time the side effect is
            // else where along the path.
            // x = readProp(b); while(modifyProp(b)) {}; print(x);
            let cfg = reaching_uses.get_cfg();
            let def_graph_node = cfg.get_node(&Some(self.get_def_cfg_node())).unwrap();
            let use_graph_node = cfg.get_node(&Some(self.use_cfg_node)).unwrap();
            let compiler_cell = RefCell::new(&mut *compiler);
            let path_check = CheckPathsBetweenNodes::with_inclusive(
                def_graph_node,
                use_graph_node,
                |n: &Option<NodeId>| {
                    side_effect_predicate.apply(&mut compiler_cell.borrow_mut(), ast_analyzer, *n)
                },
                |_: &ControlFlowGraph<NodeId>, _| true,
                false,
            );
            if path_check.some_paths_satisfy_predicate_cfg(cfg) {
                return false;
            }
        }

        true
    }

    /// Actual transformation.
    // port: FlowSensitiveInlineVariables.Candidate#inlineVariable
    fn inline_variable(&mut self, compiler: &mut AbstractCompiler) {
        Self::inline_variable_nodes(compiler, self.def.unwrap(), self.use_);
    }

    fn inline_variable_nodes(compiler: &mut AbstractCompiler, def: NodeId, use_: NodeId) {
        let mut def_parent = def.get_parent(compiler).unwrap();
        let use_parent = use_.get_parent(compiler).unwrap();
        if def.is_assign(compiler) {
            let rhs = def.get_last_child(compiler).unwrap();
            rhs.detach(compiler);
            // Oh yes! I have grandparent to remove this.
            check_state!(def_parent.is_expr_result(compiler));
            while def_parent.get_parent(compiler).unwrap().is_label(compiler) {
                def_parent = def_parent.get_parent(compiler).unwrap();
            }
            compiler.report_change_to_enclosing_scope(def_parent);
            def_parent.detach(compiler);
            use_.replace_with(compiler, rhs);
        } else if NodeUtil::is_name_declaration(compiler, Some(def_parent)) {
            let rhs = def.get_last_child(compiler).unwrap();
            if def_parent.is_const(compiler) {
                // If it is a const var we don't want to remove the rhs of the variable
                let undefined = compiler.new_string_with_token(Token::NAME, "undefined");
                rhs.replace_with(compiler, undefined);
                use_.replace_with(compiler, rhs);
            } else {
                rhs.detach(compiler);
                use_.replace_with(compiler, rhs);
            }
        } else {
            panic!("No other definitions can be inlined.");
        }
        compiler.report_change_to_enclosing_scope(use_parent);
    }

    /// Set the def node
    ///
    /// `n`: A node that has a corresponding CFG node in the CFG.
    // port: FlowSensitiveInlineVariables.Candidate#getDefinition
    fn get_definition(&mut self, compiler: &Ast, n: NodeId) {
        if let Some(found) = find_definition_in_cfg_node(compiler, &self.var_name, n) {
            self.def = Some(found);
        }
    }

    /// Computes the number of uses of the variable varName and store it in
    /// numUseWithinUseCfgNode.
    // port: FlowSensitiveInlineVariables.Candidate#getNumUseInUseCfgNode
    fn get_num_use_in_use_cfg_node(&mut self, compiler: &Ast, cfg_node: NodeId) {
        self.num_uses_within_cfg_node =
            count_uses_in_use_cfg_node_capped(compiler, &self.var_name, cfg_node);
    }

    fn forbidden_rhs_node(ast: &Ast, n: NodeId) -> bool {
        matches!(
            n.get_token(ast),
            Token::GETELEM
                | Token::GETPROP
                | Token::OPTCHAIN_GETPROP
                | Token::OPTCHAIN_GETELEM
                | Token::CLASS
                | Token::ARRAYLIT
                | Token::OBJECTLIT
                | Token::REGEXP
                | Token::NEW
        )
    }

    /// Check if the definition we're considering inline has anything that makes inlining unsafe
    /// (that hasn't already been caught).
    ///
    /// `usage_scope`: The scope we will inline the variable into.
    // port: FlowSensitiveInlineVariables.Candidate#isRhsSafeToInline
    fn is_rhs_safe_to_inline(
        &self,
        compiler: &AbstractCompiler,
        usage_scope: ScopeId,
        rejected_by_outer_scope: &mut bool,
    ) -> bool {
        let def_last_child = self.def.unwrap().get_last_child(compiler).unwrap();
        // Don't inline definitions with an R-Value that has:
        // 1) GETELEM, OPTCHAIN_GETELEM (e.g: foo?.['bar']), GETPROP, OPTCHAIN_GETPROP (e.g:
        // foo?.bar), CLASS, ARRAYLIT,
        // OBJECTLIT, REGEXP
        // 2) anything that creates a new object.
        // Example:
        // var x = a.b.c; j.c = 1; print(x);
        // Inlining print(a.b.c) is not safe - consider if j were an alias to a.b.
        if NodeUtil::has(
            compiler,
            def_last_child,
            &Self::forbidden_rhs_node,
            &|ast, n| !n.is_function(ast),
        ) {
            return false;
        }

        // Don't inline definitions with an rvalue referencing names that are not declared in the
        // usage's scope. (Unlike the above check, this includes names referenced inside function
        // expressions in the rvalue).
        // e.g. the name "a" below in the definition of "b":
        //   {
        //     let a = 3;
        //     var b = a;
        //   }
        // return b;   // "a" is not declared in this scope so we can't inline this to "return a;"
        if NodeUtil::has(
            compiler,
            def_last_child,
            &|ast: &Ast, input: NodeId| {
                if input.is_name(ast) {
                    let name = input.get_string(ast);
                    if !name.is_empty() && !usage_scope.has_slot(compiler, name) {
                        return true; // unsafe to inline.
                    }
                }
                false
            },
            &|_: &Ast, _: NodeId| true,
        ) {
            *rejected_by_outer_scope = true;
            return false;
        }
        true
    }
}

/// Given an expression by its root and sub-expression n, return true if the predicate is true
/// for some expression evaluated after n.
///
/// NOTE: this doesn't correctly check destructuring patterns, because their order of evaluation
/// is different from AST traversal order, but currently this is ok because
/// FlowSensitiveInlineVariables never inlines variable assignments inside destructuring.
///
/// Example:
///
/// NotChecked(), NotChecked(), n, Checked(), Checked();
// port: FlowSensitiveInlineVariables#checkPostExpressions
fn check_post_expressions(
    compiler: &mut AbstractCompiler,
    ast_analyzer: &AstAnalyzer,
    n: NodeId,
    expression_root: NodeId,
    predicate: &SideEffectPredicate,
) -> bool {
    let mut p = n;
    while p != expression_root {
        let mut cur = EvaluationOrder::get_next_evaluated_sibling(compiler, p);
        while let Some(c) = cur {
            if predicate.apply(compiler, ast_analyzer, Some(c)) {
                return true;
            }
            cur = EvaluationOrder::get_next_evaluated_sibling(compiler, c);
        }
        p = p.get_parent(compiler).unwrap();
    }
    false
}

fn check_post_expressions_readonly(
    ast: &Ast,
    ast_analyzer: &AstAnalyzer,
    n: NodeId,
    expression_root: NodeId,
    deps_to_check: (&PreparedMustDef<'_>, &DenseVarSet),
) -> Option<bool> {
    let mut p = n;
    while p != expression_root {
        let mut cur = EvaluationOrder::get_next_evaluated_sibling(ast, p);
        while let Some(c) = cur {
            if side_effect_predicate_readonly(ast, ast_analyzer, Some(deps_to_check), Some(c))? {
                return Some(true);
            }
            cur = EvaluationOrder::get_next_evaluated_sibling(ast, c);
        }
        p = p.get_parent(ast).unwrap();
    }
    Some(false)
}

/// Given an expression by its root and sub-expression n, return true if the predicate is true
/// for some expression evaluated before n.
///
/// Example:
///
/// Checked(), Checked(), n, NotChecked(), NotChecked();
// port: FlowSensitiveInlineVariables#checkPreExpressions
fn check_pre_expressions(
    compiler: &mut AbstractCompiler,
    ast_analyzer: &AstAnalyzer,
    n: NodeId,
    expression_root: NodeId,
    predicate: &SideEffectPredicate,
) -> bool {
    let mut p = n;
    while p != expression_root {
        let mut cur =
            EvaluationOrder::get_first_evaluated_child(compiler, p.get_parent(compiler).unwrap())
                .unwrap();
        while cur != p {
            if predicate.apply(compiler, ast_analyzer, Some(cur)) {
                return true;
            }
            cur = EvaluationOrder::get_next_evaluated_sibling(compiler, cur).unwrap();
        }
        p = p.get_parent(compiler).unwrap();
    }
    false
}

fn check_pre_expressions_readonly(
    ast: &Ast,
    ast_analyzer: &AstAnalyzer,
    n: NodeId,
    expression_root: NodeId,
    deps_to_check: (&PreparedMustDef<'_>, &DenseVarSet),
) -> Option<bool> {
    let mut p = n;
    while p != expression_root {
        let mut cur =
            EvaluationOrder::get_first_evaluated_child(ast, p.get_parent(ast).unwrap()).unwrap();
        while cur != p {
            if side_effect_predicate_readonly(ast, ast_analyzer, Some(deps_to_check), Some(cur))? {
                return Some(true);
            }
            cur = EvaluationOrder::get_next_evaluated_sibling(ast, cur).unwrap();
        }
        p = p.get_parent(ast).unwrap();
    }
    Some(false)
}

/// Rust-only (performance divergence): reverse-postorder short-circuit version of
/// `Candidate::getDefinition`. Because Java's post-order walk unconditionally overwrites `def`
/// on each match, the last matching node in post-order is identical to the first matching node in
/// reverse-postorder (`n` before its same-CFG children in reverse). For typical `VAR`/`ASSIGN`
/// CFG nodes this finishes in O(1) without walking huge RHS initializers.
// port: FlowSensitiveInlineVariables.Candidate#getDefinition.visit
fn find_definition_in_cfg_node(ast: &Ast, var_name: &JsString, n: NodeId) -> Option<NodeId> {
    match n.get_token(ast) {
        Token::NAME if n.get_string_ref(ast) == var_name && n.has_children(ast) => return Some(n),
        Token::ASSIGN => {
            let lhs = n.get_first_child(ast).unwrap();
            if lhs.is_name(ast) && lhs.get_string_ref(ast) == var_name {
                return Some(n);
            }
        }
        _ => {}
    }
    ControlFlowGraph::find_same_cfg_child_rev(ast, n, |c| {
        find_definition_in_cfg_node(ast, var_name, c)
    })
}

/// Rust-only (performance divergence): counts uses of `var_name` in `cfg_node` using parent-token
/// CFG child dispatch and short-circuiting as soon as the count exceeds 1 (callers only test
/// `count == 1`).
// port: FlowSensitiveInlineVariables.Candidate#getNumUseInUseCfgNode.visit
fn count_uses_in_use_cfg_node_capped(ast: &Ast, var_name: &JsString, cfg_node: NodeId) -> i32 {
    // port: FlowSensitiveInlineVariables.Candidate#getNumUseInUseCfgNode.isAssignChain
    fn is_assign_chain(ast: &Ast, child: NodeId, ancestor: NodeId) -> bool {
        let mut n = child;
        while n != ancestor {
            if !n.is_assign(ast) {
                return false;
            }
            n = n.get_parent(ast).unwrap();
        }
        true
    }
    fn walk(
        ast: &Ast,
        var_name: &JsString,
        cfg_node: NodeId,
        count: &mut i32,
        n: NodeId,
        parent: Option<NodeId>,
    ) -> bool {
        if ControlFlowGraph::any_same_cfg_child(ast, n, |c| {
            walk(ast, var_name, cfg_node, count, c, Some(n))
        }) {
            return true;
        }
        if n.is_name(ast) && n.get_string_ref(ast) == var_name {
            let parent = parent.unwrap();
            if parent.is_assign(ast)
                && parent.get_first_child(ast) == Some(n)
                && is_assign_chain(ast, parent, cfg_node)
            {
                // Don't count lhs of top-level assignment chain
            } else {
                *count += 1;
                if *count > 1 {
                    return true;
                }
            }
        }
        false
    }
    let mut count = 0;
    walk(ast, var_name, cfg_node, &mut count, cfg_node, None);
    count
}

#[cfg(test)]
mod tests {
    use super::*;
    use closure_rhino::ir::IR;

    #[test]
    fn lookahead_handles_wide_bodies_and_falls_back_on_deep_expressions() {
        let mut ast = Ast::new();
        let body = IR::block(&mut ast);
        let local = IR::name(&mut ast, "local");
        let value = IR::number(&mut ast, 42.0);
        let declaration = IR::var_with_value(&mut ast, local, value);
        body.add_child_to_back(&mut ast, declaration);
        for _ in 0..256 {
            let empty = IR::empty(&mut ast);
            body.add_child_to_back(&mut ast, empty);
        }
        assert!(matches!(
            InlineAnalysis::for_body(&ast, body, 128),
            InlineAnalysis::Full
        ));
        assert!(matches!(
            InlineAnalysis::for_body(&ast, body, usize::MAX),
            InlineAnalysis::NoCandidate
        ));

        let local = IR::name(&mut ast, "local");
        let read = IR::expr_result(&mut ast, local);
        body.add_child_to_back(&mut ast, read);
        assert!(matches!(
            InlineAnalysis::for_body(&ast, body, usize::MAX),
            InlineAnalysis::DeferUses
        ));

        let mut expr = IR::name(&mut ast, "deep");
        for _ in 0..128 {
            expr = IR::not(&mut ast, expr);
        }
        let deep = IR::expr_result(&mut ast, expr);
        body.add_child_to_back(&mut ast, deep);
        assert!(matches!(
            InlineAnalysis::for_body(&ast, body, usize::MAX),
            InlineAnalysis::Full
        ));
    }

    /// Whether something may be inlined in a function with this body.
    fn may_have_candidate(body: &str) -> bool {
        let mut compiler = crate::compiler::Compiler::new();
        let script = compiler.parse_test_code(format!("function f(a, b) {{ {body} }}"));
        let function = script.get_first_child(&compiler).unwrap();
        let ast_analyzer = compiler.get_ast_analyzer();
        CandidateScreen::may_have_candidate(&compiler, &ast_analyzer, function)
    }

    #[test]
    fn screen_rules_out_functions_without_a_candidate() {
        for body in [
            "g(a)",
            // The value has a side effect or is forbidden.
            "var x = g(); return x",
            "var x = a.b; return x",
            "var x = [a]; return x",
            // No read outside of a loop.
            "var x = a; while (g()) h(x)",
            // Two uses the only definition reaches.
            "var x = a + 1; g(x); return x",
            "var x; x = a + 1; if (x) g(x)",
            "var x = a + 1; if (b) { g(x) } else { h(x) }",
            "if (a) { var x = b + 1; g(x, x) }",
            "var x = a + 1; for (let i = x, j = 0; i < b; i++) j++; return x",
            "var x = a + 1; g(x); for (var {y = x} of b) {}",
            "var x = a + 1; g(x); for ([a[x]] of b) {}",
        ] {
            assert!(!may_have_candidate(body), "{body}");
        }
    }

    #[test]
    fn screen_keeps_functions_with_a_candidate() {
        for body in [
            "var x = a + 1; return x",
            // Another definition may leave this one a single use.
            "var x = a + 1; g(x); x = b + 1; return x",
            "var x = a + 1; g(x); x++; return x",
            "var x = a + 1; g(x); [x] = b; return x",
            "var x = a + 1; g(x); for (x in b) h(x);",
            "x = a + 1; g(x); for (var x = b + 1; g(x);) h()",
            // A read the definition does not reach.
            "if (a) { var x = b + 1; g(x) } return x",
            "g(x); var x = a + 1; return x",
            // The graph may lack an edge.
            "var x = a + 1; if (true) return x; return x",
            "var x = a + 1; return; g(x, x)",
            "var x = a + 1; try { g(x) } catch (e) { h(x) }",
            "var x = a + 1; switch (b) { case 1: g(x); case 2: h(x) }",
            // Reads the analysis passes over.
            "var x = a + 1; for (let i = 0, j = x; i < b; i++) j++; return x",
            "var x = a + 1; for (let i = 0, {j = x} = a; i < b; i++) g(j); return x",
            "var x = a + 1; g(x); for (x.p in b) {}",
            "var x = a + 1; g(x); for (a[x] of b) {}",
            // Java ends with an error.
            "var x = a + 1; g(x, x); for (var y in () => b) h(y)",
            "for (var y in () => b) h(y)",
            // A statement `find_definitions` does not know.
            "class C {} g(a)",
        ] {
            assert!(may_have_candidate(body), "{body}");
        }
    }
}
