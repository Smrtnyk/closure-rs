/*
 * Copyright 2009 The Closure Compiler Authors.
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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 256ac6a:
//   src/com/google/javascript/jscomp/OptimizeReturns.java.

use crate::{
    abstract_compiler::AbstractCompiler,
    coding_convention::CodingConvention,
    compiler_pass::CompilerPass,
    diagnostic::log_file::LogFile,
    node_util::{MatchShallowStatement, NodeUtil},
    optimize_calls::{
        CallGraphCompilerPass, OptimizeCalls, ParallelScreenMode, ReferenceMap,
        optcalls_parallel_screen_mode,
    },
    parallel_parse::{
        parallel_thread_count, parallel_thread_count_for_chars, root_source_chars,
        run_scoped_indexed,
    },
};
use closure_rhino::{
    check_state,
    ir::IR,
    js_string::JsString,
    node::{Ast, NodeId},
    token::Token,
};

/// A compiler pass to optimize function return results. Currently this pass looks for results
/// that are completely unused and rewrites them as: "return x()" --> "x(); return"
///
/// Future work: expand this to look for use context to avoid unneeded type coercion:
///
/// "return x.toString()" --> "return x"
///
/// "return !!x" --> "return x"
#[derive(Default)]
pub struct OptimizeReturns {
    // Allocated & cleaned up by process()
    decisions_log: Option<Box<dyn LogFile>>,
}

impl OptimizeReturns {
    // port: OptimizeReturns#OptimizeReturns
    pub fn new() -> Self {
        Self {
            decisions_log: None,
        }
    }

    // Java: decisionsLog.log(format, args). LogFile#log takes the message lazily, which is what
    // Java's `if (decisionsLog.isLogging())` guards achieve.
    fn log(&mut self, message: impl FnOnce() -> String) {
        let mut message = Some(message);
        self.decisions_log
            .as_mut()
            .unwrap()
            .log(&mut || message.take().unwrap()());
    }

    /// This reference set is a candidate for return-value-removal if: - if the all call sites are
    /// known (not aliased, not exported) - if all call sites do not use the return value - if
    /// there is at least one known function definition - if there is at least one use NOTE:
    /// unknown definitions are allowed, as only known definitions will be removed.
    // port: OptimizeReturns#isCandidate
    fn is_candidate(
        &mut self,
        compiler: &AbstractCompiler,
        name: &JsString,
        refs: &[NodeId],
    ) -> bool {
        if !OptimizeCalls::may_be_optimizable_name(compiler, name) {
            self.log(|| format!("{name}\tnot an optimizable name"));
            return false;
        }

        let mut seen_candidate_definiton = false;
        let mut seen_use = false;
        for &n in refs {
            // Assume indirect definitions references use the result
            if ReferenceMap::is_call_target(compiler, n)
                || ReferenceMap::is_opt_chain_call_target(compiler, n)
            {
                let call_node = ReferenceMap::get_call_or_new_node_for_target(compiler, n);
                if NodeUtil::is_expression_result_used(compiler, call_node) {
                    // At least one call site uses the return value, this
                    // is not a candidate.
                    // avoid build location string when not logging
                    self.log(|| {
                        format!(
                            "{name}\treturn value used: {}",
                            call_node.get_location(compiler)
                        )
                    });
                    return false;
                }
                seen_use = true;
            } else if Self::is_candidate_definition(compiler, n) {
                // NOTE: While is is possible to optimize calls to functions for which we know
                // only some of the definition are candidates but to keep things simple, only
                // optimize if all of the definitions are known.
                seen_candidate_definiton = true;
            } else {
                // If this isn't an non-aliasing reference (typeof, instanceof, etc)
                // then there is nothing that can be done.
                if !OptimizeCalls::is_allowed_reference(compiler, n) {
                    // avoid build location string when not logging
                    self.log(|| {
                        format!("{name}\tdisallowed reference: {}", n.get_location(compiler))
                    });
                    return false;
                }
            }
        }

        if !seen_use {
            self.log(|| format!("{name}\tno usage seen"));
            return false;
        }
        if !seen_candidate_definiton {
            self.log(|| format!("{name}\tno definition seen"));
            return false;
        }
        true
    }

    /// Rust-only (performance divergence): pure read-only `&Ast` + `&dyn CodingConvention`
    /// equivalent of [`Self::is_candidate`] (without logging) for parallel candidate screening.
    fn is_candidate_readonly(
        ast: &Ast,
        coding_convention: &dyn CodingConvention,
        name: &JsString,
        refs: &[NodeId],
    ) -> bool {
        if !OptimizeCalls::may_be_optimizable_name_with_convention(coding_convention, name) {
            return false;
        }

        let mut seen_candidate_definiton = false;
        let mut seen_use = false;
        for &n in refs {
            if ReferenceMap::is_call_target_ast(ast, n)
                || ReferenceMap::is_opt_chain_call_target_ast(ast, n)
            {
                let call_node = ReferenceMap::get_call_or_new_node_for_target_ast(ast, n);
                if NodeUtil::is_expression_result_used(ast, call_node) {
                    return false;
                }
                seen_use = true;
            } else if Self::is_candidate_definition_ast(ast, n) {
                seen_candidate_definiton = true;
            } else if !OptimizeCalls::is_allowed_reference_ast(ast, n) {
                return false;
            }
        }

        seen_use && seen_candidate_definiton
    }

    // port: OptimizeReturns#isCandidateDefinition
    fn is_candidate_definition(compiler: &AbstractCompiler, n: NodeId) -> bool {
        Self::is_candidate_definition_ast(compiler, n)
    }

    fn is_candidate_definition_ast(ast: &Ast, n: NodeId) -> bool {
        let parent = n.get_parent(ast).unwrap();
        if parent.is_function(ast) && NodeUtil::is_function_declaration(ast, parent) {
            return true;
        } else if ReferenceMap::is_simple_assignment_target_ast(ast, n) {
            if Self::is_candidate_function(ast, parent.get_last_child(ast).unwrap()) {
                return true;
            }
        } else if n.is_name(ast) {
            if n.has_children(ast)
                && Self::is_candidate_function(ast, n.get_first_child(ast).unwrap())
            {
                return true;
            }
        } else if Self::is_class_member_definition(ast, n) {
            return true;
        }

        false
    }

    // port: OptimizeReturns#isClassMemberDefinition
    fn is_class_member_definition(ast: &Ast, n: NodeId) -> bool {
        n.is_member_function_def(ast) && n.get_parent(ast).unwrap().is_class_members(ast)
    }

    // port: OptimizeReturns#isCandidateFunction
    fn is_candidate_function(ast: &Ast, n: NodeId) -> bool {
        match n.get_token(ast) {
            Token::FUNCTION => {
                // Named function expression can be recursive, this creates an alias of the
                // name, meaning it might be used in an unexpected way.
                !NodeUtil::is_named_function_expression(ast, n)
            }
            Token::COMMA | Token::CAST => {
                Self::is_candidate_function(ast, n.get_last_child(ast).unwrap())
            }
            Token::HOOK => {
                Self::is_candidate_function(ast, n.get_second_child(ast).unwrap())
                    && Self::is_candidate_function(ast, n.get_last_child(ast).unwrap())
            }
            Token::OR | Token::AND | Token::COALESCE => {
                Self::is_candidate_function(ast, n.get_first_child(ast).unwrap())
                    && Self::is_candidate_function(ast, n.get_last_child(ast).unwrap())
            }
            _ => false,
        }
    }

    /// Rust-only (performance divergence): tokens that can directly or transitively contain a
    /// `Token::RETURN` belonging to the enclosing function without entering a nested function.
    #[inline]
    fn is_return_container(token: Token) -> bool {
        matches!(
            token,
            Token::BLOCK
                | Token::SCRIPT
                | Token::MODULE_BODY
                | Token::ROOT
                | Token::SWITCH
                | Token::SWITCH_BODY
                | Token::CASE
                | Token::DEFAULT_CASE
                | Token::IF
                | Token::WHILE
                | Token::DO
                | Token::FOR
                | Token::FOR_IN
                | Token::FOR_OF
                | Token::FOR_AWAIT_OF
                | Token::TRY
                | Token::CATCH
                | Token::WITH
                | Token::LABEL
        )
    }

    /// Rust-only (performance divergence): read-only check whether `node` (typically a function
    /// body) contains at least one `Token::RETURN` with a return expression in the same function,
    /// walking only statement containers instead of descending into expressions.
    fn body_has_value_return(ast: &Ast, node: NodeId) -> bool {
        let token = node.get_token(ast);
        if token == Token::RETURN {
            return node.has_one_child(ast);
        }
        if !Self::is_return_container(token) {
            return false;
        }
        let mut c = node.get_first_child(ast);
        while let Some(current) = c {
            if Self::body_has_value_return(ast, current) {
                return true;
            }
            c = current.get_next(ast);
        }
        false
    }

    /// Rust-only (performance divergence): statement-container-only rewriter matching
    /// `visit_post_order(..., MatchShallowStatement)` without descending into expressions.
    fn rewrite_returns_in_stmt(compiler: &mut AbstractCompiler, body: NodeId, node: NodeId) {
        let token = node.get_token(compiler);
        if token == Token::RETURN {
            if node.has_one_child(compiler) {
                let result = node.get_first_child(compiler).unwrap();
                let keep_value = !Self::is_removable_value(compiler, result);
                result.detach(compiler);
                if keep_value {
                    let expr = IR::expr_result(compiler, result);
                    expr.srcref(compiler, result).insert_before(compiler, node);
                } else {
                    NodeUtil::mark_functions_deleted(compiler, result);
                }
                compiler.report_change_to_enclosing_scope(body);
            }
            return;
        }
        if !Self::is_return_container(token) {
            return;
        }
        let mut c = node.get_first_child(compiler);
        while let Some(current) = c {
            let next = current.get_next(compiler);
            Self::rewrite_returns_in_stmt(compiler, body, current);
            c = next;
        }
    }

    /// For the supplied function node, rewrite all the return expressions so that: return foo();
    /// becomes: foo(); return; Useless return will be removed later by the peephole optimization
    /// passes.
    // port: OptimizeReturns#rewriteReturns
    fn rewrite_returns(compiler: &mut AbstractCompiler, fn_node: NodeId) {
        check_state!(fn_node.is_function(compiler));
        let body = fn_node.get_last_child(compiler).unwrap();
        Self::rewrite_returns_in_stmt(compiler, body, body);
    }

    // Just remove objects that don't reference properties (object literals) or names (functions)
    // So we don't need to update the graph.
    // port: OptimizeReturns#isRemovableValue
    fn is_removable_value(ast: &Ast, n: NodeId) -> bool {
        match n.get_token(ast) {
            Token::TEMPLATELIT | Token::ARRAYLIT => {
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    if (!c.is_empty(ast)) && !Self::is_removable_value(ast, c) {
                        return false;
                    }
                    child = c.get_next(ast);
                }
                true
            }
            Token::REGEXP
            | Token::STRINGLIT
            | Token::NUMBER
            | Token::NULL
            | Token::TRUE
            | Token::FALSE
            | Token::TEMPLATELIT_STRING => true,
            Token::TEMPLATELIT_SUB | Token::CAST | Token::NOT | Token::VOID | Token::NEG => {
                Self::is_removable_value(ast, n.get_first_child(ast).unwrap())
            }
            _ => false,
        }
    }
}

/// Rust-only: verification helper mirroring Java's `NodeUtil#visitPostOrder` with
/// `MatchShallowStatement` to confirm `body_has_value_return` never misses a value return under
/// `CLOSURE_RS_OPTCALLS_PARALLEL_SCREEN=verify`.
fn subtree_has_value_return_via_shallow_pred(ast: &Ast, node: NodeId) -> bool {
    if MatchShallowStatement.apply(ast, node) {
        let mut c = node.get_first_child(ast);
        while let Some(current) = c {
            if subtree_has_value_return_via_shallow_pred(ast, current) {
                return true;
            }
            c = current.get_next(ast);
        }
    }
    node.is_return(ast) && node.has_one_child(ast)
}

impl CompilerPass for OptimizeReturns {
    // port: OptimizeReturns#process(Node,Node)
    fn process(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, root: NodeId) {
        // Java passes `this`; the builder owns its passes here, and an OptimizeReturns holds no
        // state between runs (decisionsLog is allocated and cleared by each process call), so a
        // new instance is the same pass.
        OptimizeCalls::builder()
            .set_compiler(compiler)
            .set_consider_externs(false)
            .add_pass(Box::new(OptimizeReturns::new()))
            .build()
            .process(compiler, externs, root);
    }
}

impl CallGraphCompilerPass for OptimizeReturns {
    // port: OptimizeReturns#process(Node,Node,ReferenceMap)
    fn process(
        &mut self,
        compiler: &mut AbstractCompiler,
        _externs: NodeId,
        root: NodeId,
        definitions: &mut ReferenceMap,
    ) {
        // try-with-resources: the log is closed when dropped; finally: decisionsLog = null.
        let log_file =
            compiler.create_or_reopen_indexed_log("OptimizeReturns", "decisions.log", &[]);
        let is_logging = log_file.is_logging();
        self.decisions_log = Some(log_file); // avoid passing the log file through a bunch of methods
        // Find all function nodes whose callers ignore the return values.
        let mut to_optimize: Vec<&Vec<NodeId>> = Vec::new();

        let mode = optcalls_parallel_screen_mode();
        let name_map = definitions.get_name_references();
        let prop_map = definitions.get_prop_references();
        let total_entries = name_map.len() + prop_map.len();
        let root_chars = root_source_chars(&compiler.ast, root);
        let threads = if mode == ParallelScreenMode::Off || is_logging || total_entries < 2 {
            1
        } else if mode == ParallelScreenMode::Verify {
            parallel_thread_count(total_entries, 1, 8).max(2)
        } else {
            parallel_thread_count_for_chars(total_entries, 2048, root_chars, 500_000, 8)
        };

        // Find all the candidates before modifying the AST.
        if threads >= 2 {
            let chunk_size = (total_entries / (threads * 8)).clamp(64, 512);
            let mut ranges: Vec<(bool, usize, usize)> =
                Vec::with_capacity(total_entries.div_ceil(chunk_size) + 2);
            let mut s = 0;
            while s < name_map.len() {
                let e = (s + chunk_size).min(name_map.len());
                ranges.push((false, s, e));
                s = e;
            }
            let mut s = 0;
            while s < prop_map.len() {
                let e = (s + chunk_size).min(prop_map.len());
                ranges.push((true, s, e));
                s = e;
            }

            // Rust-only (performance divergence): in non-verify mode, also collect function nodes
            // and filter out void functions that already contain no `return <expr>;` inside the
            // parallel worker so the serial rewrite phase skips 99%+ of untouched functions.
            if mode == ParallelScreenMode::Verify {
                let mut chunk_hits: Vec<Vec<usize>> =
                    (0..ranges.len()).map(|_| Vec::new()).collect();
                {
                    let ast: &Ast = &compiler.ast;
                    let coding_convention = compiler.get_coding_convention();
                    let batches = run_scoped_indexed(
                        "closure-optreturns",
                        threads,
                        &ranges,
                        |_, &(is_prop, start, end)| {
                            let map = if is_prop { prop_map } else { name_map };
                            let mut hits = Vec::new();
                            for idx in start..end {
                                let (key, refs) = map.get_index(idx).unwrap();
                                if Self::is_candidate_readonly(ast, coding_convention, key, refs) {
                                    hits.push(idx);
                                }
                            }
                            (!hits.is_empty()).then_some(hits)
                        },
                    );
                    for batch in batches {
                        for (r_idx, hits) in batch {
                            chunk_hits[r_idx] = hits;
                        }
                    }
                }

                let mut par_name_indices: Vec<usize> = Vec::new();
                let mut par_prop_indices: Vec<usize> = Vec::new();
                for ((is_prop, _, _), hits) in ranges.iter().zip(chunk_hits) {
                    if *is_prop {
                        par_prop_indices.extend(hits);
                    } else {
                        par_name_indices.extend(hits);
                    }
                }

                let ser_names: Vec<usize> = name_map
                    .iter()
                    .enumerate()
                    .filter_map(|(i, (k, r))| self.is_candidate(compiler, k, r).then_some(i))
                    .collect();
                let ser_props: Vec<usize> = prop_map
                    .iter()
                    .enumerate()
                    .filter_map(|(i, (k, r))| self.is_candidate(compiler, k, r).then_some(i))
                    .collect();
                assert_eq!(
                    par_name_indices, ser_names,
                    "CLOSURE_RS_OPTCALLS_PARALLEL_SCREEN=verify: OptimizeReturns names mismatch"
                );
                assert_eq!(
                    par_prop_indices, ser_props,
                    "CLOSURE_RS_OPTCALLS_PARALLEL_SCREEN=verify: OptimizeReturns props mismatch"
                );

                for idx in par_name_indices {
                    to_optimize.push(name_map.get_index(idx).unwrap().1);
                }
                for idx in par_prop_indices {
                    to_optimize.push(prop_map.get_index(idx).unwrap().1);
                }
                let mut fns_buf: Vec<NodeId> = Vec::with_capacity(8);
                for refs in to_optimize {
                    ReferenceMap::collect_function_nodes_ast(compiler, refs, &mut fns_buf);
                    for &fn_node in &fns_buf {
                        let body = fn_node.get_last_child(compiler).unwrap();
                        let fast_has = Self::body_has_value_return(compiler, body);
                        let slow_has = subtree_has_value_return_via_shallow_pred(compiler, body);
                        assert_eq!(
                            fast_has,
                            slow_has,
                            "CLOSURE_RS_OPTCALLS_PARALLEL_SCREEN=verify: body_has_value_return mismatch on {}",
                            fn_node.to_string(compiler)
                        );
                        if fast_has {
                            Self::rewrite_returns(compiler, fn_node);
                        }
                    }
                }
            } else {
                let mut chunk_fns: Vec<Vec<NodeId>> =
                    (0..ranges.len()).map(|_| Vec::new()).collect();
                {
                    let ast: &Ast = &compiler.ast;
                    let coding_convention = compiler.get_coding_convention();
                    let batches = run_scoped_indexed(
                        "closure-optreturns",
                        threads,
                        &ranges,
                        |_, &(is_prop, start, end)| {
                            let map = if is_prop { prop_map } else { name_map };
                            let mut local_fns = Vec::with_capacity(8);
                            let mut hits = Vec::new();
                            for idx in start..end {
                                let (key, refs) = map.get_index(idx).unwrap();
                                if Self::is_candidate_readonly(ast, coding_convention, key, refs) {
                                    ReferenceMap::collect_function_nodes_ast(
                                        ast,
                                        refs,
                                        &mut local_fns,
                                    );
                                    for &fn_node in &local_fns {
                                        let body = fn_node.get_last_child(ast).unwrap();
                                        if Self::body_has_value_return(ast, body) {
                                            hits.push(fn_node);
                                        }
                                    }
                                }
                            }
                            (!hits.is_empty()).then_some(hits)
                        },
                    );
                    for batch in batches {
                        for (r_idx, hits) in batch {
                            chunk_fns[r_idx] = hits;
                        }
                    }
                }
                for fn_node in chunk_fns.into_iter().flatten() {
                    Self::rewrite_returns(compiler, fn_node);
                }
            }
        } else {
            if !is_logging {
                let ast: &Ast = &compiler.ast;
                let coding_convention = compiler.get_coding_convention();
                for (key, refs) in name_map {
                    if Self::is_candidate_readonly(ast, coding_convention, key, refs) {
                        to_optimize.push(refs);
                    }
                }
                for (key, refs) in prop_map {
                    if Self::is_candidate_readonly(ast, coding_convention, key, refs) {
                        to_optimize.push(refs);
                    }
                }
            } else {
                for (key, refs) in name_map {
                    if self.is_candidate(compiler, key, refs) {
                        self.log(|| format!("name {key}\tremoving return value"));
                        to_optimize.push(refs);
                    }
                }

                for (key, refs) in prop_map {
                    if self.is_candidate(compiler, key, refs) {
                        self.log(|| format!("property {key}\tremoving return value"));
                        to_optimize.push(refs);
                    }
                }
            }

            // Now modify the AST
            let mut fns_buf: Vec<NodeId> = Vec::with_capacity(8);
            for refs in to_optimize {
                ReferenceMap::collect_function_nodes_ast(compiler, refs, &mut fns_buf);
                for &fn_node in &fns_buf {
                    Self::rewrite_returns(compiler, fn_node);
                }
            }
        }
        self.decisions_log = None;
    }
}
