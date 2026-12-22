/*
 * Copyright 2004 The Closure Compiler Authors.
 * Copyright 2006 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/CheckSideEffects.java,
//   src/com/google/javascript/jscomp/NodeTraversal.java.

use crate::{
    abstract_compiler::AbstractCompiler,
    change_tracker::ChangeTracker,
    compiler_pass::CompilerPass,
    diagnostic_type::DiagnosticType,
    j2cl_source_utils::J2clSourceUtils,
    node_traversal::{Callback, NodeTraversal},
    node_util::NodeUtil,
    parallel_parse::ParallelAnalysisMode,
    strict_mode_check::{
        CheckLookahead, LOOKAHEAD_MODE, LookaheadMode, LookaheadReads, report_all, verify_kept,
    },
    syntactic_scope_cache::SyntacticScopeCache,
};
use closure_rhino::fast_hash::IndexSet;
use closure_rhino::node::{Ast, SnapshotUse, TokenSet};
use closure_rhino::{
    check_state,
    ir::IR,
    js_string::JsString,
    node::{NodeId, Prop},
    token::Token,
};
use std::sync::LazyLock;

/// Rust-only (performance divergence): `CLOSURE_RS_STRIP_PROTECTION_FAST=off` uses the serial
/// `NodeTraversal` walk; `=verify` compares fast-skip / parallel scan hits against serial traversal.
static STRIP_PROTECTION_MODE: LazyLock<ParallelAnalysisMode> = LazyLock::new(
    || match std::env::var("CLOSURE_RS_STRIP_PROTECTION_FAST").as_deref() {
        Ok("off") => ParallelAnalysisMode::Off,
        Ok("verify") => ParallelAnalysisMode::Verify,
        _ => ParallelAnalysisMode::On,
    },
);

/// Rust-only (performance divergence): tracks the `JSCOMPILER_PRESERVE` wrapper `CALL` nodes
/// injected by `CheckSideEffects::protect_side_effects` on `js_root`, and whether the code
/// already contained any `JSCOMPILER_PRESERVE` or `$J2CL_PRESERVE$` name before protection.
pub(crate) struct SideEffectProtections {
    pub(crate) js_root: NodeId,
    pub(crate) wrapped_calls: Vec<NodeId>,
    pub(crate) saw_protector_name: bool,
    pub(crate) saw_j2cl_protector_name: bool,
}

// port: CheckSideEffects#USELESS_CODE_ERROR
pub static USELESS_CODE_ERROR: DiagnosticType =
    DiagnosticType::warning("JSC_USELESS_CODE", "Suspicious code. {0}");

/// Checks for non side effecting statements such as
///
/// ```text
/// var s = "this string is "
///         "continued on the next line but you forgot the +";
/// x == foo();  // should that be '='?
/// foo();;  // probably just a stray-semicolon. Doesn't hurt to check though
/// ```
///
/// and generates warnings.
pub struct CheckSideEffects {
    report: bool,
    problem_nodes: Vec<NodeId>,
    // Java Set<String> may hold the null returned by NodeUtil.getName.
    no_side_effect_externs: IndexSet<Option<JsString>>,
    /// Rust-only (performance divergence): more of `no_side_effect_externs`, from the bundled
    /// externs; `is_no_side_effect_extern` adds them to the set when it is first asked.
    no_side_effect_bundled_externs: Vec<&'static [&'static str]>,
    protect_side_effect_free_code: bool,
    /// Whether the synthetic extern for JSCOMPILER_PRESERVE has been injected
    preserve_function_injected: bool,
    /// Rust-only (performance divergence): whether `JSCOMPILER_PRESERVE` appeared as a `NAME` in
    /// the traversed code (before `protect_side_effects`).
    pub(crate) saw_protector_name: bool,
    /// Rust-only (performance divergence): whether `$J2CL_PRESERVE$` appeared as a `NAME` in
    /// the traversed code.
    pub(crate) saw_j2cl_protector_name: bool,
    /// Rust-only (performance divergence): see `CheckSuper::capture`.
    pub(crate) capture: Option<Vec<crate::js_error::JSError>>,
    /// Rust-only (performance divergence): while checkJsDocAndEs6Modules makes this pass's
    /// traversal of the code ahead of time (`strict_mode_check::CheckLookahead`), what the
    /// traversal would do, in order; the calls that the collection of the externs decides are
    /// decided when the pass runs (`replay`).
    deferred: Option<Vec<SideEffectEvent>>,
}

/// Rust-only (performance divergence): what the traversal of the code does (`deferred`).
#[derive(Debug, PartialEq)]
pub(crate) enum SideEffectEvent {
    /// `t.report(n, USELESS_CODE_ERROR, msg)`.
    Report(crate::js_error::JSError),
    /// `problemNodes.add(n)`.
    Problem(NodeId),
    /// A call whose result is unused, of the qualified name `qname`: a problem node and a
    /// report if a function of the externs with that name has no side effects and the root of the
    /// name is not declared in the code (`defined_in_src`).
    ExternCall {
        n: NodeId,
        qname: JsString,
        defined_in_src: bool,
    },
}

impl CheckSideEffects {
    // Protect function is used to protect the underlying node from removal. At the very end, this
    // protector function will be completely removed from production but the underlying node will be
    // preserved.
    // port: CheckSideEffects#PROTECTOR_FN
    pub const PROTECTOR_FN: &'static str = "JSCOMPILER_PRESERVE";

    // J2CL protector function is used to protect the underlying node from removal until the very end
    // so that referred prototype properties won't be removed by the compiler. At the very end, this
    // protector function and its underyling node will be completely removed from production.
    // port: CheckSideEffects#J2CL_PROTECTOR_FN
    pub const J2CL_PROTECTOR_FN: &'static str = "$J2CL_PRESERVE$";

    // port: CheckSideEffects#CheckSideEffects
    pub fn new(report: bool, protect_side_effect_free_code: bool) -> Self {
        Self {
            report,
            problem_nodes: Vec::new(),
            no_side_effect_externs: IndexSet::<_>::default(),
            no_side_effect_bundled_externs: Vec::new(),
            protect_side_effect_free_code,
            preserve_function_injected: false,
            saw_protector_name: false,
            saw_j2cl_protector_name: false,
            capture: None,
            deferred: None,
        }
    }

    /// Protect side-effect free nodes by making them parameters to a extern function call. This call
    /// will be removed after all the optimizations passes have run.
    // port: CheckSideEffects#protectSideEffects
    fn protect_side_effects(
        &mut self,
        compiler: &mut AbstractCompiler,
        root: NodeId,
    ) -> Vec<NodeId> {
        if self.problem_nodes.is_empty() {
            return Vec::new();
        }
        if !self.preserve_function_injected {
            Self::add_extern(compiler);
        }

        // Rust-only (performance divergence): wrapping non-lvalue side-effect-free expressions in
        // `JSCOMPILER_PRESERVE(expr)` adds no declarations, writes, basic-block structure changes,
        // or references to code variables (when `JSCOMPILER_PRESERVE` is absent from code), and
        // does not alter `CheckRegExp` when no wrapped node is a `NAME("RegExp")`. Check whether
        // `InferConstsHandoff` and `CheckLookahead::check_reg_exp` were clean up to this point so
        // their marks can advance past only these wrapper nodes.
        let advance_handoff = if !self.saw_protector_name {
            let handoff = compiler.infer_consts_handoff.take();
            let clean = handoff
                .as_ref()
                .is_some_and(|h| h.is_clean_below(compiler, root));
            compiler.infer_consts_handoff = handoff;
            clean
        } else {
            false
        };
        let wrapped_regexp_name = self
            .problem_nodes
            .iter()
            .any(|&n| n.is_name(compiler) && n.get_string_ref(compiler) == "RegExp");
        let advance_lookahead_regexp = !wrapped_regexp_name
            && CheckLookahead::can_advance_regexp_past_protection(compiler, root);

        let mut wrapped_calls = Vec::with_capacity(self.problem_nodes.len());
        for &n in &self.problem_nodes {
            let name = IR::name(compiler, Self::PROTECTOR_FN).srcref(compiler, n);
            name.put_boolean_prop(compiler, Prop::IS_CONSTANT_NAME, true);
            let replacement = IR::call(compiler, name, &[]).srcref(compiler, n);
            replacement.put_boolean_prop(compiler, Prop::FREE_CALL, true);
            n.replace_with(compiler, replacement);
            replacement.add_child_to_back(compiler, n);
            compiler.report_change_to_enclosing_scope(replacement);
            wrapped_calls.push(replacement);
        }

        if advance_handoff || advance_lookahead_regexp {
            let after_mark = SyntacticScopeCache::change_mark(compiler);
            if advance_handoff && let Some(handoff) = &mut compiler.infer_consts_handoff {
                handoff.advance_mark(after_mark);
            }
            if advance_lookahead_regexp {
                CheckLookahead::advance_regexp_past_protection(compiler, after_mark);
            }
        }
        wrapped_calls
    }

    /// Injects JSCOMPILER_PRESEVE into the synthetic externs
    // port: CheckSideEffects#addExtern
    pub fn add_extern(compiler: &mut AbstractCompiler) {
        NodeUtil::create_synthesized_externs_symbol(compiler, Self::PROTECTOR_FN);
    }
}

impl CheckSideEffects {
    /// Rust-only (performance divergence): makes the traversal of the code keep what it does
    /// (`deferred`).
    pub(crate) fn defer_externs(&mut self) {
        self.deferred = Some(Vec::new());
    }

    /// Rust-only (performance divergence): constructs a `CheckSideEffects` populated by parallel
    /// `CheckLookahead` workers (`strict_mode_check::traverse_leading`).
    pub(crate) fn from_lookahead(
        report: bool,
        protect_side_effect_free_code: bool,
        events: Vec<SideEffectEvent>,
        saw_protector_name: bool,
        saw_j2cl_protector_name: bool,
    ) -> Self {
        Self {
            report,
            problem_nodes: Vec::new(),
            no_side_effect_externs: IndexSet::<_>::default(),
            no_side_effect_bundled_externs: Vec::new(),
            protect_side_effect_free_code,
            preserve_function_injected: false,
            saw_protector_name,
            saw_j2cl_protector_name,
            capture: None,
            deferred: Some(events),
        }
    }

    /// Rust-only (verify mode): inspects the deferred events kept for `CheckLookahead`.
    pub(crate) fn deferred_events(&self) -> Option<&[SideEffectEvent]> {
        self.deferred.as_deref()
    }

    /// Rust-only (performance divergence): does what the traversal of the code kept (`deferred`),
    /// in order, with the externs as `collect_no_side_effect_externs` found them now: the reports
    /// go to `capture` or the compiler, the problem nodes to `problem_nodes`.
    fn replay(&mut self, compiler: &mut AbstractCompiler, events: Vec<SideEffectEvent>) {
        for event in events {
            match event {
                SideEffectEvent::Report(error) => self.report_or_capture(compiler, error),
                SideEffectEvent::Problem(n) => self.problem_nodes.push(n),
                SideEffectEvent::ExternCall {
                    n,
                    qname,
                    defined_in_src,
                } => {
                    if !defined_in_src && self.is_no_side_effect_extern(&qname) {
                        self.problem_nodes.push(n);
                        if self.report {
                            let msg = format!(
                                "The result of the extern function call '{qname}' is not being used."
                            );
                            let error = crate::js_error::JSError::make(
                                compiler,
                                n,
                                &USELESS_CODE_ERROR,
                                &[&msg],
                            );
                            self.report_or_capture(compiler, error);
                        }
                    }
                }
            }
        }
    }

    fn report_or_capture(
        &mut self,
        compiler: &mut AbstractCompiler,
        error: crate::js_error::JSError,
    ) {
        match &mut self.capture {
            Some(errors) => errors.push(error),
            None => compiler.report(error),
        }
    }

    fn is_no_side_effect_extern(&mut self, qname: &JsString) -> bool {
        for names in std::mem::take(&mut self.no_side_effect_bundled_externs) {
            self.no_side_effect_externs
                .extend(names.iter().map(|&name| Some(JsString::from(name))));
        }
        self.no_side_effect_externs.contains(&Some(qname.clone()))
    }

    /// The traversal of the externs `process` makes before that of the code.
    pub(crate) fn collect_no_side_effect_externs(
        &mut self,
        compiler: &mut AbstractCompiler,
        externs: NodeId,
    ) {
        NodeTraversal::traverse(compiler, externs, &mut GetNoSideEffectExterns(self));
    }
}

impl CompilerPass for CheckSideEffects {
    // port: CheckSideEffects#process
    fn process(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, root: NodeId) {
        // Rust-only (performance divergence): see `strict_mode_check::CheckLookahead`.
        let kept = CheckLookahead::take(compiler, root, LookaheadReads::Code, |lookahead| {
            lookahead.check_side_effects.take()
        })
        .filter(|kept| {
            kept.report == self.report
                && kept.protect_side_effect_free_code == self.protect_side_effect_free_code
        });
        self.collect_no_side_effect_externs(compiler, externs);
        if let Some(mut kept) = kept
            && let Some(events) = kept.deferred.take()
        {
            let kept_saw_protector = kept.saw_protector_name;
            let kept_saw_j2cl = kept.saw_j2cl_protector_name;
            if *LOOKAHEAD_MODE == LookaheadMode::Verify {
                self.capture = Some(Vec::new());
                self.replay(compiler, events);
                let kept_errors = self.capture.replace(Vec::new()).unwrap();
                let kept_problem_nodes = std::mem::take(&mut self.problem_nodes);
                NodeTraversal::traverse(compiler, root, self);
                verify_kept(
                    "CheckSideEffects",
                    &kept_errors,
                    &self.capture.take().unwrap(),
                );
                assert!(
                    kept_problem_nodes == self.problem_nodes,
                    "CLOSURE_RS_CHECK_LOOKAHEAD=verify: CheckSideEffects problem nodes differ\n\
                     shared traversal: {:?}\nown traversal: {:?}",
                    kept_problem_nodes,
                    self.problem_nodes
                );
                assert_eq!(
                    (kept_saw_protector, kept_saw_j2cl),
                    (self.saw_protector_name, self.saw_j2cl_protector_name),
                    "CLOSURE_RS_CHECK_LOOKAHEAD=verify: CheckSideEffects protector name flags differ"
                );
                report_all(compiler, kept_errors);
            } else {
                self.saw_protector_name = kept_saw_protector;
                self.saw_j2cl_protector_name = kept_saw_j2cl;
                self.replay(compiler, events);
            }
        } else {
            NodeTraversal::traverse(compiler, root, self);
        }

        // Code with hidden side-effect code is common, for example
        // accessing "el.offsetWidth" forces a reflow in browsers, to allow this
        // will still allowing local dead code removal in general,
        // protect the "side-effect free" code in the source.
        //
        // This also includes function calls such as with document.createElement
        let wrapped_calls = if self.protect_side_effect_free_code {
            self.protect_side_effects(compiler, root)
        } else {
            Vec::new()
        };
        compiler.side_effect_protections = Some(SideEffectProtections {
            js_root: root,
            wrapped_calls,
            saw_protector_name: self.saw_protector_name,
            saw_j2cl_protector_name: self.saw_j2cl_protector_name,
        });
    }
}

impl Callback for CheckSideEffects {
    // port: NodeTraversal.AbstractPostOrderCallback#shouldTraverse
    fn should_traverse(
        &mut self,
        _t: &mut NodeTraversal<'_>,
        _n: NodeId,
        _parent: Option<NodeId>,
    ) -> bool {
        true
    }

    // port: CheckSideEffects#visit
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, parent: Option<NodeId>) {
        // VOID nodes appear when there are extra semicolons at the BLOCK level.
        // I've been unable to think of any cases where this indicates a bug,
        // and apparently some people like keeping these semicolons around,
        // so we'll allow it.
        if n.is_empty(t) || n.is_comma(t) {
            return;
        }

        // Rust-only (performance divergence): note whether the input code already mentions either
        // protector function name so `protect_side_effects` and `StripProtection` know whether
        // untracked occurrences can exist.
        if n.is_name(t) {
            let name = n.get_string_ref(t);
            let len = name.length();
            if len == Self::PROTECTOR_FN.len() && name == Self::PROTECTOR_FN {
                self.saw_protector_name = true;
            } else if len == Self::J2CL_PROTECTOR_FN.len() && name == Self::J2CL_PROTECTOR_FN {
                self.saw_j2cl_protector_name = true;
            }
        }

        if parent.is_none() {
            return;
        }

        // Do not try to remove a block or an expr result. We already handle
        // these cases when we visit the child, and the peephole passes will
        // fix up the tree in more clever ways when these are removed.
        if n.is_expr_result(t) || n.is_block(t) {
            return;
        }

        // This no-op statement was there so that JSDoc information could
        // be attached to the name. This check should not complain about it.
        // Rust-only (performance divergence): check `get_jsdoc_info_ref` first (one array load,
        // false on ~99% of nodes) before walking `is_qualified_name`.
        if n.get_jsdoc_info_ref(t).is_some() && n.is_qualified_name(t) {
            return;
        }

        // These are used by the compiler's built-in runtime libraries for dependency management
        // they have a special meaning used in Compiler.ensureLibraryInjected
        if n.is_string_lit(t)
            && n.get_parent(t).unwrap().is_expr_result(t)
            && n.get_grandparent(t).unwrap().is_script(t)
            && n.get_source_file_name(t)
                .unwrap()
                .starts_with(AbstractCompiler::RUNTIME_LIB_DIR)
            && n.get_string_ref(t).starts_with("require ")
        {
            return;
        }

        let is_result_used = NodeUtil::is_expression_result_used(t, n);
        if !is_result_used && !n.is_void(t) {
            let is_simple_op =
                NodeUtil::is_simple_operator(t, n) || n.is_get_prop(t) || n.is_get_elem(t);
            if is_simple_op || {
                let analyzer = t.get_compiler().get_ast_analyzer();
                !analyzer.may_have_side_effects(t.get_compiler(), n)
            } {
                if self.report {
                    let mut msg = String::from("This code lacks side-effects. Is there a bug?");
                    if n.is_string_lit(t) || n.is_template_lit(t) {
                        msg = String::from("Is there a missing '+' on the previous line?");
                    } else if is_simple_op {
                        msg = format!(
                            "The result of the '{}' operator is not being used.",
                            n.get_token(t).to_string().to_ascii_lowercase()
                        );
                    }

                    if let Some(events) = &mut self.deferred {
                        events.push(SideEffectEvent::Report(crate::js_error::JSError::make(
                            t,
                            n,
                            &USELESS_CODE_ERROR,
                            &[&msg],
                        )));
                    } else {
                        crate::check_super::report_or_capture(
                            &mut self.capture,
                            t,
                            n,
                            &USELESS_CODE_ERROR,
                            &[&msg],
                        );
                    }
                }
                // TODO(johnlenz): determine if it is necessary to
                // try to protect side-effect free statements as well.
                if !NodeUtil::is_statement(t, n) {
                    if let Some(events) = &mut self.deferred {
                        events.push(SideEffectEvent::Problem(n));
                    } else {
                        self.problem_nodes.push(n);
                    }
                }
            } else if n.is_call(t) && {
                let first = n.get_first_child(t).unwrap();
                first.is_get_prop(t) || first.is_name(t) || first.is_string_lit(t)
            } {
                let first = n.get_first_child(t).unwrap();
                let qname = first.get_qualified_name(t);

                // The name should not be defined in src scopes - only externs
                let mut is_defined_in_src = false;
                if let Some(qname) = &qname {
                    if first.is_get_prop(t) {
                        let root_name_node = NodeUtil::get_root_of_qualified_name(t, first);
                        is_defined_in_src = root_name_node.is_name(t) && {
                            let scope = t.get_scope();
                            let name = root_name_node.get_string(t);
                            scope.get_var(t.get_compiler(), name).is_some()
                        };
                    } else {
                        let scope = t.get_scope();
                        is_defined_in_src =
                            scope.get_var(t.get_compiler(), qname.clone()).is_some();
                    }
                }

                if let Some(events) = &mut self.deferred {
                    if let Some(qname) = qname {
                        events.push(SideEffectEvent::ExternCall {
                            n,
                            qname,
                            defined_in_src: is_defined_in_src,
                        });
                    }
                } else if let Some(qname) = qname
                    && !is_defined_in_src
                    && self.is_no_side_effect_extern(&qname)
                {
                    self.problem_nodes.push(n);
                    if self.report {
                        let msg = format!(
                            "The result of the extern function call '{qname}' is not being used."
                        );
                        crate::check_super::report_or_capture(
                            &mut self.capture,
                            t,
                            n,
                            &USELESS_CODE_ERROR,
                            &[&msg],
                        );
                    }
                }
            }
        }
    }
}

/// Remove side-effect sync functions.
pub struct StripProtection;

impl StripProtection {
    // port: CheckSideEffects.StripProtection#StripProtection
    pub fn new() -> Self {
        Self
    }

    /// Rust-only (performance divergence): post-order `&Ast` walk collecting `(call_node, is_j2cl)`
    /// for all `JSCOMPILER_PRESERVE(...)` (and optionally `$J2CL_PRESERVE$(...)`) calls under `root`.
    fn collect_protector_calls(
        ast: &Ast,
        root: NodeId,
        check_j2cl: bool,
        out: &mut Vec<(NodeId, bool)>,
    ) {
        static CALL: TokenSet = TokenSet::of(&[Token::CALL]);
        root.skim_visits(ast, &CALL, &mut |call, _| {
            let Some(target) = call.get_first_child(ast).filter(|c| c.is_name(ast)) else {
                return;
            };
            let name = target.get_string_ref(ast);
            let len = name.length();
            if check_j2cl
                && len == CheckSideEffects::J2CL_PROTECTOR_FN.len()
                && name == CheckSideEffects::J2CL_PROTECTOR_FN
            {
                out.push((call, true));
            } else if len == CheckSideEffects::PROTECTOR_FN.len()
                && name == CheckSideEffects::PROTECTOR_FN
            {
                out.push((call, false));
            }
        });
    }

    /// Rust-only (performance divergence): collects all protector calls under `root` in exact
    /// post-order, skipping the walk when `CheckSideEffects` proved no protector names or wrappers
    /// exist, and scanning in weight-balanced parallel batches otherwise.
    fn find_protector_calls(compiler: &AbstractCompiler, root: NodeId) -> Vec<(NodeId, bool)> {
        let options = compiler.get_options();
        let has_precompiled = options.get_merged_precompiled_libraries();
        let has_j2cl_pass = options.get_j2cl_pass().should_add_j2cl_passes();
        let check_j2cl = has_precompiled
            || has_j2cl_pass
            || compiler
                .side_effect_protections
                .as_ref()
                .is_none_or(|p| p.js_root != root || p.saw_j2cl_protector_name);
        if !has_precompiled
            && !has_j2cl_pass
            && let Some(prot) = &compiler.side_effect_protections
            && prot.js_root == root
            && !prot.saw_protector_name
            && !prot.saw_j2cl_protector_name
            && prot.wrapped_calls.is_empty()
        {
            return Vec::new();
        }
        let ast = &compiler.ast;
        let root_chars = crate::parallel_parse::root_source_chars(ast, root);
        if *crate::parallel_parse::PARALLEL_ANALYSIS != ParallelAnalysisMode::Off
            && root_chars >= 1_500_000
            && crate::parallel_parse::parallel_thread_count(usize::MAX, 2, 8) > 1
        {
            let units = crate::parallel_parse::statement_units(ast, root);
            const TARGET_WEIGHT: u64 = 4096;
            const MAX_UNITS_PER_BATCH: usize = 64;
            let mut batches: Vec<(Vec<NodeId>, u64)> = Vec::new();
            let mut cur_units = Vec::new();
            let mut cur_weight = 0u64;
            for unit in units {
                let w = (unit.get_length(ast).max(64)) as u64;
                if !cur_units.is_empty()
                    && (cur_weight + w > TARGET_WEIGHT || cur_units.len() >= MAX_UNITS_PER_BATCH)
                {
                    batches.push((std::mem::take(&mut cur_units), cur_weight));
                    cur_weight = 0;
                }
                cur_units.push(unit);
                cur_weight += w;
                if cur_weight >= TARGET_WEIGHT {
                    batches.push((std::mem::take(&mut cur_units), cur_weight));
                    cur_weight = 0;
                }
            }
            if !cur_units.is_empty() {
                batches.push((cur_units, cur_weight));
            }
            let threads = crate::parallel_parse::parallel_thread_count(batches.len(), 1, 8);
            if threads > 1 {
                let mut order: Vec<usize> = (0..batches.len()).collect();
                order.sort_by(|&a, &b| batches[b].1.cmp(&batches[a].1));
                let results = crate::parallel_parse::run_scoped_indexed(
                    "closure-strip-prot",
                    threads,
                    &order,
                    |_, &batch_idx| {
                        let mut local = Vec::new();
                        for &unit in &batches[batch_idx].0 {
                            Self::collect_protector_calls(ast, unit, check_j2cl, &mut local);
                        }
                        Some((batch_idx, local))
                    },
                );
                let mut ordered: Vec<Option<Vec<(NodeId, bool)>>> =
                    (0..batches.len()).map(|_| None).collect();
                for (_, (batch_idx, local)) in results.into_iter().flatten() {
                    ordered[batch_idx] = Some(local);
                }
                let mut hits = Vec::new();
                for local in ordered.into_iter().flatten() {
                    hits.extend(local);
                }
                return hits;
            }
        }
        let mut hits = Vec::new();
        Self::collect_protector_calls(ast, root, check_j2cl, &mut hits);
        hits
    }

    fn apply_protector_calls(compiler: &mut AbstractCompiler, hits: Vec<(NodeId, bool)>) {
        for (n, is_j2cl) in hits {
            if is_j2cl {
                check_state!(
                    J2clSourceUtils::is_j2cl_source(n.get_source_file_name(compiler).as_deref()),
                    "Only allowed for J2CL code"
                );
                NodeUtil::delete_function_call(compiler, n);
            } else {
                let change_scope =
                    ChangeTracker::get_enclosing_change_scope_root(compiler, Some(n));
                let expr = n.get_last_child(compiler).unwrap();
                n.detach_children(compiler);
                n.replace_with(compiler, expr);
                if let Some(change_scope) = change_scope {
                    compiler.report_change_to_change_scope(change_scope);
                }
            }
        }
    }
}

impl Default for StripProtection {
    fn default() -> Self {
        Self::new()
    }
}

impl CompilerPass for StripProtection {
    // port: CheckSideEffects.StripProtection#process
    fn process(&mut self, compiler: &mut AbstractCompiler, _externs: NodeId, root: NodeId) {
        match *STRIP_PROTECTION_MODE {
            ParallelAnalysisMode::Off => {
                NodeTraversal::traverse(compiler, root, self);
            }
            ParallelAnalysisMode::On => {
                let hits = Self::find_protector_calls(compiler, root);
                if hits.iter().any(|&(n, is_j2cl)| {
                    is_j2cl
                        && !J2clSourceUtils::is_j2cl_source(
                            n.get_source_file_name(compiler).as_deref(),
                        )
                }) {
                    // Fall back to `NodeTraversal` so an illegal `$J2CL_PRESERVE$` panic carries
                    // Java's `INTERNAL COMPILER ERROR` node/parent/source wrapper.
                    NodeTraversal::traverse(compiler, root, self);
                } else {
                    Self::apply_protector_calls(compiler, hits);
                }
            }
            ParallelAnalysisMode::Verify => {
                let fast_hits = Self::find_protector_calls(compiler, root);
                let mut serial_hits = Vec::new();
                Self::collect_protector_calls(&compiler.ast, root, true, &mut serial_hits);
                assert_eq!(
                    fast_hits, serial_hits,
                    "CLOSURE_RS_STRIP_PROTECTION_FAST=verify: protector calls differ"
                );
                NodeTraversal::traverse(compiler, root, self);
            }
        }
    }
}

impl Callback for StripProtection {
    // port: NodeTraversal.AbstractPostOrderCallback#shouldTraverse
    fn should_traverse(
        &mut self,
        _t: &mut NodeTraversal<'_>,
        _n: NodeId,
        _parent: Option<NodeId>,
    ) -> bool {
        true
    }

    // port: CheckSideEffects.StripProtection#visit
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, _parent: Option<NodeId>) {
        if n.is_call(t) {
            let target = n.get_first_child(t).unwrap();
            if !target.is_name(t) {
                return;
            }

            if target.get_string(t) == CheckSideEffects::J2CL_PROTECTOR_FN {
                // Do not let non-J2CL code abuse it.
                check_state!(
                    J2clSourceUtils::is_j2cl_source(n.get_source_file_name(t).as_deref()),
                    "Only allowed for J2CL code"
                );
                NodeUtil::delete_function_call(t.get_compiler(), n);
                return;
            }

            // TODO(johnlenz): add this to the coding convention
            // so we can remove goog.reflect.sinkValue as well.
            if target.get_string(t) == CheckSideEffects::PROTECTOR_FN {
                let expr = n.get_last_child(t).unwrap();
                n.detach_children(t);
                n.replace_with(t, expr);
                t.report_code_change();
            }
        }
    }
}

/// Rust-only (performance divergence): `CLOSURE_RS_NO_SIDE_EFFECT_NAMES=off` visits the functions
/// without side effects in the bundled externs instead of taking their names from the build.
static NO_SIDE_EFFECT_NAMES: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
    std::env::var("CLOSURE_RS_NO_SIDE_EFFECT_NAMES").as_deref() != Ok("off")
});

/// Get fully qualified function names which are marked with @nosideeffects
///
/// TODO(ChadKillingsworth) Add support for object literals
struct GetNoSideEffectExterns<'a>(&'a mut CheckSideEffects);

impl Callback for GetNoSideEffectExterns<'_> {
    // port: CheckSideEffects.GetNoSideEffectExterns#shouldTraverse
    fn should_traverse(
        &mut self,
        t: &mut NodeTraversal<'_>,
        n: NodeId,
        _parent: Option<NodeId>,
    ) -> bool {
        if n.is_script(t)
            && let Some(seen_tags) = n.get_script_jsdoc_tags(t)
            && !seen_tags.has_no_side_effects()
        {
            return false;
        }
        true
    }

    fn should_traverse_script(
        &mut self,
        t: &mut NodeTraversal<'_>,
        script: NodeId,
        parent: Option<NodeId>,
    ) -> bool {
        let Some(record) = t.bundled_script(script, SnapshotUse::SyntaxNamesAndJsDoc) else {
            return true;
        };
        // Rust-only (performance divergence): replay just the top-level statements
        // containing @nosideeffects or JSCOMPILER_PRESERVE. The ordinary visitor still
        // resolves the best JSDoc and name, in order, and visits the live suffix. (The generated
        // `window.X = Y.Z;` hold no function, and name JSCOMPILER_PRESERVE only if the script does.)
        let mut statement = script.get_first_child(t);
        let mut index = 0;
        // The build looked up the names of nearly all of these functions.
        let targets = if *NO_SIDE_EFFECT_NAMES {
            self.0
                .no_side_effect_bundled_externs
                .push(record.data.no_side_effect_functions);
            record.data.other_side_effect_statements
        } else {
            record.data.side_effect_statements
        };
        for &target in targets {
            while index < target {
                statement = statement.unwrap().get_next(t);
                index += 1;
            }
            t.traverse_replayed_child(statement.unwrap(), script, self);
        }
        t.traverse_script_suffix(script, parent, record.rest, self);
        false
    }

    // port: CheckSideEffects.GetNoSideEffectExterns#visit
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, _parent: Option<NodeId>) {
        if n.is_function(t) {
            let js_doc = NodeUtil::get_best_jsdoc_info(t, n);
            if js_doc.is_some_and(|js_doc| js_doc.is_no_side_effects()) {
                let name = NodeUtil::get_name(t, n);
                self.0.no_side_effect_externs.insert(name);
            }
        }

        if n.is_name(t) && n.get_string_ref(t) == CheckSideEffects::PROTECTOR_FN {
            self.0.preserve_function_injected = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        compiler::Compiler,
        compiler_options::{CompilerOptions, LanguageMode},
        source_file::{SourceFile, bundled_script::BundledScript},
    };
    use closure_resources::compiler_options::Environment;
    use closure_rhino::static_source_file::StaticSourceFile;
    use std::sync::Arc;

    /// The names collected from `file` with statements appended to it, and whether it is unchanged
    /// since the build otherwise.
    fn collect(file: SourceFile) -> (IndexSet<Option<JsString>>, bool, usize) {
        let name = file.get_name().to_owned();
        let mut compiler = Compiler::new();
        let mut options = CompilerOptions::new();
        options.set_language_in(LanguageMode::ECMASCRIPT_NEXT);
        compiler.init(&[Arc::new(file)], &[], options);
        compiler.parse_inputs();
        let script = compiler.get_script_node(&name).unwrap();
        let extra = compiler.parse_synthetic_code(
            "appended",
            "var JSCOMPILER_PRESERVE; /** @nosideeffects */ function appended() {}",
        );
        while let Some(stmt) = extra.get_first_child(&compiler) {
            stmt.detach(&mut compiler);
            script.add_child_to_back(&mut compiler, stmt);
        }
        let bundled = compiler
            .parsed_script_record::<BundledScript>(script, SnapshotUse::SyntaxNamesAndJsDoc)
            .is_some();
        let mut check = CheckSideEffects::new(true, false);
        let externs = compiler.get_externs_root().unwrap();
        check.collect_no_side_effect_externs(&mut compiler, externs);
        let from_build = check
            .no_side_effect_bundled_externs
            .iter()
            .map(|names| names.len())
            .sum();
        // A script without the tag is not visited at all.
        let visited = check.preserve_function_injected;
        assert_eq!(
            check.is_no_side_effect_extern(&"appended".into()),
            visited,
            "{name}"
        );
        (check.no_side_effect_externs, bundled, from_build)
    }

    #[test]
    fn bundled_annotations_and_live_suffix_match_a_fresh_parse() {
        let mut from_build = 0;
        let mut others = 0;
        for file in SourceFile::bundled_externs(Environment::BROWSER) {
            let name = file.get_name().to_owned();
            let Some(summary) = file.bundled_script_summary() else {
                continue;
            };
            if summary.side_effect_statements.is_empty() {
                assert!(summary.no_side_effect_functions.is_empty(), "{name}");
                continue;
            }
            others += summary.other_side_effect_statements.len();
            let fresh = SourceFile::from_code(&name, file.get_code().unwrap());
            let file = SourceFile::bundled_externs(Environment::BROWSER)
                .into_iter()
                .find(|f| f.get_name() == name)
                .unwrap();
            let (names, bundled, count) = collect(file);
            let (expected, fresh_is_bundled, none) = collect(fresh);
            assert!(bundled && !fresh_is_bundled && none == 0, "{name}");
            assert_eq!(names, expected, "{name}");
            from_build += count;
        }
        assert!(from_build > 500, "{from_build}");
        assert!(others < 100, "{others}");
    }
}
