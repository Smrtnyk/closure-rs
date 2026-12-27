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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 9e36fe5:
//   src/com/google/javascript/jscomp/PeepholeOptimizationsPass.java.

//! Port of `PeepholeOptimizationsPass.java`.
//!
//! A compiler pass to run various peephole optimizations (e.g. constant folding, some useless
//! code removal, some minimizations).

use crate::{
    abstract_compiler::AbstractCompiler,
    abstract_peephole_optimization::{AbstractPeepholeOptimization, FastTokenFilter, PeepholeOp},
    accessor_summary::AccessorSummary,
    compiler_pass::CompilerPass,
    control_flow_analysis::ControlFlowAnalysis,
    node_traversal::NodeTraversal,
    node_util::NodeUtil,
    parallel_parse::{
        parallel_thread_count, parallel_thread_count_for_long_pass, root_source_chars,
        run_scoped_indexed,
    },
    peephole_minimize_conditions::PeepholeMinimizeConditions,
    platform::Platform,
    syntactic_scope_cache::{DeepFunctionStamp, SyntacticScopeCache},
    variable_renaming_policy::VariableRenamingPolicy,
};
use closure_parsing::parser::feature_set::{Feature, FeatureSet};
use closure_rhino::{
    fast_hash::LookupMap,
    js_string::JsString,
    jscomp_base::Tri,
    node::{Ast, NodeId, SideEffectFlags, TokenSet},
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
    // Rust-only (performance divergence): concrete `PeepholeOp` enum avoids virtual dispatch and
    // duplicate token lookups for built-in peephole optimizations.
    peephole_optimizations: Vec<PeepholeOp>,
    retraverse_on_change: bool,
    candidates: Option<Box<CandidateRules>>,
    fixpoint_rules: Option<Box<FixpointRules>>,
    prescreen_rules: Option<PrescreenRules>,
    worklist_bits: Option<WorklistBitMap>,
    listed_pass: Option<Box<ListedPass>>,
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
        let optimizations: Vec<PeepholeOp> = optimizations
            .into_iter()
            .map(|mut opt| opt.take_peephole_op().unwrap_or(PeepholeOp::Custom(opt)))
            .collect();
        let candidates = CandidateRules::new(&optimizations);
        let fixpoint_rules = FixpointRules::new(&pass_name, &optimizations);
        let prescreen_rules = PrescreenRules::new(&pass_name, &optimizations);
        let worklist_bits = prescreen_rules
            .filter(|_| optimizations.len() <= MAX_WORKLIST_OPS)
            .and_then(|_| WorklistBitMap::new(&optimizations));
        let listed_pass = ListedPass::new(&optimizations);
        Self {
            candidates,
            fixpoint_rules,
            prescreen_rules,
            worklist_bits,
            listed_pass,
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
        let root_chars = root_source_chars(compiler, root);
        let worklist_mode = *WORKLIST_MODE;
        let mut used_worklist = false;
        let mut round_idx = 0usize;
        while changed_scope_nodes
            .as_ref()
            .is_none_or(|nodes| !nodes.is_empty())
        {
            // Rust-only (performance divergence): walk the AST directly in post-order instead of
            // building a `NodeTraversal` / `MemoizedScopeCreator` for every changed scope root,
            // filter high-frequency tokens inline before dispatch, and on multi-threaded builds
            // collect an exact-post-order candidate worklist across `&Ast` workers (`visit_worklist`)
            // so the main thread visits only dirty nodes and skips `SyntacticScopeCache` draining
            // and `PeepholeFixpoint` table updates. A pass that acts on the nodes of a few tokens
            // (`postNormalizePeephole`) uses `visit_listed` instead.
            let listed_pass = self
                .listed_pass
                .as_deref()
                .filter(|_| changed_scope_nodes.is_some() || has_only_scripts(compiler, root));
            let normalized = compiler.get_life_cycle_stage().is_normalized();
            let change_times_shown = compiler.get_change_tracker_ref().change_times_are_shown();

            let worklist_threads = if listed_pass.is_none()
                && worklist_mode != WorklistMode::Off
                && !change_times_shown
                && self.candidates.is_some()
                && self.worklist_bits.is_some()
                && self
                    .prescreen_rules
                    .is_some_and(|p| !((p.flags & RULE_MINIMIZE_EXIT_POINTS) != 0 && !normalized))
            {
                if worklist_mode == WorklistMode::Verify {
                    parallel_thread_count(1024, 2, 8).max(1)
                } else {
                    match changed_scope_nodes.as_deref() {
                        None if root_chars >= 1_000_000 => {
                            parallel_thread_count_for_long_pass(1024, 2, root_chars)
                        }
                        Some(nodes)
                            if root_chars >= 1_000_000
                                && nodes.len() >= WORKLIST_MIN_CHANGED_SCOPES =>
                        {
                            parallel_thread_count_for_long_pass(nodes.len(), 8, root_chars)
                        }
                        _ => 0,
                    }
                }
            } else {
                0
            };
            let run_worklist = worklist_threads >= 2
                || (worklist_mode == WorklistMode::Verify && worklist_threads >= 1);
            if run_worklist {
                used_worklist = true;
                round_idx += 1;
                let candidates = self.candidates.as_deref().unwrap();
                let prescreen = self.prescreen_rules.unwrap();
                let bits = self.worklist_bits.unwrap();
                let mut walker = PeepWalker {
                    candidates: Some(candidates),
                    peephole_optimizations: &mut self.peephole_optimizations,
                    normalized,
                    change_times_shown: false,
                    name_undefined_only: false,
                    skip_leaf: [0; 256],
                    has_pending_features: false,
                    last_script: None,
                    last_node: None,
                    fixpoint: FixpointRun::default(),
                };
                let result = catch_unwind(AssertUnwindSafe(|| {
                    walker.visit_worklist(
                        compiler,
                        candidates,
                        prescreen,
                        bits,
                        root,
                        root_chars,
                        changed_scope_nodes.as_deref(),
                        worklist_threads,
                        worklist_mode == WorklistMode::Verify,
                    );
                }));
                let (last_script, last_node) = (walker.last_script, walker.last_node);
                if let Err(unexpected_exception) = result {
                    NodeTraversal::throw_unexpected_exception_at(
                        compiler,
                        last_script,
                        last_node,
                        unexpected_exception,
                    );
                }
                if !self.retraverse_on_change {
                    break;
                }
                changed_scope_nodes = compiler
                    .get_change_tracker()
                    .get_changed_scope_nodes_for_pass(&self.pass_name);
                continue;
            }

            // Rust-only (performance divergence): skip `FixpointRun::start` (and its
            // `SyntacticScopeCache::drain_changes` scan) on small changed-scope batches when no
            // existing `PeepholeFixpoint` marks can be reused (either an earlier round in this
            // pass used `visit_worklist`, or `compiler.peephole_fixpoint` is empty on a large
            // worklist-enabled build such as `peepholeOptimizations` Runs 3 & 7).
            let skip_fixpoint_tail = changed_scope_nodes
                .as_deref()
                .is_some_and(|nodes| nodes.len() < WORKLIST_MIN_CHANGED_SCOPES)
                && (used_worklist
                    || (worklist_mode == WorklistMode::On
                        && self.worklist_bits.is_some()
                        && root_chars >= crate::parallel_parse::LONG_PASS_MIN_CHARS
                        && local_records
                            .as_ref()
                            .map_or(compiler.peephole_fixpoint.clocks.is_empty(), |r| {
                                r.clocks.is_empty()
                            })));
            let mut fixpoint = match self.fixpoint_rules.as_deref() {
                Some(rules) if listed_pass.is_none() && !skip_fixpoint_tail => {
                    FixpointRun::start(compiler, rules, local_records.as_mut())
                }
                _ => FixpointRun::default(),
            };
            let min_revisit = if *PRESCREEN_MODE == PrescreenMode::Verify {
                1
            } else {
                PRESCREEN_MIN_CHANGED_SCOPES_REVISIT
            };
            let run_prescreen = round_idx == 0
                || changed_scope_nodes
                    .as_deref()
                    .is_some_and(|nodes| nodes.len() >= min_revisit);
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
            let skip_leaf =
                build_skip_leaf_table(self.candidates.as_deref(), normalized, &fixpoint);
            let name_undefined_only = self.candidates.as_deref().is_some_and(|rules| {
                normalized
                    && rules.name_always == 0
                    && rules.name_undefined != 0
                    && (!fixpoint.active
                        || (fixpoint.sensitive[Token::NAME as usize] == 0
                            && !(fixpoint.track_late_clean
                                && LATE_TRIGGER_TOKEN_TABLE[Token::NAME as usize] != 0)))
            });
            let mut walker = PeepWalker {
                candidates: self.candidates.as_deref(),
                peephole_optimizations: &mut self.peephole_optimizations,
                normalized,
                change_times_shown,
                name_undefined_only,
                skip_leaf,
                has_pending_features: false,
                last_script: None,
                last_node: None,
                fixpoint,
            };
            let result = catch_unwind(AssertUnwindSafe(|| match &changed_scope_nodes {
                _ if let Some(listed) = listed_pass => {
                    walker.visit_listed(compiler, listed, root, changed_scope_nodes.as_deref());
                }
                None => {
                    if walker.fixpoint.active {
                        walker.traverse_full::<true>(compiler, root, None, false, false, false);
                    } else {
                        walker.traverse_full::<false>(compiler, root, None, false, false, false);
                    }
                    walker.flush_features(compiler, None);
                }
                Some(nodes) => {
                    for &scope_node in nodes {
                        let script = find_enclosing_script(compiler, scope_node);
                        if walker.fixpoint.active {
                            walker.traverse_scope_root::<true>(
                                compiler, scope_node, scope_node, script, false, false, false,
                            );
                        } else {
                            walker.traverse_scope_root::<false>(
                                compiler, scope_node, scope_node, script, false, false, false,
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

        // Rust-only (performance divergence): `latePeepholeOptimizations` runs after `renameVars`
        // (which already coarse-drained `SyntacticScopeCache`) and before `varCheckValidity`.
        // When `visit_worklist` skips `FixpointRun::start`, all mutations from `latePeephole`
        // accumulate in `ast.changed_nodes` and would force `varCheckValidity`'s global-scope
        // lookup to walk them fine-grained. Coarse-draining here avoids that walk while
        // preserving sealed bundled-extern script caches.
        if used_worklist
            && self
                .fixpoint_rules
                .as_deref()
                .is_some_and(|rules| rules.is_late_pass)
        {
            SyntacticScopeCache::drain_changes_coarsely(compiler);
        }

        self.end_traversal();
    }
}

/// Rust-only (performance divergence): `CLOSURE_RS_PEEPHOLE_LISTED=off` traverses every node in the
/// passes of `listed_tokens` too; `=verify` checks after each script or function that its
/// traversal would have visited no other node.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ListedMode {
    Off,
    On,
    Verify,
}

static LISTED_MODE: LazyLock<ListedMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_PEEPHOLE_LISTED").as_deref() {
            Ok("off") => ListedMode::Off,
            Ok("verify") => ListedMode::Verify,
            _ => ListedMode::On,
        },
    );

/// Rust-only (performance divergence): metadata for passes running nothing but `ExploitAssigns`
/// and/or `OptimizeLetAndConstPeephole` (`postNormalizePeephole`). Java traverses every node.
/// `PeepWalker::visit_listed` finds candidate `BLOCK`/`SCRIPT`/`MODULE_BODY` (those passing
/// `block_needs_exploit_assigns`) and `LET`/`CONST` nodes in exact traversal order — skipping
/// expression subtrees without nested `FUNCTION`/`CLASS` via `SubtreeTokens` and running the
/// read-only scan in parallel across `&Ast` workers on large builds.
struct ListedPass {
    tokens: TokenSet,
    has_exploit_assigns: bool,
    has_opt_let_const: bool,
}

impl ListedPass {
    fn new(optimizations: &[PeepholeOp]) -> Option<Box<Self>> {
        if *LISTED_MODE == ListedMode::Off || optimizations.is_empty() {
            return None;
        }
        let mut tokens = Vec::new();
        let mut has_exploit_assigns = false;
        let mut has_opt_let_const = false;
        for optimization in optimizations {
            match optimization.get_class_name() {
                CLASS_EXPLOIT_ASSIGNS => has_exploit_assigns = true,
                CLASS_OPTIMIZE_LET_AND_CONST => has_opt_let_const = true,
                _ => return None,
            }
            tokens.extend_from_slice(optimization.candidate_tokens()?);
        }
        Some(Box::new(Self {
            tokens: TokenSet::of(&tokens),
            has_exploit_assigns,
            has_opt_let_const,
        }))
    }
}

#[inline]
fn block_needs_exploit_assigns(ast: &Ast, container: NodeId) -> bool {
    let Some(first) = container.get_first_child(ast) else {
        return false;
    };
    if first.get_next(ast).is_none() {
        return false;
    }
    let mut cur = Some(first);
    while let Some(c) = cur {
        let next = c.get_next(ast);
        if let Some(nx) = next
            && c.is_expr_result(ast)
            && block_has_exploit_assign(ast, c, nx)
        {
            return true;
        }
        cur = next;
    }
    false
}

/// Rust-only (performance divergence): collects candidate `ExploitAssigns` statement containers
/// and `OptimizeLetAndConstPeephole` declarations in exact `NodeTraversal` post-order while
/// skipping expression subtrees guaranteed to contain no nested `FUNCTION` or `CLASS`.
fn collect_listed_in_subtree<
    const STOP_AT_NESTED_SCOPE: bool,
    const HAS_EXPLOIT: bool,
    const HAS_LET_CONST: bool,
>(
    ast: &Ast,
    n: NodeId,
    enter_root: bool,
    out: &mut Vec<NodeId>,
) {
    let tok = n.get_token(ast);
    if STOP_AT_NESTED_SCOPE && !enter_root && matches!(tok, Token::FUNCTION | Token::SCRIPT) {
        return;
    }
    match tok {
        Token::BLOCK | Token::SCRIPT | Token::MODULE_BODY => {
            let mut c = n.get_first_child(ast);
            while let Some(child) = c {
                if child.has_children(ast)
                    || (HAS_LET_CONST && matches!(child.get_token(ast), Token::LET | Token::CONST))
                {
                    collect_listed_in_subtree::<STOP_AT_NESTED_SCOPE, HAS_EXPLOIT, HAS_LET_CONST>(
                        ast, child, false, out,
                    );
                }
                c = child.get_next(ast);
            }
            if HAS_EXPLOIT && block_needs_exploit_assigns(ast, n) {
                out.push(n);
            }
        }
        Token::LET | Token::CONST => {
            if n.subtree_tokens(ast).may_have_function_or_class() {
                let mut c = n.get_first_child(ast);
                while let Some(child) = c {
                    if child.has_children(ast) {
                        collect_listed_in_subtree::<STOP_AT_NESTED_SCOPE, HAS_EXPLOIT, HAS_LET_CONST>(
                            ast, child, false, out,
                        );
                    }
                    c = child.get_next(ast);
                }
            }
            if HAS_LET_CONST {
                out.push(n);
            }
        }
        Token::CLASS_MEMBERS => {
            let is_computed =
                |member: NodeId| member.is_computed_prop(ast) || member.is_computed_field_def(ast);
            if n.children(ast).any(is_computed) {
                for member in n.children(ast).filter(|&member| is_computed(member)) {
                    if let Some(name) = member.get_first_child(ast)
                        && name.has_children(ast)
                    {
                        collect_listed_in_subtree::<STOP_AT_NESTED_SCOPE, HAS_EXPLOIT, HAS_LET_CONST>(
                            ast, name, false, out,
                        );
                    }
                }
                for member in n.children(ast) {
                    if !is_computed(member) {
                        if member.has_children(ast) {
                            collect_listed_in_subtree::<
                                STOP_AT_NESTED_SCOPE,
                                HAS_EXPLOIT,
                                HAS_LET_CONST,
                            >(ast, member, false, out);
                        }
                        continue;
                    }
                    for child in member.children(ast).skip(1) {
                        if child.has_children(ast) {
                            collect_listed_in_subtree::<
                                STOP_AT_NESTED_SCOPE,
                                HAS_EXPLOIT,
                                HAS_LET_CONST,
                            >(ast, child, false, out);
                        }
                    }
                }
            } else {
                let mut c = n.get_first_child(ast);
                while let Some(child) = c {
                    if child.has_children(ast) {
                        collect_listed_in_subtree::<STOP_AT_NESTED_SCOPE, HAS_EXPLOIT, HAS_LET_CONST>(
                            ast, child, false, out,
                        );
                    }
                    c = child.get_next(ast);
                }
            }
        }
        Token::ROOT
        | Token::FUNCTION
        | Token::IF
        | Token::FOR
        | Token::WHILE
        | Token::DO
        | Token::FOR_IN
        | Token::FOR_OF
        | Token::FOR_AWAIT_OF
        | Token::SWITCH
        | Token::SWITCH_BODY
        | Token::CASE
        | Token::DEFAULT_CASE
        | Token::TRY
        | Token::CATCH
        | Token::LABEL
        | Token::WITH
        | Token::CLASS
        | Token::EXPORT => {
            let mut c = n.get_first_child(ast);
            while let Some(child) = c {
                if child.has_children(ast)
                    || (HAS_LET_CONST && matches!(child.get_token(ast), Token::LET | Token::CONST))
                {
                    collect_listed_in_subtree::<STOP_AT_NESTED_SCOPE, HAS_EXPLOIT, HAS_LET_CONST>(
                        ast, child, false, out,
                    );
                }
                c = child.get_next(ast);
            }
        }
        _ => {
            if !n.subtree_tokens(ast).may_have_function_or_class() {
                return;
            }
            let mut c = n.get_first_child(ast);
            while let Some(child) = c {
                if child.has_children(ast) {
                    collect_listed_in_subtree::<STOP_AT_NESTED_SCOPE, HAS_EXPLOIT, HAS_LET_CONST>(
                        ast, child, false, out,
                    );
                }
                c = child.get_next(ast);
            }
        }
    }
}

#[inline]
fn collect_listed_dispatch<const STOP_AT_NESTED_SCOPE: bool>(
    ast: &Ast,
    n: NodeId,
    enter_root: bool,
    listed: &ListedPass,
    out: &mut Vec<NodeId>,
) {
    match (listed.has_exploit_assigns, listed.has_opt_let_const) {
        (true, false) => {
            collect_listed_in_subtree::<STOP_AT_NESTED_SCOPE, true, false>(ast, n, enter_root, out)
        }
        (true, true) => {
            collect_listed_in_subtree::<STOP_AT_NESTED_SCOPE, true, true>(ast, n, enter_root, out)
        }
        (false, true) => {
            collect_listed_in_subtree::<STOP_AT_NESTED_SCOPE, false, true>(ast, n, enter_root, out)
        }
        (false, false) => {}
    }
}

/// Whether `root` is a ROOT of scripts.
fn has_only_scripts(ast: &Ast, root: NodeId) -> bool {
    root.is_root(ast) && root.children(ast).all(|child| child.is_script(ast))
}

/// Adds the nodes with a token of `tokens` that a traversal of the change scope rooted at `root`
/// visits, in its order: children before their parent, in a class the computed names of all
/// members before the members, and nothing of a nested change scope but its root.
fn list_nodes_of_scope(ast: &Ast, root: NodeId, tokens: &TokenSet, nodes: &mut Vec<NodeId>) {
    list_nodes(ast, root, true, tokens, nodes);
}

/// `list_nodes_of_scope` for a subtree of the scope; `enter`: whether `root` is the scope's root.
fn list_nodes(ast: &Ast, root: NodeId, enter: bool, tokens: &TokenSet, nodes: &mut Vec<NodeId>) {
    let is_computed =
        |member: NodeId| member.is_computed_prop(ast) || member.is_computed_field_def(ast);
    let mut n = root;
    let mut token = n.get_token(ast);
    loop {
        if token == Token::CLASS_MEMBERS && n.children(ast).any(is_computed) {
            for member in n.children(ast).filter(|&member| is_computed(member)) {
                if let Some(name) = member.get_first_child(ast) {
                    list_nodes(ast, name, false, tokens, nodes);
                }
            }
            for member in n.children(ast) {
                if !is_computed(member) {
                    list_nodes(ast, member, false, tokens, nodes);
                    continue;
                }
                for child in member.children(ast).skip(1) {
                    list_nodes(ast, child, false, tokens, nodes);
                }
                if tokens.contains(member.get_token(ast)) {
                    nodes.push(member);
                }
            }
        } else if (!matches!(token, Token::FUNCTION | Token::SCRIPT) || (enter && n == root))
            && let Some(first) = n.get_first_child(ast)
        {
            n = first;
            token = n.get_token(ast);
            continue;
        }
        loop {
            if tokens.contains(token) {
                nodes.push(n);
            }
            if n == root {
                return;
            }
            if let Some(next) = n.get_next(ast) {
                n = next;
                token = n.get_token(ast);
                break;
            }
            n = n.get_parent(ast).expect("a node below the scope root");
            token = n.get_token(ast);
        }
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
    call_known_methods_early: u16,
    call_known_methods_late: u16,
    call_sub_alt: u16,
    block_always: u16,
    block_statement_fusion: u16,
    block_min_exit: u16,
    block_collect_prop: u16,
    block_exploit_assigns: u16,
    block_min_cond: u16,
    block_remove_dead: u16,
    assign_always: u16,
    assign_fold_late: u16,
    assign_remove_dead: u16,
    expr_result_always: u16,
    expr_result_comma: u16,
    expr_result_remove_dead: u16,
    expr_result_min_cond: u16,
    var_always: u16,
    var_destructuring: u16,
    return_always: u16,
    return_min_cond: u16,
    return_sub_alt: u16,
    throw_always: u16,
    throw_min_cond: u16,
    getelem_always: u16,
    getelem_fold: u16,
    not_always: u16,
    not_fold_early: u16,
    not_fold_late: u16,
    not_min_cond: u16,
    and_or_always: u16,
    and_or_fold: u16,
    and_or_sub_alt_late: u16,
    eq_always: u16,
    eq_fold: u16,
    comma_always: u16,
    comma_remove_dead: u16,
    if_always: u16,
    if_remove_dead: u16,
    if_min_cond_early: u16,
    if_min_cond_late: u16,
    hook_always: u16,
    hook_remove_dead: u16,
    hook_min_cond: u16,
    for_always: u16,
    for_remove_dead: u16,
    for_min_cond_early: u16,
    for_min_cond_late: u16,
    for_min_exit: u16,
    void_always: u16,
    void_fold: u16,
    rel_always: u16,
    rel_fold: u16,
    instanceof_always: u16,
    instanceof_fold: u16,
    objectlit_always: u16,
    objectlit_fold: u16,
    arraylit_always: u16,
    arraylit_fold: u16,
    arraylit_sub_alt_late: u16,
    new_always: u16,
    new_sub_alt: u16,
    new_fold: u16,
    add_always: u16,
    add_fold: u16,
    sub_always: u16,
    sub_fold: u16,
    mul_always: u16,
    mul_fold: u16,
    mul_sub_alt_late: u16,
    div_always: u16,
    div_fold: u16,
    bitop_always: u16,
    bitop_fold: u16,
    bitop_sub_alt_late: u16,
}

impl CandidateRules {
    fn new(optimizations: &[PeepholeOp]) -> Option<Box<Self>> {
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
            call_known_methods_early: 0,
            call_known_methods_late: 0,
            call_sub_alt: 0,
            block_always: 0,
            block_statement_fusion: 0,
            block_min_exit: 0,
            block_collect_prop: 0,
            block_exploit_assigns: 0,
            block_min_cond: 0,
            block_remove_dead: 0,
            assign_always: 0,
            assign_fold_late: 0,
            assign_remove_dead: 0,
            expr_result_always: 0,
            expr_result_comma: 0,
            expr_result_remove_dead: 0,
            expr_result_min_cond: 0,
            var_always: 0,
            var_destructuring: 0,
            return_always: 0,
            return_min_cond: 0,
            return_sub_alt: 0,
            throw_always: 0,
            throw_min_cond: 0,
            getelem_always: 0,
            getelem_fold: 0,
            not_always: 0,
            not_fold_early: 0,
            not_fold_late: 0,
            not_min_cond: 0,
            and_or_always: 0,
            and_or_fold: 0,
            and_or_sub_alt_late: 0,
            eq_always: 0,
            eq_fold: 0,
            comma_always: 0,
            comma_remove_dead: 0,
            if_always: 0,
            if_remove_dead: 0,
            if_min_cond_early: 0,
            if_min_cond_late: 0,
            hook_always: 0,
            hook_remove_dead: 0,
            hook_min_cond: 0,
            for_always: 0,
            for_remove_dead: 0,
            for_min_cond_early: 0,
            for_min_cond_late: 0,
            for_min_exit: 0,
            void_always: 0,
            void_fold: 0,
            rel_always: 0,
            rel_fold: 0,
            instanceof_always: 0,
            instanceof_fold: 0,
            objectlit_always: 0,
            objectlit_fold: 0,
            arraylit_always: 0,
            arraylit_fold: 0,
            arraylit_sub_alt_late: 0,
            new_always: 0,
            new_sub_alt: 0,
            new_fold: 0,
            add_always: 0,
            add_fold: 0,
            sub_always: 0,
            sub_fold: 0,
            mul_always: 0,
            mul_fold: 0,
            mul_sub_alt_late: 0,
            div_always: 0,
            div_fold: 0,
            bitop_always: 0,
            bitop_fold: 0,
            bitop_sub_alt_late: 0,
        });
        for (index, optimization) in optimizations.iter().enumerate() {
            let bit = 1 << index;
            if optimization.may_add_features() {
                rules.adds_features |= bit;
            }
            let class_name = optimization.get_class_name();
            match optimization.candidate_tokens() {
                Some(tokens) => {
                    let is_fold_late =
                        matches!(optimization, PeepholeOp::FoldConstants(op) if op.is_late());
                    let is_min_cond_late =
                        matches!(optimization, PeepholeOp::MinimizeConditions(op) if op.is_late());
                    let is_known_late =
                        matches!(optimization, PeepholeOp::ReplaceKnownMethods(op) if op.is_late());
                    let is_sub_alt_late = matches!(optimization, PeepholeOp::SubstituteAlternateSyntax(op) if op.is_late());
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
                                CLASS_REPLACE_KNOWN_METHODS => {
                                    if is_known_late {
                                        rules.call_known_methods_late |= bit;
                                    } else {
                                        rules.call_known_methods_early |= bit;
                                    }
                                }
                                CLASS_SUBSTITUTE_ALTERNATE_SYNTAX => rules.call_sub_alt |= bit,
                                _ => rules.call_always |= bit,
                            },
                            Token::BLOCK => match class_name {
                                CLASS_STATEMENT_FUSION => rules.block_statement_fusion |= bit,
                                CLASS_MINIMIZE_EXIT_POINTS => rules.block_min_exit |= bit,
                                CLASS_COLLECT_PROPERTY_ASSIGNMENTS => {
                                    rules.block_collect_prop |= bit
                                }
                                CLASS_EXPLOIT_ASSIGNS => rules.block_exploit_assigns |= bit,
                                CLASS_MINIMIZE_CONDITIONS => rules.block_min_cond |= bit,
                                CLASS_REMOVE_DEAD_CODE => rules.block_remove_dead |= bit,
                                _ => rules.block_always |= bit,
                            },
                            Token::ASSIGN => match class_name {
                                CLASS_FOLD_CONSTANTS => rules.assign_fold_late |= bit,
                                CLASS_REMOVE_DEAD_CODE => rules.assign_remove_dead |= bit,
                                _ => rules.assign_always |= bit,
                            },
                            Token::EXPR_RESULT => match class_name {
                                CLASS_SUBSTITUTE_ALTERNATE_SYNTAX => rules.expr_result_comma |= bit,
                                CLASS_REMOVE_DEAD_CODE => rules.expr_result_remove_dead |= bit,
                                CLASS_MINIMIZE_CONDITIONS => rules.expr_result_min_cond |= bit,
                                _ => rules.expr_result_always |= bit,
                            },
                            Token::VAR => match class_name {
                                CLASS_REMOVE_DEAD_CODE => rules.var_destructuring |= bit,
                                _ => rules.var_always |= bit,
                            },
                            Token::RETURN => match class_name {
                                CLASS_MINIMIZE_CONDITIONS => rules.return_min_cond |= bit,
                                CLASS_SUBSTITUTE_ALTERNATE_SYNTAX => rules.return_sub_alt |= bit,
                                _ => rules.return_always |= bit,
                            },
                            Token::THROW => match class_name {
                                CLASS_MINIMIZE_CONDITIONS => rules.throw_min_cond |= bit,
                                _ => rules.throw_always |= bit,
                            },
                            Token::GETELEM => match class_name {
                                CLASS_FOLD_CONSTANTS => rules.getelem_fold |= bit,
                                _ => rules.getelem_always |= bit,
                            },
                            Token::NOT => match class_name {
                                CLASS_FOLD_CONSTANTS => {
                                    if is_fold_late {
                                        rules.not_fold_late |= bit;
                                    } else {
                                        rules.not_fold_early |= bit;
                                    }
                                }
                                CLASS_MINIMIZE_CONDITIONS => rules.not_min_cond |= bit,
                                _ => rules.not_always |= bit,
                            },
                            Token::AND | Token::OR => match class_name {
                                CLASS_FOLD_CONSTANTS => rules.and_or_fold |= bit,
                                CLASS_SUBSTITUTE_ALTERNATE_SYNTAX => {
                                    rules.and_or_sub_alt_late |= bit
                                }
                                _ => rules.and_or_always |= bit,
                            },
                            Token::EQ | Token::NE | Token::SHEQ | Token::SHNE => match class_name {
                                CLASS_FOLD_CONSTANTS => rules.eq_fold |= bit,
                                _ => rules.eq_always |= bit,
                            },
                            Token::COMMA => match class_name {
                                CLASS_REMOVE_DEAD_CODE => rules.comma_remove_dead |= bit,
                                _ => rules.comma_always |= bit,
                            },
                            Token::IF => match class_name {
                                CLASS_REMOVE_DEAD_CODE => rules.if_remove_dead |= bit,
                                CLASS_MINIMIZE_CONDITIONS => {
                                    if is_min_cond_late {
                                        rules.if_min_cond_late |= bit;
                                    } else {
                                        rules.if_min_cond_early |= bit;
                                    }
                                }
                                _ => rules.if_always |= bit,
                            },
                            Token::HOOK => match class_name {
                                CLASS_REMOVE_DEAD_CODE => rules.hook_remove_dead |= bit,
                                CLASS_MINIMIZE_CONDITIONS => rules.hook_min_cond |= bit,
                                _ => rules.hook_always |= bit,
                            },
                            Token::FOR => match class_name {
                                CLASS_REMOVE_DEAD_CODE => rules.for_remove_dead |= bit,
                                CLASS_MINIMIZE_CONDITIONS => {
                                    if is_min_cond_late {
                                        rules.for_min_cond_late |= bit;
                                    } else {
                                        rules.for_min_cond_early |= bit;
                                    }
                                }
                                CLASS_MINIMIZE_EXIT_POINTS => rules.for_min_exit |= bit,
                                _ => rules.for_always |= bit,
                            },
                            Token::VOID => match class_name {
                                CLASS_FOLD_CONSTANTS => rules.void_fold |= bit,
                                _ => rules.void_always |= bit,
                            },
                            Token::LT | Token::GT | Token::LE | Token::GE => match class_name {
                                CLASS_FOLD_CONSTANTS => rules.rel_fold |= bit,
                                _ => rules.rel_always |= bit,
                            },
                            Token::INSTANCEOF => match class_name {
                                CLASS_FOLD_CONSTANTS => rules.instanceof_fold |= bit,
                                _ => rules.instanceof_always |= bit,
                            },
                            Token::OBJECTLIT => match class_name {
                                CLASS_FOLD_CONSTANTS => rules.objectlit_fold |= bit,
                                _ => rules.objectlit_always |= bit,
                            },
                            Token::ARRAYLIT => match class_name {
                                CLASS_FOLD_CONSTANTS => rules.arraylit_fold |= bit,
                                CLASS_SUBSTITUTE_ALTERNATE_SYNTAX if is_sub_alt_late => {
                                    rules.arraylit_sub_alt_late |= bit
                                }
                                _ => rules.arraylit_always |= bit,
                            },
                            Token::NEW => match class_name {
                                CLASS_SUBSTITUTE_ALTERNATE_SYNTAX => rules.new_sub_alt |= bit,
                                CLASS_FOLD_CONSTANTS => rules.new_fold |= bit,
                                _ => rules.new_always |= bit,
                            },
                            Token::ADD => match class_name {
                                CLASS_FOLD_CONSTANTS => rules.add_fold |= bit,
                                _ => rules.add_always |= bit,
                            },
                            Token::SUB => match class_name {
                                CLASS_FOLD_CONSTANTS => rules.sub_fold |= bit,
                                _ => rules.sub_always |= bit,
                            },
                            Token::MUL => match class_name {
                                CLASS_FOLD_CONSTANTS => rules.mul_fold |= bit,
                                CLASS_SUBSTITUTE_ALTERNATE_SYNTAX if is_sub_alt_late => {
                                    rules.mul_sub_alt_late |= bit
                                }
                                _ => rules.mul_always |= bit,
                            },
                            Token::DIV => match class_name {
                                CLASS_FOLD_CONSTANTS => rules.div_fold |= bit,
                                _ => rules.div_always |= bit,
                            },
                            Token::BITAND | Token::BITOR | Token::BITXOR => match class_name {
                                CLASS_FOLD_CONSTANTS => rules.bitop_fold |= bit,
                                CLASS_SUBSTITUTE_ALTERNATE_SYNTAX if is_sub_alt_late => {
                                    rules.bitop_sub_alt_late |= bit
                                }
                                _ => rules.bitop_always |= bit,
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
                    rules.getelem_always |= bit;
                    rules.not_always |= bit;
                    rules.and_or_always |= bit;
                    rules.eq_always |= bit;
                    rules.comma_always |= bit;
                    rules.if_always |= bit;
                    rules.hook_always |= bit;
                    rules.for_always |= bit;
                    rules.void_always |= bit;
                    rules.rel_always |= bit;
                    rules.instanceof_always |= bit;
                    rules.objectlit_always |= bit;
                    rules.arraylit_always |= bit;
                    rules.new_always |= bit;
                    rules.add_always |= bit;
                    rules.sub_always |= bit;
                    rules.mul_always |= bit;
                    rules.div_always |= bit;
                    rules.bitop_always |= bit;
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
    fn mask_for_node(
        &self,
        ast: &Ast,
        n: NodeId,
        token: Token,
        normalized: bool,
        change_times_shown: bool,
        remaining: u16,
    ) -> u16 {
        let tok_avail = self
            .tokens
            .get(token as usize)
            .copied()
            .unwrap_or(self.unrestricted)
            & remaining;
        if tok_avail == 0 {
            return 0;
        }
        match token {
            Token::NAME => {
                let mut mask = self.name_always & remaining;
                let name_undef = self.name_undefined & remaining;
                if normalized
                    && name_undef != 0
                    && let Some(s) = n.string_payload(ast)
                    && s.as_units().len() == 9
                    && *s == "undefined"
                {
                    mask |= name_undef;
                }
                mask
            }
            Token::GETPROP => {
                let mut mask = self.getprop_always & remaining;
                let gp_win = self.getprop_window & remaining;
                let gp_lit = self.getprop_literal & remaining;
                let check_window = normalized && gp_win != 0;
                if (check_window || gp_lit != 0)
                    && let Some(left) = n.get_first_child(ast)
                {
                    match left.get_token(ast) {
                        Token::NAME if check_window => {
                            if let Some(s) = left.string_payload(ast)
                                && s.as_units().len() == 6
                                && *s == "window"
                            {
                                mask |= gp_win;
                            }
                        }
                        Token::OBJECTLIT | Token::ARRAYLIT | Token::STRINGLIT => {
                            mask |= gp_lit;
                        }
                        _ => {}
                    }
                }
                mask
            }
            Token::GETELEM => {
                let mut mask = self.getelem_always & remaining;
                let ge_fold = self.getelem_fold & remaining;
                if ge_fold != 0 {
                    match n.get_first_child(ast) {
                        None => mask |= ge_fold,
                        Some(left)
                            if matches!(
                                left.get_token(ast),
                                Token::ARRAYLIT | Token::STRINGLIT | Token::OBJECTLIT
                            ) =>
                        {
                            mask |= ge_fold;
                        }
                        _ => {}
                    }
                }
                mask
            }
            Token::CALL => {
                let mut mask = self.call_always & remaining;
                let call_def = self.call_define_properties & remaining;
                let known_mask =
                    (self.call_known_methods_early | self.call_known_methods_late) & remaining;
                let call_sub = self.call_sub_alt & remaining;
                if (call_def | known_mask | call_sub) != 0
                    && let Some(target) = n.get_first_child(ast)
                {
                    if call_def != 0
                        && target.is_get_prop(ast)
                        && target
                            .string_payload(ast)
                            .is_none_or(|p| p.as_units().len() == 16 && *p == "defineProperties")
                    {
                        mask |= call_def;
                    }
                    if known_mask != 0
                        && is_known_methods_call_candidate(
                            ast,
                            n,
                            target,
                            normalized,
                            self.call_known_methods_late != 0,
                        )
                    {
                        mask |= known_mask;
                    }
                    if call_sub != 0 && is_sub_alt_call_candidate(ast, target, normalized) {
                        mask |= call_sub;
                    }
                }
                mask
            }
            Token::BLOCK => {
                let mut mask = self.block_always & remaining;
                let b_fusion = self.block_statement_fusion & remaining;
                let b_min_exit = self.block_min_exit & remaining;
                let b_rdc = self.block_remove_dead & remaining;
                let b_min_cond = self.block_min_cond & remaining;
                let b_collect = self.block_collect_prop & remaining;
                let b_exploit = self.block_exploit_assigns & remaining;
                if (b_fusion | b_min_exit | b_rdc | b_min_cond | b_collect | b_exploit) == 0 {
                    return mask;
                }
                let parent = n.get_parent(ast);
                let parent_tok = parent.map(|p| p.get_token(ast));
                let parent_is_fn = parent_tok == Some(Token::FUNCTION);
                let may_merge_or_drop = matches!(
                    parent_tok,
                    None | Some(
                        Token::BLOCK | Token::SCRIPT | Token::MODULE_BODY | Token::CLASS_MEMBERS
                    )
                );
                let first = n.get_first_child(ast);
                let last = n.get_last_child(ast);
                let multi_child = first.is_some() && first != last;
                if multi_child {
                    // Check the last statement first so blocks ending in non-fusable statements
                    // (`VAR`, `RETURN;`, `BREAK`, `WHILE`, etc.) skip fusion checks in O(1).
                    let mut need_fusion = b_fusion != 0
                        && !parent_is_fn
                        && last.is_some_and(|l| is_fusable_last_stmt(ast, l));
                    let mut need_min_exit = if b_min_exit != 0 {
                        if !normalized || parent_tok.is_none() {
                            mask |= b_min_exit;
                            false
                        } else {
                            parent_is_fn
                        }
                    } else {
                        false
                    };
                    let mut need_rdc = if b_rdc != 0 {
                        // Rust-only (performance divergence): when `PeepholeRemoveDeadCode` is the
                        // only block pass (e.g. `earlyPeepholeOptimizations`), dispatch directly to
                        // `try_optimize_block` instead of scanning every child statement twice.
                        let rdc_only =
                            (b_fusion | b_min_exit | b_min_cond | b_collect | b_exploit) == 0;
                        if may_merge_or_drop || rdc_only {
                            mask |= b_rdc;
                            false
                        } else {
                            true
                        }
                    } else {
                        false
                    };
                    let mut need_min_cond = b_min_cond != 0;
                    let mut need_collect = b_collect != 0;
                    let mut need_exploit = b_exploit != 0;

                    if need_fusion
                        || need_min_exit
                        || need_rdc
                        || need_min_cond
                        || need_collect
                        || need_exploit
                    {
                        let mut all_prev_expr_result = true;
                        let mut cur = first;
                        while let Some(c) = cur {
                            let next = c.get_next(ast);
                            let c_tok = c.get_token(ast);
                            if need_fusion && next.is_some() && c_tok != Token::EXPR_RESULT {
                                all_prev_expr_result = false;
                                need_fusion = false;
                            }
                            if need_min_exit {
                                let hit = if next.is_some() {
                                    c_tok == Token::IF
                                        && non_last_if_has_unlabeled_exit(ast, c, Token::RETURN)
                                } else {
                                    let mut budget = 256u32;
                                    stmt_may_have_unlabeled_exit(ast, c, Token::RETURN, &mut budget)
                                };
                                if hit {
                                    mask |= b_min_exit;
                                    need_min_exit = false;
                                }
                            }
                            if need_rdc {
                                let hit = (!stmt_definitely_has_side_effects(ast, c, 4, false)
                                    && !(c_tok == Token::SCRIPT
                                        || (c_tok == Token::BLOCK && c.is_synthetic_block(ast))))
                                    || (next.is_some()
                                        && matches!(
                                            c_tok,
                                            Token::BREAK
                                                | Token::CONTINUE
                                                | Token::RETURN
                                                | Token::THROW
                                                | Token::SWITCH
                                                | Token::TRY
                                        )
                                        && stmt_may_be_dead_code_exit(ast, c))
                                    || (next.is_some_and(|nx| {
                                        matches!(
                                            c_tok,
                                            Token::EXPR_RESULT
                                                | Token::VAR
                                                | Token::LET
                                                | Token::CONST
                                        ) && block_has_conditional_after_assign(ast, c, nx)
                                    }));
                                if hit {
                                    mask |= b_rdc;
                                    need_rdc = false;
                                }
                            }
                            if need_min_cond
                                && c_tok == Token::IF
                                && block_has_replace_if(ast, c, next)
                            {
                                mask |= b_min_cond;
                                need_min_cond = false;
                            }
                            if need_collect
                                && let Some(nx) = next
                                && matches!(
                                    c_tok,
                                    Token::EXPR_RESULT | Token::VAR | Token::LET | Token::CONST
                                )
                                && ((matches!(c_tok, Token::VAR | Token::LET | Token::CONST)
                                    && !c.has_one_child(ast)
                                    && is_prop_assign_to_name_fast(ast, nx))
                                    || block_has_collect_prop_assign(ast, c, nx))
                            {
                                mask |= b_collect;
                                need_collect = false;
                            }
                            if need_exploit
                                && c_tok == Token::EXPR_RESULT
                                && let Some(nx) = next
                                && block_has_exploit_assign(ast, c, nx)
                            {
                                mask |= b_exploit;
                                need_exploit = false;
                            }
                            if !(need_fusion
                                || need_min_exit
                                || need_rdc
                                || need_min_cond
                                || need_collect
                                || need_exploit)
                            {
                                break;
                            }
                            cur = next;
                        }
                        if need_fusion && all_prev_expr_result {
                            mask |= b_fusion;
                        }
                    }
                } else {
                    // Single-child or empty BLOCK: StatementFusion, CollectPropertyAssignments,
                    // and ExploitAssigns all require >= 2 children.
                    if b_min_exit != 0 {
                        if !normalized || parent_tok.is_none() {
                            mask |= b_min_exit;
                        } else if parent_is_fn && let Some(f) = first {
                            let mut budget = 256u32;
                            if stmt_may_have_unlabeled_exit(ast, f, Token::RETURN, &mut budget) {
                                mask |= b_min_exit;
                            }
                        }
                    }
                    if b_min_cond != 0
                        && let Some(f) = first
                        && f.is_if(ast)
                        && f.has_x_children(ast, 3)
                        && f.get_second_child(ast)
                            .is_none_or(|tb| statement_must_exit_parent(ast, tb))
                    {
                        mask |= b_min_cond;
                    }
                    if b_rdc != 0 {
                        if may_merge_or_drop {
                            mask |= b_rdc;
                        } else if let Some(f) = first {
                            let ft = f.get_token(ast);
                            if !stmt_definitely_has_side_effects(ast, f, 4, false)
                                && !(ft == Token::SCRIPT
                                    || (ft == Token::BLOCK && f.is_synthetic_block(ast)))
                            {
                                mask |= b_rdc;
                            }
                        }
                    }
                }
                mask
            }
            Token::ASSIGN => {
                let mut mask = self.assign_always & remaining;
                let a_fold = self.assign_fold_late & remaining;
                let a_rdc = self.assign_remove_dead & remaining;
                if (a_fold | a_rdc) != 0
                    && let Some(left) = n.get_first_child(ast)
                    && let Some(right) = left.get_next(ast)
                {
                    if a_fold != 0 && is_foldable_assign_candidate(ast, left, right) {
                        mask |= a_fold;
                    }
                    if a_rdc != 0 && is_dead_assign_candidate(ast, left, right) {
                        mask |= a_rdc;
                    }
                }
                mask
            }
            Token::EXPR_RESULT => {
                let mut mask = self.expr_result_always & remaining;
                let er_comma = self.expr_result_comma & remaining;
                let er_rdc = self.expr_result_remove_dead & remaining;
                let er_mc = self.expr_result_min_cond & remaining;
                if (er_comma | er_rdc | er_mc) == 0 {
                    return mask;
                }
                if let Some(first) = n.get_first_child(ast) {
                    let ft = first.get_token(ast);
                    if ft == Token::COMMA {
                        mask |= er_comma;
                    }
                    if er_rdc != 0 && !is_fixed_point_unused_expr(ast, first, 8, false) {
                        mask |= er_rdc;
                    }
                    if er_mc != 0
                        && (change_times_shown || !is_safe_expr_result_for_min_cond(ast, first, 8))
                    {
                        mask |= er_mc;
                    }
                } else {
                    mask |= er_rdc | er_mc;
                }
                mask
            }
            Token::VAR => {
                let mut mask = self.var_always & remaining;
                let v_dest = self.var_destructuring & remaining;
                if v_dest != 0
                    && let Some(c) = n.get_first_child(ast)
                    && c.is_destructuring_lhs(ast)
                {
                    mask |= v_dest;
                }
                mask
            }
            Token::RETURN => {
                let mut mask = self.return_always & remaining;
                let r_sub = self.return_sub_alt & remaining;
                let r_mc = self.return_min_cond & remaining;
                let first = n.get_first_child(ast);
                if r_sub != 0
                    && let Some(f) = first
                {
                    let ft = f.get_token(ast);
                    if ft == Token::VOID {
                        mask |= r_sub;
                    } else if ft == Token::NAME
                        && let Some(s) = f.string_payload(ast)
                        && s.as_units().len() == 9
                        && *s == "undefined"
                    {
                        mask |= r_sub;
                    }
                }
                if r_mc != 0
                    && (normalized || first.is_none())
                    && !is_safe_exit_for_min_cond(ast, n, Token::RETURN)
                {
                    mask |= r_mc;
                }
                mask
            }
            Token::THROW => {
                let mut mask = self.throw_always & remaining;
                let t_mc = self.throw_min_cond & remaining;
                if t_mc != 0 && normalized && !is_safe_exit_for_min_cond(ast, n, Token::THROW) {
                    mask |= t_mc;
                }
                mask
            }
            Token::NOT => {
                let mut mask = self.not_always & remaining;
                let n_fold_early = self.not_fold_early & remaining;
                let n_fold_late = self.not_fold_late & remaining;
                let fold_mask = n_fold_early | n_fold_late;
                let n_mc = self.not_min_cond & remaining;
                if (fold_mask | n_mc) != 0 {
                    if let Some(first) = n.get_first_child(ast) {
                        if is_clean_non_complementable_condition_leaf(ast, first) {
                            // Opaque expr or `<`/`>`/`+`/etc.: unknown boolean value and not
                            // complemented by `PeepholeMinimizeConditions`.
                        } else if first.is_number(ast) && matches!(first.get_double(ast), 0.0 | 1.0)
                        {
                            // `!0` and `!1`: untouched in late `PeepholeFoldConstants` and in
                            // `PeepholeMinimizeConditions`.
                            mask |= n_fold_early;
                        } else {
                            mask |= fold_mask | n_mc;
                        }
                    } else {
                        mask |= fold_mask | n_mc;
                    }
                }
                mask
            }
            Token::AND | Token::OR => {
                let mut mask = self.and_or_always & remaining;
                let ao_fold = self.and_or_fold & remaining;
                let ao_sub = self.and_or_sub_alt_late & remaining;
                if (ao_fold | ao_sub) != 0
                    && let Some(left) = n.get_first_child(ast)
                    && let Some(right) = left.get_next(ast)
                {
                    if ao_sub != 0 && right.get_token(ast) == token {
                        mask |= ao_sub;
                    }
                    if ao_fold != 0 {
                        let parent_same_left = if let Some(p) = n.get_parent(ast) {
                            p.get_token(ast) == token && p.get_first_child(ast) == Some(n)
                        } else {
                            false
                        };
                        if !has_unknown_boolean_value(ast, left, 6)
                            || (parent_same_left
                                && !has_unknown_boolean_value(ast, right, 6)
                                && !is_definitely_side_effectful_leaf(ast, right))
                        {
                            mask |= ao_fold;
                        }
                    }
                } else {
                    mask |= ao_fold | ao_sub;
                }
                mask
            }
            Token::EQ | Token::NE | Token::SHEQ | Token::SHNE => {
                let mut mask = self.eq_always & remaining;
                let eq_f = self.eq_fold & remaining;
                if eq_f != 0 && is_foldable_eq_candidate(ast, n) {
                    mask |= eq_f;
                }
                mask
            }
            Token::COMMA => {
                let mut mask = self.comma_always & remaining;
                let c_rdc = self.comma_remove_dead & remaining;
                if c_rdc != 0 {
                    let skip_rdc = n
                        .get_first_child(ast)
                        .is_some_and(|left| is_fixed_point_unused_expr(ast, left, 8, false));
                    if !skip_rdc {
                        mask |= c_rdc;
                    }
                }
                mask
            }
            Token::IF => {
                let mut mask = self.if_always & remaining;
                let if_rdc = self.if_remove_dead & remaining;
                let min_cond_mask = (self.if_min_cond_early | self.if_min_cond_late) & remaining;
                if (if_rdc | min_cond_mask) != 0 {
                    if let Some(cond) = n.get_first_child(ast)
                        && let Some(then_branch) = cond.get_next(ast)
                    {
                        let else_branch = then_branch.get_next(ast);
                        if if_rdc != 0
                            && !(has_unknown_boolean_value(ast, cond, 4)
                                && stmt_definitely_has_side_effects(ast, then_branch, 2, false)
                                && else_branch.is_none_or(|eb| {
                                    stmt_definitely_has_side_effects(ast, eb, 2, false)
                                }))
                        {
                            mask |= if_rdc;
                        }
                        if min_cond_mask != 0
                            && (change_times_shown
                                || !is_clean_if_for_min_cond(
                                    ast,
                                    cond,
                                    then_branch,
                                    else_branch,
                                    normalized,
                                    self.if_min_cond_late == 0,
                                ))
                        {
                            mask |= min_cond_mask;
                        }
                    } else {
                        mask |= if_rdc | min_cond_mask;
                    }
                }
                mask
            }
            Token::HOOK => {
                let mut mask = self.hook_always & remaining;
                let h_rdc = self.hook_remove_dead & remaining;
                let h_mc = self.hook_min_cond & remaining;
                if (h_rdc | h_mc) != 0 {
                    if let Some(cond) = n.get_first_child(ast)
                        && let Some(then_node) = cond.get_next(ast)
                        && let Some(else_node) = then_node.get_next(ast)
                    {
                        if h_rdc != 0
                            && (!has_unknown_boolean_value(ast, cond, 4)
                                || !nodes_definitely_not_equal(ast, then_node, else_node))
                        {
                            mask |= h_rdc;
                        }
                        if h_mc != 0
                            && (change_times_shown
                                || !is_clean_condition(ast, cond, 12)
                                || (NodeUtil::is_boolean_result(ast, then_node)
                                    && NodeUtil::is_boolean_result(ast, else_node)
                                    && NodeUtil::get_boolean_value(ast, then_node) != Tri::UNKNOWN
                                    && NodeUtil::get_boolean_value(ast, else_node) != Tri::UNKNOWN))
                        {
                            mask |= h_mc;
                        }
                    } else {
                        mask |= h_rdc | h_mc;
                    }
                }
                mask
            }
            Token::FOR => {
                let mut mask = self.for_always & remaining;
                let f_rdc = self.for_remove_dead & remaining;
                let min_cond_mask = (self.for_min_cond_early | self.for_min_cond_late) & remaining;
                let f_me = self.for_min_exit & remaining;
                if (f_rdc | min_cond_mask | f_me) != 0 {
                    if let Some(init) = n.get_first_child(ast)
                        && let Some(cond) = init.get_next(ast)
                        && let Some(incr) = cond.get_next(ast)
                        && let Some(body) = incr.get_next(ast)
                    {
                        if f_rdc != 0 {
                            let cond_ok =
                                cond.is_empty(ast) || has_unknown_boolean_value(ast, cond, 4);
                            let init_ok = init.is_empty(ast)
                                || NodeUtil::is_name_declaration(ast, Some(init))
                                || is_fixed_point_unused_expr(ast, init, 4, false);
                            let incr_ok = incr.is_empty(ast)
                                || is_fixed_point_unused_expr(ast, incr, 4, false);
                            if !(cond_ok && init_ok && incr_ok) {
                                mask |= f_rdc;
                            }
                        }
                        if min_cond_mask != 0
                            && (change_times_shown
                                || (self.for_min_cond_late != 0
                                    && is_joinable_for_condition(ast, n))
                                || (!cond.is_empty(ast)
                                    && !is_clean_condition_allow_not(ast, cond, 12)))
                        {
                            mask |= min_cond_mask;
                        }
                        if f_me != 0 {
                            if !normalized {
                                mask |= f_me;
                            } else {
                                let mut budget = 256u32;
                                if stmt_may_have_unlabeled_exit(
                                    ast,
                                    body,
                                    Token::CONTINUE,
                                    &mut budget,
                                ) {
                                    mask |= f_me;
                                }
                            }
                        }
                    } else {
                        mask |= f_rdc | min_cond_mask | f_me;
                    }
                }
                mask
            }
            Token::VOID => {
                let mut mask = self.void_always & remaining;
                let vf = self.void_fold & remaining;
                if vf != 0
                    && !n
                        .get_first_child(ast)
                        .is_some_and(|c| c.is_number(ast) && c.get_double(ast) == 0.0)
                {
                    mask |= vf;
                }
                mask
            }
            Token::LT | Token::GT | Token::LE | Token::GE => {
                let mut mask = self.rel_always & remaining;
                let rf = self.rel_fold & remaining;
                if rf != 0 && is_foldable_rel_candidate(ast, n) {
                    mask |= rf;
                }
                mask
            }
            Token::INSTANCEOF => {
                let mut mask = self.instanceof_always & remaining;
                let f = self.instanceof_fold & remaining;
                if f != 0
                    && !n
                        .get_first_child(ast)
                        .is_some_and(|left| is_arith_operand_unknown(ast, left))
                {
                    mask |= f;
                }
                mask
            }
            Token::OBJECTLIT => {
                let mut mask = self.objectlit_always & remaining;
                let f = self.objectlit_fold & remaining;
                if f != 0 {
                    let mut c = n.get_first_child(ast);
                    while let Some(elem) = c {
                        if elem.is_spread(ast) {
                            mask |= f;
                            break;
                        }
                        c = elem.get_next(ast);
                    }
                }
                mask
            }
            Token::ARRAYLIT => {
                let mut mask = self.arraylit_always & remaining;
                let af = self.arraylit_fold & remaining;
                let asub = self.arraylit_sub_alt_late & remaining;
                if (af | asub) != 0 {
                    let mut all_strings = asub != 0;
                    let mut count = 0usize;
                    let mut c = n.get_first_child(ast);
                    while let Some(elem) = c {
                        let et = elem.get_token(ast);
                        if af != 0 && et == Token::ITER_SPREAD {
                            mask |= af;
                            all_strings = false;
                            break;
                        }
                        if all_strings {
                            if et == Token::STRINGLIT {
                                count += 1;
                            } else {
                                all_strings = false;
                                if af == 0 {
                                    break;
                                }
                            }
                        }
                        c = elem.get_next(ast);
                    }
                    if all_strings && count >= 6 {
                        mask |= asub;
                    }
                }
                mask
            }
            Token::NEW => {
                let mut mask = self.new_always & remaining;
                let ns = self.new_sub_alt & remaining;
                let nf = self.new_fold & remaining;
                if ns != 0
                    && normalized
                    && n.get_first_child(ast).is_some_and(|first| {
                        first.is_name(ast)
                            && first.string_payload(ast).is_some_and(|s| {
                                *s == "Object" || *s == "Array" || *s == "Error" || *s == "RegExp"
                            })
                    })
                {
                    mask |= ns;
                }
                if nf != 0
                    && n.get_parent(ast).is_some_and(|parent| {
                        parent.is_add(ast)
                            || (parent.is_get_elem(ast) && parent.get_last_child(ast) == Some(n))
                    })
                {
                    mask |= nf;
                }
                mask
            }
            Token::ADD => {
                let mut mask = self.add_always & remaining;
                let f = self.add_fold & remaining;
                if f != 0 && is_foldable_add_candidate(ast, n) {
                    mask |= f;
                }
                mask
            }
            Token::SUB => {
                let mut mask = self.sub_always & remaining;
                let f = self.sub_fold & remaining;
                if f != 0 && is_foldable_sub_candidate(ast, n) {
                    mask |= f;
                }
                mask
            }
            Token::MUL => {
                let mut mask = self.mul_always & remaining;
                let ms = self.mul_sub_alt_late & remaining;
                let mf = self.mul_fold & remaining;
                if ms != 0
                    && n.get_last_child(ast).is_none_or(|rhs| {
                        matches!(rhs.get_token(ast), Token::MUL | Token::DIV | Token::MOD)
                    })
                {
                    mask |= ms;
                }
                if mf != 0 && is_foldable_mul_candidate(ast, n) {
                    mask |= mf;
                }
                mask
            }
            Token::DIV => {
                let mut mask = self.div_always & remaining;
                let f = self.div_fold & remaining;
                if f != 0 && is_foldable_div_candidate(ast, n) {
                    mask |= f;
                }
                mask
            }
            Token::BITAND | Token::BITOR | Token::BITXOR => {
                let mut mask = self.bitop_always & remaining;
                let bs = self.bitop_sub_alt_late & remaining;
                let bf = self.bitop_fold & remaining;
                if bs != 0
                    && n.get_last_child(ast)
                        .is_none_or(|rhs| rhs.get_token(ast) == token)
                {
                    mask |= bs;
                }
                if bf != 0 && is_foldable_bitop_candidate(ast, n, token) {
                    mask |= bf;
                }
                mask
            }
            _ => tok_avail,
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
    /// body `BLOCK` or a `MARK_DEEP` statement/block containing a nested `FUNCTION` was marked,
    /// allowing `holds()` and parallel prescreen workers to verify in O(1) that the full subtree
    /// (including nested functions) is still unchanged without re-scanning.
    deep_stamps: LookupMap<NodeId, DeepFunctionStamp>,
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

    /// Rust-only (performance divergence): bulk-sets `CleanStmt` marks clustered by arena page,
    /// resolving `self.pages[page]` once per run of consecutive same-page entries.
    fn set_run<F>(&mut self, items: &[CleanStmt], mut value_of: F)
    where
        F: FnMut(&CleanStmt) -> T,
    {
        let mut i = 0;
        while i < items.len() {
            let item = &items[i];
            let index = item.stmt.arena_index();
            let page = index >> STATEMENT_PAGE_BITS;
            let value = value_of(item);
            if self.pages.get(page).and_then(|p| p.as_ref()).is_none() {
                if value != T::default() {
                    self.set_in_new_page(page, index & (STATEMENT_PAGE - 1), value);
                }
                i += 1;
                continue;
            }
            let values = self.pages[page].as_mut().unwrap();
            values[index & (STATEMENT_PAGE - 1)] = value;
            i += 1;
            while i < items.len() {
                let next_item = &items[i];
                let next_index = next_item.stmt.arena_index();
                if (next_index >> STATEMENT_PAGE_BITS) != page {
                    break;
                }
                values[next_index & (STATEMENT_PAGE - 1)] = value_of(next_item);
                i += 1;
            }
        }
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

/// The bit of a mark that says the record covers nested `FUNCTION` subtrees via
/// `PeepholeFixpoint::deep_stamps` (`SyntacticScopeCache::recorded_deep_stamp`).
const MARK_DEEP: u32 = 1 << 28;

/// The bits of a mark that hold the clock.
const MARK_CLOCK: u32 = MARK_DEEP - 1;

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
    assume_private_reads_are_pure: bool,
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
            && self.assume_private_reads_are_pure == other.assume_private_reads_are_pure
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
    /// Per token, 1 for every `fixpoint_context_tokens` (nested `FUNCTION` is tracked separately
    /// via `nested_fn_met` so full traversals can record `MARK_DEEP` across clean nested functions).
    sensitive: [u8; 256],
    /// Whether `Token::RETURN` / `Token::THROW` sensitivity comes solely from
    /// `PeepholeMinimizeConditions` (which is a no-op on `THROW` and value-bearing `RETURN` when
    /// `!normalized`).
    min_cond_only_return_throw: bool,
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
    fn new(pass_name: &str, optimizations: &[PeepholeOp]) -> Option<Box<Self>> {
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
        let mut other_return_throw = false;
        let mut rules = Box::new(Self {
            sensitive: [0; 256],
            min_cond_only_return_throw: false,
            script_features: Vec::new(),
            optimizations: Vec::with_capacity(optimizations.len()),
            is_late_pass,
            track_late_clean: false,
            preserve_compiler_records: false,
        });
        for optimization in optimizations {
            let name = optimization.get_class_name();
            for &token in optimization.fixpoint_context_tokens()? {
                if name != CLASS_MINIMIZE_CONDITIONS
                    && matches!(token, Token::RETURN | Token::THROW)
                {
                    other_return_throw = true;
                }
                rules.add_sensitive(token);
            }
            for &feature in optimization.script_features_read() {
                if !rules.script_features.contains(&feature) {
                    rules.script_features.push(feature);
                }
            }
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
        rules.min_cond_only_return_throw = has_min_cond && !other_return_throw;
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
    /// Whether this pass runs `late` peephole rules (`latePeepholeOptimizations`).
    is_late_pass: bool,
    /// Whether this non-late pass should record `MARK_LATE_CLEAN` bits for donation into
    /// `latePeepholeOptimizations`.
    track_late_clean: bool,
    resets: u32,
    sensitive: [u8; 256],
    /// When `true` (`!normalized` and `RETURN`/`THROW` sensitivity is solely from
    /// `PeepholeMinimizeConditions`), `THROW` is not sensitive and `RETURN` is only sensitive
    /// when childless (`return;`).
    bare_return_only_sensitive: bool,
    script_features: Vec<Feature>,
    verify: bool,
    /// Rust-only (performance divergence): whether clean `FUNCTION` body `BLOCK`s are recorded
    /// and skipped in `PeepholeFixpoint` and parallel prescreening.
    fn_body_skip: bool,
    /// `CLOSURE_RS_PEEPHOLE_FN_BODY_SKIP=verify`: traverse skipped function bodies and panic if
    /// any change occurs.
    verify_fn_body: bool,
    /// The statement that is being verified, as it was before its traversal.
    verified_tree: Option<PrintedTree>,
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
            is_late_pass: false,
            track_late_clean: false,
            resets: 0,
            sensitive: [0; 256],
            bare_return_only_sensitive: false,
            script_features: Vec::new(),
            verify: false,
            fn_body_skip: false,
            verify_fn_body: false,
            verified_tree: None,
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChildSkip {
    Miss,
    Skip,
    Revisit,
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
        let clean_change_stamp = compiler.get_change_tracker().get_change_stamp();
        let analyzer = compiler.get_ast_analyzer();
        compiler.statement_side_effects.begin(
            analyzer,
            resets,
            clean_change_stamp,
            *FIXPOINT_MODE == FixpointMode::Verify
                || *PRESCREEN_MODE == PrescreenMode::Verify
                || *FN_BODY_SKIP_MODE == FnBodySkipMode::Verify,
        );
        let options = compiler.get_options();
        let normalized = compiler.get_life_cycle_stage().is_normalized();
        // Rust-only (performance divergence): when variable renaming is enabled, `renameVars`
        // coarse-drains `SyntacticScopeCache` immediately before `latePeepholeOptimizations`,
        // invalidating all prior marks anyway, so skip `MARK_LATE_CLEAN` tracking in
        // `peepholeOptimizations` unless variable renaming is OFF.
        let track_late_clean = rules.track_late_clean
            && options.get_variable_renaming() == VariableRenamingPolicy::OFF;
        let context = FixpointContext {
            optimizations: rules.optimizations.clone(),
            script_features: rules.script_features.clone(),
            is_late_pass: rules.is_late_pass,
            normalized,
            accessor_summary: compiler.get_accessor_summary().cloned(),
            reg_exp_global_references: compiler.has_reg_exp_global_references(),
            use_types_for_local_optimization: options.should_use_types_for_local_optimization(),
            assume_getters_are_pure: options.get_assume_getters_are_pure(),
            assume_private_reads_are_pure: options.get_assume_private_reads_are_pure(),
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
        let bare_return_only_sensitive = !normalized && rules.min_cond_only_return_throw;
        let mut sensitive = rules.sensitive;
        if bare_return_only_sensitive {
            sensitive[Token::THROW as usize] = 0;
        }
        Self {
            active: true,
            records,
            context: index,
            donors,
            can_skip_full: has_donors || has_self_clocks,
            is_late_pass: rules.is_late_pass,
            track_late_clean,
            resets,
            sensitive,
            bare_return_only_sensitive,
            script_features: rules.script_features.clone(),
            verify: *FIXPOINT_MODE == FixpointMode::Verify,
            fn_body_skip: *FN_BODY_SKIP_MODE != FnBodySkipMode::Off,
            verify_fn_body: *FN_BODY_SKIP_MODE == FnBodySkipMode::Verify,
            verified_tree: None,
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
        is_fn_body: bool,
        is_cf_block: bool,
    ) -> FixpointEntry {
        let trackable = in_block && (token != Token::BLOCK || is_fn_body || is_cf_block);
        let entry = if trackable && self.verifying == 0 {
            FixpointEntry::Record(self.before(compiler))
        } else {
            FixpointEntry::Plain
        };
        self.note_node(compiler, n, token);
        entry
    }

    /// `PeepWalker::traverse_scope_root` (or `traverse_full` when `can_skip_full`) reaches `n`.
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
        is_cf_block: bool,
        pending_features: bool,
    ) -> FixpointEntry {
        // Never record or skip a bare `BLOCK` directly inside a statement container (`BLOCK`/
        // `SCRIPT`/`MODULE_BODY`): if a control-flow `BLOCK` is later moved into a statement
        // container by `try_fold_if` / `try_fold_try` without stamping the moved child, skipping
        // it here would miss `PeepholeRemoveDeadCode::try_merge_block`.
        if !in_block
            || self.verifying != 0
            || (token == Token::BLOCK && !is_fn_body && !is_cf_block)
        {
            self.note_node(compiler, n, token);
            return FixpointEntry::Plain;
        }
        if !pending_features && let Some(mark) = self.holds(compiler, n, script) {
            self.skipped += 1;
            let revisit = !is_fn_body && !is_cf_block && mark & MARK_REVISIT != 0;
            if revisit {
                // For the statement around this one.
                self.note_node_sensitive(compiler, n, token);
            }
            if mark & MARK_DEEP != 0 {
                // Preserve nested-function accounting for enclosing statements/blocks.
                self.nested_fn_met += 1;
            }
            if self.track_late_clean && mark & MARK_LATE_CLEAN == 0 {
                // Skipped statement was not proven late-clean, so enclosing statements are not
                // late-clean either.
                self.late_triggers_met += 1;
            }
            if !self.verify && !((is_fn_body || (mark & MARK_DEEP != 0)) && self.verify_fn_body) {
                return if revisit {
                    FixpointEntry::Revisit
                } else {
                    FixpointEntry::Skip
                };
            }
            let before = self.before(compiler);
            self.verified_tree = Some(printed_tree(compiler, n));
            self.verifying += 1;
            compiler.statement_side_effects.set_suspended(true);
            return FixpointEntry::Verify(before, mark);
        }
        let before = self.before(compiler);
        self.note_node(compiler, n, token);
        FixpointEntry::Record(before)
    }

    #[inline]
    fn is_node_sensitive(&self, ast: &Ast, n: NodeId, token: Token) -> bool {
        if self.sensitive[token as usize & 0xff] == 0 {
            return false;
        }
        !(self.bare_return_only_sensitive && token == Token::RETURN && n.has_children(ast))
    }

    #[inline]
    fn note_node_sensitive(&mut self, ast: &Ast, n: NodeId, token: Token) {
        if self.is_node_sensitive(ast, n, token) {
            self.sensitive_met += 1;
        }
    }

    #[inline]
    fn note_nested_fn(&mut self) {
        self.nested_fn_met += 1;
    }

    #[inline]
    fn note_node(&mut self, ast: &Ast, n: NodeId, token: Token) {
        self.note_node_sensitive(ast, n, token);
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

    /// Validates an already-loaded non-zero `mark` for `n`.
    ///
    /// Rust-only (performance divergence): `FixpointRun::start` already drained all pre-traversal
    /// changes into `SyntacticScopeCache`, and audited peephole optimizations never mutate a later
    /// unvisited sibling before its parent is visited, so checking recorded stamps directly avoids
    /// invoking `SyntacticScopeCache::record_changes` after every single AST mutation mid-pass.
    /// When `clock.round == cur_round && clock.flag_round == cur_flag_round`, the mark was proved
    /// valid at the current drained clock (e.g. by parallel prescreening in this round), so no
    /// lookup into `SyntacticScopeCache::stamps`, `flag_stamps`, or `deep_stamps` is needed.
    #[inline]
    fn holds_with_mark(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        mark: u32,
        script: Option<NodeId>,
    ) -> Option<u32> {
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
        if !context_ok
            || (!self.script_features.is_empty()
                && clock.features != self.features(compiler, script))
        {
            return None;
        }
        let (cur_round, cur_flag_round, cur_resets) = SyntacticScopeCache::change_clock(compiler);
        if cur_resets != self.resets {
            return None;
        }
        let unchanged = if clock.round == cur_round && clock.flag_round == cur_flag_round {
            true
        } else if mark & MARK_DEEP != 0 {
            self.records.deep_stamps.get(&n).is_some_and(|&saved| {
                compiler.syntactic_scope_cache.recorded_deep_stamp(n) == saved
            })
        } else {
            compiler
                .syntactic_scope_cache
                .recorded_unchanged_since(n, (clock.round, clock.flag_round, cur_resets))
        };
        unchanged.then_some(mark)
    }

    /// Whether the statement `n` was recorded in this context and is unchanged since.
    /// Returns `Some(mark)` when valid so `enter` avoids a second `StatementTable::get` lookup.
    #[inline]
    fn holds(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        script: Option<NodeId>,
    ) -> Option<u32> {
        self.checked += 1;
        let mark = self.mark(n);
        if mark == 0 {
            return None;
        }
        self.holds_with_mark(compiler, n, mark, script)
    }

    /// Rust-only (performance divergence): fast inline check used in `PeepWalker`'s child loop to
    /// skip clean statements, function bodies, and control-flow `BLOCK`s without pushing a
    /// recursive `traverse_full` / `traverse_scope_root` stack frame. Caller guarantees
    /// `!verify && !verify_fn_body && verifying == 0 && !pending_features`.
    #[inline]
    fn try_skip_clean_child(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        token: Token,
        script: Option<NodeId>,
        is_fn_body: bool,
        is_cf_block: bool,
    ) -> ChildSkip {
        let mark = self.mark(n);
        if mark == 0 {
            return ChildSkip::Miss;
        }
        let Some(mark) = self.holds_with_mark(compiler, n, mark, script) else {
            return ChildSkip::Miss;
        };
        self.checked += 1;
        self.skipped += 1;
        let revisit = !is_fn_body && !is_cf_block && (mark & MARK_REVISIT) != 0;
        if revisit {
            self.note_node_sensitive(compiler, n, token);
        }
        if (mark & MARK_DEEP) != 0 {
            self.nested_fn_met += 1;
        }
        if self.track_late_clean && (mark & MARK_LATE_CLEAN) == 0 {
            self.late_triggers_met += 1;
        }
        if revisit {
            ChildSkip::Revisit
        } else {
            ChildSkip::Skip
        }
    }

    /// Records whether the visit of the statement (or function body / control-flow `BLOCK`) `n`
    /// changed nothing.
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
        is_deep: bool,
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
            if is_deep {
                let stamp = compiler.syntactic_scope_cache.recorded_deep_stamp(n);
                self.records.deep_stamps.insert(n, stamp);
            }
            self.records.clocks.len() as u32
                | if transferable { MARK_TRANSFERABLE } else { 0 }
                | if revisit { MARK_REVISIT } else { 0 }
                | if late_clean { MARK_LATE_CLEAN } else { 0 }
                | if is_deep { MARK_DEEP } else { 0 }
        } else {
            0
        };
        self.records.marks.set(n, mark);
    }

    /// `CLOSURE_RS_PEEPHOLE_FIXPOINT=verify`: the statement `n` the traversal would have skipped
    /// was traversed; it must have changed nothing.
    ///
    /// Stamps that moved do not prove a change: PeepholeFoldConstants#tryFoldObjectPropAccess puts
    /// a temporary node in the place of the value to ask whether the rest of the object literal has
    /// side effects, and then puts the value back. That moves the stamps on every visit, also when
    /// nothing is folded. So the nodes and their printed tree are compared then.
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
        let stamps_unchanged = if mark & MARK_DEEP != 0 {
            self.records
                .deep_stamps
                .get(&n)
                .copied()
                .is_some_and(|saved| {
                    SyntacticScopeCache::deep_function_stamp_is_current(compiler, n, saved)
                })
        } else {
            SyntacticScopeCache::unchanged_since(
                compiler,
                n,
                (clock.round, clock.flag_round, self.resets),
            )
        };
        let tree_before = self.verified_tree.take();
        let tree_unchanged =
            stamps_unchanged || tree_before.is_some_and(|tree| tree == printed_tree(compiler, n));
        if after.change_stamp != before.change_stamp
            || after.reports_made != before.reports_made
            || pending_features
            || !tree_unchanged
        {
            panic!(
                "CLOSURE_RS_PEEPHOLE_FIXPOINT=verify: a skipped statement changed when traversed: \
                 change stamp {} -> {}, errors reported {} -> {}, features pending {}, tree \
                 unchanged {}, statement {}",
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

/// The nodes of a tree in preorder and the tree as `--print_tree` prints it.
type PrintedTree = (Vec<NodeId>, String);

fn printed_tree(compiler: &mut AbstractCompiler, root: NodeId) -> PrintedTree {
    let mut nodes = Vec::new();
    let mut pending = vec![root];
    while let Some(n) = pending.pop() {
        nodes.push(n);
        pending.extend(n.get_next(compiler).filter(|_| n != root));
        pending.extend(n.get_first_child(compiler));
    }
    (nodes, crate::node_printing::to_string_tree(compiler, root))
}

#[inline]
fn is_statement_container(token: Token) -> bool {
    matches!(token, Token::BLOCK | Token::SCRIPT | Token::MODULE_BODY)
}

#[inline]
fn is_cf_block_parent(token: Token) -> bool {
    matches!(
        token,
        Token::IF
            | Token::FOR
            | Token::WHILE
            | Token::DO
            | Token::FOR_IN
            | Token::FOR_OF
            | Token::FOR_AWAIT_OF
            | Token::TRY
            | Token::CATCH
            | Token::CASE
            | Token::DEFAULT_CASE
    )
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

/// Rust-only (performance divergence): precomputes which childless non-statement leaf tokens
/// are guaranteed no-ops in both `FixpointRun::note_node` and `PeepWalker::visit_node`, allowing
/// `traverse_full` and `traverse_scope_root` to skip recursive stack frames for leaves.
fn build_skip_leaf_table(
    candidates: Option<&CandidateRules>,
    normalized: bool,
    fixpoint: &FixpointRun,
) -> [u8; 256] {
    let mut skip = [0u8; 256];
    let Some(rules) = candidates else {
        return skip;
    };
    for (i, &mask) in rules.tokens.iter().enumerate() {
        if mask == 0 {
            skip[i] = 1;
        }
    }
    // Custom-dispatched tokens in `CandidateRules::mask_for_node`.
    skip[Token::NAME as usize] =
        u8::from(rules.name_always == 0 && (!normalized || rules.name_undefined == 0));
    // Childless `{}` / `[]` have zero spreads and < 6 strings, so they are always no-ops.
    skip[Token::OBJECTLIT as usize] = u8::from(rules.objectlit_always == 0);
    skip[Token::ARRAYLIT as usize] = u8::from(rules.arraylit_always == 0);
    for &t in &[
        Token::GETPROP,
        Token::GETELEM,
        Token::CALL,
        Token::BLOCK,
        Token::ASSIGN,
        Token::EXPR_RESULT,
        Token::VAR,
        Token::RETURN,
        Token::THROW,
        Token::NOT,
        Token::AND,
        Token::OR,
        Token::EQ,
        Token::NE,
        Token::SHEQ,
        Token::SHNE,
        Token::IF,
        Token::HOOK,
        Token::COMMA,
        Token::VOID,
        Token::LT,
        Token::GT,
        Token::LE,
        Token::GE,
        Token::INSTANCEOF,
        Token::NEW,
        Token::ADD,
        Token::SUB,
        Token::MUL,
        Token::DIV,
        Token::BITAND,
        Token::BITOR,
        Token::BITXOR,
        // Scope roots and `is_scope_exit_token` tokens.
        Token::SCRIPT,
        Token::FUNCTION,
        Token::MODULE_BODY,
        Token::CLASS,
        Token::MEMBER_FIELD_DEF,
        Token::COMPUTED_FIELD_DEF,
        Token::FOR,
        Token::FOR_IN,
        Token::FOR_OF,
        Token::FOR_AWAIT_OF,
        Token::SWITCH_BODY,
    ] {
        skip[t as usize] = 0;
    }
    if fixpoint.active {
        for i in 0..256 {
            if fixpoint.sensitive[i] != 0
                || (fixpoint.track_late_clean && LATE_TRIGGER_TOKEN_TABLE[i] != 0)
            {
                skip[i] = 0;
            }
        }
    }
    skip
}

struct PeepWalker<'a> {
    candidates: Option<&'a CandidateRules>,
    peephole_optimizations: &'a mut [PeepholeOp],
    normalized: bool,
    change_times_shown: bool,
    /// True when childless `Token::NAME` only ever dispatches `name_undefined` (`"undefined"`,
    /// len == 9) and needs no fixpoint note, so non-9-char names skip `visit_node` inline.
    name_undefined_only: bool,
    skip_leaf: [u8; 256],
    has_pending_features: bool,
    last_script: Option<NodeId>,
    last_node: Option<NodeId>,
    fixpoint: FixpointRun,
}

enum ListedFullUnit {
    Script {
        script: NodeId,
        order: usize,
        sort_len: i32,
    },
    ScriptRange {
        script: NodeId,
        first: NodeId,
        count: usize,
        order: usize,
        sort_len: i32,
    },
    ScriptSelf {
        script: NodeId,
        order: usize,
    },
}

impl PeepWalker<'_> {
    /// The traversal of a pass with `ListedPass`: of the scripts of `root`, or of
    /// `changed_scopes`.
    fn visit_listed(
        &mut self,
        compiler: &mut AbstractCompiler,
        listed: &ListedPass,
        root: NodeId,
        changed_scopes: Option<&[NodeId]>,
    ) {
        let verify = *LISTED_MODE == ListedMode::Verify;
        let root_chars = root_source_chars(compiler, root);
        let Some(scopes) = changed_scopes else {
            let mut scripts = Vec::new();
            let mut next = root.get_first_child(compiler);
            while let Some(script) = next {
                next = script.get_next(compiler);
                if Platform::is_thread_interrupted() {
                    self.last_script = Some(script);
                    self.last_node = Some(script);
                    panic!("java.lang.InterruptedException");
                }
                scripts.push(script);
            }
            let max_threads = parallel_thread_count_for_long_pass(1024, 2, root_chars);
            if max_threads >= 2 && !scripts.is_empty() {
                let multi_script = scripts.len() > 1;
                let whole_script_max = (root_chars / (max_threads * 2))
                    .max(PRESCREEN_WHOLE_SCRIPT_MAX_CHARS as usize)
                    .min(i32::MAX as usize) as i32;
                let ast: &Ast = &compiler.ast;
                let mut units: Vec<ListedFullUnit> = Vec::with_capacity(scripts.len());
                let mut order = 0usize;
                for &script in &scripts {
                    if !script.has_children(ast) {
                        continue;
                    }
                    let len = script.get_length(ast);
                    if multi_script && len > 0 && len < whole_script_max {
                        units.push(ListedFullUnit::Script {
                            script,
                            order,
                            sort_len: len,
                        });
                        order += 1;
                    } else {
                        let mut cur = script.get_first_child(ast);
                        let mut chunk_first: Option<NodeId> = None;
                        let mut chunk_count = 0usize;
                        while let Some(stmt) = cur {
                            if chunk_first.is_none() {
                                chunk_first = Some(stmt);
                            }
                            chunk_count += 1;
                            cur = stmt.get_next(ast);
                            if (chunk_count >= PRESCREEN_STMT_CHUNK || cur.is_none())
                                && let Some(first) = chunk_first.take()
                            {
                                units.push(ListedFullUnit::ScriptRange {
                                    script,
                                    first,
                                    count: chunk_count,
                                    order,
                                    sort_len: (chunk_count as i32) * 1024,
                                });
                                order += 1;
                                chunk_count = 0;
                            }
                        }
                        if listed.has_exploit_assigns && block_needs_exploit_assigns(ast, script) {
                            units.push(ListedFullUnit::ScriptSelf { script, order });
                            order += 1;
                        }
                    }
                }
                let threads = (units.len() / 2).min(max_threads);
                if threads >= 2 && units.len() >= 4 {
                    units.sort_unstable_by(|a, b| {
                        let la = match *a {
                            ListedFullUnit::Script { sort_len, .. }
                            | ListedFullUnit::ScriptRange { sort_len, .. } => sort_len,
                            ListedFullUnit::ScriptSelf { .. } => 0,
                        };
                        let lb = match *b {
                            ListedFullUnit::Script { sort_len, .. }
                            | ListedFullUnit::ScriptRange { sort_len, .. } => sort_len,
                            ListedFullUnit::ScriptSelf { .. } => 0,
                        };
                        lb.cmp(&la)
                    });
                    let batches =
                        run_scoped_indexed("peephole-listed", threads, &units, |_, unit| {
                            let mut out = Vec::new();
                            let (script, unit_order) = match *unit {
                                ListedFullUnit::Script { script, order, .. } => {
                                    collect_listed_dispatch::<false>(
                                        ast, script, true, listed, &mut out,
                                    );
                                    (script, order)
                                }
                                ListedFullUnit::ScriptRange {
                                    script,
                                    first,
                                    count,
                                    order,
                                    ..
                                } => {
                                    let mut cur = Some(first);
                                    let mut rem = count;
                                    while rem > 0
                                        && let Some(stmt) = cur
                                    {
                                        if stmt.has_children(ast)
                                            || (listed.has_opt_let_const
                                                && matches!(
                                                    stmt.get_token(ast),
                                                    Token::LET | Token::CONST
                                                ))
                                        {
                                            collect_listed_dispatch::<false>(
                                                ast, stmt, false, listed, &mut out,
                                            );
                                        }
                                        cur = stmt.get_next(ast);
                                        rem -= 1;
                                    }
                                    (script, order)
                                }
                                ListedFullUnit::ScriptSelf { script, order } => {
                                    out.push(script);
                                    (script, order)
                                }
                            };
                            (!out.is_empty()).then_some((unit_order, script, out))
                        });
                    let mut ordered: Vec<(usize, NodeId, Vec<NodeId>)> = Vec::new();
                    for worker_results in batches {
                        for (_, item) in worker_results {
                            ordered.push(item);
                        }
                    }
                    ordered.sort_unstable_by_key(|&(ord, _, _)| ord);
                    let mut prev_script: Option<NodeId> = None;
                    for (_, script, nodes) in ordered {
                        if prev_script != Some(script) {
                            if prev_script.is_some() {
                                self.flush_features(compiler, prev_script);
                            }
                            prev_script = Some(script);
                        }
                        for &n in &nodes {
                            let token = n.get_token(compiler);
                            self.visit_listed_node(compiler, n, token, Some(script));
                        }
                    }
                    if prev_script.is_some() {
                        self.flush_features(compiler, prev_script);
                    }
                    if verify {
                        for &script in &scripts {
                            let stamp_before = compiler.get_change_tracker().get_change_stamp();
                            let mut all = Vec::new();
                            script.skim_visits(compiler, &listed.tokens, &mut |n, _| all.push(n));
                            self.visit_nodes(compiler, &all, Some(script));
                            assert_eq!(
                                compiler.get_change_tracker().get_change_stamp(),
                                stamp_before,
                                "CLOSURE_RS_PEEPHOLE_LISTED=verify: skipped listed node changed"
                            );
                        }
                    }
                    return;
                }
            }
            let mut nodes = Vec::new();
            for &script in &scripts {
                nodes.clear();
                collect_listed_dispatch::<false>(compiler, script, true, listed, &mut nodes);
                self.visit_listed_nodes(compiler, &nodes, Some(script));
                if verify {
                    let stamp_before = compiler.get_change_tracker().get_change_stamp();
                    let mut all = Vec::new();
                    script.skim_visits(compiler, &listed.tokens, &mut |n, _| all.push(n));
                    self.visit_nodes(compiler, &all, Some(script));
                    assert_eq!(
                        compiler.get_change_tracker().get_change_stamp(),
                        stamp_before,
                        "CLOSURE_RS_PEEPHOLE_LISTED=verify: skipped listed node changed"
                    );
                }
            }
            return;
        };

        // Changed scopes (Round 2+): parallelize read-only candidate collection when large.
        let threads = if scopes.len() >= 128 {
            parallel_thread_count_for_long_pass(scopes.len(), PRESCREEN_SCOPE_CHUNK, root_chars)
        } else {
            1
        };
        if threads >= 2 {
            let mut chunks: Vec<(usize, usize)> = Vec::new();
            let mut start = 0usize;
            while start < scopes.len() {
                let end = (start + PRESCREEN_SCOPE_CHUNK).min(scopes.len());
                chunks.push((start, end));
                start = end;
            }
            let ast: &Ast = &compiler.ast;
            let batches = run_scoped_indexed("peephole-listed", threads, &chunks, |_, &(s, e)| {
                let mut out: Vec<(NodeId, Vec<NodeId>)> = Vec::new();
                for &scope in &scopes[s..e] {
                    let mut nodes = Vec::new();
                    collect_listed_dispatch::<true>(ast, scope, true, listed, &mut nodes);
                    if !nodes.is_empty() {
                        out.push((scope, nodes));
                    }
                }
                (!out.is_empty()).then_some(out)
            });
            let mut ordered = Vec::new();
            for worker_results in batches {
                ordered.extend(worker_results);
            }
            ordered.sort_unstable_by_key(|&(idx, _)| idx);
            for (_, chunk) in ordered {
                for (scope, nodes) in chunk {
                    let script = find_enclosing_script(compiler, scope);
                    self.visit_listed_nodes(compiler, &nodes, script);
                }
            }
            if verify {
                for &scope in scopes {
                    let script = find_enclosing_script(compiler, scope);
                    let stamp_before = compiler.get_change_tracker().get_change_stamp();
                    let mut all = Vec::new();
                    list_nodes_of_scope(compiler, scope, &listed.tokens, &mut all);
                    self.visit_nodes(compiler, &all, script);
                    assert_eq!(
                        compiler.get_change_tracker().get_change_stamp(),
                        stamp_before,
                        "CLOSURE_RS_PEEPHOLE_LISTED=verify: skipped listed scope node changed"
                    );
                }
            }
            return;
        }

        let mut nodes = Vec::new();
        for &scope in scopes {
            let script = find_enclosing_script(compiler, scope);
            nodes.clear();
            collect_listed_dispatch::<true>(compiler, scope, true, listed, &mut nodes);
            self.visit_listed_nodes(compiler, &nodes, script);
            if verify {
                let stamp_before = compiler.get_change_tracker().get_change_stamp();
                let mut all = Vec::new();
                list_nodes_of_scope(compiler, scope, &listed.tokens, &mut all);
                self.visit_nodes(compiler, &all, script);
                assert_eq!(
                    compiler.get_change_tracker().get_change_stamp(),
                    stamp_before,
                    "CLOSURE_RS_PEEPHOLE_LISTED=verify: skipped listed scope node changed"
                );
            }
        }
    }

    /// Rust-only (performance divergence): dispatches an already-filtered `ListedPass` candidate
    /// (`ExploitAssigns` / `OptimizeLetAndConstPeephole`) directly without re-running
    /// `CandidateRules::mask_for_node(Token::BLOCK)` over every child statement of the block.
    #[inline]
    fn visit_listed_node(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        token: Token,
        script: Option<NodeId>,
    ) {
        self.last_script = script;
        self.last_node = Some(n);
        if self.peephole_optimizations.len() == 1 {
            let optim = &mut self.peephole_optimizations[0];
            optim.optimize_subtree_with_token(compiler, n, token);
            if optim.may_add_features() && optim.has_new_features() {
                self.has_pending_features = true;
            }
            return;
        }
        let Some(rules) = self.candidates else {
            self.visit_node(compiler, n, token, script);
            return;
        };
        let mask = rules
            .tokens
            .get(token as usize)
            .copied()
            .unwrap_or(rules.unrestricted);
        if mask != 0 {
            self.visit_node_with_mask(compiler, n, token, mask, script);
        }
    }

    fn visit_listed_nodes(
        &mut self,
        compiler: &mut AbstractCompiler,
        nodes: &[NodeId],
        script: Option<NodeId>,
    ) {
        for &n in nodes {
            let token = n.get_token(compiler);
            self.visit_listed_node(compiler, n, token, script);
        }
        self.flush_features(compiler, script);
    }

    fn visit_nodes(
        &mut self,
        compiler: &mut AbstractCompiler,
        nodes: &[NodeId],
        script: Option<NodeId>,
    ) {
        for &n in nodes {
            let token = n.get_token(compiler);
            self.visit_node(compiler, n, token, script);
        }
        self.flush_features(compiler, script);
    }

    /// `FIX`: whether the traversal keeps `PeepholeFixpoint` records (`self.fixpoint.active`);
    /// `in_block` then says whether `n` is a statement (parent is a BLOCK, SCRIPT or MODULE_BODY),
    /// a `FUNCTION` body `BLOCK` (`is_fn_body == true`), or a control-flow child `BLOCK`
    /// (`is_cf_block == true`).
    fn traverse_full<const FIX: bool>(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        current_script: Option<NodeId>,
        in_block: bool,
        is_fn_body: bool,
        is_cf_block: bool,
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
                    is_cf_block,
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
                self.fixpoint
                    .enter_full(compiler, n, token, in_block, is_fn_body, is_cf_block)
            }
        } else {
            FixpointEntry::Plain
        };
        let child_in_block = FIX && is_statement_container(token);
        let is_fn = FIX && token == Token::FUNCTION && self.fixpoint.fn_body_skip;
        let cf_parent = FIX && is_cf_block_parent(token);
        let inline_skip_ok = FIX
            && self.fixpoint.can_skip_full
            && !self.fixpoint.verify
            && !self.fixpoint.verify_fn_body
            && self.fixpoint.verifying == 0;
        let mut child = n.get_first_child(compiler);
        while let Some(c) = child {
            let next = c.get_next(compiler);
            if inline_skip_ok && child_in_block && !self.has_pending_features {
                let ct = c.get_token(compiler);
                if ct != Token::BLOCK && ct != Token::SCRIPT {
                    match self
                        .fixpoint
                        .try_skip_clean_child(compiler, c, ct, script, false, false)
                    {
                        ChildSkip::Skip => {
                            child = next;
                            continue;
                        }
                        ChildSkip::Revisit => {
                            self.visit_node(compiler, c, ct, script);
                            child = next;
                            continue;
                        }
                        ChildSkip::Miss => {}
                    }
                }
            }
            if !child_in_block && token != Token::FUNCTION && !c.has_children(compiler) {
                let ct = c.get_token(compiler);
                if self.skip_leaf[ct as usize & 0xff] != 0 {
                    child = next;
                    continue;
                }
                if ct == Token::NAME && self.name_undefined_only {
                    if let Some(s) = c.string_payload(compiler)
                        && s.as_units().len() == 9
                        && *s == "undefined"
                    {
                        self.visit_node(compiler, c, ct, script);
                    }
                    child = next;
                    continue;
                }
                if !is_scope_exit_token(ct) && !matches!(ct, Token::SCRIPT | Token::FUNCTION) {
                    if FIX {
                        self.fixpoint.note_node(compiler, c, ct);
                    }
                    self.visit_node(compiler, c, ct, script);
                    child = next;
                    continue;
                }
            }
            let child_fn_body = is_fn && next.is_none() && c.is_block(compiler);
            let child_cf_block = cf_parent
                && c.is_block(compiler)
                && c.get_first_child(compiler) != c.get_last_child(compiler);
            if inline_skip_ok
                && (child_fn_body || child_cf_block)
                && !self.has_pending_features
                && self.fixpoint.try_skip_clean_child(
                    compiler,
                    c,
                    Token::BLOCK,
                    script,
                    child_fn_body,
                    child_cf_block,
                ) == ChildSkip::Skip
            {
                child = next;
                continue;
            }
            // Every audited `fixpoint_context_tokens` (RETURN/THROW/LABEL/SWITCH/LET/CONST)
            // only reads up to the enclosing FUNCTION, so seal `sensitive_met` around a nested
            // function body during full traversal (`nested_fn_met` still marks enclosing records
            // with `MARK_DEEP`).
            let saved_sensitive = if FIX && token == Token::FUNCTION && next.is_none() {
                Some(self.fixpoint.sensitive_met)
            } else {
                None
            };
            self.traverse_full::<FIX>(
                compiler,
                c,
                script,
                child_in_block || child_fn_body || child_cf_block,
                child_fn_body,
                child_cf_block,
            );
            if let Some(saved) = saved_sensitive {
                self.fixpoint.sensitive_met = saved;
            }
            child = next;
        }
        if self.has_pending_features && is_scope_exit_token(token) {
            self.flush_features(compiler, script);
        }
        if FIX
            && let FixpointEntry::Verify(before, mark) = entry
            && !is_fn_body
            && !is_cf_block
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
                FixpointEntry::Record(before) => self.fixpoint_record::<true>(
                    compiler,
                    n,
                    token,
                    script,
                    before,
                    is_fn_body,
                    is_cf_block,
                ),
                FixpointEntry::Verify(before, mark) => {
                    self.fixpoint.verifying -= 1;
                    compiler.statement_side_effects.set_suspended(false);
                    if is_fn_body || is_cf_block || mark & MARK_REVISIT == 0 {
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

    /// `FIX`, `in_block`, `is_fn_body`, and `is_cf_block` as for `traverse_full`.
    #[allow(clippy::too_many_arguments)]
    fn traverse_scope_root<const FIX: bool>(
        &mut self,
        compiler: &mut AbstractCompiler,
        scope_node: NodeId,
        n: NodeId,
        current_script: Option<NodeId>,
        in_block: bool,
        is_fn_body: bool,
        is_cf_block: bool,
    ) {
        let token = n.get_token(compiler);
        // `ChangeTracker::is_change_scope_root` of the token read once.
        if n != scope_node && matches!(token, Token::SCRIPT | Token::FUNCTION) {
            if FIX {
                // The function's body is a change scope of its own, which `traverse_scope_root`
                // does not visit; prevent enclosing statements from being recorded as clean.
                self.fixpoint.note_nested_fn();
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
        // Rust-only (performance divergence): skip a statement (or function body / control-flow
        // `BLOCK`) whose last visit with this pass's optimizations changed nothing and which has
        // not changed since (`PeepholeFixpoint`).
        let entry = if FIX {
            let pending_features = self.has_pending_features;
            let entry = self.fixpoint.enter(
                compiler,
                n,
                token,
                script,
                in_block,
                is_fn_body,
                is_cf_block,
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
        let cf_parent = FIX && is_cf_block_parent(token);
        let inline_skip_ok = FIX
            && !self.fixpoint.verify
            && !self.fixpoint.verify_fn_body
            && self.fixpoint.verifying == 0;
        let mut child = n.get_first_child(compiler);
        while let Some(c) = child {
            let next = c.get_next(compiler);
            if inline_skip_ok && child_in_block && !self.has_pending_features {
                let ct = c.get_token(compiler);
                if matches!(ct, Token::FUNCTION | Token::SCRIPT) {
                    self.fixpoint.note_nested_fn();
                    child = next;
                    continue;
                }
                if ct != Token::BLOCK {
                    match self
                        .fixpoint
                        .try_skip_clean_child(compiler, c, ct, script, false, false)
                    {
                        ChildSkip::Skip => {
                            child = next;
                            continue;
                        }
                        ChildSkip::Revisit => {
                            self.visit_node(compiler, c, ct, script);
                            child = next;
                            continue;
                        }
                        ChildSkip::Miss => {}
                    }
                }
            }
            if !child_in_block && token != Token::FUNCTION && !c.has_children(compiler) {
                let ct = c.get_token(compiler);
                if self.skip_leaf[ct as usize & 0xff] != 0 {
                    child = next;
                    continue;
                }
                if ct == Token::NAME && self.name_undefined_only {
                    if let Some(s) = c.string_payload(compiler)
                        && s.as_units().len() == 9
                        && *s == "undefined"
                    {
                        self.visit_node(compiler, c, ct, script);
                    }
                    child = next;
                    continue;
                }
                if !is_scope_exit_token(ct) && !matches!(ct, Token::SCRIPT | Token::FUNCTION) {
                    if FIX {
                        self.fixpoint.note_node(compiler, c, ct);
                    }
                    self.visit_node(compiler, c, ct, script);
                    child = next;
                    continue;
                }
            }
            let child_fn_body = is_fn && next.is_none() && c.is_block(compiler);
            let child_cf_block = cf_parent
                && c.is_block(compiler)
                && c.get_first_child(compiler) != c.get_last_child(compiler);
            if inline_skip_ok
                && (child_fn_body || child_cf_block)
                && !self.has_pending_features
                && self.fixpoint.try_skip_clean_child(
                    compiler,
                    c,
                    Token::BLOCK,
                    script,
                    child_fn_body,
                    child_cf_block,
                ) == ChildSkip::Skip
            {
                child = next;
                continue;
            }
            self.traverse_scope_root::<FIX>(
                compiler,
                scope_node,
                c,
                script,
                child_in_block || child_fn_body || child_cf_block,
                child_fn_body,
                child_cf_block,
            );
            child = next;
        }
        if self.has_pending_features && is_scope_exit_token(token) {
            self.flush_features(compiler, script);
        }
        if FIX
            && let FixpointEntry::Verify(before, mark) = entry
            && !is_fn_body
            && !is_cf_block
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
                FixpointEntry::Record(before) => self.fixpoint_record::<false>(
                    compiler,
                    n,
                    token,
                    script,
                    before,
                    is_fn_body,
                    is_cf_block,
                ),
                FixpointEntry::Verify(before, mark) => {
                    self.fixpoint.verifying -= 1;
                    compiler.statement_side_effects.set_suspended(false);
                    if is_fn_body || is_cf_block || mark & MARK_REVISIT == 0 {
                        let pending_features = self.has_pending_features;
                        self.fixpoint
                            .verify_unchanged(compiler, n, mark, before, pending_features);
                    }
                }
            }
        }
    }

    /// Records whether the visit of the statement (or function body / control-flow `BLOCK`) `n`
    /// that began at `before` changed nothing.
    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn fixpoint_record<const FULL: bool>(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        token: Token,
        script: Option<NodeId>,
        before: FixpointBefore,
        is_fn_body: bool,
        is_cf_block: bool,
    ) {
        let pending_features = self.has_pending_features;
        let fixpoint = &mut self.fixpoint;
        let now = fixpoint.before(compiler);
        let has_nested_fn = now.nested_fn_met != before.nested_fn_met;
        let nested_ok = !has_nested_fn || (FULL && fixpoint.fn_body_skip);
        let (unchanged, revisit) = if is_fn_body {
            // Rust-only (performance divergence): every audited `fixpoint_context_tokens`
            // (RETURN/THROW/LABEL/SWITCH/LET/CONST) only reads up to the enclosing FUNCTION,
            // never outside a function body BLOCK. In a full traversal (`FULL == true`), nested
            // functions were also traversed and covered by `MARK_DEEP`.
            let ok = !pending_features
                && now.change_stamp == before.change_stamp
                && now.reports_made == before.reports_made
                && nested_ok;
            (ok, false)
        } else {
            // Context tokens met: none, or only the statement's own (`token`, met first).
            let own = u64::from(!is_cf_block && fixpoint.is_node_sensitive(compiler, n, token));
            let met = now.sensitive_met - before.sensitive_met;
            let ok = !pending_features
                && now.change_stamp == before.change_stamp
                && now.reports_made == before.reports_made
                && nested_ok
                && (met == 0 || met == own);
            (ok, met != 0)
        };
        let late_clean =
            fixpoint.track_late_clean && now.late_triggers_met == before.late_triggers_met;
        let is_deep = has_nested_fn && FULL;
        fixpoint.record(
            compiler,
            n,
            script,
            unchanged,
            now.normalized_reads == before.normalized_reads,
            revisit,
            late_clean,
            is_deep,
        );
    }

    /// Rust-only (performance divergence): executes a precomputed non-zero candidate `mask` on
    /// `n` without calling `CandidateRules::mask_for_node` on entry; if any optimization mutates
    /// the AST or replaces `n`, recomputes `mask_for_node` for the remaining optimizations.
    #[inline]
    fn visit_node_with_mask(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        initial_token: Token,
        mut candidates: u16,
        current_script: Option<NodeId>,
    ) {
        if candidates == 0 {
            return;
        }
        let Some(rules) = self.candidates else {
            self.visit_node(compiler, n, initial_token, current_script);
            return;
        };
        let mut current_node = n;
        let mut cur_token = initial_token;
        let mut next;
        self.last_script = current_script;
        self.last_node = Some(n);
        loop {
            let i = candidates.trailing_zeros() as usize;
            let stamp_before = compiler.get_change_tracker().get_change_stamp();
            let optim = &mut self.peephole_optimizations[i];
            let result = optim.optimize_subtree_with_token(compiler, current_node, cur_token);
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
            cur_token = token;
            candidates = rules.mask_for_node(
                compiler,
                current_node,
                token,
                self.normalized,
                self.change_times_shown,
                remaining,
            );
            if candidates == 0 {
                return;
            }
        }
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

    #[inline]
    fn visit_node(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        initial_token: Token,
        current_script: Option<NodeId>,
    ) {
        let Some(rules) = self.candidates else {
            let mut current_node = n;
            self.last_script = current_script;
            self.last_node = Some(n);
            for optim in self.peephole_optimizations.iter_mut() {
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
            return;
        };
        let candidates = rules.mask_for_node(
            compiler,
            n,
            initial_token,
            self.normalized,
            self.change_times_shown,
            u16::MAX,
        );
        if candidates != 0 {
            self.visit_node_with_mask(compiler, n, initial_token, candidates, current_script);
        }
    }

    /// Rust-only (performance divergence): scans the AST (or `changed_scopes`) read-only in
    /// parallel across `&Ast` workers to collect an exact-post-order worklist of candidate
    /// `(NodeId, precomputed_mask, descendants)` entries, then applies only those entries serially
    /// on the main thread — avoiding main-thread traversal over clean subtrees, `PeepholeFixpoint`
    /// table writes, and `SyntacticScopeCache::drain_changes`.
    #[allow(clippy::too_many_arguments)]
    fn visit_worklist(
        &mut self,
        compiler: &mut AbstractCompiler,
        candidates: &CandidateRules,
        prescreen: PrescreenRules,
        bits: WorklistBitMap,
        root: NodeId,
        root_chars: usize,
        changed_scopes: Option<&[NodeId]>,
        max_threads: usize,
        verify: bool,
    ) {
        let normalized = self.normalized;
        let token_flags =
            build_prescreen_token_flags(prescreen.flags, normalized, false, &[0; 256]);
        let name_undefined_only = normalized
            && (prescreen.flags & RULES_SUBSTITUTE_ALT) != 0
            && (token_flags[Token::NAME as usize]
                & (TF_SENSITIVE | TF_LATE_TRIGGER | TF_NESTED_SCOPE))
                == 0;
        let ast: &Ast = &compiler.ast;
        let wctx = WorklistCtx {
            ast,
            rules: prescreen.flags,
            normalized,
            name_undefined_only,
            token_flags,
            token_masks: &candidates.tokens,
            bits,
        };

        let mut units: Vec<WorklistUnit> = Vec::new();
        let mut post_visits: Vec<(usize, Option<NodeId>, NodeId)> = Vec::new();
        match changed_scopes {
            None => {
                collect_worklist_full_units(
                    ast,
                    &candidates.tokens,
                    root,
                    root_chars,
                    max_threads,
                    &mut units,
                    &mut post_visits,
                );
            }
            Some(scopes) => {
                collect_worklist_scope_units(
                    ast,
                    &candidates.tokens,
                    scopes,
                    &mut units,
                    &mut post_visits,
                );
            }
        }

        let threads = if verify {
            max_threads.min(units.len()).max(1)
        } else if changed_scopes.is_some() {
            (units.len() / 4).min(max_threads).max(1)
        } else {
            (units.len() / 2).min(max_threads).max(1)
        };
        if units.len() > 1 {
            units.sort_unstable_by_key(|a| std::cmp::Reverse(a.sort_len()));
        }
        let scope_slice = changed_scopes.unwrap_or(&[]);
        let batches = run_scoped_indexed(
            "peephole-worklist",
            threads,
            &units,
            |_, unit| match *unit {
                WorklistUnit::Subtree {
                    node,
                    script,
                    order,
                    ..
                } => {
                    let mut out = Vec::new();
                    collect_worklist_in_subtree::<false>(&wctx, node, true, &mut out);
                    (!out.is_empty()).then_some(WorklistBatch::Flat { order, script, out })
                }
                WorklistUnit::ChildRange {
                    first,
                    count,
                    script,
                    order,
                    stop_at_nested,
                    ..
                } => {
                    let mut out = Vec::new();
                    let mut cur = Some(first);
                    let mut rem = count;
                    if stop_at_nested {
                        while rem > 0
                            && let Some(stmt) = cur
                        {
                            collect_worklist_in_subtree::<true>(&wctx, stmt, false, &mut out);
                            cur = stmt.get_next(wctx.ast);
                            rem -= 1;
                        }
                    } else {
                        while rem > 0
                            && let Some(stmt) = cur
                        {
                            collect_worklist_in_subtree::<false>(&wctx, stmt, false, &mut out);
                            cur = stmt.get_next(wctx.ast);
                            rem -= 1;
                        }
                    }
                    (!out.is_empty()).then_some(WorklistBatch::Flat { order, script, out })
                }
                WorklistUnit::ScopeSubtree {
                    node,
                    script,
                    order,
                    ..
                } => {
                    let mut out = Vec::new();
                    collect_worklist_in_subtree::<true>(&wctx, node, false, &mut out);
                    (!out.is_empty()).then_some(WorklistBatch::Flat { order, script, out })
                }
                WorklistUnit::ScopeBatch { start, end, order } => {
                    let mut scopes_out: Vec<(Option<NodeId>, Vec<WorkItem>)> = Vec::new();
                    for &scope in &scope_slice[start..end] {
                        let mut out = Vec::new();
                        collect_worklist_in_subtree::<true>(&wctx, scope, true, &mut out);
                        if !out.is_empty() {
                            let script = find_enclosing_script(wctx.ast, scope);
                            scopes_out.push((script, out));
                        }
                    }
                    (!scopes_out.is_empty()).then_some(WorklistBatch::Scopes {
                        order,
                        scopes: scopes_out,
                    })
                }
            },
        );

        let mut ordered: Vec<WorklistBatch> = Vec::with_capacity(post_visits.len() + units.len());
        for worker_results in batches {
            for (_, batch) in worker_results {
                ordered.push(batch);
            }
        }
        for (order, script, node) in post_visits {
            ordered.push(WorklistBatch::Post {
                order,
                script,
                node,
            });
        }
        ordered.sort_unstable_by_key(WorklistBatch::order);

        if verify {
            let mut flat: Vec<WorkItem> = Vec::new();
            for batch in ordered {
                match batch {
                    WorklistBatch::Flat { out, .. } => flat.extend(out),
                    WorklistBatch::Scopes { scopes, .. } => {
                        for (_, out) in scopes {
                            flat.extend(out);
                        }
                    }
                    WorklistBatch::Post { node, .. } => {
                        flat.push(WorkItem {
                            node,
                            mask: WORK_HAS_CHILDREN,
                            descendants: u16::MAX,
                        });
                    }
                }
            }
            let mut cursor = 0usize;
            let mut last_mutated_pos = 0usize;
            match changed_scopes {
                None => {
                    self.verify_worklist_full(
                        compiler,
                        root,
                        None,
                        candidates,
                        &flat,
                        &mut cursor,
                        &mut last_mutated_pos,
                    );
                    self.flush_features(compiler, None);
                }
                Some(scopes) => {
                    for &scope in scopes {
                        let script = find_enclosing_script(compiler, scope);
                        self.verify_worklist_scope(
                            compiler,
                            scope,
                            scope,
                            script,
                            candidates,
                            &flat,
                            &mut cursor,
                            &mut last_mutated_pos,
                        );
                        self.flush_features(compiler, script);
                    }
                }
            }
            assert_eq!(
                cursor,
                flat.len(),
                "CLOSURE_RS_PEEPHOLE_WORKLIST=verify: worklist cursor {cursor} != flat.len() {}",
                flat.len()
            );
            return;
        }

        let mut pos = 0usize;
        let mut last_mutated_pos = 0usize;
        let mut prev_script: Option<NodeId> = None;
        let mut total_items = 0u64;
        let mut mutated_parents = 0u64;
        let mut skipped_pre = 0u64;
        for batch in ordered {
            match batch {
                WorklistBatch::Flat { script, out, .. } => {
                    if script != prev_script {
                        if prev_script.is_some() && self.has_pending_features {
                            self.flush_features(compiler, prev_script);
                        }
                        if let Some(s) = script
                            && Platform::is_thread_interrupted()
                        {
                            self.last_script = Some(s);
                            self.last_node = Some(s);
                            panic!("java.lang.InterruptedException");
                        }
                        prev_script = script;
                    }
                    self.execute_worklist_items(
                        compiler,
                        &out,
                        script,
                        &mut pos,
                        &mut last_mutated_pos,
                        &mut total_items,
                        &mut mutated_parents,
                        &mut skipped_pre,
                    );
                }
                WorklistBatch::Scopes { scopes, .. } => {
                    for (script, out) in scopes {
                        if script != prev_script {
                            if prev_script.is_some() && self.has_pending_features {
                                self.flush_features(compiler, prev_script);
                            }
                            if let Some(s) = script
                                && Platform::is_thread_interrupted()
                            {
                                self.last_script = Some(s);
                                self.last_node = Some(s);
                                panic!("java.lang.InterruptedException");
                            }
                            prev_script = script;
                        }
                        self.execute_worklist_items(
                            compiler,
                            &out,
                            script,
                            &mut pos,
                            &mut last_mutated_pos,
                            &mut total_items,
                            &mut mutated_parents,
                            &mut skipped_pre,
                        );
                    }
                }
                WorklistBatch::Post { script, node, .. } => {
                    if script != prev_script {
                        if prev_script.is_some() && self.has_pending_features {
                            self.flush_features(compiler, prev_script);
                        }
                        prev_script = script;
                    }
                    pos += 1;
                    total_items += 1;
                    mutated_parents += 1;
                    let token = node.get_token(compiler);
                    let stamp_before = compiler.get_change_tracker().get_change_stamp();
                    self.visit_node(compiler, node, token, script);
                    if compiler.get_change_tracker().get_change_stamp() != stamp_before {
                        last_mutated_pos = pos;
                    }
                    if self.has_pending_features {
                        self.flush_features(compiler, script);
                    }
                }
            }
        }
        if self.has_pending_features {
            self.flush_features(compiler, prev_script);
        }
        if *FIXPOINT_STATS {
            eprintln!(
                "peephole worklist: {}: items {total_items}, mutated_parents {mutated_parents}, \
                 skipped_pre {skipped_pre}, units {}, threads {threads}",
                if changed_scopes.is_none() {
                    "full traversal"
                } else {
                    "changed scopes"
                },
                units.len(),
            );
        }
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn execute_worklist_items(
        &mut self,
        compiler: &mut AbstractCompiler,
        items: &[WorkItem],
        script: Option<NodeId>,
        pos: &mut usize,
        last_mutated_pos: &mut usize,
        total_items: &mut u64,
        mutated_parents: &mut u64,
        skipped_pre: &mut u64,
    ) {
        *total_items += items.len() as u64;
        for &item in items {
            *pos += 1;
            let has_children = (item.mask & WORK_HAS_CHILDREN) != 0;
            let mask = item.mask & !WORK_HAS_CHILDREN;
            let child_mutated = has_children && {
                let desc = item.descendants as usize;
                desc == u16::MAX as usize || *last_mutated_pos >= *pos - desc
            };
            let node = item.node;
            if !child_mutated {
                if mask == 0 {
                    *skipped_pre += 1;
                    continue;
                }
                let token = node.get_token(compiler);
                let stamp_before = compiler.get_change_tracker().get_change_stamp();
                self.visit_node_with_mask(compiler, node, token, mask, script);
                if compiler.get_change_tracker().get_change_stamp() != stamp_before {
                    *last_mutated_pos = *pos;
                }
            } else {
                *mutated_parents += 1;
                let token = node.get_token(compiler);
                let stamp_before = compiler.get_change_tracker().get_change_stamp();
                self.visit_node(compiler, node, token, script);
                if compiler.get_change_tracker().get_change_stamp() != stamp_before {
                    *last_mutated_pos = *pos;
                }
            }
            if self.has_pending_features {
                self.flush_features(compiler, script);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn verify_worklist_visit_node(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        script: Option<NodeId>,
        candidates: &CandidateRules,
        items: &[WorkItem],
        cursor: &mut usize,
        last_mutated_pos: &mut usize,
    ) {
        let token = n.get_token(compiler);
        if let Some(&item) = items.get(*cursor)
            && item.node == n
        {
            *cursor += 1;
            let pos = *cursor;
            let has_children = (item.mask & WORK_HAS_CHILDREN) != 0;
            let mask = item.mask & !WORK_HAS_CHILDREN;
            let child_mutated = has_children && {
                let desc = item.descendants as usize;
                desc == u16::MAX as usize || *last_mutated_pos >= pos - desc
            };
            if !child_mutated {
                // Verify every optimization bit omitted from `mask` is a true no-op on `n`.
                let full_mask = candidates
                    .tokens
                    .get(token as usize)
                    .copied()
                    .unwrap_or(candidates.unrestricted);
                let mut skipped = full_mask & !mask;
                while skipped != 0 {
                    let i = skipped.trailing_zeros() as usize;
                    skipped &= skipped - 1;
                    let stamp_before = compiler.get_change_tracker().get_change_stamp();
                    let reports_before = compiler.reports_made();
                    let optim = &mut self.peephole_optimizations[i];
                    let res = optim.optimize_subtree_with_token(compiler, n, token);
                    let added_feat = optim.has_new_features();
                    assert!(
                        res == Some(n)
                            && compiler.get_change_tracker().get_change_stamp() == stamp_before
                            && compiler.reports_made() == reports_before
                            && !added_feat,
                        "CLOSURE_RS_PEEPHOLE_WORKLIST=verify: skipped pass {} changed {:?}: {}",
                        optim.get_class_name(),
                        token,
                        n.to_string_tree(compiler)
                    );
                }
                if mask != 0 {
                    let stamp_before = compiler.get_change_tracker().get_change_stamp();
                    self.visit_node_with_mask(compiler, n, token, mask, script);
                    if compiler.get_change_tracker().get_change_stamp() != stamp_before {
                        *last_mutated_pos = pos;
                    }
                }
            } else {
                let stamp_before = compiler.get_change_tracker().get_change_stamp();
                self.visit_node(compiler, n, token, script);
                if compiler.get_change_tracker().get_change_stamp() != stamp_before {
                    *last_mutated_pos = pos;
                }
            }
        } else {
            let stamp_before = compiler.get_change_tracker().get_change_stamp();
            let reports_before = compiler.reports_made();
            let pending_before = self.has_pending_features;
            self.visit_node(compiler, n, token, script);
            assert!(
                compiler.get_change_tracker().get_change_stamp() == stamp_before
                    && compiler.reports_made() == reports_before
                    && self.has_pending_features == pending_before,
                "CLOSURE_RS_PEEPHOLE_WORKLIST=verify: omitted node {:?} changed: {}",
                token,
                n.to_string_tree(compiler)
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn verify_worklist_full(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        current_script: Option<NodeId>,
        candidates: &CandidateRules,
        items: &[WorkItem],
        cursor: &mut usize,
        last_mutated_pos: &mut usize,
    ) {
        let token = n.get_token(compiler);
        let script = if token == Token::SCRIPT {
            Some(n)
        } else {
            current_script
        };
        let mut child = n.get_first_child(compiler);
        while let Some(c) = child {
            let next = c.get_next(compiler);
            self.verify_worklist_full(
                compiler,
                c,
                script,
                candidates,
                items,
                cursor,
                last_mutated_pos,
            );
            child = next;
        }
        if self.has_pending_features && is_scope_exit_token(token) {
            self.flush_features(compiler, script);
        }
        self.verify_worklist_visit_node(
            compiler,
            n,
            script,
            candidates,
            items,
            cursor,
            last_mutated_pos,
        );
        if self.has_pending_features && token == Token::SCRIPT {
            self.flush_features(compiler, script);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn verify_worklist_scope(
        &mut self,
        compiler: &mut AbstractCompiler,
        scope_node: NodeId,
        n: NodeId,
        current_script: Option<NodeId>,
        candidates: &CandidateRules,
        items: &[WorkItem],
        cursor: &mut usize,
        last_mutated_pos: &mut usize,
    ) {
        let token = n.get_token(compiler);
        if n != scope_node && matches!(token, Token::SCRIPT | Token::FUNCTION) {
            return;
        }
        let script = if token == Token::SCRIPT {
            Some(n)
        } else {
            current_script
        };
        let mut child = n.get_first_child(compiler);
        while let Some(c) = child {
            let next = c.get_next(compiler);
            self.verify_worklist_scope(
                compiler,
                scope_node,
                c,
                script,
                candidates,
                items,
                cursor,
                last_mutated_pos,
            );
            child = next;
        }
        if self.has_pending_features && is_scope_exit_token(token) {
            self.flush_features(compiler, script);
        }
        self.verify_worklist_visit_node(
            compiler,
            n,
            script,
            candidates,
            items,
            cursor,
            last_mutated_pos,
        );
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

/// Rust-only (performance divergence): inline `CALL` pre-filter for `PeepholeReplaceKnownMethods`,
/// shared by `CandidateRules::mask_for_node` and parallel prescreening (`node_may_change`).
#[inline]
fn is_known_methods_call_candidate(
    ast: &Ast,
    call: NodeId,
    target: NodeId,
    normalized: bool,
    late: bool,
) -> bool {
    match target.get_token(ast) {
        Token::GETPROP => {
            let Some(prop) = target.string_payload(ast) else {
                return true;
            };
            let Some(recv) = target.get_first_child(ast) else {
                return true;
            };
            if is_slice_like_method(prop) {
                if recv.is_string_lit(ast) {
                    return true;
                }
                if !call.has_x_children(ast, 3) {
                    return false;
                }
                if let Some(arg1) = target.get_next(ast)
                    && let Some(arg2) = arg1.get_next(ast)
                    && (is_arith_operand_unknown(ast, arg1) || is_arith_operand_unknown(ast, arg2))
                {
                    return false;
                }
                return true;
            }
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
                            b'g' => late && *recv_name == "goog" && *prop == "weakUsage",
                            b'A' if normalized && *recv_name == "Array" => {
                                if *prop == "of" {
                                    true
                                } else if *prop == "isArray" {
                                    let Some(arg1) = target.get_next(ast) else {
                                        return true;
                                    };
                                    arg1.get_next(ast).is_none() && !is_opaque_expr(ast, arg1)
                                } else {
                                    false
                                }
                            }
                            b'M' if normalized
                                && *recv_name == "Math"
                                && is_known_math_method(prop) =>
                            {
                                let mut arg = target.get_next(ast);
                                while let Some(a) = arg {
                                    if is_arith_operand_unknown(ast, a) {
                                        return false;
                                    }
                                    arg = a.get_next(ast);
                                }
                                true
                            }
                            b'N' if normalized
                                && *recv_name == "Number"
                                && is_known_number_method(prop) =>
                            {
                                if *prop == "parseInt" || *prop == "parseFloat" {
                                    target.get_next(ast).is_some_and(|a| {
                                        a.is_string_lit(ast)
                                            || NodeUtil::is_numeric_literal(ast, Some(a))
                                    })
                                } else {
                                    target.get_next(ast).is_some_and(|a| {
                                        a.get_next(ast).is_none()
                                            && !is_arith_operand_unknown(ast, a)
                                    })
                                }
                            }
                            b'S' if normalized
                                && *recv_name == "String"
                                && *prop == "fromCharCode" =>
                            {
                                let mut arg = target.get_next(ast);
                                while let Some(a) = arg {
                                    if !NodeUtil::is_numeric_literal(ast, Some(a)) {
                                        return false;
                                    }
                                    arg = a.get_next(ast);
                                }
                                true
                            }
                            _ => false,
                        }
                    }
                    None => true,
                },
                _ => false,
            }
        }
        Token::NAME => match target.string_payload(ast) {
            Some(name) => {
                let u = name.as_units();
                if u.is_empty() {
                    return false;
                }
                match u[0] as u8 {
                    b'p' => {
                        normalized
                            && (*name == "parseInt" || *name == "parseFloat")
                            && target.get_next(ast).is_some_and(|a| {
                                a.is_string_lit(ast) || NodeUtil::is_numeric_literal(ast, Some(a))
                            })
                    }
                    b'g' => late && *name == "goog$weakUsage",
                    _ => false,
                }
            }
            None => true,
        },
        _ => false,
    }
}

/// Rust-only (performance divergence): inline `CALL` pre-filter for
/// `PeepholeSubstituteAlternateSyntax`, shared by `CandidateRules::mask_for_node` and
/// `node_may_change`.
#[inline]
fn is_sub_alt_call_candidate(ast: &Ast, target: NodeId, normalized: bool) -> bool {
    match target.get_token(ast) {
        Token::CALL => true,
        Token::NAME => match target.string_payload(ast) {
            Some(name) => {
                let u = name.as_units();
                if u.is_empty() {
                    return false;
                }
                match u[0] as u8 {
                    b'O' => normalized && *name == "Object" && target.get_next(ast).is_none(),
                    b'A' => {
                        normalized
                            && *name == "Array"
                            && match target.get_next(ast) {
                                None => true,
                                Some(a) if a.get_next(ast).is_some() => true,
                                Some(a) => {
                                    matches!(a.get_token(ast), Token::STRINGLIT | Token::ARRAYLIT)
                                        || (a.is_number(ast) && a.get_double(ast) == 0.0)
                                }
                            }
                    }
                    b'B' => {
                        *name == "Boolean"
                            && target
                                .get_next(ast)
                                .is_some_and(|a| a.get_next(ast).is_none())
                    }
                    b'S' => {
                        *name == "String"
                            && target.get_next(ast).is_some_and(|a| {
                                a.get_next(ast).is_none() && NodeUtil::is_immutable_value(ast, a)
                            })
                    }
                    _ => false,
                }
            }
            None => true,
        },
        _ => false,
    }
}

#[inline]
fn is_prop_assign_to_name_fast(ast: &Ast, n: NodeId) -> bool {
    NodeUtil::is_expr_assign(ast, n)
        && n.get_first_first_child(ast).is_some_and(|lhs| {
            NodeUtil::is_normal_get(ast, lhs)
                && lhs.get_first_child(ast).is_some_and(|obj| obj.is_name(ast))
        })
}

#[inline]
fn is_fusable_last_stmt(ast: &Ast, last: NodeId) -> bool {
    match last.get_token(ast) {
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
    }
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

/// Rust-only (performance divergence): `CLOSURE_RS_PEEPHOLE_WORKLIST=off` disables the parallel
/// exact-post-order candidate worklist (`visit_worklist`); `=verify` runs it on every pass and
/// asserts every omitted node and omitted pass bit makes zero changes in exact post-order.
/// Automatically yields to `FixpointMode::Verify` / `PrescreenMode::Verify` / `FnBodySkipMode::Verify`
/// when `CLOSURE_RS_PEEPHOLE_WORKLIST` is unset so those verification toggles still exercise their
/// respective fallback paths.
#[derive(Clone, Copy, PartialEq, Eq)]
enum WorklistMode {
    Off,
    On,
    Verify,
}

static WORKLIST_MODE: LazyLock<WorklistMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_PEEPHOLE_WORKLIST").as_deref() {
            Ok("off") => WorklistMode::Off,
            Ok("verify") => WorklistMode::Verify,
            _ if *FIXPOINT_MODE == FixpointMode::Verify
                || *PRESCREEN_MODE == PrescreenMode::Verify
                || *FN_BODY_SKIP_MODE == FnBodySkipMode::Verify =>
            {
                WorklistMode::Off
            }
            _ => WorklistMode::On,
        },
    );

/// Bit 15 of `WorkItem::mask` marks an ancestor node that has at least one emitted descendant.
const WORK_HAS_CHILDREN: u16 = 1 << 15;
const MAX_WORKLIST_OPS: usize = 15;
/// Minimum number of changed scopes to launch parallel `visit_worklist` in `On` mode.
const WORKLIST_MIN_CHANGED_SCOPES: usize = 32;
/// Changed-scope chunk size for parallel `visit_worklist` work stealing.
const WORKLIST_SCOPE_CHUNK: usize = 16;

#[derive(Clone, Copy)]
struct WorklistBitMap {
    remove_dead: u16,
    min_cond: u16,
    sub_alt_early: u16,
    sub_alt_late: u16,
    known_methods: u16,
    fold_const_early: u16,
    fold_const_late: u16,
    collect_prop: u16,
    min_exit: u16,
    stmt_fusion: u16,
    exploit_assigns: u16,
    opt_let_const: u16,
}

impl WorklistBitMap {
    fn new(optimizations: &[PeepholeOp]) -> Option<Self> {
        if optimizations.is_empty() || optimizations.len() > MAX_WORKLIST_OPS {
            return None;
        }
        let mut bits = Self {
            remove_dead: 0,
            min_cond: 0,
            sub_alt_early: 0,
            sub_alt_late: 0,
            known_methods: 0,
            fold_const_early: 0,
            fold_const_late: 0,
            collect_prop: 0,
            min_exit: 0,
            stmt_fusion: 0,
            exploit_assigns: 0,
            opt_let_const: 0,
        };
        for (i, optim) in optimizations.iter().enumerate() {
            let bit = 1u16 << i;
            let tokens = optim.candidate_tokens()?;
            match optim {
                PeepholeOp::RemoveDeadCode(_) => bits.remove_dead |= bit,
                PeepholeOp::MinimizeConditions(_) => bits.min_cond |= bit,
                PeepholeOp::SubstituteAlternateSyntax(op) => {
                    if op.is_late() {
                        bits.sub_alt_late |= bit;
                    } else {
                        bits.sub_alt_early |= bit;
                    }
                }
                PeepholeOp::ReplaceKnownMethods(_) => bits.known_methods |= bit,
                PeepholeOp::FoldConstants(op) => {
                    if op.is_late() {
                        bits.fold_const_late |= bit;
                    } else {
                        bits.fold_const_early |= bit;
                    }
                }
                PeepholeOp::CollectPropertyAssignments(_) => bits.collect_prop |= bit,
                PeepholeOp::MinimizeExitPoints(_) => bits.min_exit |= bit,
                PeepholeOp::StatementFusion(_) => bits.stmt_fusion |= bit,
                PeepholeOp::ExploitAssigns(_) => bits.exploit_assigns |= bit,
                PeepholeOp::Custom(_) => match optim.get_class_name() {
                    CLASS_OPTIMIZE_LET_AND_CONST => bits.opt_let_const |= bit,
                    CLASS_J2CL_EQUALITY | CLASS_J2CL_STRING_VALUE_OF | CLASS_J2CL_UNDEFINED
                        if tokens.is_empty() => {}
                    _ => return None,
                },
            }
        }
        Some(bits)
    }

    #[inline]
    fn from_prescreen_flags(rules: u16) -> Self {
        Self {
            remove_dead: rules & RULE_REMOVE_DEAD_CODE,
            min_cond: rules & RULE_MINIMIZE_CONDITIONS,
            sub_alt_early: rules & RULE_SUBSTITUTE_ALT_EARLY,
            sub_alt_late: rules & RULE_SUBSTITUTE_ALT_LATE,
            known_methods: rules & RULE_REPLACE_KNOWN_METHODS,
            fold_const_early: rules & RULE_FOLD_CONSTANTS_EARLY,
            fold_const_late: rules & RULE_FOLD_CONSTANTS_LATE,
            collect_prop: rules & RULE_COLLECT_PROP_ASSIGNS,
            min_exit: rules & RULE_MINIMIZE_EXIT_POINTS,
            stmt_fusion: rules & RULE_STATEMENT_FUSION,
            exploit_assigns: rules & RULE_EXPLOIT_ASSIGNS,
            opt_let_const: rules & RULE_OPTIMIZE_LET_CONST,
        }
    }

    #[inline]
    fn sub_alt(self) -> u16 {
        self.sub_alt_early | self.sub_alt_late
    }

    #[inline]
    fn fold_const(self) -> u16 {
        self.fold_const_early | self.fold_const_late
    }
}

#[derive(Clone, Copy)]
struct WorkItem {
    node: NodeId,
    mask: u16,
    descendants: u16,
}

enum WorklistUnit {
    Subtree {
        node: NodeId,
        script: Option<NodeId>,
        order: usize,
        sort_len: i32,
    },
    ChildRange {
        first: NodeId,
        count: usize,
        script: Option<NodeId>,
        order: usize,
        sort_len: i32,
        stop_at_nested: bool,
    },
    ScopeSubtree {
        node: NodeId,
        script: Option<NodeId>,
        order: usize,
        sort_len: i32,
    },
    ScopeBatch {
        start: usize,
        end: usize,
        order: usize,
    },
}

impl WorklistUnit {
    #[inline]
    fn sort_len(&self) -> i32 {
        match *self {
            Self::Subtree { sort_len, .. }
            | Self::ChildRange { sort_len, .. }
            | Self::ScopeSubtree { sort_len, .. } => sort_len,
            Self::ScopeBatch { start, end, .. } => ((end - start) as i32) * 1024,
        }
    }
}

enum WorklistBatch {
    Flat {
        order: usize,
        script: Option<NodeId>,
        out: Vec<WorkItem>,
    },
    Scopes {
        order: usize,
        scopes: Vec<(Option<NodeId>, Vec<WorkItem>)>,
    },
    Post {
        order: usize,
        script: Option<NodeId>,
        node: NodeId,
    },
}

impl WorklistBatch {
    #[inline]
    fn order(&self) -> usize {
        match *self {
            Self::Flat { order, .. } | Self::Scopes { order, .. } | Self::Post { order, .. } => {
                order
            }
        }
    }
}

struct WorklistCtx<'a> {
    ast: &'a Ast,
    rules: u16,
    normalized: bool,
    name_undefined_only: bool,
    token_flags: [u8; 256],
    token_masks: &'a [u16; Token::PLACEHOLDER3 as usize + 1],
    bits: WorklistBitMap,
}

/// Returns `true` iff `stmt` contains a large function body that should be split across parallel
/// `visit_worklist` workers (mirroring `collect_large_iife_bodies` without allocating).
fn stmt_has_splittable_iife_body(ast: &Ast, stmt: NodeId, nested: bool) -> bool {
    let expr = match stmt.get_token(ast) {
        Token::FUNCTION => return is_large_fn_body(ast, stmt, nested).is_some(),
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
        return is_large_fn_body(ast, expr, nested).is_some();
    }
    if !expr.is_call(ast) {
        return false;
    }
    let Some(callee) = expr.get_first_child(ast) else {
        return false;
    };
    if callee_iife_function(ast, callee).is_some_and(|f| is_large_fn_body(ast, f, nested).is_some())
    {
        return true;
    }
    let mut arg = callee.get_next(ast);
    while let Some(a) = arg {
        if a.is_function(ast) && is_large_fn_body(ast, a, nested).is_some() {
            return true;
        }
        arg = a.get_next(ast);
    }
    false
}

/// Splits a statement/expression wrapper around one or more large function bodies into worklist
/// units and `post_visits` in **exact DFS post-order**.
#[allow(clippy::too_many_arguments)]
fn push_worklist_split_node(
    ast: &Ast,
    token_masks: &[u16; Token::PLACEHOLDER3 as usize + 1],
    node: NodeId,
    script: Option<NodeId>,
    depth: u8,
    order: &mut usize,
    units: &mut Vec<WorklistUnit>,
    post_visits: &mut Vec<(usize, Option<NodeId>, NodeId)>,
) {
    let tok = node.get_token(ast);
    let mut child = node.get_first_child(ast);
    while let Some(c) = child {
        let next = c.get_next(ast);
        let ct = c.get_token(ast);
        if tok == Token::FUNCTION && next.is_none() && ct == Token::BLOCK && c.has_children(ast) {
            push_worklist_container_units(
                ast,
                token_masks,
                c,
                script,
                false,
                depth,
                order,
                units,
                post_visits,
            );
        } else if depth < 8
            && c.has_children(ast)
            && ((ct == Token::FUNCTION && is_large_fn_body(ast, c, depth > 0).is_some())
                || (matches!(
                    ct,
                    Token::CALL
                        | Token::GETPROP
                        | Token::ASSIGN
                        | Token::NOT
                        | Token::POS
                        | Token::NEG
                        | Token::VOID
                        | Token::BITNOT
                        | Token::NAME
                ) && (c.get_length(ast) <= 0
                    || c.get_length(ast) >= LARGE_IIFE_SPLIT_CHARS as i32)))
        {
            push_worklist_split_node(
                ast,
                token_masks,
                c,
                script,
                depth + 1,
                order,
                units,
                post_visits,
            );
        } else {
            units.push(WorklistUnit::Subtree {
                node: c,
                script,
                order: *order,
                sort_len: c.get_length(ast).max(1),
            });
            *order += 1;
        }
        child = next;
    }
    if token_masks.get(tok as usize).copied().unwrap_or(1) != 0 {
        post_visits.push((*order, script, node));
        *order += 1;
    }
}

#[allow(clippy::too_many_arguments)]
fn push_worklist_container_units(
    ast: &Ast,
    token_masks: &[u16; Token::PLACEHOLDER3 as usize + 1],
    container: NodeId,
    script: Option<NodeId>,
    stop_at_nested: bool,
    depth: u8,
    order: &mut usize,
    units: &mut Vec<WorklistUnit>,
    post_visits: &mut Vec<(usize, Option<NodeId>, NodeId)>,
) {
    let mut chunk_first: Option<NodeId> = None;
    let mut chunk_count = 0usize;
    let flush = |first: &mut Option<NodeId>,
                 count: &mut usize,
                 order: &mut usize,
                 units: &mut Vec<WorklistUnit>| {
        if let Some(f) = first.take() {
            units.push(WorklistUnit::ChildRange {
                first: f,
                count: *count,
                script,
                order: *order,
                sort_len: (*count as i32) * 1024,
                stop_at_nested,
            });
            *order += 1;
            *count = 0;
        }
    };
    let nested = depth > 0;
    let mut cur = container.get_first_child(ast);
    while let Some(stmt) = cur {
        let next = stmt.get_next(ast);
        if !stop_at_nested && depth < 8 {
            let tok = stmt.get_token(ast);
            if matches!(
                tok,
                Token::FUNCTION
                    | Token::EXPR_RESULT
                    | Token::RETURN
                    | Token::VAR
                    | Token::LET
                    | Token::CONST
            ) {
                let len = if tok == Token::EXPR_RESULT {
                    stmt.get_first_child(ast).map_or(0, |e| e.get_length(ast))
                } else {
                    stmt.get_length(ast)
                };
                if ((!nested && len <= 0) || len >= LARGE_IIFE_SPLIT_CHARS as i32)
                    && stmt_has_splittable_iife_body(ast, stmt, nested)
                {
                    flush(&mut chunk_first, &mut chunk_count, order, units);
                    push_worklist_split_node(
                        ast,
                        token_masks,
                        stmt,
                        script,
                        depth + 1,
                        order,
                        units,
                        post_visits,
                    );
                    cur = next;
                    continue;
                }
            }
        }
        if chunk_first.is_none() {
            chunk_first = Some(stmt);
        }
        chunk_count += 1;
        if chunk_count >= PRESCREEN_STMT_CHUNK {
            flush(&mut chunk_first, &mut chunk_count, order, units);
        }
        cur = next;
    }
    flush(&mut chunk_first, &mut chunk_count, order, units);
    let c_tok = container.get_token(ast);
    if token_masks.get(c_tok as usize).copied().unwrap_or(1) != 0 {
        post_visits.push((*order, script, container));
        *order += 1;
    }
}

fn collect_worklist_full_units(
    ast: &Ast,
    token_masks: &[u16; Token::PLACEHOLDER3 as usize + 1],
    root: NodeId,
    root_chars: usize,
    max_threads: usize,
    units: &mut Vec<WorklistUnit>,
    post_visits: &mut Vec<(usize, Option<NodeId>, NodeId)>,
) {
    let mut order = 0usize;
    if is_statement_container(root.get_token(ast)) {
        let script = root.is_script(ast).then_some(root);
        push_worklist_container_units(
            ast,
            token_masks,
            root,
            script,
            false,
            0,
            &mut order,
            units,
            post_visits,
        );
        return;
    }
    if !root.is_root(ast) {
        units.push(WorklistUnit::Subtree {
            node: root,
            script: None,
            order: 0,
            sort_len: root.get_length(ast).max(1),
        });
        return;
    }
    let multi_script = root
        .get_first_child(ast)
        .is_some_and(|first| first.get_next(ast).is_some());
    let whole_script_max = (root_chars / (max_threads.max(1) * 4))
        .clamp(PRESCREEN_WHOLE_SCRIPT_MAX_CHARS as usize, 512_000)
        as i32;
    let mut child = root.get_first_child(ast);
    while let Some(c) = child {
        let script = c.is_script(ast).then_some(c);
        let ct = c.get_token(ast);
        if is_statement_container(ct) {
            let len = c.get_length(ast);
            if multi_script && len > 0 && len < whole_script_max {
                if c.has_children(ast) || token_masks.get(ct as usize).copied().unwrap_or(1) != 0 {
                    units.push(WorklistUnit::Subtree {
                        node: c,
                        script,
                        order,
                        sort_len: len,
                    });
                    order += 1;
                }
            } else {
                push_worklist_container_units(
                    ast,
                    token_masks,
                    c,
                    script,
                    false,
                    0,
                    &mut order,
                    units,
                    post_visits,
                );
            }
        } else {
            units.push(WorklistUnit::Subtree {
                node: c,
                script,
                order,
                sort_len: c.get_length(ast).max(1),
            });
            order += 1;
        }
        child = c.get_next(ast);
    }
}

fn collect_worklist_scope_units(
    ast: &Ast,
    token_masks: &[u16; Token::PLACEHOLDER3 as usize + 1],
    nodes: &[NodeId],
    units: &mut Vec<WorklistUnit>,
    post_visits: &mut Vec<(usize, Option<NodeId>, NodeId)>,
) {
    let mut order = 0usize;
    let large_batch = nodes.len() >= 128;
    let mut batch_start = 0usize;
    let push_batches =
        |mut s: usize, e: usize, order: &mut usize, units: &mut Vec<WorklistUnit>| {
            while s < e {
                let next = (s + WORKLIST_SCOPE_CHUNK).min(e);
                units.push(WorklistUnit::ScopeBatch {
                    start: s,
                    end: next,
                    order: *order,
                });
                *order += 1;
                s = next;
            }
        };
    let mut i = 0usize;
    while i < nodes.len() {
        let scope_node = nodes[i];
        let is_fn = scope_node.is_function(ast);
        let len = scope_node.get_length(ast);
        let maybe_split = if large_batch {
            len >= 128_000
        } else {
            !is_fn || len <= 0 || len >= 16_384
        };
        let split_body = if maybe_split {
            let body = if is_fn {
                scope_node.get_last_child(ast).filter(|b| b.is_block(ast))
            } else if is_statement_container(scope_node.get_token(ast)) {
                Some(scope_node)
            } else {
                None
            };
            body.filter(|&b| {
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
            })
        } else {
            None
        };
        if let Some(body) = split_body {
            if batch_start < i {
                push_batches(batch_start, i, &mut order, units);
            }
            let script = find_enclosing_script(ast, scope_node);
            if is_fn {
                let mut c = scope_node.get_first_child(ast);
                while let Some(ch) = c {
                    if ch == body {
                        push_worklist_container_units(
                            ast,
                            token_masks,
                            body,
                            script,
                            true,
                            0,
                            &mut order,
                            units,
                            post_visits,
                        );
                    } else if ch.has_children(ast)
                        || token_masks
                            .get(ch.get_token(ast) as usize)
                            .copied()
                            .unwrap_or(1)
                            != 0
                    {
                        units.push(WorklistUnit::ScopeSubtree {
                            node: ch,
                            script,
                            order,
                            sort_len: ch.get_length(ast).max(1),
                        });
                        order += 1;
                    }
                    c = ch.get_next(ast);
                }
            } else {
                push_worklist_container_units(
                    ast,
                    token_masks,
                    body,
                    script,
                    true,
                    0,
                    &mut order,
                    units,
                    post_visits,
                );
            }
            i += 1;
            batch_start = i;
        } else {
            i += 1;
        }
    }
    if batch_start < nodes.len() {
        push_batches(batch_start, nodes.len(), &mut order, units);
    }
}

/// Returns `true` iff `CALL`'s unmutated `target` could match any `CALL` optimization when an
/// argument mutates (`defineProperties`, `PeepholeReplaceKnownMethods`,
/// `PeepholeSubstituteAlternateSyntax`).
#[inline]
fn call_target_may_match_any_pass(ast: &Ast, target: NodeId, rules: u16, normalized: bool) -> bool {
    match target.get_token(ast) {
        Token::NAME => {
            let Some(name) = target.string_payload(ast) else {
                return true;
            };
            let u = name.as_units();
            if u.is_empty() {
                return false;
            }
            match u[0] as u8 {
                b'O' => (rules & RULES_SUBSTITUTE_ALT) != 0 && normalized && *name == "Object",
                b'A' => (rules & RULES_SUBSTITUTE_ALT) != 0 && normalized && *name == "Array",
                b'B' => (rules & RULES_SUBSTITUTE_ALT) != 0 && *name == "Boolean",
                b'S' => (rules & RULES_SUBSTITUTE_ALT) != 0 && *name == "String",
                b'p' => {
                    (rules & RULE_REPLACE_KNOWN_METHODS) != 0
                        && normalized
                        && (*name == "parseInt" || *name == "parseFloat")
                }
                b'g' => (rules & RULE_REPLACE_KNOWN_METHODS_LATE) != 0 && *name == "goog$weakUsage",
                _ => false,
            }
        }
        Token::GETPROP => {
            let Some(prop) = target.string_payload(ast) else {
                return true;
            };
            if (rules & RULES_FOLD_CONSTANTS) != 0
                && prop.as_units().len() == 16
                && *prop == "defineProperties"
            {
                return true;
            }
            if (rules & RULE_REPLACE_KNOWN_METHODS) == 0 {
                return false;
            }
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
                Token::NAME => recv.string_payload(ast).is_none_or(|r| {
                    let u = r.as_units();
                    if u.is_empty() {
                        return false;
                    }
                    match u[0] as u8 {
                        b'g' => {
                            (rules & RULE_REPLACE_KNOWN_METHODS_LATE) != 0
                                && *r == "goog"
                                && *prop == "weakUsage"
                        }
                        b'A' => {
                            normalized && *r == "Array" && (*prop == "of" || *prop == "isArray")
                        }
                        b'M' => normalized && *r == "Math" && is_known_math_method(prop),
                        b'N' => normalized && *r == "Number" && is_known_number_method(prop),
                        b'S' => normalized && *r == "String" && *prop == "fromCharCode",
                        _ => false,
                    }
                }),
                _ => false,
            }
        }
        Token::CALL => (rules & RULES_SUBSTITUTE_ALT) != 0,
        _ => false,
    }
}

const EMIT_ANY: u8 = 1 << 0;
const EMIT_SELF: u8 = 1 << 1;

/// Returns `true` iff `next` is a conditional statement/expression targeted by
/// `PeepholeRemoveDeadCode::try_optimize_conditional_after_assign`.
#[inline]
fn next_is_conditional_after_assign_target(ast: &Ast, next: Option<NodeId>) -> bool {
    let Some(nx) = next else {
        return false;
    };
    match nx.get_token(ast) {
        Token::IF => true,
        Token::EXPR_RESULT => nx.get_first_child(ast).is_some_and(|e| {
            matches!(
                e.get_token(ast),
                Token::HOOK | Token::AND | Token::OR | Token::COALESCE
            )
        }),
        _ => false,
    }
}

/// Returns `true` iff an expression `expr` whose own root had `(emit & EMIT_SELF) == 0` is
/// guaranteed to remain side-effectful and at fixed point for `PeepholeRemoveDeadCode` even if
/// descendants strictly inside `expr` mutate.
#[inline]
fn expr_stays_side_effectful_on_desc_mutation(ast: &Ast, expr: NodeId) -> bool {
    match expr.get_token(ast) {
        Token::ASSIGN
        | Token::ASSIGN_BITOR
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
        | Token::ASSIGN_MOD
        | Token::ASSIGN_OR
        | Token::ASSIGN_AND
        | Token::ASSIGN_COALESCE => assign_target_definitely_has_side_effects(ast, expr),
        Token::CALL | Token::OPTCHAIN_CALL | Token::TAGGED_TEMPLATELIT => {
            let se_flags = expr.get_side_effect_flags(ast);
            (se_flags & !SideEffectFlags::MUTATES_ARGUMENTS) != SideEffectFlags::NO_SIDE_EFFECTS
                && call_definitely_has_side_effects(ast, expr)
        }
        Token::NEW => {
            let se_flags = expr.get_side_effect_flags(ast);
            (se_flags & !SideEffectFlags::MUTATES_ARGUMENTS) != SideEffectFlags::NO_SIDE_EFFECTS
                && new_definitely_has_side_effects(ast, expr)
        }
        Token::INC
        | Token::DEC
        | Token::DELPROP
        | Token::AWAIT
        | Token::YIELD
        | Token::THROW
        | Token::DYNAMIC_IMPORT => true,
        _ => false,
    }
}

/// Returns `true` iff an unemitted statement `stmt` (`(emit & EMIT_SELF) == 0`) is guaranteed to
/// keep `AstAnalyzer::may_have_side_effects(stmt) == true` even if descendants strictly inside it
/// mutate.
fn stmt_stays_side_effectful_on_desc_mutation(ast: &Ast, stmt: NodeId, depth: u8) -> bool {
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
        Token::SWITCH => stmt
            .get_second_child(ast)
            .is_some_and(|sb| sb.is_switch_body(ast)),
        Token::EXPR_RESULT => stmt
            .get_first_child(ast)
            .is_some_and(|e| expr_stays_side_effectful_on_desc_mutation(ast, e)),
        Token::TRY if depth > 0 => {
            let Some(try_block) = stmt.get_first_child(ast) else {
                return false;
            };
            if let Some(catch_block) = try_block.get_next(ast) {
                if catch_block.has_children(ast) {
                    return true;
                }
                if let Some(finally_block) = catch_block.get_next(ast)
                    && stmt_stays_side_effectful_on_desc_mutation(ast, finally_block, depth - 1)
                {
                    return true;
                }
            }
            stmt_stays_side_effectful_on_desc_mutation(ast, try_block, depth - 1)
        }
        Token::BLOCK if depth > 0 => {
            let mut c = stmt.get_first_child(ast);
            while let Some(child) = c {
                if stmt_stays_side_effectful_on_desc_mutation(ast, child, depth - 1) {
                    return true;
                }
                c = child.get_next(ast);
            }
            false
        }
        Token::IF if depth > 0 => {
            let Some(cond) = stmt.get_first_child(ast) else {
                return false;
            };
            let Some(then_body) = cond.get_next(ast) else {
                return false;
            };
            if stmt_stays_side_effectful_on_desc_mutation(ast, then_body, depth - 1) {
                return true;
            }
            then_body
                .get_next(ast)
                .is_some_and(|eb| stmt_stays_side_effectful_on_desc_mutation(ast, eb, depth - 1))
        }
        _ => false,
    }
}

/// Returns `true` iff two unemitted `BLOCK`s (`(emit & EMIT_SELF) == 0`) have last statements
/// whose tokens (or `EXPR_RESULT` expression tokens / assigned LHS names) cannot become equal
/// after mutations strictly inside their descendants.
#[inline]
fn branch_last_stmts_cannot_become_equal(ast: &Ast, then_b: NodeId, else_b: NodeId) -> bool {
    let (Some(lt), Some(lf)) = (then_b.get_last_child(ast), else_b.get_last_child(ast)) else {
        return true;
    };
    let tt = lt.get_token(ast);
    let tf = lf.get_token(ast);
    if tt != tf {
        return true;
    }
    if tt == Token::EXPR_RESULT
        && let (Some(et), Some(ef)) = (lt.get_first_child(ast), lf.get_first_child(ast))
    {
        let ett = et.get_token(ast);
        let etf = ef.get_token(ast);
        if ett != etf {
            return true;
        }
        if ett == Token::ASSIGN
            && let (Some(lhs_t), Some(lhs_f)) = (et.get_first_child(ast), ef.get_first_child(ast))
        {
            if lhs_t.get_token(ast) != lhs_f.get_token(ast) {
                return true;
            }
            if matches!(lhs_t.get_token(ast), Token::NAME | Token::GETPROP)
                && lhs_t.string_payload(ast) != lhs_f.string_payload(ast)
            {
                return true;
            }
        }
    }
    false
}

/// Returns `true` iff neither `n`'s direct follow nor its enclosing break-target follow has
/// token `token` (guaranteed unaffected by mutations strictly inside `n`, because follow nodes
/// lie strictly after `n` in post-order).
#[inline]
fn exit_has_no_same_token_follow(ast: &Ast, n: NodeId, token: Token) -> bool {
    let follow = skip_finally_nodes_ast(ast, ControlFlowAnalysis::compute_follow_node(ast, n));
    if let Some(f) = follow
        && f.get_token(ast) == token
    {
        return false;
    }
    let mut break_target = n;
    while !ControlFlowAnalysis::is_break_target(ast, break_target, None) {
        if break_target.is_function(ast) || break_target.is_script(ast) {
            return true;
        }
        let Some(p) = break_target.get_parent(ast) else {
            return false;
        };
        break_target = p;
    }
    let bt_follow = skip_finally_nodes_ast(
        ast,
        ControlFlowAnalysis::compute_follow_node(ast, break_target),
    );
    !bt_follow.is_some_and(|f| f.get_token(ast) == token)
}

/// Returns `true` iff an unemitted direct child statement `c` of a `BLOCK` (whose own node/token
/// cannot change, only descendants strictly inside `c` may mutate) is mathematically guaranteed
/// NOT to alter the applicability of any `BLOCK`-level peephole pass on the enclosing `BLOCK`.
#[inline]
fn unemitted_stmt_cannot_affect_block(
    ast: &Ast,
    bits: &WorklistBitMap,
    prev_is_single_return_if: bool,
    c: NodeId,
    next: Option<NodeId>,
) -> bool {
    if bits.exploit_assigns != 0 {
        return false;
    }
    match c.get_token(ast) {
        Token::FUNCTION => true,
        Token::THROW => true,
        Token::RETURN => c.has_children(ast) && (bits.min_cond == 0 || !prev_is_single_return_if),
        Token::VAR => {
            !next_is_conditional_after_assign_target(ast, next)
                && (bits.collect_prop == 0
                    || !next.is_some_and(|nx| is_prop_assign_to_name_fast(ast, nx)))
        }
        Token::LET | Token::CONST if bits.opt_let_const == 0 => {
            !next_is_conditional_after_assign_target(ast, next)
                && (bits.collect_prop == 0
                    || !next.is_some_and(|nx| is_prop_assign_to_name_fast(ast, nx)))
        }
        Token::EXPR_RESULT => {
            !next_is_conditional_after_assign_target(ast, next)
                && (bits.collect_prop == 0
                    || (!is_prop_assign_to_name_fast(ast, c)
                        && !next.is_some_and(|nx| is_prop_assign_to_name_fast(ast, nx))))
        }
        Token::IF => {
            let rdc_ok =
                bits.remove_dead == 0 || stmt_stays_side_effectful_on_desc_mutation(ast, c, 2);
            let min_cond_ok = bits.min_cond == 0
                || (!prev_is_single_return_if
                    && (c.has_x_children(ast, 3)
                        || !c
                            .get_second_child(ast)
                            .is_some_and(|tb| is_single_return_block(ast, tb))
                        || !next.is_some_and(|nx| nx.is_if(ast) || nx.is_return(ast))));
            rdc_ok && min_cond_ok
        }
        Token::FOR | Token::WHILE | Token::DO | Token::FOR_OF | Token::FOR_AWAIT_OF => true,
        Token::FOR_IN | Token::LABEL => bits.stmt_fusion == 0 || next.is_some(),
        Token::CLASS => bits.remove_dead == 0 || NodeUtil::is_class_declaration(ast, c),
        Token::SWITCH => bits.remove_dead == 0 || next.is_none(),
        Token::TRY => {
            bits.remove_dead == 0
                || (next.is_none() && stmt_stays_side_effectful_on_desc_mutation(ast, c, 2))
        }
        _ => false,
    }
}

/// Rust-only (performance divergence): scans `n` read-only in exact post-order, pushing only
/// candidate `WorkItem`s (and ancestors whose emitted descendants may affect them) into `out`.
/// Returns a bitmask of `EMIT_ANY` (at least one `WorkItem` pushed in this subtree) and
/// `EMIT_SELF` (`n` itself was pushed as a `WorkItem`, meaning `n`'s root token/node may change).
fn collect_worklist_in_subtree<const STOP_AT_NESTED_SCOPE: bool>(
    ctx: &WorklistCtx<'_>,
    n: NodeId,
    enter_root: bool,
    out: &mut Vec<WorkItem>,
) -> u8 {
    let ast = ctx.ast;
    let token = n.get_token(ast);
    if STOP_AT_NESTED_SCOPE && !enter_root && matches!(token, Token::SCRIPT | Token::FUNCTION) {
        return 0;
    }

    // Fast iterative skip for clean `GETPROP` chains (`this.a.b.c`) rooted at a clean leaf.
    if token == Token::GETPROP {
        let mut cur = n;
        let mut chain_clean = true;
        loop {
            let Some(recv) = cur.get_first_child(ast) else {
                chain_clean = false;
                break;
            };
            let rt = recv.get_token(ast);
            if matches!(rt, Token::OBJECTLIT | Token::ARRAYLIT | Token::STRINGLIT)
                && (ctx.rules & RULES_FOLD_CONSTANTS) != 0
            {
                chain_clean = false;
                break;
            }
            if rt == Token::NAME {
                if ctx.normalized
                    && (ctx.rules & RULES_SUBSTITUTE_ALT) != 0
                    && recv
                        .string_payload(ast)
                        .is_some_and(|s| s.as_units().len() == 6 && *s == "window")
                    && cur.string_payload(ast).is_some_and(|p| {
                        *p == "Object"
                            || *p == "Array"
                            || *p == "Error"
                            || *p == "RegExp"
                            || *p == "Math"
                    })
                {
                    chain_clean = false;
                    break;
                }
                if !recv.has_children(ast) {
                    if ctx.name_undefined_only {
                        if recv
                            .string_payload(ast)
                            .is_some_and(|s| s.as_units().len() == 9 && *s == "undefined")
                        {
                            chain_clean = false;
                        }
                        break;
                    }
                    let rf = ctx.token_flags[rt as usize & 0xff];
                    if (rf & TF_MAY_CHANGE) != 0 {
                        chain_clean = false;
                    }
                    break;
                }
            }
            if rt == Token::GETPROP {
                cur = recv;
                continue;
            }
            if !recv.has_children(ast) {
                let rf = ctx.token_flags[rt as usize & 0xff];
                if (rf & TF_MAY_CHANGE) != 0 {
                    chain_clean = false;
                }
                break;
            }
            chain_clean = false;
            break;
        }
        if chain_clean {
            return 0;
        }
    }

    let first_child = n.get_first_child(ast);
    let flags = ctx.token_flags[token as usize & 0xff];
    if first_child.is_none() {
        if (flags & TF_MAY_CHANGE) == 0 {
            return 0;
        }
        let mask = node_candidate_mask::<false>(
            ast,
            ctx.rules,
            ctx.normalized,
            &ctx.bits,
            ctx.token_masks,
            n,
            token,
            true,
        );
        if mask != 0 {
            out.push(WorkItem {
                node: n,
                mask,
                descendants: 0,
            });
            return EMIT_ANY | EMIT_SELF;
        }
        return 0;
    }

    let start_len = out.len();
    let is_block = token == Token::BLOCK;
    let mut first_child_emit = 0u8;
    let mut second_child_emit = 0u8;
    let mut third_child_emit = 0u8;
    let mut fourth_child_emit = 0u8;
    let mut block_child_relevant = false;
    let mut prev_is_single_return_if = false;
    let mut child_idx = 0usize;
    let mut child = first_child;
    while let Some(c) = child {
        let next = c.get_next(ast);
        let emit = if !c.has_children(ast) {
            let ct = c.get_token(ast);
            let c_flags = ctx.token_flags[ct as usize & 0xff];
            if (c_flags & TF_MAY_CHANGE) == 0 {
                0
            } else if ct == Token::NAME && ctx.name_undefined_only {
                if c.string_payload(ast)
                    .is_some_and(|s| s.as_units().len() == 9 && *s == "undefined")
                {
                    out.push(WorkItem {
                        node: c,
                        mask: ctx.bits.sub_alt(),
                        descendants: 0,
                    });
                    EMIT_ANY | EMIT_SELF
                } else {
                    0
                }
            } else if matches!(ct, Token::TRUE | Token::FALSE) && ctx.bits.sub_alt_late != 0 {
                out.push(WorkItem {
                    node: c,
                    mask: ctx.bits.sub_alt_late,
                    descendants: 0,
                });
                EMIT_ANY | EMIT_SELF
            } else {
                let cmask = node_candidate_mask::<false>(
                    ast,
                    ctx.rules,
                    ctx.normalized,
                    &ctx.bits,
                    ctx.token_masks,
                    c,
                    ct,
                    true,
                );
                if cmask != 0 {
                    out.push(WorkItem {
                        node: c,
                        mask: cmask,
                        descendants: 0,
                    });
                    EMIT_ANY | EMIT_SELF
                } else {
                    0
                }
            }
        } else {
            collect_worklist_in_subtree::<STOP_AT_NESTED_SCOPE>(ctx, c, false, out)
        };
        match child_idx {
            0 => first_child_emit = emit,
            1 => second_child_emit = emit,
            2 => third_child_emit = emit,
            3 => fourth_child_emit = emit,
            _ => {}
        }
        if is_block {
            if emit != 0
                && !block_child_relevant
                && ((emit & EMIT_SELF) != 0
                    || !unemitted_stmt_cannot_affect_block(
                        ast,
                        &ctx.bits,
                        prev_is_single_return_if,
                        c,
                        next,
                    ))
            {
                block_child_relevant = true;
            }
            if !block_child_relevant && ctx.bits.min_cond != 0 {
                prev_is_single_return_if = c.is_if(ast)
                    && c.has_two_children(ast)
                    && c.get_second_child(ast)
                        .is_some_and(|tb| is_single_return_block(ast, tb));
            }
        }
        child_idx += 1;
        child = next;
    }

    let desc_count = out.len() - start_len;
    if desc_count == 0 {
        if (flags & TF_MAY_CHANGE) == 0 {
            return 0;
        }
        let mask = node_candidate_mask::<false>(
            ast,
            ctx.rules,
            ctx.normalized,
            &ctx.bits,
            ctx.token_masks,
            n,
            token,
            true,
        );
        if mask != 0 {
            out.push(WorkItem {
                node: n,
                mask,
                descendants: 0,
            });
            return EMIT_ANY | EMIT_SELF;
        }
        return 0;
    }

    // At least one descendant was emitted. Skip emitting `n` itself (or evaluate statically without
    // `WORK_HAS_CHILDREN`) whenever no descendant mutation can change `n`'s pass applicability.
    let tok_mask = ctx.token_masks.get(token as usize).copied().unwrap_or(1);
    if tok_mask == 0 {
        return EMIT_ANY;
    }
    let target_emitted = first_child_emit != 0;
    match token {
        Token::NAME => {
            let mask = node_candidate_mask::<false>(
                ast,
                ctx.rules,
                ctx.normalized,
                &ctx.bits,
                ctx.token_masks,
                n,
                token,
                false,
            );
            if mask != 0 {
                out.push(WorkItem {
                    node: n,
                    mask,
                    descendants: 0,
                });
                return EMIT_ANY | EMIT_SELF;
            }
            return EMIT_ANY;
        }
        Token::VAR => {
            if !first_child.is_some_and(|c| c.is_destructuring_lhs(ast)) {
                return EMIT_ANY;
            }
        }
        Token::LET | Token::CONST if ctx.bits.opt_let_const == 0 => {
            if !first_child.is_some_and(|c| c.is_destructuring_lhs(ast)) {
                return EMIT_ANY;
            }
        }
        Token::OBJECTLIT => {
            let mut has_spread = false;
            let mut c = first_child;
            while let Some(elem) = c {
                if elem.is_spread(ast) {
                    has_spread = true;
                    break;
                }
                c = elem.get_next(ast);
            }
            if !has_spread {
                return EMIT_ANY;
            }
        }
        Token::ARRAYLIT => {
            let mut has_spread = false;
            let mut count = 0usize;
            let mut c = first_child;
            while let Some(elem) = c {
                if elem.is_spread(ast) {
                    has_spread = true;
                    break;
                }
                count += 1;
                c = elem.get_next(ast);
            }
            if !has_spread && (ctx.bits.sub_alt_late == 0 || count < 6) {
                return EMIT_ANY;
            }
        }
        Token::CALL if !target_emitted => {
            if let Some(target) = first_child
                && !call_target_may_match_any_pass(ast, target, ctx.rules, ctx.normalized)
            {
                return EMIT_ANY;
            }
        }
        Token::NEW if !target_emitted => {
            let ctor_match = ctx.normalized
                && (ctx.rules & RULES_SUBSTITUTE_ALT) != 0
                && first_child.is_some_and(|first| {
                    first.is_name(ast)
                        && first.string_payload(ast).is_some_and(|s| {
                            *s == "Object" || *s == "Array" || *s == "Error" || *s == "RegExp"
                        })
                });
            let fold_match = (ctx.rules & RULES_FOLD_CONSTANTS) != 0
                && n.get_parent(ast).is_some_and(|parent| {
                    parent.is_add(ast)
                        || (parent.is_get_elem(ast) && parent.get_last_child(ast) == Some(n))
                });
            if !ctor_match && !fold_match {
                return EMIT_ANY;
            }
        }
        Token::ASSIGN if !target_emitted => {
            if let Some(lhs) = first_child
                && !lhs.is_destructuring_pattern(ast)
                && let Some(rhs) = lhs.get_next(ast)
            {
                let rhs_tok = rhs.get_token(ast);
                let rhs_cannot_trigger = matches!(
                    rhs_tok,
                    Token::TRUE | Token::FALSE | Token::FUNCTION | Token::CLASS | Token::OBJECTLIT
                ) || ((second_child_emit & EMIT_SELF) == 0
                    && rhs_tok != Token::NAME
                    && !is_foldable_assign_rhs(rhs_tok))
                    || (ctx.bits.fold_const_late == 0 && !lhs.is_name(ast));
                if rhs_cannot_trigger {
                    return EMIT_ANY;
                }
            }
        }
        Token::GETPROP if (first_child_emit & EMIT_SELF) == 0 => {
            if let Some(left) = first_child
                && !matches!(
                    left.get_token(ast),
                    Token::NAME | Token::OBJECTLIT | Token::ARRAYLIT | Token::STRINGLIT
                )
            {
                return EMIT_ANY;
            }
        }
        Token::GETELEM if (first_child_emit & EMIT_SELF) == 0 => {
            if let Some(left) = first_child
                && !matches!(
                    left.get_token(ast),
                    Token::ARRAYLIT | Token::STRINGLIT | Token::OBJECTLIT
                )
            {
                return EMIT_ANY;
            }
        }
        Token::NOT if (first_child_emit & EMIT_SELF) == 0 => {
            if let Some(first) = first_child
                && is_clean_non_complementable_condition_leaf(ast, first)
            {
                return EMIT_ANY;
            }
        }
        Token::COMMA
            if first_child_emit == 0
                || ((first_child_emit & EMIT_SELF) == 0
                    && first_child
                        .is_some_and(|l| expr_stays_side_effectful_on_desc_mutation(ast, l))) =>
        {
            let mask = if first_child_emit == 0 && (flags & TF_MAY_CHANGE) != 0 {
                node_candidate_mask::<false>(
                    ast,
                    ctx.rules,
                    ctx.normalized,
                    &ctx.bits,
                    ctx.token_masks,
                    n,
                    token,
                    false,
                )
            } else {
                0
            };
            if mask != 0 {
                out.push(WorkItem {
                    node: n,
                    mask,
                    descendants: 0,
                });
                return EMIT_ANY | EMIT_SELF;
            }
            return EMIT_ANY;
        }
        Token::EXPR_RESULT if (first_child_emit & EMIT_SELF) == 0 => {
            if let Some(expr) = first_child {
                let expr_stays_safe = if expr_stays_side_effectful_on_desc_mutation(ast, expr) {
                    true
                } else {
                    match expr.get_token(ast) {
                        Token::COMMA if ctx.bits.sub_alt_early == 0 => {
                            // `COMMA` had `EMIT_SELF == 0`, so its left child stays fixed-point;
                            // if its right child is a side-effectful leaf, both `RDC` and
                            // `MinCond` leave `EXPR_RESULT(COMMA)` untouched.
                            expr.get_first_child(ast).is_some_and(|l| {
                                crate::peephole_minimize_conditions::has_valid_precedence(
                                    l.get_token(ast),
                                )
                            }) && expr.get_last_child(ast).is_some_and(|r| {
                                expr_stays_side_effectful_on_desc_mutation(ast, r)
                                    && !r.is_throw(ast)
                            })
                        }
                        Token::AND | Token::OR => {
                            expr.get_first_child(ast)
                                .is_some_and(|l| is_clean_condition_leaf(ast, l))
                                && expr.get_last_child(ast).is_some_and(|r| {
                                    expr_stays_side_effectful_on_desc_mutation(ast, r)
                                        && !r.is_throw(ast)
                                })
                                && (ctx.bits.min_cond == 0
                                    || crate::peephole_minimize_conditions::is_clean_minimized_condition(
                                        ast, expr, false,
                                    ))
                        }
                        _ => false,
                    }
                };
                if expr_stays_safe {
                    return EMIT_ANY;
                }
            }
        }
        Token::BLOCK if !block_child_relevant => {
            // Every emitted descendant lies strictly inside statements that cannot alter any
            // `BLOCK`-level pass on `n`, so evaluate `n`'s exact mask once without
            // `WORK_HAS_CHILDREN`.
            let mask = if (flags & TF_MAY_CHANGE) != 0 {
                node_candidate_mask::<false>(
                    ast,
                    ctx.rules,
                    ctx.normalized,
                    &ctx.bits,
                    ctx.token_masks,
                    n,
                    token,
                    false,
                )
            } else {
                0
            };
            if mask != 0 {
                out.push(WorkItem {
                    node: n,
                    mask,
                    descendants: 0,
                });
                return EMIT_ANY | EMIT_SELF;
            }
            return EMIT_ANY;
        }
        Token::RETURN => {
            if let Some(expr) = first_child {
                let expr_tok = expr.get_token(ast);
                let sub_alt_safe = ctx.bits.sub_alt() == 0
                    || matches!(
                        expr_tok,
                        Token::TRUE
                            | Token::FALSE
                            | Token::FUNCTION
                            | Token::CLASS
                            | Token::OBJECTLIT
                            | Token::ARRAYLIT
                    )
                    || ((first_child_emit & EMIT_SELF) == 0
                        && !matches!(expr_tok, Token::VOID | Token::NAME));
                let min_cond_safe = ctx.bits.min_cond == 0
                    || !ctx.normalized
                    || (n.get_next(ast).is_none()
                        && n.get_parent(ast).is_some_and(|p| {
                            p.is_block(ast)
                                && p.get_parent(ast).is_some_and(|gp| gp.is_function(ast))
                        }))
                    || exit_has_no_same_token_follow(ast, n, Token::RETURN);
                if sub_alt_safe && min_cond_safe {
                    return EMIT_ANY;
                }
            }
        }
        Token::THROW => {
            let min_cond_safe = ctx.bits.min_cond == 0
                || !ctx.normalized
                || (n.get_next(ast).is_none()
                    && n.get_parent(ast).is_some_and(|p| {
                        p.is_block(ast) && p.get_parent(ast).is_some_and(|gp| gp.is_function(ast))
                    }))
                || exit_has_no_same_token_follow(ast, n, Token::THROW);
            if min_cond_safe {
                return EMIT_ANY;
            }
        }
        Token::EQ | Token::NE | Token::SHEQ | Token::SHNE => {
            if let Some(left) = first_child
                && let Some(right) = left.get_next(ast)
            {
                let stays_non_nan_prim_or_opaque = |node: NodeId, emit: u8| {
                    let t = node.get_token(ast);
                    matches!(t, Token::TRUE | Token::FALSE)
                        || (t == Token::NAME
                            && node
                                .string_payload(ast)
                                .is_some_and(|s| s.as_units().len() == 9 && *s == "undefined"))
                        || ((emit & EMIT_SELF) == 0
                            && (is_opaque_expr(ast, node)
                                || (emit == 0 && is_non_nan_primitive(ast, node))))
                };
                let l_opaque_stays =
                    (first_child_emit & EMIT_SELF) == 0 && is_opaque_expr(ast, left);
                let r_opaque_stays =
                    (second_child_emit & EMIT_SELF) == 0 && is_opaque_expr(ast, right);
                if (l_opaque_stays && stays_non_nan_prim_or_opaque(right, second_child_emit))
                    || (r_opaque_stays && stays_non_nan_prim_or_opaque(left, first_child_emit))
                {
                    return EMIT_ANY;
                }
            }
        }
        Token::LT | Token::GT | Token::LE | Token::GE => {
            if let Some(left) = first_child
                && let Some(right) = left.get_next(ast)
            {
                let stays_non_nan_prim = |node: NodeId, emit: u8| {
                    matches!(node.get_token(ast), Token::TRUE | Token::FALSE)
                        || (emit == 0 && is_non_nan_primitive(ast, node))
                };
                let l_opaque_stays =
                    (first_child_emit & EMIT_SELF) == 0 && is_opaque_expr(ast, left);
                let r_opaque_stays =
                    (second_child_emit & EMIT_SELF) == 0 && is_opaque_expr(ast, right);
                if (l_opaque_stays && stays_non_nan_prim(right, second_child_emit))
                    || (r_opaque_stays && stays_non_nan_prim(left, first_child_emit))
                {
                    return EMIT_ANY;
                }
            }
        }
        Token::AND | Token::OR if (first_child_emit & EMIT_SELF) == 0 => {
            if let Some(left) = first_child
                && let Some(right) = left.get_next(ast)
            {
                let left_stays_unknown_bool = is_clean_condition_leaf(ast, left)
                    || (first_child_emit == 0 && has_unknown_boolean_value(ast, left, 4));
                if left_stays_unknown_bool {
                    let right_tok = right.get_token(ast);
                    let right_is_bool_lit = matches!(right_tok, Token::TRUE | Token::FALSE);
                    let sub_alt_ok = ctx.bits.sub_alt_late == 0
                        || right_is_bool_lit
                        || ((second_child_emit & EMIT_SELF) == 0 && right_tok != token);
                    let parent_same_left = n.get_parent(ast).is_some_and(|p| {
                        p.get_token(ast) == token && p.get_first_child(ast) == Some(n)
                    });
                    let parent_fold_ok = !parent_same_left
                        || ((second_child_emit & EMIT_SELF) == 0
                            && ((second_child_emit == 0
                                && has_unknown_boolean_value(ast, right, 4))
                                || is_clean_condition_leaf(ast, right)
                                || expr_stays_side_effectful_on_desc_mutation(ast, right)));
                    if sub_alt_ok && parent_fold_ok {
                        return EMIT_ANY;
                    }
                }
            }
        }
        Token::HOOK
            if (first_child_emit & EMIT_SELF) == 0
                && let Some(cond) = first_child
                && (first_child_emit == 0 || is_clean_condition_leaf(ast, cond))
                && let Some(then_node) = cond.get_next(ast)
                && let Some(else_node) = then_node.get_next(ast) =>
        {
            let tt = then_node.get_token(ast);
            let et = else_node.get_token(ast);
            let t_bool_lit = matches!(tt, Token::TRUE | Token::FALSE);
            let e_bool_lit = matches!(et, Token::TRUE | Token::FALSE);
            let t_non_bool = (second_child_emit & EMIT_SELF) == 0
                && !t_bool_lit
                && (is_opaque_expr(ast, then_node)
                    || expr_stays_side_effectful_on_desc_mutation(ast, then_node)
                    || matches!(
                        tt,
                        Token::NUMBER
                            | Token::STRINGLIT
                            | Token::NULL
                            | Token::OBJECTLIT
                            | Token::ARRAYLIT
                    ));
            let e_non_bool = (third_child_emit & EMIT_SELF) == 0
                && !e_bool_lit
                && (is_opaque_expr(ast, else_node)
                    || expr_stays_side_effectful_on_desc_mutation(ast, else_node)
                    || matches!(
                        et,
                        Token::NUMBER
                            | Token::STRINGLIT
                            | Token::NULL
                            | Token::OBJECTLIT
                            | Token::ARRAYLIT
                    ));
            let cannot_both_bool = t_non_bool || e_non_bool;
            let cannot_equal = (second_child_emit == 0
                && third_child_emit == 0
                && nodes_definitely_not_equal(ast, then_node, else_node))
                || (t_bool_lit && e_non_bool)
                || (e_bool_lit && t_non_bool)
                || ((second_child_emit & EMIT_SELF) == 0
                    && (third_child_emit & EMIT_SELF) == 0
                    && tt != et);
            if cannot_both_bool && cannot_equal {
                let mask = if (flags & TF_MAY_CHANGE) != 0 {
                    node_candidate_mask::<false>(
                        ast,
                        ctx.rules,
                        ctx.normalized,
                        &ctx.bits,
                        ctx.token_masks,
                        n,
                        token,
                        false,
                    )
                } else {
                    0
                };
                if mask != 0 {
                    out.push(WorkItem {
                        node: n,
                        mask,
                        descendants: 0,
                    });
                    return EMIT_ANY | EMIT_SELF;
                }
                return EMIT_ANY;
            }
        }
        Token::IF
            if (first_child_emit & EMIT_SELF) == 0
                && (second_child_emit & EMIT_SELF) == 0
                && (third_child_emit & EMIT_SELF) == 0
                && let Some(cond) = first_child
                && (first_child_emit == 0 || is_clean_condition_leaf(ast, cond))
                && let Some(then_branch) = cond.get_next(ast) =>
        {
            let can_eval_static = if child_idx == 2 {
                !then_branch.is_block(ast)
                    || !then_branch.has_one_child(ast)
                    || then_branch.get_first_child(ast).is_some_and(|only| {
                        !only.is_expr_result(ast)
                            && !only.is_if(ast)
                            && stmt_stays_side_effectful_on_desc_mutation(ast, only, 2)
                    })
            } else if child_idx == 3
                && let Some(else_branch) = then_branch.get_next(ast)
            {
                let repeated_ok = !ctx.normalized
                    || (second_child_emit == 0 && third_child_emit == 0)
                    || (then_branch.is_block(ast)
                        && else_branch.is_block(ast)
                        && branch_last_stmts_cannot_become_equal(ast, then_branch, else_branch));
                let dangling_ok = third_child_emit == 0
                    || is_clean_condition_leaf(ast, cond)
                    || !else_branch.is_block(ast)
                    || !else_branch.has_one_child(ast);
                repeated_ok && dangling_ok
            } else {
                false
            };
            if can_eval_static {
                let mask = if (flags & TF_MAY_CHANGE) != 0 {
                    node_candidate_mask::<false>(
                        ast,
                        ctx.rules,
                        ctx.normalized,
                        &ctx.bits,
                        ctx.token_masks,
                        n,
                        token,
                        false,
                    )
                } else {
                    0
                };
                if mask != 0 {
                    out.push(WorkItem {
                        node: n,
                        mask,
                        descendants: 0,
                    });
                    return EMIT_ANY | EMIT_SELF;
                }
                return EMIT_ANY;
            }
        }
        Token::FOR
            if (first_child_emit & EMIT_SELF) == 0
                && (second_child_emit & EMIT_SELF) == 0
                && (third_child_emit & EMIT_SELF) == 0
                && (fourth_child_emit & EMIT_SELF) == 0
                && let Some(init) = first_child
                && let Some(cond) = init.get_next(ast)
                && let Some(incr) = cond.get_next(ast) =>
        {
            let init_ok = first_child_emit == 0
                || init.is_empty(ast)
                || NodeUtil::is_name_declaration(ast, Some(init))
                || expr_stays_side_effectful_on_desc_mutation(ast, init);
            let cond_ok =
                second_child_emit == 0 || cond.is_empty(ast) || is_clean_condition_leaf(ast, cond);
            let incr_ok = third_child_emit == 0
                || incr.is_empty(ast)
                || expr_stays_side_effectful_on_desc_mutation(ast, incr);
            if init_ok && cond_ok && incr_ok {
                let mask = if (flags & TF_MAY_CHANGE) != 0 {
                    node_candidate_mask::<false>(
                        ast,
                        ctx.rules,
                        ctx.normalized,
                        &ctx.bits,
                        ctx.token_masks,
                        n,
                        token,
                        false,
                    )
                } else {
                    0
                };
                if mask != 0 {
                    out.push(WorkItem {
                        node: n,
                        mask,
                        descendants: 0,
                    });
                    return EMIT_ANY | EMIT_SELF;
                }
                return EMIT_ANY;
            }
        }
        Token::WHILE
            if (first_child_emit & EMIT_SELF) == 0
                && (second_child_emit & EMIT_SELF) == 0
                && first_child
                    .is_some_and(|c| first_child_emit == 0 || is_clean_condition_leaf(ast, c)) =>
        {
            let mask = if (flags & TF_MAY_CHANGE) != 0 {
                node_candidate_mask::<false>(
                    ast,
                    ctx.rules,
                    ctx.normalized,
                    &ctx.bits,
                    ctx.token_masks,
                    n,
                    token,
                    false,
                )
            } else {
                0
            };
            if mask != 0 {
                out.push(WorkItem {
                    node: n,
                    mask,
                    descendants: 0,
                });
                return EMIT_ANY | EMIT_SELF;
            }
            return EMIT_ANY;
        }
        Token::DO
            if (first_child_emit & EMIT_SELF) == 0
                && (second_child_emit & EMIT_SELF) == 0
                && first_child
                    .and_then(|b| b.get_next(ast))
                    .is_some_and(|c| second_child_emit == 0 || is_clean_condition_leaf(ast, c)) =>
        {
            let mask = if (flags & TF_MAY_CHANGE) != 0 {
                node_candidate_mask::<false>(
                    ast,
                    ctx.rules,
                    ctx.normalized,
                    &ctx.bits,
                    ctx.token_masks,
                    n,
                    token,
                    false,
                )
            } else {
                0
            };
            if mask != 0 {
                out.push(WorkItem {
                    node: n,
                    mask,
                    descendants: 0,
                });
                return EMIT_ANY | EMIT_SELF;
            }
            return EMIT_ANY;
        }
        Token::FOR_IN | Token::FOR_OF | Token::FOR_AWAIT_OF => {
            let mask = if (flags & TF_MAY_CHANGE) != 0 {
                node_candidate_mask::<false>(
                    ast,
                    ctx.rules,
                    ctx.normalized,
                    &ctx.bits,
                    ctx.token_masks,
                    n,
                    token,
                    false,
                )
            } else {
                0
            };
            if mask != 0 {
                out.push(WorkItem {
                    node: n,
                    mask,
                    descendants: 0,
                });
                return EMIT_ANY | EMIT_SELF;
            }
            return EMIT_ANY;
        }
        Token::TRY
            if (first_child_emit & EMIT_SELF) == 0
                && (second_child_emit & EMIT_SELF) == 0
                && (third_child_emit & EMIT_SELF) == 0 =>
        {
            let mask = if (flags & TF_MAY_CHANGE) != 0 {
                node_candidate_mask::<false>(
                    ast,
                    ctx.rules,
                    ctx.normalized,
                    &ctx.bits,
                    ctx.token_masks,
                    n,
                    token,
                    false,
                )
            } else {
                0
            };
            if mask != 0 {
                out.push(WorkItem {
                    node: n,
                    mask,
                    descendants: 0,
                });
                return EMIT_ANY | EMIT_SELF;
            }
            return EMIT_ANY;
        }
        _ => {}
    }

    let pre_mask = if (flags & TF_MAY_CHANGE) != 0 {
        node_candidate_mask::<false>(
            ast,
            ctx.rules,
            ctx.normalized,
            &ctx.bits,
            ctx.token_masks,
            n,
            token,
            false,
        )
    } else {
        0
    };
    out.push(WorkItem {
        node: n,
        mask: WORK_HAS_CHILDREN | pre_mask,
        descendants: desc_count.min(u16::MAX as usize) as u16,
    });
    EMIT_ANY | EMIT_SELF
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

/// Minimum number of changed scope roots to trigger parallel pre-screening in `On` mode on
/// Round 0 (`round_idx == 0`).
const PRESCREEN_MIN_CHANGED_SCOPES: usize = 512;
/// Higher threshold for Round 1+ revisit prescreening so tiny rounds avoid thread-spawn overhead.
const PRESCREEN_MIN_CHANGED_SCOPES_REVISIT: usize = 512;
/// Chunk size of sibling statements per parallel work unit when splitting giant scripts/IIFEs.
const PRESCREEN_STMT_CHUNK: usize = 128;
/// Scripts smaller than this char threshold are handed to workers whole without main-thread splitting.
const PRESCREEN_WHOLE_SCRIPT_MAX_CHARS: i32 = 256_000;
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
const RULE_REPLACE_KNOWN_METHODS_LATE: u16 = 1 << 13;

const RULES_SUBSTITUTE_ALT: u16 = RULE_SUBSTITUTE_ALT_EARLY | RULE_SUBSTITUTE_ALT_LATE;
const RULES_FOLD_CONSTANTS: u16 = RULE_FOLD_CONSTANTS_EARLY | RULE_FOLD_CONSTANTS_LATE;

#[derive(Clone, Copy)]
struct PrescreenRules {
    flags: u16,
}

impl PrescreenRules {
    fn new(_pass_name: &str, optimizations: &[PeepholeOp]) -> Option<Self> {
        if optimizations.is_empty() {
            return None;
        }
        let mut flags = 0u16;
        let mut has_min_cond_late = false;
        for optim in optimizations {
            let tokens = optim.candidate_tokens()?;
            match optim {
                PeepholeOp::RemoveDeadCode(_) => flags |= RULE_REMOVE_DEAD_CODE,
                PeepholeOp::MinimizeConditions(op) => {
                    flags |= RULE_MINIMIZE_CONDITIONS;
                    if op.is_late() {
                        has_min_cond_late = true;
                    }
                }
                PeepholeOp::SubstituteAlternateSyntax(op) => {
                    if op.is_late() {
                        flags |= RULE_SUBSTITUTE_ALT_LATE;
                    } else {
                        flags |= RULE_SUBSTITUTE_ALT_EARLY;
                    }
                }
                PeepholeOp::ReplaceKnownMethods(op) => {
                    flags |= RULE_REPLACE_KNOWN_METHODS;
                    if op.is_late() {
                        flags |= RULE_REPLACE_KNOWN_METHODS_LATE;
                    }
                }
                PeepholeOp::FoldConstants(op) => {
                    if op.is_late() {
                        flags |= RULE_FOLD_CONSTANTS_LATE;
                    } else {
                        flags |= RULE_FOLD_CONSTANTS_EARLY;
                    }
                }
                PeepholeOp::CollectPropertyAssignments(_) => flags |= RULE_COLLECT_PROP_ASSIGNS,
                PeepholeOp::MinimizeExitPoints(_) => flags |= RULE_MINIMIZE_EXIT_POINTS,
                PeepholeOp::StatementFusion(_) => flags |= RULE_STATEMENT_FUSION,
                PeepholeOp::ExploitAssigns(_) => flags |= RULE_EXPLOIT_ASSIGNS,
                PeepholeOp::Custom(_) => match optim.get_class_name() {
                    CLASS_OPTIMIZE_LET_AND_CONST => flags |= RULE_OPTIMIZE_LET_CONST,
                    CLASS_J2CL_EQUALITY | CLASS_J2CL_STRING_VALUE_OF | CLASS_J2CL_UNDEFINED
                        if tokens.is_empty() => {}
                    _ => return None,
                },
            }
        }
        if (flags & RULE_MINIMIZE_CONDITIONS) != 0 && !has_min_cond_late {
            flags |= RULE_MINIMIZE_CONDITIONS_EARLY;
        }
        Some(Self { flags })
    }
}

enum PrescreenUnit {
    /// Walk every statement of `container` (`SCRIPT`/`BLOCK`/`MODULE_BODY`) during a full
    /// traversal, avoiding main-thread statement splitting on moderate scripts.
    FullContainer { container: NodeId, features: u32 },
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
    is_deep: bool,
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
    bare_return_only_sensitive: bool,
    /// True when the pass has only statement/block-level rules (`ExploitAssigns` /
    /// `OptimizeLetAndConstPeephole`) and zero expression-level rules.
    stmt_only_rules: bool,
    /// True when leaf `Token::NAME` only needs an inline `== "undefined"` check (no sensitivity,
    /// late-trigger, or nested-scope flags).
    name_undefined_only: bool,
    token_flags: [u8; 256],
    has_script_features: bool,
    script_features: &'a LookupMap<NodeId, u32>,
    /// The `SyntacticScopeCache` resets every clock is from (`FixpointContext::resets`).
    resets: u32,
    /// Existing `PeepholeFixpoint` state (when `!force_verify` and marks may already hold from
    /// an earlier round or donor context) so workers skip re-scanning unchanged statements and
    /// function bodies that `FixpointRun::holds()` will already accept.
    existing_marks: Option<&'a StatementTable<u32>>,
    /// Whether to check `existing_valid_stmt` per top-level statement (disabled on Round 0 of
    /// `latePeepholeOptimizations` where only `LateClean*` donors exist and `renameVars`
    /// invalidated most per-statement marks; `fn_body` is still checked).
    check_existing_stmts: bool,
    deep_stamps: &'a LookupMap<NodeId, DeepFunctionStamp>,
    clocks: &'a [FixpointClock],
    donors: &'a [DonorMode],
    context: u32,
}

impl PrescreenCtx<'_> {
    /// Rust-only (performance divergence): read-only check guaranteeing `FixpointRun::holds()`
    /// will accept `n` in the current traversal. Returns `Some((revisit, late_clean, is_deep))`
    /// when valid.
    #[inline]
    fn existing_valid_stmt(&self, n: NodeId, features: u32) -> Option<(bool, bool, bool)> {
        let marks = self.existing_marks?;
        let mark = marks.get(n);
        if mark == 0 {
            return None;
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
            return None;
        }
        let is_deep = (mark & MARK_DEEP) != 0;
        let unchanged = if is_deep {
            self.deep_stamps
                .get(&n)
                .is_some_and(|&saved| self.scope_cache.recorded_deep_stamp(n) == saved)
        } else {
            self.scope_cache
                .recorded_unchanged_since(n, (clock.round, clock.flag_round, self.resets))
        };
        unchanged.then_some((
            (mark & MARK_REVISIT) != 0,
            (mark & MARK_LATE_CLEAN) != 0,
            is_deep,
        ))
    }

    #[inline]
    fn is_node_sensitive(&self, n: NodeId, token: Token, flags: u8) -> bool {
        (flags & TF_SENSITIVE) != 0
            && !(self.bare_return_only_sensitive
                && token == Token::RETURN
                && n.has_children(self.ast))
    }
}

impl FixpointRun {
    /// Rust-only (performance divergence): scans statements read-only in parallel across `&Ast`
    /// workers before `traverse_full` or large `changed_scope_nodes` batches (`>= 256`), marking
    /// statements and whole function bodies proven to trigger zero peephole changes in
    /// `PeepholeFixpoint::marks` so the main-thread traversal skips them in O(1) and Round 2+
    /// reuses the marks directly.
    fn prescreen_parallel(
        &mut self,
        compiler: &mut AbstractCompiler,
        prescreen: PrescreenRules,
        root: NodeId,
        changed_scope_nodes: Option<&[NodeId]>,
        is_revisit_round: bool,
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

        // Rust-only (performance divergence): check the source-size and busy-machine thread gate
        // BEFORE walking scripts/scopes to build work units, avoiding wasted main-thread work on
        // small benchmarks (< 500 KB) or single-threaded runs.
        let ast: &Ast = &compiler.ast;
        let root_chars = root_source_chars(ast, root);
        let max_threads = if force_verify {
            parallel_thread_count(1024, 2, 8).max(1)
        } else {
            let est_items = changed_scope_nodes.map_or(1024, |n| n.len());
            let t = parallel_thread_count_for_long_pass(est_items, 2, root_chars);
            if t < 2 {
                // On 1 thread, a separate pre-screen pass would double-scan the AST.
                return;
            }
            t
        };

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
                    root_chars,
                    max_threads,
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
            parallel_thread_count(units.len(), 2, max_threads).max(1)
        } else {
            if units.len() < 4 {
                return;
            }
            let t = (units.len() / 2).min(max_threads);
            if t < 2 {
                return;
            }
            t
        };

        let (round, flag_round, _) = SyntacticScopeCache::change_clock(compiler);
        let token_flags = build_prescreen_token_flags(
            prescreen.flags,
            normalized,
            self.track_late_clean,
            &self.sensitive,
        );
        let scope_cache: &SyntacticScopeCache = &compiler.syntactic_scope_cache;
        let can_reuse_marks = !force_verify && (is_revisit_round || self.can_skip_full);
        let has_late_only_donors_only = !is_revisit_round
            && self.can_skip_full
            && !self
                .records
                .clocks
                .iter()
                .any(|c| c.context == self.context)
            && !self
                .donors
                .iter()
                .any(|&d| matches!(d, DonorMode::All | DonorMode::TransferableOnly));
        let check_existing_stmts = can_reuse_marks && !has_late_only_donors_only;
        let stmt_only_rules =
            (prescreen.flags & !(RULE_EXPLOIT_ASSIGNS | RULE_OPTIMIZE_LET_CONST)) == 0;
        let name_undefined_only = normalized
            && (prescreen.flags & RULES_SUBSTITUTE_ALT) != 0
            && (token_flags[Token::NAME as usize]
                & (TF_SENSITIVE | TF_LATE_TRIGGER | TF_NESTED_SCOPE))
                == 0;
        let ctx = PrescreenCtx {
            ast,
            scope_cache,
            rules: prescreen.flags,
            normalized,
            track_late_clean: self.track_late_clean,
            fn_body_skip: self.fn_body_skip,
            bare_return_only_sensitive: self.bare_return_only_sensitive,
            stmt_only_rules,
            name_undefined_only,
            token_flags,
            has_script_features,
            script_features: &script_features_map,
            resets: self.resets,
            existing_marks: can_reuse_marks.then_some(&self.records.marks),
            check_existing_stmts,
            deep_stamps: &self.records.deep_stamps,
            clocks: &self.records.clocks,
            donors: &self.donors,
            context: self.context,
        };
        // Rust-only (performance divergence): passes that never donate `MARK_DEEP` function bodies
        // to a subsequent full traversal (`latePeepholeOptimizations`, `!normalized` peephole, or
        // `earlyPeepholeOptimizations` RDC-only) skip populating `deep_stamps` for clean `FUNCTION`
        // and function-body `BLOCK` entries on full traversals: Round 1 hits the same-clock O(1)
        // fast path without consulting `deep_stamps`, and any hypothetical later check misses
        // conservatively.
        let is_rdc_only = (prescreen.flags & !RULE_REMOVE_DEAD_CODE) == 0;
        let skip_fn_deep_stamps = !force_verify
            && changed_scope_nodes.is_none()
            && !self.track_late_clean
            && (self.is_late_pass || !normalized || is_rdc_only);
        let scope_slice = changed_scope_nodes.unwrap_or(&[]);
        let batches = run_scoped_indexed("peephole-prescreen", threads, &units, |_, unit| {
            let mut out = Vec::new();
            match *unit {
                PrescreenUnit::FullContainer {
                    container,
                    features,
                } => {
                    let mut cur = container.get_first_child(ctx.ast);
                    while let Some(stmt) = cur {
                        if !ctx.check_existing_stmts
                            || stmt.is_block(ctx.ast)
                            || ctx.existing_valid_stmt(stmt, features).is_none()
                        {
                            prescreen_statement::<false>(&ctx, stmt, features, false, &mut out);
                        }
                        cur = stmt.get_next(ctx.ast);
                    }
                }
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
                        if !ctx.check_existing_stmts
                            || stmt.is_block(ctx.ast)
                            || ctx.existing_valid_stmt(stmt, features).is_none()
                        {
                            prescreen_statement::<false>(&ctx, stmt, features, false, &mut out);
                        }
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
                        if !ctx.check_existing_stmts
                            || stmt.is_block(ctx.ast)
                            || ctx.existing_valid_stmt(stmt, features).is_none()
                        {
                            prescreen_statement::<true>(&ctx, stmt, features, false, &mut out);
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
            if out.is_empty() {
                None
            } else {
                let mut deep = Vec::new();
                for item in &out {
                    if item.is_deep
                        && !(skip_fn_deep_stamps
                            && matches!(
                                item.stmt.get_token(ctx.ast),
                                Token::FUNCTION | Token::BLOCK
                            ))
                    {
                        deep.push((item.stmt, ctx.scope_cache.recorded_deep_stamp(item.stmt)));
                    }
                }
                Some((out, deep))
            }
        });

        let mut total_prescreened = 0u64;
        let mut need_deep_stamps = 0usize;
        for worker_results in &batches {
            for (_, (_, deep)) in worker_results {
                need_deep_stamps += deep.len();
            }
        }
        let missing_deep = need_deep_stamps.saturating_sub(self.records.deep_stamps.len());
        if missing_deep > 0 {
            self.records.deep_stamps.reserve(missing_deep);
        }

        if !has_script_features {
            let clock = FixpointClock {
                context: self.context,
                features: 0,
                round,
                flag_round,
            };
            if self.records.clocks.last() != Some(&clock) {
                if self.records.clocks.len() >= MAX_FIXPOINT_CLOCKS {
                    return;
                }
                self.records.clocks.push(clock);
            }
            let clock_idx = self.records.clocks.len() as u32;
            for worker_results in batches {
                for (_, (stmts, deep)) in worker_results {
                    total_prescreened += stmts.len() as u64;
                    self.records.marks.set_run(&stmts, |item| {
                        clock_idx
                            | if item.transferable {
                                MARK_TRANSFERABLE
                            } else {
                                0
                            }
                            | if item.revisit { MARK_REVISIT } else { 0 }
                            | if item.late_clean { MARK_LATE_CLEAN } else { 0 }
                            | if item.is_deep { MARK_DEEP } else { 0 }
                    });
                    for (node, stamp) in deep {
                        self.records.deep_stamps.insert(node, stamp);
                    }
                }
            }
        } else {
            let mut last_features = u32::MAX;
            let mut last_clock_idx = 0u32;
            let mut clock_for_features: [(u32, u32); 4] = [(u32::MAX, 0); 4];
            let mut cached_clocks = 0usize;
            let mut clocks_full = false;
            for worker_results in batches {
                for (_, (stmts, deep)) in worker_results {
                    if clocks_full {
                        break;
                    }
                    let clocks = &mut self.records.clocks;
                    let context = self.context;
                    self.records.marks.set_run(&stmts, |item| {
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
                                    context,
                                    features: item.features,
                                    round,
                                    flag_round,
                                };
                                if clocks.last() != Some(&clock) {
                                    if clocks.len() >= MAX_FIXPOINT_CLOCKS {
                                        clocks_full = true;
                                        return 0;
                                    }
                                    clocks.push(clock);
                                }
                                let idx = clocks.len() as u32;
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
                        total_prescreened += 1;
                        clock_idx
                            | if item.transferable {
                                MARK_TRANSFERABLE
                            } else {
                                0
                            }
                            | if item.revisit { MARK_REVISIT } else { 0 }
                            | if item.late_clean { MARK_LATE_CLEAN } else { 0 }
                            | if item.is_deep { MARK_DEEP } else { 0 }
                    });
                    if !clocks_full {
                        for (node, stamp) in deep {
                            self.records.deep_stamps.insert(node, stamp);
                        }
                    }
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
    // Rust-only (performance divergence): never walk statement lists of functions whose known
    // source length is under `LARGE_IIFE_SPLIT_CHARS` (16 KB) serially on the main thread; only
    // fall back to counting statements on top-level synthesized functions with unknown length.
    if nested || len > 0 {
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
            let tok = node.get_token(ast);
            if matches!(
                tok,
                Token::FUNCTION
                    | Token::EXPR_RESULT
                    | Token::RETURN
                    | Token::VAR
                    | Token::LET
                    | Token::CONST
            ) {
                let len = if tok == Token::EXPR_RESULT {
                    node.get_first_child(ast).map_or(0, |e| e.get_length(ast))
                } else {
                    node.get_length(ast)
                };
                if (!nested && len <= 0) || len >= LARGE_IIFE_SPLIT_CHARS as i32 {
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
    root_chars: usize,
    max_threads: usize,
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
    let multi_script = root
        .get_first_child(ast)
        .is_some_and(|first| first.get_next(ast).is_some());
    // Rust-only (performance divergence): on multi-script builds, any script smaller than half a
    // single thread's average share (`root_chars / (max_threads * 2)`) is handed directly to the
    // work-stealing pool without walking its statements on the main thread, sorted largest-first
    // to eliminate tail-latency imbalance across workers.
    let whole_script_max = (root_chars / (max_threads.max(1) * 4))
        .clamp(PRESCREEN_WHOLE_SCRIPT_MAX_CHARS as usize, 512_000)
        as i32;
    let mut whole_scripts: Vec<(i32, usize, NodeId, u32)> = Vec::new();
    let mut orig_idx = 0usize;
    let mut child = root.get_first_child(ast);
    while let Some(c) = child {
        if is_statement_container(c.get_token(ast)) {
            let features = if has_script_features {
                script_features.get(&c).copied().unwrap_or(0)
            } else {
                0
            };
            let len = c.get_length(ast);
            if multi_script && len > 0 && len < whole_script_max {
                if c.has_children(ast) {
                    whole_scripts.push((len, orig_idx, c, features));
                    orig_idx += 1;
                }
            } else {
                push_statement_chunks(ast, c, features, true, 0, units);
            }
        }
        child = c.get_next(ast);
    }
    if whole_scripts.len() > 1 {
        whole_scripts.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    }
    for (_, _, container, features) in whole_scripts {
        units.push(PrescreenUnit::FullContainer {
            container,
            features,
        });
    }
}

fn collect_scope_prescreen_units(
    ast: &Ast,
    nodes: &[NodeId],
    has_script_features: bool,
    script_features: &LookupMap<NodeId, u32>,
    units: &mut Vec<PrescreenUnit>,
) {
    // Rust-only (performance divergence): when there are already >= 128 changed scopes, only split
    // genuinely giant scopes (>= 128 KB) on the main thread instead of scanning function/script
    // child lists serially before launching workers.
    let large_batch = nodes.len() >= 128;
    let mut batch_start = 0usize;
    let mut i = 0usize;
    while i < nodes.len() {
        let scope_node = nodes[i];
        let is_fn = scope_node.is_function(ast);
        let len = scope_node.get_length(ast);
        let maybe_split = if large_batch {
            len >= 128_000
        } else {
            !is_fn || len <= 0 || len >= 16_384
        };
        let split_body = if maybe_split {
            let body = if is_fn {
                scope_node.get_last_child(ast).filter(|b| b.is_block(ast))
            } else if is_statement_container(scope_node.get_token(ast)) {
                Some(scope_node)
            } else {
                None
            };
            body.filter(|&b| {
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
            })
        } else {
            None
        };
        if let Some(body) = split_body {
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
            push_statement_chunks(ast, body, features, false, 0, units);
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
            if ctx.fn_body_skip {
                prescreen_function_body::<true>(ctx, body, features, out);
                return;
            }
            let mut cur = body.get_first_child(ctx.ast);
            while let Some(stmt) = cur {
                if !ctx.check_existing_stmts
                    || stmt.is_block(ctx.ast)
                    || ctx.existing_valid_stmt(stmt, features).is_none()
                {
                    prescreen_statement::<true>(ctx, stmt, features, false, out);
                }
                cur = stmt.get_next(ctx.ast);
            }
        }
        t if is_statement_container(t) => {
            let mut cur = scope_node.get_first_child(ctx.ast);
            while let Some(stmt) = cur {
                if !ctx.check_existing_stmts
                    || stmt.is_block(ctx.ast)
                    || ctx.existing_valid_stmt(stmt, features).is_none()
                {
                    prescreen_statement::<true>(ctx, stmt, features, false, out);
                }
                cur = stmt.get_next(ctx.ast);
            }
        }
        _ => {}
    }
}

/// Rust-only (performance divergence): prescreens a `FUNCTION` body `BLOCK` and records a
/// `CleanStmt` for `body` itself when every child statement (including any nested `FUNCTION`s in
/// full traversal or already-valid `MARK_DEEP` statements) is clean and `body` itself triggers no
/// block-level optimization (`node_may_change`).
fn prescreen_function_body<const STOP_AT_NESTED_SCOPE: bool>(
    ctx: &PrescreenCtx<'_>,
    body: NodeId,
    features: u32,
    out: &mut Vec<CleanStmt>,
) -> SubtreeStatus {
    if ctx.fn_body_skip
        && let Some((false, lc, _is_deep)) = ctx.existing_valid_stmt(body, features)
    {
        return SubtreeStatus {
            clean: true,
            sensitive: false,
            has_nested_fn: true,
            late_clean: lc,
        };
    }
    let start_len = out.len();
    let mut clean_below = true;
    let mut nested_fn_below = false;
    let mut late_clean = true;
    let mut cur = body.get_first_child(ctx.ast);
    while let Some(stmt) = cur {
        let token = stmt.get_token(ctx.ast);
        if ctx.check_existing_stmts
            && token != Token::BLOCK
            && let Some((revisit, lc, is_deep)) = ctx.existing_valid_stmt(stmt, features)
        {
            if revisit {
                let flags = ctx.token_flags[token as usize & 0xff];
                let self_clean = (flags & TF_MAY_CHANGE) == 0 || !node_may_change(ctx, stmt, token);
                clean_below &= self_clean;
            }
            nested_fn_below |= is_deep;
            late_clean &= lc;
            cur = stmt.get_next(ctx.ast);
            continue;
        }
        let status = prescreen_statement::<STOP_AT_NESTED_SCOPE>(ctx, stmt, features, false, out);
        clean_below &= status.clean;
        nested_fn_below |= status.has_nested_fn;
        late_clean &= status.late_clean;
        cur = stmt.get_next(ctx.ast);
    }
    // Note: when `clean_below == true`, any `nested_fn_below` was either proven clean during full
    // traversal (`!STOP_AT_NESTED_SCOPE`) or verified unchanged via an existing `MARK_DEEP` mark.
    if ctx.fn_body_skip && clean_below && !node_may_change(ctx, body, Token::BLOCK) {
        // Truncate redundant inner statement marks: `body` itself will be skipped in O(1) on
        // the main thread, avoiding unnecessary per-statement merge writes.
        out.truncate(start_len);
        let body_late_clean = ctx.track_late_clean && late_clean;
        out.push(CleanStmt {
            stmt: body,
            features,
            revisit: false,
            transferable: true,
            late_clean: body_late_clean,
            is_deep: nested_fn_below,
        });
        return SubtreeStatus {
            clean: true,
            sensitive: false,
            has_nested_fn: true,
            late_clean,
        };
    }
    SubtreeStatus {
        clean: false,
        sensitive: false,
        has_nested_fn: true,
        late_clean: false,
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
) -> SubtreeStatus {
    let mut clean = ctx.fn_body_skip;
    let mut late_clean = true;
    let mut has_body = false;
    let mut child = fn_node.get_first_child(ctx.ast);
    while let Some(c) = child {
        let next = c.get_next(ctx.ast);
        if next.is_none() && c.is_block(ctx.ast) {
            has_body = true;
            let body_status = prescreen_function_body::<false>(ctx, c, features, out);
            clean &= body_status.clean;
            late_clean &= body_status.late_clean;
        } else if next.is_none() || c.has_children(ctx.ast) {
            let sub = prescreen_expr_or_subnode::<false>(
                ctx,
                c,
                c.get_token(ctx.ast),
                features,
                late_clean && ctx.track_late_clean,
                out,
            );
            clean &= sub.clean && !sub.sensitive;
            late_clean &= sub.late_clean;
            if next.is_none() {
                has_body = true;
            }
        }
        child = next;
    }
    if clean && has_body {
        SubtreeStatus {
            clean: true,
            sensitive: false,
            has_nested_fn: true,
            late_clean,
        }
    } else {
        SubtreeStatus {
            clean: false,
            sensitive: true,
            has_nested_fn: true,
            late_clean: false,
        }
    }
}

/// Fast expression walker for statement/block-only passes (`postNormalizePeephole`): expressions
/// can never trigger `ExploitAssigns` or `OptimizeLetAndConstPeephole`, so only nested `FUNCTION`
/// subtrees need discovery.
fn prescreen_expr_nested_fn_only<const STOP_AT_NESTED_SCOPE: bool>(
    ctx: &PrescreenCtx<'_>,
    n: NodeId,
    features: u32,
    out: &mut Vec<CleanStmt>,
) -> SubtreeStatus {
    // A cached subtree with neither FUNCTION nor SCRIPT has no nested
    // change scope for this walk to visit.
    if !n.subtree_tokens(ctx.ast).may_have_change_scope() {
        return SubtreeStatus {
            clean: true,
            sensitive: false,
            has_nested_fn: false,
            late_clean: true,
        };
    }
    let token = n.get_token(ctx.ast);
    if token == Token::FUNCTION {
        if !STOP_AT_NESTED_SCOPE {
            return prescreen_function_node(ctx, n, features, out);
        }
        return SubtreeStatus {
            clean: false,
            sensitive: true,
            has_nested_fn: true,
            late_clean: false,
        };
    }
    if token == Token::SCRIPT {
        return SubtreeStatus {
            clean: false,
            sensitive: true,
            has_nested_fn: true,
            late_clean: false,
        };
    }
    let mut clean = true;
    let mut has_nested_fn = false;
    let mut child = n.get_first_child(ctx.ast);
    while let Some(c) = child {
        if c.has_children(ctx.ast) {
            let st = prescreen_expr_nested_fn_only::<STOP_AT_NESTED_SCOPE>(ctx, c, features, out);
            if STOP_AT_NESTED_SCOPE && !st.clean {
                return st;
            }
            clean &= st.clean;
            has_nested_fn |= st.has_nested_fn;
        }
        child = c.get_next(ctx.ast);
    }
    SubtreeStatus {
        clean,
        sensitive: false,
        has_nested_fn,
        late_clean: true,
    }
}

#[derive(Clone, Copy)]
struct SubtreeStatus {
    /// True iff no node in this subtree may trigger an AST change, diagnostic, or script feature.
    clean: bool,
    /// True iff this subtree contains any `fixpoint_context_tokens` (excluding sealed nested
    /// functions whose bodies were proven clean).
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
    is_cf_block: bool,
    out: &mut Vec<CleanStmt>,
) -> SubtreeStatus {
    let token = stmt.get_token(ctx.ast);
    let can_record_self = token != Token::BLOCK || is_cf_block;

    let flags = ctx.token_flags[token as usize & 0xff];
    if (flags & TF_NESTED_SCOPE) != 0 {
        if !STOP_AT_NESTED_SCOPE && token == Token::FUNCTION {
            let start_len = out.len();
            let status = prescreen_function_node(ctx, stmt, features, out);
            if status.clean && ctx.fn_body_skip {
                out.truncate(start_len);
                out.push(CleanStmt {
                    stmt,
                    features,
                    revisit: false,
                    transferable: true,
                    late_clean: ctx.track_late_clean && status.late_clean,
                    is_deep: true,
                });
                return status;
            }
        }
        return SubtreeStatus {
            clean: false,
            sensitive: true,
            has_nested_fn: true,
            late_clean: false,
        };
    }
    let self_sensitive = !is_cf_block && ctx.is_node_sensitive(stmt, token, flags);
    let child_in_block = (flags & TF_STMT_CONTAINER) != 0;
    let cf_parent = is_cf_block_parent(token);
    let start_len = out.len();

    let mut clean_below = true;
    let mut sensitive_below = false;
    let mut nested_fn_below = false;
    let mut late_clean =
        (flags & TF_LATE_TRIGGER) == 0 || !node_has_late_only_trigger(ctx.ast, stmt, token);

    let mut child = stmt.get_first_child(ctx.ast);
    let expr_only_stmt = (flags & TF_MAY_HOLD_STMT) == 0;
    while let Some(c) = child {
        let next = c.get_next(ctx.ast);
        if !child_in_block && !c.has_children(ctx.ast) {
            let ct = c.get_token(ctx.ast);
            let c_flags = ctx.token_flags[ct as usize & 0xff];
            if (c_flags & (TF_SENSITIVE | TF_MAY_CHANGE | TF_LATE_TRIGGER | TF_NESTED_SCOPE)) == 0 {
                child = next;
                continue;
            }
            if ct == Token::NAME && ctx.name_undefined_only {
                if let Some(s) = c.string_payload(ctx.ast)
                    && s.as_units().len() == 9
                    && *s == "undefined"
                {
                    clean_below = false;
                }
                child = next;
                continue;
            }
        }
        let status = if child_in_block {
            prescreen_statement::<STOP_AT_NESTED_SCOPE>(ctx, c, features, false, out)
        } else if cf_parent && c.is_block(ctx.ast) {
            let multi_cf_block = c.get_first_child(ctx.ast) != c.get_last_child(ctx.ast);
            prescreen_statement::<STOP_AT_NESTED_SCOPE>(ctx, c, features, multi_cf_block, out)
        } else if expr_only_stmt && (ctx.stmt_only_rules || !clean_below) {
            prescreen_expr_nested_fn_only::<STOP_AT_NESTED_SCOPE>(ctx, c, features, out)
        } else {
            prescreen_expr_or_subnode::<STOP_AT_NESTED_SCOPE>(
                ctx,
                c,
                c.get_token(ctx.ast),
                features,
                late_clean && ctx.track_late_clean,
                out,
            )
        };
        clean_below &= status.clean;
        sensitive_below |= status.sensitive;
        nested_fn_below |= status.has_nested_fn;
        late_clean &= status.late_clean;
        child = next;
    }

    if clean_below {
        let nested_ok = !nested_fn_below || ctx.fn_body_skip;
        if !sensitive_below && nested_ok {
            if self_sensitive {
                // Every node below `stmt` is clean and non-sensitive; `MARK_REVISIT` skips
                // traversing the children and still visits `stmt` itself on the main thread.
                if can_record_self {
                    out.truncate(start_len);
                    out.push(CleanStmt {
                        stmt,
                        features,
                        revisit: true,
                        transferable: true,
                        late_clean: ctx.track_late_clean && late_clean,
                        is_deep: nested_fn_below,
                    });
                }
                let self_clean = ctx.fn_body_skip
                    && ((flags & TF_MAY_CHANGE) == 0 || !node_may_change(ctx, stmt, token));
                return SubtreeStatus {
                    clean: self_clean,
                    sensitive: true,
                    has_nested_fn: nested_fn_below,
                    late_clean,
                };
            }
            let self_may_change = (flags & TF_MAY_CHANGE) != 0 && node_may_change(ctx, stmt, token);
            if !self_may_change {
                if can_record_self {
                    // Truncate redundant inner marks: `stmt` itself will be skipped as a single
                    // unit in O(1) on the main thread, avoiding unnecessary merge writes.
                    out.truncate(start_len);
                    out.push(CleanStmt {
                        stmt,
                        features,
                        revisit: false,
                        transferable: true,
                        late_clean: ctx.track_late_clean && late_clean,
                        is_deep: nested_fn_below,
                    });
                }
                return SubtreeStatus {
                    clean: true,
                    sensitive: false,
                    has_nested_fn: nested_fn_below,
                    late_clean,
                };
            }
        } else if ctx.fn_body_skip && nested_ok {
            // `sensitive_below` blocks marking `stmt` itself, but an enclosing function body
            // `BLOCK` seals intra-function context tokens (RETURN/THROW/LABEL/SWITCH/LET/CONST),
            // so propagate `clean` up to `prescreen_function_body`.
            let self_clean = (flags & TF_MAY_CHANGE) == 0 || !node_may_change(ctx, stmt, token);
            return SubtreeStatus {
                clean: self_clean,
                sensitive: true,
                has_nested_fn: nested_fn_below,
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
    mut n: NodeId,
    mut token: Token,
    features: u32,
    check_late: bool,
    out: &mut Vec<CleanStmt>,
) -> SubtreeStatus {
    // Rust-only (performance divergence): unroll `GETPROP` chains (`this.a.b.c`) iteratively to
    // avoid recursive stack frames on every property access.
    while token == Token::GETPROP {
        let Some(recv) = n.get_first_child(ctx.ast) else {
            return SubtreeStatus {
                clean: false,
                sensitive: false,
                has_nested_fn: false,
                late_clean: true,
            };
        };
        let rt = recv.get_token(ctx.ast);
        if matches!(rt, Token::OBJECTLIT | Token::ARRAYLIT | Token::STRINGLIT)
            && (ctx.rules & RULES_FOLD_CONSTANTS) != 0
        {
            return SubtreeStatus {
                clean: false,
                sensitive: false,
                has_nested_fn: false,
                late_clean: true,
            };
        }
        if rt == Token::NAME {
            if ctx.name_undefined_only {
                let mut is_window_ctor = false;
                let mut is_undef = false;
                if let Some(s) = recv.string_payload(ctx.ast) {
                    let len = s.as_units().len();
                    if len == 6
                        && *s == "window"
                        && n.string_payload(ctx.ast).is_some_and(|p| {
                            *p == "Object"
                                || *p == "Array"
                                || *p == "Error"
                                || *p == "RegExp"
                                || *p == "Math"
                        })
                    {
                        is_window_ctor = true;
                    } else if len == 9 && *s == "undefined" {
                        is_undef = true;
                    }
                }
                if is_window_ctor || is_undef {
                    return SubtreeStatus {
                        clean: false,
                        sensitive: false,
                        has_nested_fn: false,
                        late_clean: true,
                    };
                }
                if !recv.has_children(ctx.ast) {
                    return SubtreeStatus {
                        clean: true,
                        sensitive: false,
                        has_nested_fn: false,
                        late_clean: true,
                    };
                }
            } else if ctx.normalized
                && (ctx.rules & RULES_SUBSTITUTE_ALT) != 0
                && recv
                    .string_payload(ctx.ast)
                    .is_some_and(|s| s.as_units().len() == 6 && *s == "window")
                && n.string_payload(ctx.ast).is_some_and(|p| {
                    *p == "Object"
                        || *p == "Array"
                        || *p == "Error"
                        || *p == "RegExp"
                        || *p == "Math"
                })
            {
                return SubtreeStatus {
                    clean: false,
                    sensitive: false,
                    has_nested_fn: false,
                    late_clean: true,
                };
            }
        }
        if !recv.has_children(ctx.ast) {
            let r_flags = ctx.token_flags[rt as usize & 0xff];
            if (r_flags & (TF_SENSITIVE | TF_MAY_CHANGE | TF_LATE_TRIGGER | TF_NESTED_SCOPE)) == 0 {
                return SubtreeStatus {
                    clean: true,
                    sensitive: false,
                    has_nested_fn: false,
                    late_clean: true,
                };
            }
        }
        n = recv;
        token = rt;
    }

    let flags = ctx.token_flags[token as usize & 0xff];
    if (flags & TF_NESTED_SCOPE) != 0 {
        if !STOP_AT_NESTED_SCOPE && token == Token::FUNCTION {
            return prescreen_function_node(ctx, n, features, out);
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
        let sensitive = ctx.is_node_sensitive(n, token, flags);
        let late_clean = !check_late
            || (flags & TF_LATE_TRIGGER) == 0
            || !node_has_late_only_trigger(ctx.ast, n, token);
        let clean = (flags & TF_MAY_CHANGE) == 0 || !node_may_change(ctx, n, token);
        return SubtreeStatus {
            clean,
            sensitive,
            has_nested_fn: false,
            late_clean,
        };
    }

    let self_sensitive = ctx.is_node_sensitive(n, token, flags);
    let expr_only_node = (flags & TF_MAY_HOLD_STMT) == 0;
    let can_abort = STOP_AT_NESTED_SCOPE && expr_only_node;
    let early_checked = expr_only_node && (flags & TF_MAY_CHANGE) != 0;
    if early_checked && ((can_abort && self_sensitive) || node_may_change(ctx, n, token)) {
        if can_abort {
            return SubtreeStatus {
                clean: false,
                sensitive: true,
                has_nested_fn: true,
                late_clean: false,
            };
        }
        // Full traversal: this expression is already dirty, so skip all `node_may_change` and
        // `node_has_late_only_trigger` checks below and only discover nested `FUNCTION`s.
        let mut has_nested_fn = false;
        let mut c = first_child.filter(|_| n.subtree_tokens(ctx.ast).may_have_change_scope());
        while let Some(child) = c {
            if child.has_children(ctx.ast) {
                let st = prescreen_expr_nested_fn_only::<false>(ctx, child, features, out);
                has_nested_fn |= st.has_nested_fn;
            }
            c = child.get_next(ctx.ast);
        }
        return SubtreeStatus {
            clean: false,
            sensitive: self_sensitive || has_nested_fn,
            has_nested_fn,
            late_clean: false,
        };
    }
    if can_abort && self_sensitive {
        return SubtreeStatus {
            clean: false,
            sensitive: true,
            has_nested_fn: true,
            late_clean: false,
        };
    }

    let child_in_block = (flags & TF_STMT_CONTAINER) != 0;
    let cf_parent = is_cf_block_parent(token);
    let mut clean_below = true;
    let mut sensitive = self_sensitive;
    let mut has_nested_fn = false;
    let mut late_clean = !check_late
        || (flags & TF_LATE_TRIGGER) == 0
        || !node_has_late_only_trigger(ctx.ast, n, token);

    let mut child = first_child;
    while let Some(c) = child {
        let next = c.get_next(ctx.ast);
        if !child_in_block && !c.has_children(ctx.ast) {
            let ct = c.get_token(ctx.ast);
            let c_flags = ctx.token_flags[ct as usize & 0xff];
            if (c_flags & (TF_SENSITIVE | TF_MAY_CHANGE | TF_LATE_TRIGGER | TF_NESTED_SCOPE)) == 0 {
                child = next;
                continue;
            }
            if ct == Token::NAME && ctx.name_undefined_only {
                if let Some(s) = c.string_payload(ctx.ast)
                    && s.as_units().len() == 9
                    && *s == "undefined"
                {
                    if can_abort {
                        return SubtreeStatus {
                            clean: false,
                            sensitive: true,
                            has_nested_fn: true,
                            late_clean: false,
                        };
                    }
                    clean_below = false;
                }
                child = next;
                continue;
            }
        }
        let status = if child_in_block {
            prescreen_statement::<STOP_AT_NESTED_SCOPE>(ctx, c, features, false, out)
        } else if cf_parent && c.is_block(ctx.ast) {
            let multi_cf_block = c.get_first_child(ctx.ast) != c.get_last_child(ctx.ast);
            prescreen_statement::<STOP_AT_NESTED_SCOPE>(ctx, c, features, multi_cf_block, out)
        } else if expr_only_node && (ctx.stmt_only_rules || !clean_below) {
            prescreen_expr_nested_fn_only::<STOP_AT_NESTED_SCOPE>(ctx, c, features, out)
        } else {
            prescreen_expr_or_subnode::<STOP_AT_NESTED_SCOPE>(
                ctx,
                c,
                c.get_token(ctx.ast),
                features,
                check_late && late_clean,
                out,
            )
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

    let nested_ok = !has_nested_fn || ctx.fn_body_skip;
    let clean = nested_ok
        && (!sensitive || ctx.fn_body_skip)
        && clean_below
        && (early_checked || (flags & TF_MAY_CHANGE) == 0 || !node_may_change(ctx, n, token));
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
        Token::NAME => n
            .string_payload(ast)
            .is_some_and(|s| match s.as_units().len() {
                3 => *s != "NaN",
                8 => *s != "Infinity",
                9 => *s != "undefined",
                _ => true,
            }),
        Token::GETPROP => {
            // Only `Number.NaN` has `NodeUtil::is_nan == true`; skip `ast.strings` for every
            // non-`NAME` receiver (`this.x`, `a.b.c`, `arr[i].x`, `fn().x`).
            !n.get_first_child(ast).is_some_and(|r| r.is_name(ast))
                || n.string_payload(ast)
                    .is_some_and(|p| p.as_units().len() != 3 || *p != "NaN")
        }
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
        Token::NEG | Token::POS | Token::BITNOT => n
            .get_first_child(ast)
            .is_some_and(|c| is_opaque_expr(ast, c)),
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
/// returns `true` for an already-known assignment operator node `n`: rejects property writes on
/// local/literal roots such as `(new PureCtor()).p = x` or `({}).p = x`.
#[inline]
fn assign_target_definitely_has_side_effects(ast: &Ast, n: NodeId) -> bool {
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
                        return c
                            .string_payload(ast)
                            .is_some_and(|s| match s.as_units().len() {
                                3 => *s != "NaN",
                                8 => *s != "Infinity",
                                9 => *s != "undefined",
                                _ => true,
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
            let u = s.as_units();
            !matches!(u.len(), 5..=7)
                || !matches!(u[0] as u8, b'O' | b'A' | b'S' | b'N' | b'B' | b'R' | b'E')
                || (*s != "Object"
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
            let u = method.as_units();
            if matches!(u.len(), 4..=8)
                && matches!(u[0] as u8, b'e' | b'm' | b'r' | b's' | b't' | b'v')
                && (*method == "valueOf"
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
            let recv_tok = recv.get_token(ast);
            if (se_flags & !SideEffectFlags::MUTATES_THIS) == SideEffectFlags::NO_SIDE_EFFECTS {
                let definitely_non_local = matches!(
                    recv_tok,
                    Token::THIS
                        | Token::GETPROP
                        | Token::GETELEM
                        | Token::OPTCHAIN_GETPROP
                        | Token::OPTCHAIN_GETELEM
                ) || (recv_tok == Token::NAME
                    && recv
                        .string_payload(ast)
                        .is_some_and(|s| match s.as_units().len() {
                            3 => *s != "NaN",
                            8 => *s != "Infinity",
                            9 => *s != "undefined",
                            _ => true,
                        }));
                if !definitely_non_local && NodeUtil::evaluates_to_local_value(ast, recv) {
                    return false;
                }
            }
            !(recv_tok == Token::NAME
                && recv
                    .string_payload(ast)
                    .is_some_and(|s| s.as_units().len() == 4 && *s == "Math"))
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
    match n.get_token(ast) {
        Token::ASSIGN
        | Token::ASSIGN_BITOR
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
        | Token::ASSIGN_MOD
        | Token::ASSIGN_OR
        | Token::ASSIGN_AND
        | Token::ASSIGN_COALESCE => assign_target_definitely_has_side_effects(ast, n),
        Token::CALL | Token::OPTCHAIN_CALL | Token::TAGGED_TEMPLATELIT => {
            call_definitely_has_side_effects(ast, n)
        }
        Token::NEW => new_definitely_has_side_effects(ast, n),
        Token::INC
        | Token::DEC
        | Token::DELPROP
        | Token::AWAIT
        | Token::YIELD
        | Token::THROW
        | Token::DYNAMIC_IMPORT => true,
        _ => false,
    }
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
    match n.get_token(ast) {
        Token::ASSIGN
        | Token::ASSIGN_BITOR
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
        | Token::ASSIGN_MOD
        | Token::ASSIGN_OR
        | Token::ASSIGN_AND
        | Token::ASSIGN_COALESCE => assign_target_definitely_has_side_effects(ast, n),
        Token::CALL | Token::OPTCHAIN_CALL | Token::TAGGED_TEMPLATELIT => {
            call_definitely_has_side_effects(ast, n)
        }
        Token::NEW => new_definitely_has_side_effects(ast, n),
        Token::INC
        | Token::DEC
        | Token::DELPROP
        | Token::AWAIT
        | Token::YIELD
        | Token::THROW
        | Token::DYNAMIC_IMPORT => true,
        Token::COMMA if depth > 0 => {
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
        Token::AND | Token::OR if depth > 0 => {
            let Some(right) = n.get_last_child(ast) else {
                return false;
            };
            is_fixed_point_unused_expr(ast, right, depth - 1, rdc_active)
        }
        Token::HOOK if depth > 0 => {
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
        Token::SWITCH => stmt
            .get_second_child(ast)
            .is_some_and(|sb| sb.is_switch_body(ast)),
        Token::TRY => {
            if depth == 0 {
                return false;
            }
            let Some(try_block) = stmt.get_first_child(ast) else {
                return false;
            };
            if let Some(catch_block) = try_block.get_next(ast) {
                if catch_block.has_children(ast) {
                    return true;
                }
                if let Some(finally_block) = catch_block.get_next(ast)
                    && stmt_definitely_has_side_effects(ast, finally_block, depth - 1, rdc_active)
                {
                    return true;
                }
            }
            stmt_definitely_has_side_effects(ast, try_block, depth - 1, rdc_active)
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
        Token::AND | Token::OR | Token::COMMA | Token::COALESCE => {
            // Check rightmost child first so left-leaning `StatementFusion` comma chains return
            // `true` in O(1) without recursing down the left spine.
            if let Some(last) = expr.get_last_child(ast)
                && expr_definitely_has_side_effects(ast, last, depth - 1)
            {
                return true;
            }
            expr.get_first_child(ast)
                .is_some_and(|f| expr_definitely_has_side_effects(ast, f, depth - 1))
        }
        Token::HOOK => {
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

/// Pure `&Ast` structural check guaranteeing that `n` is a `NOT`/`AND`/`OR`/`COMMA` boolean tree
/// whose leaves are all `is_clean_condition_leaf` (zero `HOOK`s, unknown boolean value, non-literal,
/// untouched by `perform_condition_substitutions`, and valid precedence on every `CostNode` leaf).
fn all_clean_condition_leaves(ast: &Ast, n: NodeId, depth: u8) -> bool {
    if is_clean_condition_leaf(ast, n) {
        return true;
    }
    if depth == 0 {
        return false;
    }
    match n.get_token(ast) {
        Token::NOT => n
            .get_first_child(ast)
            .is_some_and(|c| all_clean_condition_leaves(ast, c, depth - 1)),
        Token::AND | Token::OR => {
            let Some(left) = n.get_first_child(ast) else {
                return false;
            };
            let Some(right) = left.get_next(ast) else {
                return false;
            };
            all_clean_condition_leaves(ast, left, depth - 1)
                && all_clean_condition_leaves(ast, right, depth - 1)
        }
        Token::COMMA => {
            let Some(left) = n.get_first_child(ast) else {
                return false;
            };
            let Some(right) = left.get_next(ast) else {
                return false;
            };
            crate::peephole_minimize_conditions::has_valid_precedence(left.get_token(ast))
                && all_clean_condition_leaves(ast, right, depth - 1)
        }
        _ => false,
    }
}

#[inline]
fn is_clean_condition(ast: &Ast, n: NodeId, depth: u8) -> bool {
    if is_clean_condition_leaf(ast, n) {
        return true;
    }
    all_clean_condition_leaves(ast, n, depth)
        && crate::peephole_minimize_conditions::is_clean_minimized_condition(ast, n, false)
}

/// Like `is_clean_condition`, but allows an unchanged leading `NOT` or `pos.len > neg.len`: valid
/// in `PREFER_UNNEGATED` contexts (`WHILE`, `FOR`, `DO`, `NOT` inner condition, `IF` without `else`
/// when not folding on `short_cond`, or when `RULE_MINIMIZE_CONDITIONS` is inactive).
#[inline]
fn is_clean_condition_allow_not(ast: &Ast, n: NodeId, depth: u8) -> bool {
    if is_clean_condition_leaf(ast, n) {
        return true;
    }
    if n.is_not(ast)
        && n.get_first_child(ast)
            .is_some_and(|inner| is_clean_non_complementable_condition_leaf(ast, inner))
    {
        return true;
    }
    all_clean_condition_leaves(ast, n, depth)
        && crate::peephole_minimize_conditions::is_clean_minimized_condition(ast, n, true)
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

/// Pure `&Ast` conservative check guaranteeing:
/// 1. `PeepholeMinimizeConditions::perform_condition_substitutions(compiler, n)` is a no-op,
/// 2. `get_side_effect_free_boolean_value(compiler, n) == Tri::UNKNOWN`, and
/// 3. every leaf reached by `compute_condition_cost` has valid precedence.
fn expr_result_no_cond_subst(ast: &Ast, n: NodeId, depth: u8) -> bool {
    let tok = n.get_token(ast);
    if (tok != Token::THROW && is_definitely_side_effectful_leaf(ast, n))
        || is_clean_condition_leaf(ast, n)
    {
        return true;
    }
    if depth == 0 {
        return false;
    }
    match tok {
        Token::NOT => n
            .get_first_child(ast)
            .is_some_and(|c| expr_result_no_cond_subst(ast, c, depth - 1)),
        Token::COMMA => {
            let Some(left) = n.get_first_child(ast) else {
                return false;
            };
            let Some(right) = left.get_next(ast) else {
                return false;
            };
            crate::peephole_minimize_conditions::has_valid_precedence(left.get_token(ast))
                && expr_result_no_cond_subst(ast, right, depth - 1)
        }
        Token::AND | Token::OR => {
            let Some(left) = n.get_first_child(ast) else {
                return false;
            };
            let Some(right) = left.get_next(ast) else {
                return false;
            };
            expr_result_no_cond_subst(ast, left, depth - 1)
                && expr_result_no_cond_subst(ast, right, depth - 1)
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
            crate::peephole_minimize_conditions::has_valid_precedence(cond.get_token(ast))
                && (is_definitely_side_effectful_leaf(ast, then_node)
                    || nodes_definitely_not_equal(ast, cond, then_node))
                && expr_result_no_cond_subst(ast, then_node, depth - 1)
                && expr_result_no_cond_subst(ast, else_node, depth - 1)
        }
        _ => false,
    }
}

/// Pure `&Ast` conservative check guaranteeing that `EXPR_RESULT(expr)` is left untouched by both
/// `PeepholeMinimizeConditions::perform_condition_substitutions` and `try_minimize_expr_result`
/// (producing a non-`NOT`, unchanged `MeasuredNode` with `positive.length <= negative.length`).
#[inline]
fn is_safe_expr_result_for_min_cond(ast: &Ast, expr: NodeId, depth: u8) -> bool {
    if is_definitely_side_effectful_leaf(ast, expr) {
        return true;
    }
    expr_result_no_cond_subst(ast, expr, depth)
        && crate::peephole_minimize_conditions::is_clean_minimized_condition(ast, expr, false)
}

#[inline]
fn is_single_expr_result_block(ast: &Ast, n: NodeId) -> bool {
    n.is_block(ast)
        && n.has_one_child(ast)
        && n.get_first_child(ast)
            .is_some_and(|c| c.is_expr_result(ast))
}

#[inline]
fn is_foldable_var_and_assign_branches(ast: &Ast, var_block: NodeId, expr_block: NodeId) -> bool {
    if !var_block.is_block(ast) || !var_block.has_one_child(ast) {
        return false;
    }
    let Some(var) = var_block.get_first_child(ast) else {
        return false;
    };
    if !var.is_var(ast) || !var.has_one_child(ast) {
        return false;
    }
    let Some(var_name) = var.get_first_child(ast) else {
        return false;
    };
    if !var_name.has_children(ast) || !var_name.is_name(ast) {
        return false;
    }
    let Some(expr_stmt) = expr_block.get_first_child(ast) else {
        return false;
    };
    let Some(assign) = expr_stmt.get_first_child(ast) else {
        return false;
    };
    assign.is_assign(ast)
        && assign.get_first_child(ast).is_some_and(|lhs| {
            lhs.is_name(ast) && lhs.string_payload(ast) == var_name.string_payload(ast)
        })
}

#[inline]
fn is_single_return_express_block(ast: &Ast, n: NodeId) -> bool {
    n.is_block(ast)
        && n.has_one_child(ast)
        && n.get_first_child(ast)
            .is_some_and(|c| c.is_return(ast) && c.has_one_child(ast))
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

/// Conservative read-only predicate guaranteeing `PeepholeRemoveDeadCode::try_optimize_switch`
/// leaves `switch_node` completely untouched (non-literal condition, non-trivial cases so neither
/// `try_optimize_default_case`, `is_useless_case`, constant-condition folding, nor
/// `try_remove_switch` can fire).
#[inline]
fn is_clean_switch_for_rdc(ast: &Ast, switch_node: NodeId) -> bool {
    let Some(cond) = switch_node.get_first_child(ast) else {
        return false;
    };
    let non_literal_cond = is_opaque_expr(ast, cond)
        || is_non_const_arith_expr(ast, cond)
        || matches!(
            cond.get_token(ast),
            Token::ADD
                | Token::TYPEOF
                | Token::BITNOT
                | Token::POS
                | Token::OPTCHAIN_GETPROP
                | Token::OPTCHAIN_GETELEM
                | Token::OPTCHAIN_CALL
        );
    if !non_literal_cond {
        return false;
    }
    let Some(switch_body) = cond.get_next(ast) else {
        return false;
    };
    let Some(first_case) = switch_body.get_first_child(ast) else {
        return false;
    };
    // Single default case is removed by `try_remove_switch`.
    if first_case.get_next(ast).is_none() && first_case.is_default_case(ast) {
        return false;
    }
    let mut prev_empty = false;
    let mut has_default = false;
    let mut saw_non_default_unlabeled_break = false;
    let mut cur = Some(first_case);
    while let Some(case) = cur {
        let is_default = case.is_default_case(ast);
        if !is_default && !case.is_case(ast) {
            return false;
        }
        // Any empty case immediately falling through to `default` is removed by
        // `try_optimize_default_case`.
        if is_default {
            if prev_empty {
                return false;
            }
            has_default = true;
        }
        let Some(block) = case.get_last_child(ast) else {
            return false;
        };
        if !block.is_block(ast) {
            return false;
        }
        if let Some(first_stmt) = block.get_first_child(ast) {
            // `is_useless_case` immediately returns `false` on any first statement other than
            // an unlabeled `BREAK` (which is itself not useless for a non-default case when a
            // surviving `default:` exists) or an uninitialized single-declarator `VAR`.
            match first_stmt.get_token(ast) {
                Token::BREAK if !first_stmt.has_children(ast) => {
                    if is_default {
                        return false;
                    }
                    saw_non_default_unlabeled_break = true;
                }
                Token::VAR
                    if first_stmt.has_one_child(ast)
                        && first_stmt.get_first_first_child(ast).is_none() =>
                {
                    return false;
                }
                _ => {}
            }
            prev_empty = false;
        } else {
            if is_default {
                return false;
            }
            prev_empty = true;
        }
        cur = case.get_next(ast);
    }
    // A trailing empty case (or chain of empty cases at the end) is useless and removed; a
    // non-default `case X: break;` is only kept when a surviving `default:` is present.
    !prev_empty && (!saw_non_default_unlabeled_break || has_default)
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
    let Some(first) = block.get_first_child(ast) else {
        return false;
    };
    let Some(last) = block.get_last_child(ast) else {
        return false;
    };
    if first == last || !first.is_expr_result(ast) {
        return false;
    }
    if block.get_parent(ast).is_some_and(|p| p.is_function(ast)) {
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

#[inline]
fn if_block_ends_with_unlabeled_exit(ast: &Ast, src_block: NodeId, exit_type: Token) -> bool {
    let exit_node = if src_block.is_block(ast) {
        let Some(last) = src_block.get_last_child(ast) else {
            return false;
        };
        last
    } else {
        src_block
    };
    exit_node.get_token(ast) == exit_type && !exit_node.has_children(ast)
}

#[inline]
fn non_last_if_has_unlabeled_exit(ast: &Ast, if_node: NodeId, exit_type: Token) -> bool {
    let Some(then_block) = if_node.get_second_child(ast) else {
        return true;
    };
    if if_block_ends_with_unlabeled_exit(ast, then_block, exit_type) {
        return true;
    }
    then_block
        .get_next(ast)
        .is_some_and(|eb| if_block_ends_with_unlabeled_exit(ast, eb, exit_type))
}

fn switch_may_have_unlabeled_exit(
    ast: &Ast,
    switch_node: NodeId,
    exit_type: Token,
    budget: &mut u32,
) -> bool {
    let Some(body) = switch_node.get_second_child(ast) else {
        return true;
    };
    let mut case = body.get_first_child(ast);
    while let Some(c) = case {
        let next = c.get_next(ast);
        let Some(block) = c.get_last_child(ast) else {
            return true;
        };
        if next.is_some() {
            if let Some(last) = block.get_last_child(ast)
                && last.is_break(ast)
                && !last.has_children(ast)
                && let Some(prev) = last.get_previous(ast)
                && stmt_may_have_unlabeled_exit(ast, prev, exit_type, budget)
            {
                return true;
            }
        } else if stmt_may_have_unlabeled_exit(ast, block, exit_type, budget) {
            return true;
        }
        case = next;
    }
    false
}

/// Exact structural match with `MinimizeExitPoints::try_minimize_exits` for an unlabeled exit token
/// (`Token::RETURN`, `Token::CONTINUE`, or `Token::BREAK`). Never descends into nested loops,
/// functions, expressions, or non-last `BLOCK` children (other than checking top-level `IF` branch
/// tails matching `try_minimize_if_block_exits`).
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
                let next = child.get_next(ast);
                if next.is_some() {
                    if child.is_if(ast) && non_last_if_has_unlabeled_exit(ast, child, exit_type) {
                        return true;
                    }
                } else {
                    return stmt_may_have_unlabeled_exit(ast, child, exit_type, budget);
                }
                c = next;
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
            if exit_type == Token::BREAK {
                return false;
            }
            switch_may_have_unlabeled_exit(ast, n, exit_type, budget)
        }
        _ => false,
    }
}

#[inline]
fn stmt_may_be_dead_code_exit(ast: &Ast, cur: NodeId) -> bool {
    match cur.get_token(ast) {
        Token::BREAK | Token::CONTINUE | Token::RETURN | Token::THROW => true,
        Token::SWITCH => {
            // `PeepholeRemoveDeadCode::is_switch_exit` requires a `DEFAULT_CASE` and every
            // non-empty (or final) case block to end in `RETURN`, `THROW`, or labeled `BREAK`.
            let Some(body) = cur.get_second_child(ast) else {
                return true;
            };
            let mut has_default = false;
            let mut case = body.get_first_child(ast);
            while let Some(c) = case {
                let next_case = c.get_next(ast);
                if c.is_default_case(ast) {
                    has_default = true;
                }
                if let Some(block) = c.get_last_child(ast)
                    && (block.has_children(ast) || next_case.is_none())
                    && !block.get_last_child(ast).is_some_and(|last| {
                        matches!(last.get_token(ast), Token::RETURN | Token::THROW)
                            || (last.is_break(ast) && last.has_children(ast))
                    })
                {
                    return false;
                }
                case = next_case;
            }
            has_default
        }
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
    // Rust-only (performance divergence): check `next` first because most statements are not
    // followed by an `IF` or conditional `EXPR_RESULT`.
    let (cond, is_coalesce) = match next.get_token(ast) {
        Token::IF => (next.get_first_child(ast), false),
        Token::EXPR_RESULT => match next.get_first_child(ast) {
            Some(c) => match c.get_token(ast) {
                Token::HOOK | Token::AND | Token::OR => (c.get_first_child(ast), false),
                Token::COALESCE => (c.get_first_child(ast), true),
                _ => return false,
            },
            None => return false,
        },
        _ => return false,
    };
    let Some(cond) = cond else {
        return false;
    };
    if !cond.is_name(ast) {
        return false;
    }
    let (lhs_name, rhs) = if NodeUtil::is_expr_assign(ast, cur) {
        let Some(assign) = cur.get_first_child(ast) else {
            return false;
        };
        let Some(lhs) = assign.get_first_child(ast) else {
            return false;
        };
        if !lhs.is_name(ast) {
            return false;
        }
        let Some(rhs) = lhs.get_next(ast) else {
            return false;
        };
        (lhs, rhs)
    } else if NodeUtil::is_name_declaration(ast, Some(cur)) && cur.has_one_child(ast) {
        let Some(first) = cur.get_first_child(ast) else {
            return false;
        };
        if !first.is_name(ast) {
            return false;
        }
        let Some(rhs) = first.get_first_child(ast) else {
            return false;
        };
        (first, rhs)
    } else {
        return false;
    };
    if !lhs_name.matches_name_node(ast, cond) {
        return false;
    }
    if is_coalesce {
        !is_opaque_expr(ast, rhs)
    } else {
        !has_unknown_boolean_value(ast, rhs, 4)
    }
}

#[inline]
fn block_has_collect_prop_assign(ast: &Ast, cur: NodeId, next: NodeId) -> bool {
    // Rust-only (performance divergence): check `cur`'s `{}` / `[]` initializer first (rejects
    // >99% of statements in 1–2 token reads instead of traversing `next` on every assignment).
    let (assigned_name, assigned_val) = match cur.get_token(ast) {
        Token::VAR | Token::LET | Token::CONST => {
            if !cur.has_one_child(ast) {
                return false;
            }
            let Some(name) = cur.get_first_child(ast) else {
                return false;
            };
            (name, name.get_first_child(ast))
        }
        Token::EXPR_RESULT => {
            let Some(assign) = cur.get_first_child(ast) else {
                return false;
            };
            if !assign.is_assign(ast) {
                return false;
            }
            let Some(lhs) = assign.get_first_child(ast) else {
                return false;
            };
            (lhs, assign.get_last_child(ast))
        }
        _ => return false,
    };
    let Some(val) = assigned_val else {
        return false;
    };
    let val_tok = val.get_token(ast);
    if !matches!(val_tok, Token::OBJECTLIT | Token::ARRAYLIT) {
        return false;
    }
    if !assigned_name.is_name(ast) {
        return false;
    }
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
    if val_tok == Token::ARRAYLIT
        && (!next_lhs.is_get_elem(ast)
            || !next_lhs
                .get_second_child(ast)
                .is_some_and(|p| p.is_number(ast)))
    {
        return false;
    }
    if next_lhs
        .get_next(ast)
        .is_some_and(|rhs| is_definitely_side_effectful_leaf(ast, rhs))
    {
        return false;
    }
    assigned_name.string_payload(ast) == next_obj.string_payload(ast)
}

#[inline]
fn block_has_replace_if(ast: &Ast, cur: NodeId, next: Option<NodeId>) -> bool {
    if !cur.is_if(ast) {
        return false;
    }
    let Some(then_branch) = cur.get_second_child(ast) else {
        return true;
    };
    if then_branch.get_next(ast).is_some() {
        statement_must_exit_parent(ast, then_branch)
    } else if is_single_return_block(ast, then_branch)
        && let Some(nx) = next
    {
        match nx.get_token(ast) {
            Token::IF => {
                let Some(next_then) = nx.get_second_child(ast) else {
                    return true;
                };
                if !nodes_definitely_not_equal(ast, then_branch, next_then) {
                    return true;
                }
                next_then
                    .get_next(ast)
                    .is_some_and(|ne| !nodes_definitely_not_equal(ast, then_branch, ne))
            }
            Token::RETURN => nx.has_one_child(ast),
            _ => false,
        }
    } else {
        false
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

#[inline]
fn skip_finally_nodes_ast(ast: &Ast, mut n: Option<NodeId>) -> Option<NodeId> {
    while let Some(node) = n
        && let Some(parent) = node.get_parent(ast)
        && NodeUtil::is_try_finally_node(ast, parent, node)
    {
        n = ControlFlowAnalysis::compute_follow_node(ast, node);
    }
    n
}

/// Pure `&Ast` conservative check guaranteeing both `PeepholeMinimizeConditions::try_remove_redundant_exit`
/// and `try_replace_exit_with_break` leave `RETURN` / `THROW` node `n` untouched (for both
/// value-bearing and bare `return;` exits at any nesting depth).
fn is_safe_exit_for_min_cond(ast: &Ast, n: NodeId, token: Token) -> bool {
    let has_value = token == Token::THROW || n.has_children(ast);
    // Fast path: `return expr;` / `throw expr;` at the end of a function body.
    if has_value
        && n.get_next(ast).is_none()
        && let Some(parent) = n.get_parent(ast)
        && parent.is_block(ast)
        && parent.get_parent(ast).is_some_and(|gp| gp.is_function(ast))
    {
        return true;
    }
    // Check `try_remove_redundant_exit`:
    let follow = skip_finally_nodes_ast(ast, ControlFlowAnalysis::compute_follow_node(ast, n));
    match follow {
        None => {
            if !has_value {
                return false;
            }
        }
        Some(f) => {
            if f.get_token(ast) == token && n.is_equivalent_to(ast, f) {
                return false;
            }
        }
    }
    // Check `try_replace_exit_with_break`: find enclosing break target.
    let mut break_target = n;
    while !ControlFlowAnalysis::is_break_target(ast, break_target, None) {
        if break_target.is_function(ast) || break_target.is_script(ast) {
            return true;
        }
        let Some(p) = break_target.get_parent(ast) else {
            return false;
        };
        break_target = p;
    }
    let bt_follow = skip_finally_nodes_ast(
        ast,
        ControlFlowAnalysis::compute_follow_node(ast, break_target),
    );
    match bt_follow {
        None => has_value,
        Some(f) => !(f.get_token(ast) == token && n.is_equivalent_to(ast, f)),
    }
}

#[inline]
fn is_goog_weak_usage_call_fast(ast: &Ast, call: NodeId) -> bool {
    let Some(target) = call.get_first_child(ast) else {
        return false;
    };
    match target.get_token(ast) {
        Token::NAME => target
            .string_payload(ast)
            .is_some_and(|s| s.as_units().len() == 14 && *s == "goog$weakUsage"),
        Token::GETPROP => target.get_first_child(ast).is_some_and(|recv| {
            recv.is_name(ast)
                && target
                    .string_payload(ast)
                    .is_some_and(|prop| prop.as_units().len() == 9 && *prop == "weakUsage")
                && recv
                    .string_payload(ast)
                    .is_some_and(|r| r.as_units().len() == 4 && *r == "goog")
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
    const ALL_ONE_TOKENS: [u16; Token::PLACEHOLDER3 as usize + 1] =
        [u16::MAX; Token::PLACEHOLDER3 as usize + 1];
    let bits = WorklistBitMap::from_prescreen_flags(ctx.rules);
    node_candidate_mask::<true>(
        ctx.ast,
        ctx.rules,
        ctx.normalized,
        &bits,
        &ALL_ONE_TOKENS,
        n,
        token,
        true,
    ) != 0
}

/// Rust-only (performance divergence): unified read-only candidate mask evaluator shared by
/// parallel prescreening (`STOP_ON_FIRST = true`) and parallel exact-post-order worklist
/// collection (`STOP_ON_FIRST = false`). Returns a bitmask of passes in `bits` that may change
/// `n`; any omitted pass bit is mathematically guaranteed to produce zero AST changes, zero
/// diagnostics, and zero new script features on `n` (assuming no descendant changed when
/// `clean_below == true`).
#[inline]
#[allow(clippy::too_many_arguments)]
fn node_candidate_mask<const STOP_ON_FIRST: bool>(
    ast: &Ast,
    rules: u16,
    normalized: bool,
    bits: &WorklistBitMap,
    token_masks: &[u16; Token::PLACEHOLDER3 as usize + 1],
    n: NodeId,
    token: Token,
    clean_below: bool,
) -> u16 {
    let fallback = || token_masks.get(token as usize).copied().unwrap_or(u16::MAX);
    let rdc_active = clean_below && bits.remove_dead != 0;

    match token {
        Token::NAME => {
            if bits.sub_alt() != 0
                && normalized
                && let Some(s) = n.string_payload(ast)
                && s.as_units().len() == 9
                && *s == "undefined"
            {
                bits.sub_alt()
            } else {
                0
            }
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
        | Token::EXPORT_SPEC => 0,

        Token::GETPROP => {
            if (bits.sub_alt() | bits.fold_const()) == 0 {
                return 0;
            }
            let Some(left) = n.get_first_child(ast) else {
                return fallback();
            };
            match left.get_token(ast) {
                Token::NAME => {
                    if bits.sub_alt() != 0
                        && normalized
                        && left.string_payload(ast).is_some_and(|s| *s == "window")
                        && n.string_payload(ast).is_some_and(|p| {
                            *p == "Object"
                                || *p == "Array"
                                || *p == "Error"
                                || *p == "RegExp"
                                || *p == "Math"
                        })
                    {
                        bits.sub_alt()
                    } else {
                        0
                    }
                }
                Token::OBJECTLIT | Token::ARRAYLIT | Token::STRINGLIT => bits.fold_const(),
                _ => 0,
            }
        }

        Token::CALL => {
            if (bits.fold_const() | bits.known_methods | bits.sub_alt()) == 0 {
                return 0;
            }
            let Some(target) = n.get_first_child(ast) else {
                return fallback();
            };
            let mut mask = 0u16;
            if bits.fold_const() != 0
                && target.is_get_prop(ast)
                && target
                    .string_payload(ast)
                    .is_none_or(|prop| prop.as_units().len() == 16 && *prop == "defineProperties")
            {
                mask |= bits.fold_const();
                if STOP_ON_FIRST {
                    return mask;
                }
            }
            if bits.known_methods != 0
                && is_known_methods_call_candidate(
                    ast,
                    n,
                    target,
                    normalized,
                    (rules & RULE_REPLACE_KNOWN_METHODS_LATE) != 0,
                )
            {
                mask |= bits.known_methods;
                if STOP_ON_FIRST {
                    return mask;
                }
            }
            if bits.sub_alt() != 0 && is_sub_alt_call_candidate(ast, target, normalized) {
                mask |= bits.sub_alt();
            }
            mask
        }

        Token::NEW => {
            let mut mask = 0u16;
            if bits.sub_alt() != 0
                && normalized
                && let Some(first) = n.get_first_child(ast)
                && first.is_name(ast)
                && first.string_payload(ast).is_some_and(|s| {
                    *s == "Object" || *s == "Array" || *s == "Error" || *s == "RegExp"
                })
            {
                mask |= bits.sub_alt();
                if STOP_ON_FIRST {
                    return mask;
                }
            }
            if bits.fold_const() != 0
                && let Some(parent) = n.get_parent(ast)
                && (parent.is_add(ast)
                    || (parent.is_get_elem(ast) && parent.get_last_child(ast) == Some(n)))
            {
                mask |= bits.fold_const();
            }
            mask
        }

        Token::TRUE | Token::FALSE => bits.sub_alt_late,

        Token::ASSIGN => {
            if (bits.remove_dead | bits.fold_const_late) == 0 {
                return 0;
            }
            let (Some(left), Some(right)) = (
                n.get_first_child(ast),
                n.get_first_child(ast).and_then(|l| l.get_next(ast)),
            ) else {
                return fallback();
            };
            let mut mask = 0u16;
            if bits.fold_const_late != 0 && is_foldable_assign_candidate(ast, left, right) {
                mask |= bits.fold_const_late;
                if STOP_ON_FIRST {
                    return mask;
                }
            }
            if bits.remove_dead != 0 && is_dead_assign_candidate(ast, left, right) {
                mask |= bits.remove_dead;
            }
            mask
        }

        Token::ASSIGN_SUB => {
            let mut mask = bits.fold_const_early;
            if STOP_ON_FIRST && mask != 0 {
                return mask;
            }
            if (bits.sub_alt() | bits.fold_const_late) == 0 {
                return mask;
            }
            let Some(right) = n.get_last_child(ast) else {
                return fallback();
            };
            if bits.sub_alt() != 0 {
                let target = if right.is_neg(ast) {
                    right.get_first_child(ast)
                } else {
                    Some(right)
                };
                if target.is_none_or(|t| t.is_number(ast) && t.get_double(ast) == 1.0) {
                    mask |= bits.sub_alt();
                    if STOP_ON_FIRST {
                        return mask;
                    }
                }
            }
            if bits.fold_const_late != 0
                && !right.is_number(ast)
                && !is_neg_positive_finite_number(ast, right)
                && !is_arith_operand_unknown(ast, right)
            {
                mask |= bits.fold_const_late;
            }
            mask
        }

        Token::ASSIGN_ADD | Token::ASSIGN_EXPONENT => bits.fold_const_early,

        Token::ASSIGN_BITOR
        | Token::ASSIGN_BITXOR
        | Token::ASSIGN_BITAND
        | Token::ASSIGN_LSH
        | Token::ASSIGN_RSH
        | Token::ASSIGN_URSH
        | Token::ASSIGN_MUL
        | Token::ASSIGN_DIV
        | Token::ASSIGN_MOD => {
            let mut mask = bits.fold_const_early;
            if STOP_ON_FIRST && mask != 0 {
                return mask;
            }
            if bits.fold_const_late != 0 {
                let Some(right) = n.get_last_child(ast) else {
                    return fallback();
                };
                if !right.is_number(ast)
                    && !is_neg_positive_finite_number(ast, right)
                    && !is_arith_operand_unknown(ast, right)
                {
                    mask |= bits.fold_const_late;
                }
            }
            mask
        }

        Token::EXPR_RESULT => {
            if (bits.remove_dead | bits.min_cond | bits.sub_alt_early) == 0 {
                return 0;
            }
            let Some(first) = n.get_first_child(ast) else {
                return fallback();
            };
            let mut mask = 0u16;
            if bits.sub_alt_early != 0 && first.is_comma(ast) {
                mask |= bits.sub_alt_early;
                if STOP_ON_FIRST {
                    return mask;
                }
            }
            if bits.remove_dead != 0 && !is_fixed_point_unused_expr(ast, first, 16, rdc_active) {
                mask |= bits.remove_dead;
                if STOP_ON_FIRST {
                    return mask;
                }
            }
            if bits.min_cond != 0 && !is_safe_expr_result_for_min_cond(ast, first, 8) {
                mask |= bits.min_cond;
            }
            mask
        }

        Token::VAR => {
            if bits.remove_dead != 0
                && n.get_first_child(ast)
                    .is_some_and(|c| c.is_destructuring_lhs(ast))
            {
                bits.remove_dead
            } else {
                0
            }
        }

        Token::LET | Token::CONST => {
            let mut mask = bits.opt_let_const;
            if bits.remove_dead != 0
                && n.get_first_child(ast)
                    .is_some_and(|c| c.is_destructuring_lhs(ast))
            {
                mask |= bits.remove_dead;
            }
            mask
        }

        Token::RETURN => {
            let mut mask = 0u16;
            if bits.sub_alt() != 0
                && let Some(first) = n.get_first_child(ast)
                && (first.is_void(ast)
                    || (first.is_name(ast)
                        && first
                            .string_payload(ast)
                            .is_some_and(|s| s.as_units().len() == 9 && *s == "undefined")))
            {
                mask |= bits.sub_alt();
                if STOP_ON_FIRST {
                    return mask;
                }
            }
            if bits.min_cond != 0
                && (normalized || !n.has_children(ast))
                && !is_safe_exit_for_min_cond(ast, n, Token::RETURN)
            {
                mask |= bits.min_cond;
            }
            mask
        }

        Token::THROW => {
            if bits.min_cond != 0 && normalized && !is_safe_exit_for_min_cond(ast, n, Token::THROW)
            {
                bits.min_cond
            } else {
                0
            }
        }

        Token::GETELEM => {
            if bits.fold_const() != 0
                && n.get_first_child(ast).is_none_or(|left| {
                    matches!(
                        left.get_token(ast),
                        Token::ARRAYLIT | Token::STRINGLIT | Token::OBJECTLIT
                    )
                })
            {
                bits.fold_const()
            } else {
                0
            }
        }

        Token::VOID => {
            if bits.fold_const() != 0
                && !n
                    .get_first_child(ast)
                    .is_some_and(|c| c.is_number(ast) && c.get_double(ast) == 0.0)
            {
                bits.fold_const()
            } else {
                0
            }
        }

        Token::TYPEOF => {
            if bits.fold_const() != 0
                && !n
                    .get_first_child(ast)
                    .is_some_and(|c| is_opaque_expr(ast, c))
            {
                bits.fold_const()
            } else {
                0
            }
        }

        Token::ARRAYLIT => {
            let mut mask = 0u16;
            if bits.fold_const() != 0 {
                let mut c = n.get_first_child(ast);
                while let Some(elem) = c {
                    if elem.is_spread(ast) {
                        mask |= bits.fold_const();
                        if STOP_ON_FIRST {
                            return mask;
                        }
                        break;
                    }
                    c = elem.get_next(ast);
                }
            }
            if bits.sub_alt_late != 0 && is_late_string_array_candidate(ast, n) {
                mask |= bits.sub_alt_late;
            }
            mask
        }

        Token::OBJECTLIT => {
            if bits.fold_const() != 0 {
                let mut c = n.get_first_child(ast);
                while let Some(elem) = c {
                    if elem.is_spread(ast) {
                        return bits.fold_const();
                    }
                    c = elem.get_next(ast);
                }
            }
            0
        }

        Token::NOT => {
            if (bits.fold_const() | bits.min_cond) == 0 {
                return 0;
            }
            let Some(first) = n.get_first_child(ast) else {
                return fallback();
            };
            if is_clean_non_complementable_condition_leaf(ast, first) {
                return 0;
            }
            // `!0` and `!1` are left untouched in late mode (and by PeepholeMinimizeConditions).
            if first.is_number(ast) && matches!(first.get_double(ast), 0.0 | 1.0) {
                return bits.fold_const_early;
            }
            // `!!x` for an opaque (non-boolean-result) expression `x`.
            if first.is_not(ast)
                && first
                    .get_first_child(ast)
                    .is_some_and(|inner| is_opaque_expr(ast, inner))
            {
                return 0;
            }
            // `!(a && b)`, `!(a || b)`, `!(a, b)` when the inner condition is already minimal.
            if matches!(first.get_token(ast), Token::AND | Token::OR | Token::COMMA)
                && is_clean_condition_allow_not(ast, first, 3)
            {
                return 0;
            }
            // `!(a == b)` has `Tri::UNKNOWN` boolean value; only `PeepholeMinimizeConditions`
            // complements comparison operators.
            if matches!(
                first.get_token(ast),
                Token::EQ | Token::NE | Token::SHEQ | Token::SHNE
            ) {
                return bits.min_cond;
            }
            bits.fold_const() | bits.min_cond
        }

        Token::POS => {
            if bits.fold_const() != 0
                && !n
                    .get_first_child(ast)
                    .is_some_and(|c| is_opaque_expr(ast, c))
            {
                bits.fold_const()
            } else {
                0
            }
        }

        Token::NEG => {
            if bits.fold_const() != 0
                && !n
                    .get_first_child(ast)
                    .is_some_and(|c| c.is_number(ast) || is_arith_operand_unknown(ast, c))
            {
                bits.fold_const()
            } else {
                0
            }
        }

        Token::BITNOT => {
            if bits.fold_const() != 0
                && !n
                    .get_first_child(ast)
                    .is_some_and(|c| is_arith_operand_unknown(ast, c))
            {
                bits.fold_const()
            } else {
                0
            }
        }

        Token::EQ | Token::NE | Token::SHEQ | Token::SHNE => {
            if bits.fold_const() != 0 && is_foldable_eq_candidate(ast, n) {
                bits.fold_const()
            } else {
                0
            }
        }

        Token::LT | Token::GT | Token::LE | Token::GE => {
            if bits.fold_const() != 0 && is_foldable_rel_candidate(ast, n) {
                bits.fold_const()
            } else {
                0
            }
        }

        Token::ADD => {
            if bits.fold_const() != 0 && is_foldable_add_candidate(ast, n) {
                bits.fold_const()
            } else {
                0
            }
        }

        Token::SUB => {
            if bits.fold_const() != 0 && is_foldable_sub_candidate(ast, n) {
                bits.fold_const()
            } else {
                0
            }
        }

        Token::MUL => {
            let mut mask = 0u16;
            if bits.sub_alt_late != 0
                && n.get_last_child(ast).is_none_or(|right| {
                    matches!(right.get_token(ast), Token::MUL | Token::DIV | Token::MOD)
                })
            {
                mask |= bits.sub_alt_late;
                if STOP_ON_FIRST {
                    return mask;
                }
            }
            if bits.fold_const() != 0 && is_foldable_mul_candidate(ast, n) {
                mask |= bits.fold_const();
            }
            mask
        }

        Token::DIV => {
            if bits.fold_const() != 0 && is_foldable_div_candidate(ast, n) {
                bits.fold_const()
            } else {
                0
            }
        }

        Token::MOD | Token::EXPONENT | Token::LSH | Token::RSH | Token::URSH => {
            if bits.fold_const() == 0 {
                return 0;
            }
            let (Some(left), Some(right)) = (
                n.get_first_child(ast),
                n.get_first_child(ast).and_then(|l| l.get_next(ast)),
            ) else {
                return bits.fold_const();
            };
            let l_unk = is_arith_operand_unknown(ast, left);
            let r_unk = is_arith_operand_unknown(ast, right);
            if !((l_unk && (r_unk || is_const_number_no_convert(ast, right)))
                || (r_unk && is_const_number_no_convert(ast, left)))
            {
                bits.fold_const()
            } else {
                0
            }
        }

        Token::BITAND | Token::BITOR | Token::BITXOR => {
            let mut mask = 0u16;
            if bits.sub_alt_late != 0
                && n.get_last_child(ast)
                    .is_none_or(|right| right.get_token(ast) == token)
            {
                mask |= bits.sub_alt_late;
                if STOP_ON_FIRST {
                    return mask;
                }
            }
            if bits.fold_const() != 0 && is_foldable_bitop_candidate(ast, n, token) {
                mask |= bits.fold_const();
            }
            mask
        }

        Token::AND | Token::OR => {
            if (bits.fold_const() | bits.sub_alt_late) == 0 {
                return 0;
            }
            let (Some(left), Some(right)) = (
                n.get_first_child(ast),
                n.get_first_child(ast).and_then(|l| l.get_next(ast)),
            ) else {
                return fallback();
            };
            let mut mask = 0u16;
            if bits.sub_alt_late != 0 && right.get_token(ast) == token {
                mask |= bits.sub_alt_late;
                if STOP_ON_FIRST {
                    return mask;
                }
            }
            if bits.fold_const() != 0
                && (!has_unknown_boolean_value(ast, left, 4)
                    || (n.get_parent(ast).is_some_and(|p| {
                        p.get_token(ast) == token && p.get_first_child(ast) == Some(n)
                    }) && !has_unknown_boolean_value(ast, right, 4)
                        && !is_definitely_side_effectful_leaf(ast, right)))
            {
                mask |= bits.fold_const();
            }
            mask
        }

        Token::BLOCK => {
            let mut mask = 0u16;
            let parent = n.get_parent(ast);
            let parent_tok = parent.map(|p| p.get_token(ast));
            let mut check_min_exit =
                bits.min_exit != 0 && parent_tok.is_none_or(|t| t == Token::FUNCTION);
            let mut check_rdc = bits.remove_dead != 0;
            if check_rdc {
                let merge_or_drop = match parent_tok {
                    None => !n.is_synthetic_block(ast),
                    Some(Token::BLOCK | Token::SCRIPT | Token::MODULE_BODY) => {
                        !n.is_synthetic_block(ast)
                            && (normalized || NodeUtil::can_merge_block(ast, n))
                    }
                    Some(Token::CLASS_MEMBERS) => {
                        !n.has_children(ast) && !n.is_synthetic_block(ast)
                    }
                    _ => false,
                };
                if merge_or_drop {
                    mask |= bits.remove_dead;
                    if STOP_ON_FIRST {
                        return mask;
                    }
                    check_rdc = false;
                }
            }
            let mut check_fusion = bits.stmt_fusion != 0 && parent_tok != Some(Token::FUNCTION);
            let mut check_min_cond = bits.min_cond != 0;
            let mut check_collect = bits.collect_prop != 0;
            let mut check_exploit = bits.exploit_assigns != 0;
            if check_fusion
                || check_rdc
                || check_min_cond
                || check_collect
                || check_exploit
                || check_min_exit
            {
                let mut cur = n.get_first_child(ast);
                let mut count = 0usize;
                let mut all_prev_expr_result = true;
                let mut last_node = None;
                while let Some(c) = cur {
                    let next = c.get_next(ast);
                    let c_tok = c.get_token(ast);
                    if check_min_exit {
                        let hit = if next.is_some() {
                            c_tok == Token::IF
                                && non_last_if_has_unlabeled_exit(ast, c, Token::RETURN)
                        } else {
                            let mut budget = 256u32;
                            stmt_may_have_unlabeled_exit(ast, c, Token::RETURN, &mut budget)
                        };
                        if hit {
                            mask |= bits.min_exit;
                            if STOP_ON_FIRST {
                                return mask;
                            }
                            check_min_exit = false;
                        }
                    }
                    if check_fusion {
                        count += 1;
                        if next.is_some() {
                            if c_tok != Token::EXPR_RESULT {
                                all_prev_expr_result = false;
                                check_fusion = false;
                            }
                        } else {
                            last_node = Some(c);
                        }
                    }
                    if check_rdc {
                        let hit = (!stmt_definitely_has_side_effects(ast, c, 4, rdc_active)
                            && !(c_tok == Token::SCRIPT
                                || (c_tok == Token::BLOCK && c.is_synthetic_block(ast))))
                            || (next.is_some()
                                && matches!(
                                    c_tok,
                                    Token::BREAK
                                        | Token::CONTINUE
                                        | Token::RETURN
                                        | Token::THROW
                                        | Token::SWITCH
                                        | Token::TRY
                                )
                                && stmt_may_be_dead_code_exit(ast, c))
                            || next.is_some_and(|nx| {
                                matches!(
                                    c_tok,
                                    Token::EXPR_RESULT | Token::VAR | Token::LET | Token::CONST
                                ) && block_has_conditional_after_assign(ast, c, nx)
                            });
                        if hit {
                            mask |= bits.remove_dead;
                            if STOP_ON_FIRST {
                                return mask;
                            }
                            check_rdc = false;
                        }
                    }
                    if check_min_cond && c_tok == Token::IF && block_has_replace_if(ast, c, next) {
                        mask |= bits.min_cond;
                        if STOP_ON_FIRST {
                            return mask;
                        }
                        check_min_cond = false;
                    }
                    if check_collect
                        && let Some(nx) = next
                        && matches!(
                            c_tok,
                            Token::EXPR_RESULT | Token::VAR | Token::LET | Token::CONST
                        )
                        && ((matches!(c_tok, Token::VAR | Token::LET | Token::CONST)
                            && !c.has_one_child(ast)
                            && is_prop_assign_to_name_fast(ast, nx))
                            || block_has_collect_prop_assign(ast, c, nx))
                    {
                        mask |= bits.collect_prop;
                        if STOP_ON_FIRST {
                            return mask;
                        }
                        check_collect = false;
                    }
                    if check_exploit
                        && c_tok == Token::EXPR_RESULT
                        && let Some(nx) = next
                        && block_has_exploit_assign(ast, c, nx)
                    {
                        mask |= bits.exploit_assigns;
                        if STOP_ON_FIRST {
                            return mask;
                        }
                        check_exploit = false;
                    }
                    if !(check_fusion
                        || check_rdc
                        || check_min_cond
                        || check_collect
                        || check_exploit
                        || check_min_exit)
                    {
                        break;
                    }
                    cur = next;
                }
                if check_fusion
                    && count >= 2
                    && all_prev_expr_result
                    && let Some(last) = last_node
                    && is_fusable_last_stmt(ast, last)
                {
                    mask |= bits.stmt_fusion;
                }
            }
            mask
        }

        Token::SCRIPT => {
            bits.remove_dead
                | bits.collect_prop
                | bits.exploit_assigns
                | if !normalized { bits.min_exit } else { 0 }
        }

        Token::MODULE_BODY => bits.exploit_assigns,

        Token::IF => {
            if (bits.remove_dead | bits.min_cond) == 0 {
                return 0;
            }
            let Some(cond) = n.get_first_child(ast) else {
                return fallback();
            };
            let Some(then_branch) = cond.get_next(ast) else {
                return fallback();
            };
            let else_branch = then_branch.get_next(ast);
            let mut mask = 0u16;
            if bits.remove_dead != 0 {
                let check_cond = !STOP_ON_FIRST || bits.min_cond == 0;
                if (check_cond && !has_unknown_boolean_value(ast, cond, 4))
                    || !stmt_definitely_has_side_effects(ast, then_branch, 3, rdc_active)
                    || else_branch
                        .is_some_and(|eb| !stmt_definitely_has_side_effects(ast, eb, 3, rdc_active))
                {
                    mask |= bits.remove_dead;
                    if STOP_ON_FIRST {
                        return mask;
                    }
                }
            }
            if bits.min_cond != 0
                && !is_clean_if_for_min_cond(
                    ast,
                    cond,
                    then_branch,
                    else_branch,
                    normalized,
                    (rules & RULE_MINIMIZE_CONDITIONS_EARLY) != 0,
                )
            {
                mask |= bits.min_cond;
            }
            mask
        }

        Token::FOR => {
            if (bits.remove_dead | bits.min_cond | bits.min_exit) == 0 {
                return 0;
            }
            let Some(init) = n.get_first_child(ast) else {
                return fallback();
            };
            let Some(cond) = init.get_next(ast) else {
                return fallback();
            };
            let Some(incr) = cond.get_next(ast) else {
                return fallback();
            };
            let Some(body) = incr.get_next(ast) else {
                return fallback();
            };
            let mut mask = 0u16;
            if bits.remove_dead != 0 {
                let cond_ok = cond.is_empty(ast) || has_unknown_boolean_value(ast, cond, 4);
                let init_ok = init.is_empty(ast)
                    || NodeUtil::is_name_declaration(ast, Some(init))
                    || is_fixed_point_unused_expr(ast, init, 4, rdc_active);
                let incr_ok =
                    incr.is_empty(ast) || is_fixed_point_unused_expr(ast, incr, 4, rdc_active);
                if !(cond_ok && init_ok && incr_ok) {
                    mask |= bits.remove_dead;
                    if STOP_ON_FIRST {
                        return mask;
                    }
                }
            }
            if bits.min_cond != 0
                && (((rules & RULE_MINIMIZE_CONDITIONS_EARLY) == 0
                    && is_joinable_for_condition(ast, n))
                    || (!cond.is_empty(ast) && !is_clean_condition_allow_not(ast, cond, 12)))
            {
                mask |= bits.min_cond;
                if STOP_ON_FIRST {
                    return mask;
                }
            }
            if bits.min_exit != 0 {
                let mut budget = 256u32;
                if stmt_may_have_unlabeled_exit(ast, body, Token::CONTINUE, &mut budget) {
                    mask |= bits.min_exit;
                }
            }
            mask
        }

        Token::WHILE => {
            if (bits.min_cond | bits.min_exit) == 0 {
                return 0;
            }
            let Some(cond) = n.get_first_child(ast) else {
                return fallback();
            };
            let Some(body) = cond.get_next(ast) else {
                return fallback();
            };
            let mut mask = 0u16;
            if bits.min_cond != 0 && !is_clean_condition_allow_not(ast, cond, 12) {
                mask |= bits.min_cond;
                if STOP_ON_FIRST {
                    return mask;
                }
            }
            if bits.min_exit != 0 {
                let mut budget = 256u32;
                if stmt_may_have_unlabeled_exit(ast, body, Token::CONTINUE, &mut budget) {
                    mask |= bits.min_exit;
                }
            }
            mask
        }

        Token::DO => {
            if (bits.remove_dead | bits.min_cond | bits.min_exit) == 0 {
                return 0;
            }
            let Some(body) = n.get_first_child(ast) else {
                return fallback();
            };
            let Some(cond) = body.get_next(ast) else {
                return fallback();
            };
            let mut mask = 0u16;
            let cond_unknown_bool = has_unknown_boolean_value(ast, cond, 4);
            if bits.remove_dead != 0
                && (!cond_unknown_bool || !body.is_block(ast) || !body.has_children(ast))
            {
                mask |= bits.remove_dead;
                if STOP_ON_FIRST {
                    return mask;
                }
            }
            if bits.min_cond != 0 && !is_clean_condition_allow_not(ast, cond, 12) {
                mask |= bits.min_cond;
                if STOP_ON_FIRST {
                    return mask;
                }
            }
            if bits.min_exit != 0 {
                if !cond_unknown_bool {
                    mask |= bits.min_exit;
                } else {
                    let mut budget = 256u32;
                    if stmt_may_have_unlabeled_exit(ast, body, Token::CONTINUE, &mut budget) {
                        mask |= bits.min_exit;
                    }
                }
            }
            mask
        }

        Token::FOR_IN | Token::FOR_OF | Token::FOR_AWAIT_OF => {
            if bits.min_exit == 0 {
                return 0;
            }
            let Some(body) = n.get_last_child(ast) else {
                return bits.min_exit;
            };
            let mut budget = 256u32;
            if stmt_may_have_unlabeled_exit(ast, body, Token::CONTINUE, &mut budget) {
                bits.min_exit
            } else {
                0
            }
        }

        Token::SWITCH => {
            let mut mask = 0u16;
            if bits.min_exit != 0 {
                let mut budget = 256u32;
                if switch_may_have_unlabeled_exit(ast, n, Token::BREAK, &mut budget) {
                    mask |= bits.min_exit;
                    if STOP_ON_FIRST {
                        return mask;
                    }
                }
            }
            if bits.remove_dead != 0 && !is_clean_switch_for_rdc(ast, n) {
                mask |= bits.remove_dead;
            }
            mask
        }

        Token::LABEL => bits.remove_dead | bits.min_exit,

        Token::TRY => {
            if bits.remove_dead == 0 {
                return 0;
            }
            let Some(body) = n.get_first_child(ast) else {
                return bits.remove_dead;
            };
            let Some(catch_block) = body.get_next(ast) else {
                return bits.remove_dead;
            };
            let finally_block = catch_block.get_next(ast);
            if !body.has_children(ast)
                || (!catch_block.has_children(ast)
                    && finally_block.is_none_or(|f| !f.has_children(ast)))
            {
                bits.remove_dead
            } else {
                0
            }
        }

        Token::ARRAY_PATTERN | Token::OBJECT_PATTERN | Token::DEFAULT_VALUE => bits.remove_dead,

        Token::HOOK => {
            if (bits.remove_dead | bits.min_cond) == 0 {
                return 0;
            }
            let Some(cond) = n.get_first_child(ast) else {
                return fallback();
            };
            let Some(then_node) = cond.get_next(ast) else {
                return fallback();
            };
            let Some(else_node) = then_node.get_next(ast) else {
                return fallback();
            };
            let mut mask = 0u16;
            if bits.remove_dead != 0
                && (!has_unknown_boolean_value(ast, cond, 4)
                    || !nodes_definitely_not_equal(ast, then_node, else_node))
            {
                mask |= bits.remove_dead;
                if STOP_ON_FIRST {
                    return mask;
                }
            }
            if bits.min_cond != 0
                && (!is_clean_condition(ast, cond, 12)
                    || (NodeUtil::is_boolean_result(ast, then_node)
                        && NodeUtil::is_boolean_result(ast, else_node)
                        && NodeUtil::get_boolean_value(ast, then_node) != Tri::UNKNOWN
                        && NodeUtil::get_boolean_value(ast, else_node) != Tri::UNKNOWN))
            {
                mask |= bits.min_cond;
            }
            mask
        }

        Token::COMMA => {
            if bits.remove_dead == 0 {
                return 0;
            }
            let Some(left) = n.get_first_child(ast) else {
                return bits.remove_dead;
            };
            if !is_fixed_point_unused_expr(ast, left, 8, rdc_active) {
                bits.remove_dead
            } else {
                0
            }
        }

        Token::COALESCE => bits.fold_const() | bits.sub_alt_late,
        Token::TEMPLATELIT => bits.fold_const() | bits.sub_alt(),
        Token::ITER_SPREAD => bits.fold_const(),
        Token::INSTANCEOF => {
            if bits.fold_const() != 0
                && !n
                    .get_first_child(ast)
                    .is_some_and(|left| is_arith_operand_unknown(ast, left))
            {
                bits.fold_const()
            } else {
                0
            }
        }
        Token::OPTCHAIN_CALL | Token::OPTCHAIN_GETPROP | Token::OPTCHAIN_GETELEM => {
            let cand = fallback() & (bits.remove_dead | bits.fold_const());
            if cand != 0
                && !n
                    .get_first_child(ast)
                    .is_some_and(|left| is_opaque_expr(ast, left))
            {
                cand
            } else {
                0
            }
        }
        _ => fallback(),
    }
}

#[inline]
fn is_foldable_eq_candidate(ast: &Ast, n: NodeId) -> bool {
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
    let is_num_prim = |x: NodeId| is_non_nan_number(ast, x) || is_neg_non_nan_number(ast, x);
    !((l_num_unk && (r_num_unk || r_op || is_num_prim(right)))
        || (r_num_unk && (l_op || is_num_prim(left))))
}

#[inline]
fn is_foldable_rel_candidate(ast: &Ast, n: NodeId) -> bool {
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
    if (l_op && is_non_nan_primitive(ast, right)) || (r_op && is_non_nan_primitive(ast, left)) {
        return false;
    }
    let l_arith = is_non_const_arith_expr(ast, left) || left.is_add(ast);
    let r_arith = is_non_const_arith_expr(ast, right) || right.is_add(ast);
    !((l_arith && (r_arith || r_op || is_non_nan_primitive(ast, right)))
        || (r_arith && (l_op || is_non_nan_primitive(ast, left))))
}

#[inline]
fn is_foldable_add_candidate(ast: &Ast, n: NodeId) -> bool {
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
            || (x.is_string_lit(ast) && x.string_payload(ast).is_some_and(|s| !s.is_empty()))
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

#[inline]
fn is_foldable_sub_candidate(ast: &Ast, n: NodeId) -> bool {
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

#[inline]
fn is_foldable_mul_candidate(ast: &Ast, n: NodeId) -> bool {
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
        || (r_unk && is_non_one_const_number(ast, left)))
}

#[inline]
fn is_foldable_div_candidate(ast: &Ast, n: NodeId) -> bool {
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

#[inline]
fn is_foldable_bitop_candidate(ast: &Ast, n: NodeId, token: Token) -> bool {
    let (Some(left), Some(right)) = (
        n.get_first_child(ast),
        n.get_first_child(ast).and_then(|l| l.get_next(ast)),
    ) else {
        return true;
    };
    let l_unk = is_arith_operand_unknown(ast, left);
    let r_unk = is_arith_operand_unknown(ast, right);
    if left.get_token(ast) == token && !r_unk {
        return true;
    }
    !((l_unk && (r_unk || is_const_number_no_convert(ast, right)))
        || (r_unk && is_const_number_no_convert(ast, left)))
}

#[inline]
fn is_clean_if_for_min_cond(
    ast: &Ast,
    cond: NodeId,
    then_branch: NodeId,
    else_branch: Option<NodeId>,
    normalized: bool,
    early: bool,
) -> bool {
    match else_branch {
        None => {
            if !is_clean_condition_allow_not(ast, cond, 12) {
                return false;
            }
            if then_branch.is_block(ast)
                && then_branch.has_one_child(ast)
                && let Some(only) = then_branch.get_first_child(ast)
            {
                if only.is_expr_result(ast) {
                    let expr = only.get_first_child(ast);
                    let blocked_by_early_prop_assign = early
                        && expr.is_some_and(|e| {
                            PeepholeMinimizeConditions::is_property_assignment_in_expression(ast, e)
                        });
                    let blocked_by_precedence = !cond.is_not(ast)
                        && NodeUtil::precedence(cond.get_token(ast))
                            < NodeUtil::precedence(Token::AND)
                        && expr.is_some_and(|e| {
                            NodeUtil::precedence(e.get_token(ast))
                                < NodeUtil::precedence(Token::AND)
                        })
                        && is_clean_condition(ast, cond, 12);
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
                        return false;
                    }
                } else if only.is_if(ast) && only.has_two_children(ast) {
                    return false;
                }
            }
            true
        }
        Some(eb) => {
            if normalized {
                if !then_branch.is_block(ast) || !eb.is_block(ast) {
                    return false;
                }
                if let (Some(lt), Some(lf)) =
                    (then_branch.get_last_child(ast), eb.get_last_child(ast))
                    && !nodes_definitely_not_equal(ast, lt, lf)
                {
                    return false;
                }
            }
            if is_single_return_express_block(ast, then_branch)
                && is_single_return_express_block(ast, eb)
            {
                return false;
            }
            let then_expr = is_single_expr_result_block(ast, then_branch);
            let else_expr = is_single_expr_result_block(ast, eb);
            if then_expr && else_expr {
                return false;
            }
            if (else_expr && is_foldable_var_and_assign_branches(ast, then_branch, eb))
                || (then_expr && is_foldable_var_and_assign_branches(ast, eb, then_branch))
            {
                return false;
            }
            if PeepholeMinimizeConditions::consumes_dangling_else(ast, eb) {
                is_clean_condition_allow_not(ast, cond, 12)
            } else {
                is_clean_condition(ast, cond, 12)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::Compiler;

    /// The nodes with a token of `tokens` that are in the change scope `scope`, in the order in
    /// which `script.skim_visits` found them.
    fn of_scope(ast: &Ast, scope: NodeId, skimmed: &[NodeId]) -> Vec<NodeId> {
        let is_scope_root = |n: NodeId| matches!(n.get_token(ast), Token::SCRIPT | Token::FUNCTION);
        let is_in_scope = |n: NodeId| {
            let mut parent = n.get_parent(ast);
            while let Some(p) = parent
                && !is_scope_root(p)
            {
                parent = p.get_parent(ast);
            }
            n == scope || parent == Some(scope)
        };
        skimmed
            .iter()
            .copied()
            .filter(|&n| is_in_scope(n))
            .collect()
    }

    #[test]
    fn listed_nodes_of_scopes_are_in_the_order_of_a_traversal() {
        let mut compiler = Compiler::new();
        let script = compiler.parse_test_code(
            "let a = function() { const b = 1; { let c; } }; if (a) { let d = () => { let e; } } \
             class C { static { let f; } m() { for (const g of a) { g(); } } } \
             switch (a) { case 1: let h; } l: { const i = 0, j = class { x = 1 }; } \
             class D { static { let k; } [class { static { let l; } }]() {} \
               [function() {}] = class { static { let m; } }; n() {} } \
             class E { [a]() {} static { let o; } }",
        );
        let tokens = TokenSet::of(&[
            Token::SCRIPT,
            Token::BLOCK,
            Token::LET,
            Token::CONST,
            Token::FUNCTION,
            Token::COMPUTED_PROP,
        ]);
        let mut skimmed = Vec::new();
        script.skim_visits(&compiler, &tokens, &mut |n, _| skimmed.push(n));
        let mut scopes = 0;
        for &scope in &skimmed {
            if matches!(scope.get_token(&compiler), Token::SCRIPT | Token::FUNCTION) {
                let mut listed = Vec::new();
                list_nodes_of_scope(&compiler, scope, &tokens, &mut listed);
                assert_eq!(listed, of_scope(&compiler, scope, &skimmed));
                scopes += 1;
            }
        }
        assert!(scopes > 6, "{scopes}");
    }

    #[test]
    fn only_passes_of_the_two_optimizations_have_listed_tokens() {
        let exploit_assigns =
            || PeepholeOp::ExploitAssigns(crate::exploit_assigns::ExploitAssigns::new());
        let listed = ListedPass::new(&[exploit_assigns()]).unwrap();
        assert!(listed.tokens.contains(Token::BLOCK) && !listed.tokens.contains(Token::CALL));
        assert!(listed.has_exploit_assigns && !listed.has_opt_let_const);
        assert!(
            ListedPass::new(&[
                exploit_assigns(),
                PeepholeOp::FoldConstants(
                    crate::peephole_fold_constants::PeepholeFoldConstants::new(false, false)
                ),
            ])
            .is_none()
        );
    }

    #[test]
    fn only_a_root_of_scripts_is_listed() {
        let mut compiler = Compiler::new();
        let script = compiler.parse_test_code("f()");
        assert!(!has_only_scripts(&compiler, script));
        let root = compiler.new_node_with_child(Token::ROOT, script);
        assert!(has_only_scripts(&compiler, root));
        let other = closure_rhino::ir::IR::block(&mut compiler);
        root.add_child_to_back(&mut compiler, other);
        assert!(!has_only_scripts(&compiler, root));
    }

    #[test]
    fn collect_listed_dispatch_matches_traversal_order_and_filters_exploit_assigns() {
        let mut compiler = Compiler::new();
        let script = compiler.parse_test_code(
            "function f(a) { a = 1; return a; } \
             function clean(b) { foo(b); bar(b); } \
             class C { [function() { let x = 1; x = 2; return x; }()]() { a = 1; b = a; } }",
        );
        let listed = ListedPass::new(&[PeepholeOp::ExploitAssigns(
            crate::exploit_assigns::ExploitAssigns::new(),
        )])
        .unwrap();
        let mut collected = Vec::new();
        collect_listed_dispatch::<false>(&compiler, script, true, &listed, &mut collected);
        assert_eq!(collected.len(), 3);
        let mut skimmed = Vec::new();
        script.skim_visits(&compiler, &listed.tokens, &mut |n, _| skimmed.push(n));
        let expected: Vec<NodeId> = skimmed
            .into_iter()
            .filter(|&n| block_needs_exploit_assigns(&compiler, n))
            .collect();
        assert_eq!(collected, expected);
    }

    #[test]
    fn worklist_verify_matches_full_peephole_traversal() {
        let mut compiler = Compiler::new();
        let js = "(function() { \
            var a = true, b = false; \
            if (a) { foo(1 + 2); bar(b); } \
            if (x) { a = 1; b = 2; } \
            L: for (; false;) { foo(); } \
            if (!y) return 1; else return 2; \
            var arr = ['a','b','c','d','e','f','g']; \
            return foo(true, arr, a === b); \
        })();";
        let script = compiler.parse_test_code(js);
        let root = compiler.new_node_with_child(Token::ROOT, script);
        let externs = compiler.new_node(Token::ROOT);
        let mut pass = PeepholeOptimizationsPass::new(
            "latePeepholeOptimizations",
            vec![
                Box::new(crate::statement_fusion::StatementFusion::new()),
                Box::new(crate::peephole_remove_dead_code::PeepholeRemoveDeadCode::new()),
                Box::new(
                    crate::peephole_minimize_conditions::PeepholeMinimizeConditions::new(true),
                ),
                Box::new(
                    crate::peephole_substitute_alternate_syntax::PeepholeSubstituteAlternateSyntax::new(true),
                ),
                Box::new(
                    crate::peephole_replace_known_methods::PeepholeReplaceKnownMethods::new(
                        true, false,
                    ),
                ),
                Box::new(crate::peephole_fold_constants::PeepholeFoldConstants::new(
                    true, false,
                )),
            ],
        );
        pass.begin_traversal(&mut compiler);
        let candidates = pass.candidates.as_deref().unwrap();
        let prescreen = pass.prescreen_rules.unwrap();
        let bits = pass.worklist_bits.unwrap();
        let mut walker = PeepWalker {
            candidates: Some(candidates),
            peephole_optimizations: &mut pass.peephole_optimizations,
            normalized: false,
            change_times_shown: false,
            name_undefined_only: false,
            skip_leaf: [0; 256],
            has_pending_features: false,
            last_script: None,
            last_node: None,
            fixpoint: FixpointRun::default(),
        };
        walker.visit_worklist(
            &mut compiler,
            candidates,
            prescreen,
            bits,
            root,
            js.len(),
            None,
            2,
            true,
        );
        pass.end_traversal();
        let _ = externs;
    }
}
