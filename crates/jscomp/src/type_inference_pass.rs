/*
 * Copyright 2004 The Closure Compiler Authors.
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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 9e36fe5:
//   src/com/google/javascript/jscomp/TypeInferencePass.java,
//   src/com/google/javascript/jscomp/TypedScopeCreator.java.

//! A compiler pass to run the type inference analysis.
//!
//! Java's `TypeInferencePass`. The Java fields `compiler` and `registry` are not stored (DESIGN
//! §6). Java shares one `TypedScopeCreator` between this pass, its NodeTraversals and every
//! TypeInference it runs; here the pass owns it in a `RefCell` (the traversal creates scopes
//! through `SharedTypedScopeCreator`, the scope callbacks borrow it between scope creations) and
//! hands it back with `into_scope_creator`.
use crate::{
    abstract_compiler::AbstractCompiler,
    abstract_scope::AbstractScopeHandle,
    coding_convention::AssertionFunctionLookup,
    control_flow_analysis::ControlFlowAnalysis,
    control_flow_graph::ControlFlowGraph,
    data_flow_analysis::DataFlowAnalysis,
    graph::{adjacency_graph::AdjacencyGraph, graph_node::GraphNode},
    node_traversal::{
        Callback, NodeTraversal, ScopedCallback, TypedScopeEntry, WalkBranch, is_plain_token,
    },
    node_util::NodeUtil,
    reverse_abstract_interpreter::ReverseAbstractInterpreter,
    scope::ScopeId,
    scope_creator::ScopeCreator,
    source_file::{bundled_script::BundledScript, declarations},
    type_inference::{AcyclicInferenceMode, TypeInference, acyclic_inference_mode},
    typed_scope::TypedScope,
    typed_scope_creator::{
        TypedScopeCreator,
        extern_inference::{self, ExternInference},
    },
};
use closure_jstype::{
    JSTypeNative, TypeId, js_type_registry::resolution::EXTERN_SCOPES, prelude::JSType,
};
use closure_rhino::fast_hash::IndexMap;
use closure_rhino::{
    check_state,
    node::{NodeId, SnapshotUse},
    token::Token,
};
use std::{
    cell::RefCell,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
};

/// Java's `LinkedHashMap<Integer, HashMultiset<Token>>`: (stepCount, Token) -> populationCount.
type StepCountHistogram = IndexMap<i32, IndexMap<Token, i32>>;

pub struct TypeInferencePass {
    reverse_interpreter: Arc<dyn ReverseAbstractInterpreter>,
    use_linear_flow: bool,
    top_scope: Option<TypedScope>,
    scope_creator: RefCell<TypedScopeCreator>,
    assertion_function_lookup: AssertionFunctionLookup,

    // (stepCount, Token) -> populationCount
    step_count_histogram: Option<RefCell<StepCountHistogram>>,
}

impl TypeInferencePass {
    // port: TypeInferencePass#TypeInferencePass
    pub fn new(
        compiler: &mut AbstractCompiler,
        reverse_interpreter: Arc<dyn ReverseAbstractInterpreter>,
        scope_creator: TypedScopeCreator,
    ) -> Self {
        let assertion_function_lookup =
            AssertionFunctionLookup::of(compiler.get_coding_convention().get_assertion_functions());
        let step_count_histogram = if compiler.is_debug_logging_enabled() {
            Some(RefCell::new(IndexMap::<_, _>::default()))
        } else {
            None
        };
        let use_linear_flow = step_count_histogram.is_none()
            && compiler.owns_reverse_abstract_interpreter(&reverse_interpreter);
        Self {
            reverse_interpreter,
            use_linear_flow,
            top_scope: None,
            scope_creator: RefCell::new(scope_creator),
            assertion_function_lookup,
            step_count_histogram,
        }
    }

    /// Rust-only: returns the scope creator Java shares with the compiler.
    pub fn into_scope_creator(self) -> TypedScopeCreator {
        self.scope_creator.into_inner()
    }

    // port: TypeInferencePass#inferAllScopes
    /// Execute type inference running over part of the scope tree.
    ///
    /// Returns the top scope, either newly created, or patched by this inference.
    pub fn infer_all_scopes(
        &mut self,
        compiler: &mut AbstractCompiler,
        inference_root: NodeId,
    ) -> TypedScope {
        let mut cfg_scopes = Vec::new();
        let mut deferred_extern_stubs = Vec::new();
        let omit_empty_extern_stub_scopes =
            self.scope_creator.borrow().omit_empty_extern_stub_scopes()
                && self.step_count_histogram.is_none();
        // Type analysis happens in two major phases.
        // 1) Finding all the symbols.
        // 2) Propagating all the inferred types.
        //
        // The order of this analysis is non-obvious. In a complete inference
        // system, we may need to backtrack arbitrarily far. But the compile-time
        // costs would be unacceptable.
        //
        // We do one pass where we do typed scope creation for all scopes
        // in pre-order.
        //
        // Then we do a second pass where we do all type inference
        // (type propagation) in pre-order.
        //
        // We use a memoized scope creator so that we never create a scope
        // more than once.
        //
        // This will allow us to handle cases like:
        // var ns = {};
        // (function() { /** JSDoc */ ns.method = function() {}; })();
        // ns.method();
        // In this code, we need to build the symbol table for the inner scope in
        // order to propagate the type of ns.method in the outer scope.
        {
            let closer = compiler
                .get_type_registry()
                .get_resolver()
                .open_for_definition();
            check_state!(inference_root.is_root(compiler));
            check_state!(inference_root.get_parent(compiler).is_none());
            check_state!(self.top_scope.is_none());
            let top_scope =
                self.scope_creator
                    .borrow_mut()
                    .create_scope(compiler, inference_root, None);
            self.top_scope = Some(top_scope);

            let mut trav_cfg_scopes: Vec<TypedScopeEntry> = Vec::new();
            if direct_first_scope_enabled() {
                let mut walker = FirstScopeWalker {
                    scope_creator: &self.scope_creator,
                    cfg_scopes: &mut cfg_scopes,
                    deferred_extern_stubs: &mut deferred_extern_stubs,
                    omit_empty_extern_stub_scopes,
                    may_contain_synthetic_blocks: compiler
                        .get_options_opt()
                        .is_none_or(|o| o.get_synthetic_block_start_marker().is_some()),
                    current_script: None,
                    current_node: Some(inference_root),
                };
                walker.run(compiler, inference_root, top_scope);
            } else {
                let mut scope_creator = SharedTypedScopeCreator(&self.scope_creator);
                let mut callback = FirstScopeBuildingCallback {
                    cfg_scopes: &mut trav_cfg_scopes,
                    deferred_extern_stubs: &mut deferred_extern_stubs,
                    omit_empty_extern_stub_scopes,
                };
                NodeTraversal::builder()
                    .set_compiler(compiler)
                    .set_callback(&mut callback)
                    .set_scope_creator(&mut scope_creator)
                    .build()
                    .traverse_with_scope(inference_root, top_scope);
            }
            self.scope_creator
                .borrow()
                .resolve_weak_imports_pre_resolution(compiler);
            // try-with-resources: the closer closes when the block ends.
            crate::typed_scope_creator::close_type_resolver(compiler, closer, top_scope);
            if !trav_cfg_scopes.is_empty() {
                self.scope_creator.borrow_mut().finish_and_freeze(compiler);
                TypeInference::infer_extern_stub_parameter_nodes_batch(
                    compiler,
                    &deferred_extern_stubs,
                );
                let mut acyclic_scratch = self.use_linear_flow.then(|| {
                    crate::type_inference::AcyclicInferenceScratch::new(compiler, inference_root)
                });
                NodeTraversal::replay_typed_scopes(
                    compiler,
                    inference_root,
                    trav_cfg_scopes,
                    |compiler, node, scope| {
                        self.infer_scope(compiler, node, scope, acyclic_scratch.as_mut());
                    },
                );
                let unknown_type: TypeId = compiler
                    .get_type_registry()
                    .get_native_type(JSTypeNative::UNKNOWN_TYPE);
                let all_symbols = self.scope_creator.borrow().get_all_symbols(compiler);
                for var in all_symbols {
                    if var.get_type(compiler).is_none() {
                        var.set_type(compiler, Some(unknown_type));
                    }
                }
                return self.top_scope.unwrap();
            }
        }
        self.scope_creator.borrow_mut().finish_and_freeze(compiler);

        // Rust-only (performance divergence): assign resolved parameter types directly on
        // unchanged bundled extern stubs whose empty function/block TypedScopes were omitted.
        TypeInference::infer_extern_stub_parameter_nodes_batch(compiler, &deferred_extern_stubs);

        let mut acyclic_scratch = self
            .use_linear_flow
            .then(|| crate::type_inference::AcyclicInferenceScratch::new(compiler, inference_root));
        // port: TypeInferencePass.SecondScopeBuildingCallback#enterScope
        // Rust-only (performance divergence): type resolution leaves the scope roots and AST
        // structure in place. Run the CFGs in their observed preorder after types are frozen.
        let mut replay_node: Option<NodeId> = Some(inference_root);
        let mut replay_script: Option<NodeId> = None;
        let replay_result = catch_unwind(AssertUnwindSafe(|| {
            for (node, script, scope) in cfg_scopes {
                replay_node = Some(node);
                replay_script = script;
                self.infer_scope(compiler, node, scope, acyclic_scratch.as_mut());
            }
        }));
        if let Err(err) = replay_result {
            NodeTraversal::throw_unexpected_exception_at(compiler, replay_script, replay_node, err);
        }

        // Normalize TypedVars to have the '?' type instead of null after inference is complete.
        // This currently cannot be done any earlier because it breaks inference of variables
        // assigned in local scopes.
        // TODO(b/149843534): this should be a crash instead.
        let unknown_type: TypeId = compiler
            .get_type_registry()
            .get_native_type(JSTypeNative::UNKNOWN_TYPE);
        let all_symbols = self.scope_creator.borrow().get_all_symbols(compiler);
        for var in all_symbols {
            if var.get_type(compiler).is_none() {
                var.set_type(compiler, Some(unknown_type));
            }
        }

        if let Some(step_count_histogram) = &self.step_count_histogram {
            let step_count_histogram = step_count_histogram.borrow();
            let mut histogram =
                compiler.create_or_reopen_log("TypeInferencePass", "step_histogram.log", &[]);
            histogram.log(&mut || "step_count token population".to_owned());

            let mut totals = [0, 0];
            let mut step_counts: Vec<i32> = step_count_histogram.keys().copied().collect();
            step_counts.sort_by(|a, b| b.cmp(a));
            for step_count in step_counts {
                // Java's HashMultiset iterates in hash order; the entries here keep insertion
                // order before the same stable sort by count.
                let mut entries: Vec<(Token, i32)> = step_count_histogram[&step_count]
                    .iter()
                    .map(|(&token, &count)| (token, count))
                    .collect();
                entries.sort_by_key(|&(_, count)| count);
                for (token, count) in entries {
                    totals[0] += step_count * count;
                    totals[1] += count;
                    histogram.log_format(format_args!("{} {} {}", step_count, token, count));
                }
            }
            histogram.log_format(format_args!("{} TOTAL {}", totals[0], totals[1]));
        }

        self.top_scope.unwrap()
    }

    // port: TypeInferencePass#inferScope
    fn infer_scope(
        &self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        scope: TypedScope,
        mut acyclic_scratch: Option<&mut crate::type_inference::AcyclicInferenceScratch>,
    ) {
        let mut scope_creator = self.scope_creator.borrow_mut();
        if self.use_linear_flow
            && n == scope.get_root_node(compiler)
            && let Some(scratch) = acyclic_scratch.as_deref_mut()
        {
            match acyclic_inference_mode() {
                AcyclicInferenceMode::On => {
                    if let Some(body) = TypeInference::classify_acyclic_function(compiler, n) {
                        TypeInference::infer_acyclic_function(
                            compiler,
                            Arc::clone(&self.reverse_interpreter),
                            scope,
                            &mut scope_creator,
                            &self.assertion_function_lookup,
                            body,
                            scratch,
                        );
                        return;
                    }
                }
                AcyclicInferenceMode::Off => {
                    if let Some((body, statements)) =
                        ControlFlowAnalysis::linear_function(compiler, n)
                    {
                        TypeInference::infer_linear_function(
                            compiler,
                            Arc::clone(&self.reverse_interpreter),
                            scope,
                            &mut scope_creator,
                            &self.assertion_function_lookup,
                            body,
                            &statements,
                        );
                        return;
                    }
                }
                AcyclicInferenceMode::Verify => {
                    if let Some(body) = TypeInference::classify_acyclic_function(compiler, n) {
                        fn snapshot_subtree_types(
                            ast: &closure_rhino::node::Ast,
                            node: NodeId,
                            out: &mut Vec<(NodeId, Option<TypeId>)>,
                        ) {
                            out.push((node, node.get_jstype(ast)));
                            let mut c = node.get_first_child(ast);
                            while let Some(child) = c {
                                snapshot_subtree_types(ast, child, out);
                                c = child.get_next(ast);
                            }
                        }
                        let mut before_types = Vec::new();
                        snapshot_subtree_types(&compiler.ast, n, &mut before_types);
                        let mut tracked_scopes: Vec<TypedScope> = Vec::new();
                        {
                            let mapper = scope_creator.get_node_to_scope_mapper();
                            for &(node, _) in &before_types {
                                if let Some(s) = mapper(Some(node))
                                    && !tracked_scopes.contains(&s)
                                {
                                    tracked_scopes.push(s);
                                }
                            }
                            let mut anc = scope.get_parent(compiler);
                            while let Some(p) = anc {
                                if p.is_global(compiler) {
                                    break;
                                }
                                if !tracked_scopes.contains(&p) {
                                    tracked_scopes.push(p);
                                }
                                anc = p.get_parent(compiler);
                            }
                        }
                        let mut scope_snapshots: Vec<(
                            TypedScope,
                            Vec<crate::typed_var::TypedVar>,
                            Vec<Option<TypeId>>,
                        )> = tracked_scopes
                            .iter()
                            .map(|&s| {
                                let vars = s.get_var_iterable(compiler);
                                let tys = vars.iter().map(|v| v.get_type(compiler)).collect();
                                (s, vars, tys)
                            })
                            .collect();
                        let before_err_count = compiler.get_error_count();
                        let before_prop_epoch =
                            compiler.get_type_registry().property_mutation_epoch();

                        TypeInference::infer_acyclic_function(
                            compiler,
                            Arc::clone(&self.reverse_interpreter),
                            scope,
                            &mut scope_creator,
                            &self.assertion_function_lookup,
                            body,
                            scratch,
                        );
                        let fast_types: Vec<Option<TypeId>> = before_types
                            .iter()
                            .map(|&(node, _)| node.get_jstype(&compiler.ast))
                            .collect();
                        let fast_scope_var_types: Vec<Vec<Option<TypeId>>> = scope_snapshots
                            .iter()
                            .map(|(_, vars, _)| vars.iter().map(|v| v.get_type(compiler)).collect())
                            .collect();
                        let fast_err_count = compiler.get_error_count();
                        let after_prop_epoch =
                            compiler.get_type_registry().property_mutation_epoch();

                        // If acyclic reported an error (e.g. REASSIGN_CLASS_PROTOTYPE) or
                        // mutated a `JSTypeRegistry` property (which cannot be rolled back
                        // in-place before running the reference CFG), skip the duplicate CFG run.
                        // Otherwise restore any newly added vars and mutated TypedVar types across
                        // `scope` and its nested block scopes so the reference CFG run starts identically.
                        if fast_err_count == before_err_count
                            && after_prop_epoch == before_prop_epoch
                        {
                            for (s, vars, orig_tys) in &mut scope_snapshots {
                                if s.get_var_count(compiler) as usize > vars.len() {
                                    let after_vars = s.get_var_iterable(compiler);
                                    for v in after_vars {
                                        if !vars.contains(&v) {
                                            s.undeclare(compiler, v);
                                        }
                                    }
                                }
                                for (&v, &orig_ty) in vars.iter().zip(orig_tys.iter()) {
                                    if v.get_type(compiler) != orig_ty {
                                        v.set_type(compiler, orig_ty);
                                    }
                                }
                            }
                            for &(node, orig_ty) in &before_types {
                                if node.get_jstype(&compiler.ast) != orig_ty {
                                    node.set_jstype(&mut compiler.ast, orig_ty);
                                }
                            }
                            let cfg = Self::compute_cfg(compiler, n);
                            let mut ref_ti = TypeInference::new(
                                compiler,
                                cfg,
                                Arc::clone(&self.reverse_interpreter),
                                scope,
                                &mut scope_creator,
                                &self.assertion_function_lookup,
                            );
                            ref_ti.analyze_indexed(compiler);
                            let ref_types: Vec<Option<TypeId>> = before_types
                                .iter()
                                .map(|&(node, _)| node.get_jstype(&compiler.ast))
                                .collect();
                            let ref_scope_var_types: Vec<Vec<Option<TypeId>>> = scope_snapshots
                                .iter()
                                .map(|(_, vars, _)| {
                                    vars.iter().map(|v| v.get_type(compiler)).collect()
                                })
                                .collect();
                            let types_eq = |compiler: &mut AbstractCompiler,
                                            ft: Option<TypeId>,
                                            rt: Option<TypeId>|
                             -> bool {
                                match (ft, rt) {
                                    (Some(a), Some(b)) => {
                                        let (reg, ast) = compiler.get_type_registry_and_ast();
                                        if a == b || a.equals(reg, ast, b) {
                                            return true;
                                        }
                                        // `traverse_new` on templatized constructors (e.g. `new Set()`)
                                        // allocates a fresh specialized constructor `FunctionType`
                                        // per run whose nominal identity differs across runs even
                                        // when its instance type and signature are identical.
                                        if a.is_constructor(reg)
                                            && b.is_constructor(reg)
                                            && a.to_string(reg, ast) == b.to_string(reg, ast)
                                        {
                                            let ia = a.to_maybe_function_type(reg).and_then(|f| {
                                                closure_jstype::function_type::FunctionType::get_instance_type(f, reg)
                                            });
                                            let ib = b.to_maybe_function_type(reg).and_then(|f| {
                                                closure_jstype::function_type::FunctionType::get_instance_type(f, reg)
                                            });
                                            return match (ia, ib) {
                                                (Some(x), Some(y)) => {
                                                    x == y || x.equals(reg, ast, y)
                                                }
                                                (None, None) => true,
                                                _ => false,
                                            };
                                        }
                                        false
                                    }
                                    (None, None) => true,
                                    _ => false,
                                }
                            };
                            for (&ft, &rt) in fast_types.iter().zip(ref_types.iter()) {
                                if !types_eq(compiler, ft, rt) {
                                    let mut details = String::new();
                                    for (j, (&(jn, _), (&jft, &jrt))) in before_types
                                        .iter()
                                        .zip(fast_types.iter().zip(ref_types.iter()))
                                        .enumerate()
                                    {
                                        let eq = types_eq(compiler, jft, jrt);
                                        let (reg, ast) = compiler.get_type_registry_and_ast();
                                        let jfs = jft
                                            .map(|t| t.to_string(reg, ast))
                                            .unwrap_or_else(|| "None".into());
                                        let jrs = jrt
                                            .map(|t| t.to_string(reg, ast))
                                            .unwrap_or_else(|| "None".into());
                                        use std::fmt::Write as _;
                                        let mark = if eq { "  " } else { "! " };
                                        let _ = writeln!(
                                            details,
                                            "{mark}[{j}] {:?} ({}): fast={jfs}, ref={jrs}",
                                            jn.get_token(ast),
                                            jn.to_string_with_options(ast, false, false, false),
                                        );
                                    }
                                    let (_, ast) = compiler.get_type_registry_and_ast();
                                    panic!(
                                        "CLOSURE_RS_ACYCLIC_INFERENCE=verify: node JSType mismatch in fn={}:{}:\n{details}",
                                        n.get_source_file_name(ast).unwrap_or_default(),
                                        n.get_lineno(ast),
                                    );
                                }
                            }
                            for ((_, vars, _), (fast_vt, ref_vt)) in scope_snapshots
                                .iter()
                                .zip(fast_scope_var_types.iter().zip(ref_scope_var_types.iter()))
                            {
                                for (&v, (&ft, &rt)) in
                                    vars.iter().zip(fast_vt.iter().zip(ref_vt.iter()))
                                {
                                    if !types_eq(compiler, ft, rt) {
                                        let vname = v.get_name(compiler);
                                        let (reg, ast) = compiler.get_type_registry_and_ast();
                                        let fs = ft
                                            .map(|t| t.to_string(reg, ast))
                                            .unwrap_or_else(|| "None".into());
                                        let rs = rt
                                            .map(|t| t.to_string(reg, ast))
                                            .unwrap_or_else(|| "None".into());
                                        panic!(
                                            "CLOSURE_RS_ACYCLIC_INFERENCE=verify: var {vname} type mismatch in fn={}:{}: fast={fs}, ref={rs}",
                                            n.get_source_file_name(ast).unwrap_or_default(),
                                            n.get_lineno(ast),
                                        );
                                    }
                                }
                            }
                        }
                        return;
                    }
                }
            }
        }
        let mut externs = None;
        let is_global = n.is_root(compiler) && n.get_parent(compiler).is_none();
        let (cfg, linear_scripts) = if self.use_linear_flow && is_global {
            // Rust-only (performance divergence): see `extern_inference`.
            externs = extern_inference::begin(compiler, scope);
            let restored = externs
                .as_ref()
                .map_or(&[][..], ExternInference::restored_scripts);
            let (cfg, scripts) = ControlFlowAnalysis::global_inference_cfg(compiler, n, restored);
            (cfg, Some(scripts))
        } else {
            (Self::compute_cfg(compiler, n), None)
        };
        let used_scratch = !is_global && acyclic_scratch.is_some();
        let mut type_inference = if !is_global && let Some(scratch) = acyclic_scratch.as_deref_mut()
        {
            TypeInference::new_with_scratch(
                compiler,
                cfg,
                Arc::clone(&self.reverse_interpreter),
                scope,
                &mut scope_creator,
                &self.assertion_function_lookup,
                scratch,
            )
        } else {
            TypeInference::new(
                compiler,
                cfg,
                Arc::clone(&self.reverse_interpreter),
                scope,
                &mut scope_creator,
                &self.assertion_function_lookup,
            )
        };
        type_inference.linear_scripts = linear_scripts;
        type_inference.externs = externs;
        type_inference.analyze_indexed(compiler);
        if n.get_parent(compiler).is_none() && compiler.typed_externs.inferred_state.is_some() {
            extern_inference::keep_test_state(compiler, n);
        }

        if let Some(step_count_histogram) = &self.step_count_histogram {
            let cfg = type_inference.get_cfg();
            let mut step_count_histogram = step_count_histogram.borrow_mut();
            for node in cfg.get_nodes() {
                if node == cfg.get_implicit_return() {
                    continue;
                }

                let state = type_inference.flow_state(node);
                let token = node.get_value(cfg).unwrap().get_token(compiler);
                *step_count_histogram
                    .entry(state.get_step_count())
                    .or_default()
                    .entry(token)
                    .or_insert(0) += 1;
            }
        }
        if used_scratch && let Some(scratch) = acyclic_scratch {
            type_inference.return_to_scratch(scratch);
        }
    }

    // port: TypeInferencePass#computeCfg
    fn compute_cfg(compiler: &mut AbstractCompiler, n: NodeId) -> ControlFlowGraph<NodeId> {
        ControlFlowAnalysis::builder()
            .set_cfg_root(n)
            .set_include_edge_annotations(true)
            .compute_cfg(compiler)
    }
}

fn direct_first_scope_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("CLOSURE_RS_DIRECT_FIRST_SCOPE").as_deref() != Ok("off"))
}

// port: TypeInferencePass.FirstScopeBuildingCallback
struct FirstScopeBuildingCallback<'a> {
    cfg_scopes: &'a mut Vec<TypedScopeEntry>,
    deferred_extern_stubs: &'a mut Vec<NodeId>,
    omit_empty_extern_stub_scopes: bool,
}

impl Callback for FirstScopeBuildingCallback<'_> {
    fn should_traverse(&mut self, _: &mut NodeTraversal<'_>, _: NodeId, _: Option<NodeId>) -> bool {
        true
    }

    fn should_traverse_script(
        &mut self,
        t: &mut NodeTraversal<'_>,
        script: NodeId,
        parent: Option<NodeId>,
    ) -> bool {
        let Some((facts, suffix)) = t.bundled_script_prefix(script, SnapshotUse::SyntaxAndNames)
        else {
            return true;
        };
        t.get_compiler()
            .get_type_registry()
            .resolution_watch_deferred(Some(EXTERN_SCOPES));
        let mut child = script.get_first_child(t);
        for &record in facts.declarations {
            let statement = child.expect("recorded extern statement");
            child = statement.get_next(t);
            if record == declarations::OTHER {
                self.walk_branch(t, statement, Some(script));
            } else if record & declarations::HAS_FUNCTION != 0 {
                let stub = declarations::initializer(t, statement, record).unwrap();
                if self.omit_empty_extern_stub_scopes
                    && declarations::is_plain_stub_no_scope(record)
                    && !stub.get_parent(t).is_some_and(|p| {
                        matches!(
                            p.get_token(t),
                            Token::FUNCTION | Token::FOR_OF | Token::FOR_AWAIT_OF
                        )
                    })
                {
                    self.deferred_extern_stubs.push(stub);
                } else {
                    self.walk_branch(t, stub, stub.get_parent(t));
                }
            }
        }
        debug_assert_eq!(child, suffix);
        t.get_compiler()
            .get_type_registry()
            .resolution_watch_deferred(None);
        t.traverse_script_suffix(script, parent, suffix, self);
        false
    }

    #[inline(always)]
    fn passes_over(&self, token: Token, _parent: Token) -> bool {
        is_plain_token(token)
    }

    fn visit(&mut self, _: &mut NodeTraversal<'_>, _: NodeId, _: Option<NodeId>) {}

    fn as_scoped_callback(&mut self) -> Option<&mut dyn ScopedCallback> {
        Some(self)
    }
}

impl ScopedCallback for FirstScopeBuildingCallback<'_> {
    fn enter_scope(&mut self, t: &mut NodeTraversal<'_>) {
        let scope = t.get_typed_scope();
        let compiler = t.get_compiler();
        if scope.is_cfg_root_scope(compiler) && !scope.is_module_scope(compiler) {
            self.cfg_scopes.push(t.typed_scope_entry(scope));
        }
    }

    fn exit_scope(&mut self, _: &mut NodeTraversal<'_>) {}
}

/// Rust-only (performance divergence): direct monomorphized scope-root DFS replacing
/// `FirstScopeBuildingCallback` + `NodeTraversal` in `TypeInferencePass::infer_all_scopes`.
/// Preserves exact preorder scope creation, CFG-root recording, and panic node context.
// port: TypeInferencePass.FirstScopeBuildingCallback
struct FirstScopeWalker<'a> {
    scope_creator: &'a RefCell<TypedScopeCreator>,
    cfg_scopes: &'a mut Vec<(NodeId, Option<NodeId>, TypedScope)>,
    deferred_extern_stubs: &'a mut Vec<NodeId>,
    omit_empty_extern_stub_scopes: bool,
    may_contain_synthetic_blocks: bool,
    current_script: Option<NodeId>,
    current_node: Option<NodeId>,
}

impl FirstScopeWalker<'_> {
    fn run(&mut self, compiler: &mut AbstractCompiler, root: NodeId, top_scope: TypedScope) {
        let result = catch_unwind(AssertUnwindSafe(|| {
            if top_scope.is_cfg_root_scope(compiler) && !top_scope.is_module_scope(compiler) {
                self.cfg_scopes.push((root, None, top_scope));
            }
            let mut child = root.get_first_child(compiler);
            while let Some(c) = child {
                let next = c.get_next(compiler);
                self.walk_branch(compiler, c, top_scope);
                child = next;
            }
        }));
        if let Err(err) = result {
            NodeTraversal::throw_unexpected_exception_at(
                compiler,
                self.current_script,
                self.current_node,
                err,
            );
        }
    }

    #[inline]
    fn enter_scope(
        &mut self,
        compiler: &mut AbstractCompiler,
        scope_root: NodeId,
        entry_node: NodeId,
        parent_scope: TypedScope,
    ) -> TypedScope {
        self.current_node = Some(entry_node);
        let scope =
            self.scope_creator
                .borrow_mut()
                .create_scope(compiler, scope_root, Some(parent_scope));
        if scope.is_cfg_root_scope(compiler) && !scope.is_module_scope(compiler) {
            self.cfg_scopes
                .push((entry_node, self.current_script, scope));
        }
        scope
    }

    fn walk_branch(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        parent_scope: TypedScope,
    ) {
        match n.get_token(compiler) {
            Token::SCRIPT => {
                self.current_script = Some(n);
                self.current_node = Some(n);
                let bundled = (!self.may_contain_synthetic_blocks)
                    .then(|| {
                        compiler
                            .parsed_script_record::<BundledScript>(n, SnapshotUse::SyntaxAndNames)
                    })
                    .flatten();
                if let Some((facts, suffix)) = bundled {
                    compiler
                        .get_type_registry()
                        .resolution_watch_deferred(Some(EXTERN_SCOPES));
                    let mut child = n.get_first_child(compiler);
                    for &record in facts.declarations {
                        let statement = child.expect("recorded extern statement");
                        child = statement.get_next(compiler);
                        if record == declarations::OTHER {
                            self.walk_branch(compiler, statement, parent_scope);
                        } else if record & declarations::HAS_FUNCTION != 0 {
                            let stub =
                                declarations::initializer(compiler, statement, record).unwrap();
                            if self.omit_empty_extern_stub_scopes
                                && declarations::is_plain_stub_no_scope(record)
                                && !stub.get_parent(compiler).is_some_and(|p| {
                                    matches!(
                                        p.get_token(compiler),
                                        Token::FUNCTION | Token::FOR_OF | Token::FOR_AWAIT_OF
                                    )
                                })
                            {
                                self.deferred_extern_stubs.push(stub);
                            } else {
                                self.walk_branch(compiler, stub, parent_scope);
                            }
                        }
                    }
                    debug_assert_eq!(child, suffix);
                    compiler.get_type_registry().resolution_watch_deferred(None);
                    let mut cur = suffix;
                    while let Some(c) = cur {
                        let next = c.get_next(compiler);
                        self.walk_branch(compiler, c, parent_scope);
                        cur = next;
                    }
                } else {
                    let mut child = n.get_first_child(compiler);
                    while let Some(c) = child {
                        let next = c.get_next(compiler);
                        self.walk_branch(compiler, c, parent_scope);
                        child = next;
                    }
                }
            }
            Token::FUNCTION => {
                let fn_scope = self.enter_scope(compiler, n, n, parent_scope);
                let fn_name = n.get_first_child(compiler).unwrap();
                let args = fn_name.get_next(compiler).unwrap();
                let body = args.get_next(compiler).unwrap();
                let mut p = args.get_first_child(compiler);
                while let Some(param) = p {
                    let next = param.get_next(compiler);
                    if !param.is_name(compiler) || param.has_children(compiler) {
                        self.walk_branch(compiler, param, fn_scope);
                    }
                    p = next;
                }
                self.walk_branch(compiler, body, fn_scope);
            }
            Token::MODULE_BODY => {
                let mod_scope = self.enter_scope(compiler, n, n, parent_scope);
                let mut child = n.get_first_child(compiler);
                while let Some(c) = child {
                    let next = c.get_next(compiler);
                    self.walk_branch(compiler, c, mod_scope);
                    child = next;
                }
            }
            Token::CLASS => {
                let class_name = n.get_first_child(compiler).unwrap();
                let extends_clause = class_name.get_next(compiler).unwrap();
                let body = extends_clause.get_next(compiler).unwrap();
                if !extends_clause.is_empty(compiler) {
                    self.walk_branch(compiler, extends_clause, parent_scope);
                }
                let class_scope = self.enter_scope(compiler, n, n, parent_scope);
                self.walk_branch(compiler, body, class_scope);
            }
            Token::CLASS_MEMBERS => {
                let mut child = n.get_first_child(compiler);
                while let Some(c) = child {
                    let next = c.get_next(compiler);
                    if c.is_computed_prop(compiler) || c.is_computed_field_def(compiler) {
                        let key = c.get_first_child(compiler).unwrap();
                        self.walk_branch(compiler, key, parent_scope);
                    }
                    child = next;
                }
                let mut child = n.get_first_child(compiler);
                while let Some(c) = child {
                    let next = c.get_next(compiler);
                    match c.get_token(compiler) {
                        Token::COMPUTED_PROP => {
                            let val = c.get_last_child(compiler).unwrap();
                            self.walk_branch(compiler, val, parent_scope);
                        }
                        Token::COMPUTED_FIELD_DEF => {
                            let field_scope = self.enter_scope(compiler, c, n, parent_scope);
                            if c.has_two_children(compiler) {
                                let rhs = c.get_last_child(compiler).unwrap();
                                self.walk_branch(compiler, rhs, field_scope);
                            }
                        }
                        Token::MEMBER_FIELD_DEF => {
                            let field_scope = self.enter_scope(compiler, c, n, parent_scope);
                            let mut fc = c.get_first_child(compiler);
                            while let Some(f) = fc {
                                let fnext = f.get_next(compiler);
                                self.walk_branch(compiler, f, field_scope);
                                fc = fnext;
                            }
                        }
                        Token::BLOCK
                        | Token::MEMBER_FUNCTION_DEF
                        | Token::MEMBER_VARIABLE_DEF
                        | Token::GETTER_DEF
                        | Token::SETTER_DEF => {
                            self.walk_branch(compiler, c, parent_scope);
                        }
                        other => panic!("Invalid class member: {other}"),
                    }
                    child = next;
                }
            }
            Token::BLOCK => {
                let creates = !(self.may_contain_synthetic_blocks
                    && n.is_synthetic_block(compiler))
                    && n.get_parent(compiler).is_some_and(|p| {
                        !NodeUtil::is_switch_case(compiler, p) && !p.is_catch(compiler)
                    });
                let scope = if creates {
                    self.enter_scope(compiler, n, n, parent_scope)
                } else {
                    parent_scope
                };
                let mut child = n.get_first_child(compiler);
                while let Some(c) = child {
                    let next = c.get_next(compiler);
                    self.walk_branch(compiler, c, scope);
                    child = next;
                }
            }
            Token::FOR
            | Token::FOR_IN
            | Token::FOR_OF
            | Token::FOR_AWAIT_OF
            | Token::SWITCH_BODY => {
                let scope = self.enter_scope(compiler, n, n, parent_scope);
                let mut child = n.get_first_child(compiler);
                while let Some(c) = child {
                    let next = c.get_next(compiler);
                    self.walk_branch(compiler, c, scope);
                    child = next;
                }
            }
            _ => {
                let mut child = n.get_first_child(compiler);
                while let Some(c) = child {
                    let next = c.get_next(compiler);
                    self.walk_branch(compiler, c, parent_scope);
                    child = next;
                }
            }
        }
    }
}

/// Rust-only: the pass's shared `TypedScopeCreator` as the NodeTraversal's scope creator
/// (Java hands the same object to `NodeTraversal.Builder#setScopeCreator`).
pub struct SharedTypedScopeCreator<'a>(pub &'a RefCell<TypedScopeCreator>);

impl ScopeCreator for SharedTypedScopeCreator<'_> {
    fn create_scope(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        parent: Option<ScopeId>,
    ) -> ScopeId {
        let parent = parent.map(AbstractScopeHandle::from);
        self.create_abstract_scope(compiler, n, parent)
            .untyped(compiler)
    }

    // port: TypedScopeCreator#createScope(Node,AbstractScope)
    fn create_abstract_scope(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        parent: Option<AbstractScopeHandle>,
    ) -> AbstractScopeHandle {
        // checkArgument(parent == null || parent instanceof TypedScope)
        let parent = parent.map(|parent| parent.typed(compiler));
        AbstractScopeHandle::Typed(self.0.borrow_mut().create_scope(compiler, n, parent))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Compiler, flow_scope::FlowScope, typed_var::TypedVar};
    use closure_jstype::prelude::JSType;
    use closure_rhino::{ir::IR, outcome::Outcome};
    use std::sync::Mutex;

    struct RecordingInterpreter {
        inner: Arc<dyn ReverseAbstractInterpreter>,
        calls: Mutex<Vec<(NodeId, Outcome)>>,
    }

    impl ReverseAbstractInterpreter for RecordingInterpreter {
        fn get_preciser_scope_knowing_condition_outcome(
            &self,
            compiler: &mut AbstractCompiler,
            condition: NodeId,
            scope: Arc<dyn FlowScope>,
            outcome: Outcome,
        ) -> Arc<dyn FlowScope> {
            self.calls.lock().unwrap().push((condition, outcome));
            self.inner
                .get_preciser_scope_knowing_condition_outcome(compiler, condition, scope, outcome)
        }
    }

    #[derive(Debug, PartialEq)]
    struct InferenceResult {
        nodes: Vec<(NodeId, Option<TypeId>, Option<String>)>,
        slots: Vec<(TypedVar, TypedScope, Option<TypeId>, String, bool)>,
        diagnostics: Vec<String>,
    }

    /// Held by the tests that set a mode for the whole process or compare what two modes leave,
    /// the numbers of the vars included, which differ between modes.
    fn lock_modes() -> std::sync::MutexGuard<'static, ()> {
        static MODES: Mutex<()> = Mutex::new(());
        MODES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn infer_with_recording(record: bool) -> InferenceResult {
        infer(
            r#"
            class C {}
            /** @param {number} declared */ function empty(declared) {}
            (function (arg, {n = 3} = {}, ...rest) {
                function nested(x = arg ? 1 : 2) { return x && n; }
                var unbound;
                let result = nested() || arg;
                rest[0] = result;
                C.prototype = {};
                return unbound ?? result;
            })('abc', {n: 5}, 7);
        "#,
            record,
        )
    }

    fn infer(source: &str, record: bool) -> InferenceResult {
        let mut compiler = Compiler::new();
        let script = compiler.parse_test_code(source);
        let declarations = compiler.parse_synthetic_code(
            "declarations",
            "var value = 1; function hoisted() {} value = 'narrowed';",
        );
        let prefix = compiler.parse_synthetic_code(
            "prefix",
            "var result = value && value.length; result = result || 3;",
        );
        let externs = IR::root(&mut compiler, &[declarations]);
        let sources = IR::root(&mut compiler, &[prefix, script]);
        let root = IR::root(&mut compiler, &[externs, sources]);
        let native = compiler.get_reverse_abstract_interpreter();
        let recording = Arc::new(RecordingInterpreter {
            inner: Arc::clone(&native),
            calls: Mutex::new(Vec::new()),
        });
        let interpreter: Arc<dyn ReverseAbstractInterpreter> =
            if record { recording.clone() } else { native };
        let creator = TypedScopeCreator::new(&mut compiler);
        let mut pass = TypeInferencePass::new(&mut compiler, interpreter, creator);
        assert_eq!(pass.use_linear_flow, !record);
        pass.infer_all_scopes(&mut compiler, root);
        if record {
            assert!(!recording.calls.lock().unwrap().is_empty());
        }

        results(compiler, root, pass)
    }

    /// The scopes, types and warnings are the same when the walks call back at every node.
    #[test]
    fn passing_over_expressions_changes_nothing() {
        use crate::node_traversal::PASS_OVER;
        use std::sync::atomic::Ordering::Relaxed;

        let _modes = lock_modes();
        for source in [
            // Declarations next to, in and around expressions.
            "/** @const */ var ns = {};
             /** @type {number} */ ns.stub;
             /** @type {string} */ ns[Symbol.iterator];
             /** @enum {number} */ ns.E = {A: 1, B: 2};
             /** @enum */ var Alias = ns.E;
             /** @typedef {{a: number}} */ ns.Def;
             /** @constructor */ ns.A = function() { /** @type {?string} */ this.name; this.size = 1; };
             ns.A.prototype.get = function() { return this.name || (this.size, `${this.size + 1}`); };
             (ns.x = 1, ns.y = /** @type {string} */ (ns.z = 'a'), !(ns.w = [1, ...[2]]));
             ns.stub ? ns.stub++ : (ns.stub -= 2, typeof ns.stub);
             if (ns.stub in ns) { let inner = -ns.stub; var hoisted = inner ** 2; }",
            // Escaped and reassigned names, in every position that assigns.
            "function outer(p, {q, r: s = p} = {}, ...[t]) {
               var a = 1, b, c = a + p, o = {}, list = [];
               let d = () => a = 2, e = () => b + (() => c++)(), f = v => (o.x = v, v);
               for (o.k in p) { a += o.k; }
               for (b of list) { list[a] = b; }
               for (const [i, {j = i}] of list) { [o.m, a] = [j, d]; ({n: o.n, ...c} = p); }
               function g() { p = null; o.x.y = q; s ||= t; return; }
               function h() { try { g(); } catch ({message}) { throw a ? message : d(); } }
               return function bleeding(z = bleeding) { return b && new h(...list)?.[z]; };
             }
             outer(1)(outer);",
            // Classes, object literals and functions below expressions.
            "/** @constructor */ function Base() {}
             var K = [1, class Inner extends (0, Base) {
               static s = [() => 1, {m() { return 1; }}];
               /** @type {number} */ f = 1 + (function() { return this; }, 2);
               static { var local = (class { get v() { return -1; } }, 3); }
               /** @return {string} */ ['c' + 1]() { return (() => { return 'x'; })(); }
               constructor(a = {b: [function() {}]}) { super(); this.g = a ? {h: a} : null; }
             }][1];
             Base.prototype = {/** @type {string} */ a: 'b' + 1, c: !0 && {d: void 0}};
             lend(1 + 2, /** @lends {Base.prototype} */ ({late: null, later: function() {}}));
             label: { (function() { return typeof K; })() || K; break label; }
             switch (K && K.s) { case ns(1n): let sw = /a/ || `b`; default: sw = 2; }",
        ] {
            let passed = infer(source, false);
            PASS_OVER.store(false, Relaxed);
            let ordinary = infer(source, false);
            PASS_OVER.store(true, Relaxed);
            assert!(passed.slots.len() > 5);
            assert_eq!(passed, ordinary, "{source}");
        }
    }

    fn results(mut compiler: Compiler, root: NodeId, pass: TypeInferencePass) -> InferenceResult {
        let mut nodes = Vec::new();
        let mut pending = vec![root];
        while let Some(node) = pending.pop() {
            let ty = node.get_jstype(&compiler);
            let name = ty.map(|ty| {
                let (reg, ast) = compiler.get_type_registry_and_ast();
                ty.to_string(reg, ast)
            });
            nodes.push((node, ty, name));
            pending.extend(node.children(&compiler));
        }
        let slots = pass
            .into_scope_creator()
            .get_all_symbols(&compiler)
            .into_iter()
            .map(|v| {
                (
                    v,
                    v.get_scope(&compiler),
                    v.get_type(&compiler),
                    v.to_string(&mut compiler),
                    v.is_type_inferred(&compiler),
                )
            })
            .collect();
        let diagnostics = compiler
            .get_errors()
            .into_iter()
            .chain(compiler.get_warnings())
            .map(|e| format!("{} {:?} {}", e.type_.key, e.node, e))
            .collect();
        InferenceResult {
            nodes,
            slots,
            diagnostics,
        }
    }

    #[test]
    fn bundled_declarations_match_live_scope_and_type_construction() {
        use crate::{
            compiler_options::{CompilerOptions, LanguageMode},
            source_file::{SourceFile, bundled_script::BundledScript},
        };
        use closure_resources::compiler_options::Environment;
        use closure_rhino::{node::SnapshotUse, static_source_file::StaticSourceFile};

        let _modes = lock_modes();
        #[derive(Clone, Copy, PartialEq)]
        enum Edit {
            Append,
            JsDoc,
            BodyAndProperty,
            Transplant,
        }

        fn run(bundled: bool, edit: Edit) -> InferenceResult {
            let mut compiler = Compiler::new();
            let mut options = CompilerOptions::new();
            options.set_language_in(LanguageMode::ECMASCRIPT_NEXT);
            let file = SourceFile::bundled_externs(Environment::BROWSER)
                .into_iter()
                .find(|f| f.get_name().ends_with("/w3c_abort.js"))
                .unwrap();
            let name = file.get_name().to_owned();
            let file = if bundled {
                file
            } else {
                SourceFile::from_code(&name, file.get_code().unwrap())
            };
            let src = SourceFile::from_code(
                "app.js",
                "/** @constructor */ function SourceOnly() {}
                 /** @typedef {number} */ var SourceNumber;
                 var result = AbortSignal.later(new SourceOnly());",
            );
            compiler.init(&[Arc::new(file)], &[Arc::new(src)], options);
            let root = compiler.parse_inputs().unwrap();
            let script = compiler.get_script_node(&name).unwrap();
            let extra = compiler.parse_synthetic_code(
                "appended",
                "/** @type {SourceNumber} */ AbortSignal.extra;
                 /** @param {!SourceOnly} value
                  * @return {!SourceOnly} */
                 AbortSignal.later = function(value) {};
                 function appended(arg) { function nested() { return arg; } return nested(); }",
            );
            while let Some(n) = extra.get_first_child(&compiler) {
                n.detach(&mut compiler);
                script.add_child_to_back(&mut compiler, n);
            }
            let prop = script
                .children(&compiler)
                .find_map(|n| {
                    let expr = n.get_first_child(&compiler)?;
                    expr.matches_qualified_name(&compiler, "AbortSignal.prototype.aborted")
                        .then_some(expr)
                })
                .unwrap();
            if matches!(edit, Edit::JsDoc | Edit::BodyAndProperty) {
                let source_typedef = compiler
                    .get_script_node("app.js")
                    .unwrap()
                    .get_second_child(&compiler)
                    .unwrap()
                    .get_jsdoc_info(&compiler);
                assert!(source_typedef.as_ref().unwrap().has_typedef_type());
                prop.set_jsdoc_info(&mut compiler, source_typedef);
            }
            if edit == Edit::BodyAndProperty {
                let stub = script
                    .children(&compiler)
                    .find_map(|n| {
                        let assign = n.get_first_child(&compiler)?;
                        let lhs = assign.get_first_child(&compiler)?;
                        lhs.matches_qualified_name(&compiler, "AbortSignal.timeout")
                            .then(|| assign.get_second_child(&compiler).unwrap())
                    })
                    .unwrap();
                let body = stub.get_last_child(&compiler).unwrap();
                let ret = IR::return_node(&mut compiler);
                body.add_child_to_back(&mut compiler, ret);
                prop.set_string(&mut compiler, "alternate");
            }
            if edit == Edit::Transplant {
                // CompilerInput retains its own numeric script root when another compiler's
                // complete arena replaces this one. The donor's watched record travels with it.
                let other = SourceFile::bundled_externs(Environment::BROWSER)
                    .into_iter()
                    .find(|f| f.get_name().ends_with("/w3c_selection.js"))
                    .unwrap();
                let other_name = other.get_name().to_owned();
                let mut owner = Compiler::new();
                let mut options = CompilerOptions::new();
                options.set_language_in(LanguageMode::ECMASCRIPT_NEXT);
                owner.init(&[Arc::new(other)], &[], options);
                owner.parse_inputs().unwrap();
                let old = owner.get_script_node(&other_name).unwrap();
                assert_eq!(old, script);
                let id = old.get_input_id(&owner).unwrap();
                let records = owner
                    .get_input(&id)
                    .unwrap()
                    .bundled_declarations(old)
                    .unwrap();
                if bundled {
                    let (facts, _) = compiler
                        .parsed_script_record::<BundledScript>(script, SnapshotUse::SyntaxAndNames)
                        .unwrap();
                    assert_ne!(facts.declarations.len(), records.len());
                }
                std::mem::swap(&mut owner.ast, &mut compiler.ast);
                compiler = owner;
                script.set_input_id(&mut compiler, Some(id));
            }
            assert_eq!(
                compiler
                    .parsed_script_record::<BundledScript>(script, SnapshotUse::SyntaxAndNames)
                    .is_some(),
                bundled && edit != Edit::BodyAndProperty
            );
            assert_eq!(
                compiler
                    .parsed_script_record::<BundledScript>(script, SnapshotUse::SyntaxNamesAndJsDoc)
                    .is_some(),
                bundled && matches!(edit, Edit::Append | Edit::Transplant)
            );
            let creator = TypedScopeCreator::new(&mut compiler);
            let interpreter = compiler.get_reverse_abstract_interpreter();
            let mut pass = TypeInferencePass::new(&mut compiler, interpreter, creator);
            pass.infer_all_scopes(&mut compiler, root);
            results(compiler, root, pass)
        }

        for edit in [
            Edit::Append,
            Edit::JsDoc,
            Edit::BodyAndProperty,
            Edit::Transplant,
        ] {
            assert_eq!(run(true, edit), run(false, edit));
        }
    }

    #[test]
    fn extern_parameter_types_and_slots_match_the_full_flow_graph() {
        use crate::{
            compiler_options::{CompilerOptions, LanguageMode},
            source_file::SourceFile,
        };
        let _modes = lock_modes();
        fn run(force_graph: bool) -> InferenceResult {
            let mut compiler = Compiler::new();
            let mut options = CompilerOptions::new();
            options.set_language_in(LanguageMode::ECMASCRIPT_NEXT);
            let ext = SourceFile::from_code(
                "extern.js",
                r#"
                /** @constructor */ function API() {}
                /** @param {!Later} second
                 * @param {boolean} missingFirst
                 * @param {number=} first
                 * @param {boolean} missingLast
                 * @return {!Later} */
                API.prototype.read = function(first, second, extra) {};
                /** @param {T} value
                 * @return {T}
                 * @template T */
                var identity = function(value) {};
                /** @param {...string} values */ function collect(values) {}
                function inline(/** number */ n) {}
                function noParams() {}
                /** @param {{key: number}} object */ function unpack({key}) {}
                function defaulted(x = 3, ...rest) {}
            "#,
            );
            let src = SourceFile::from_code(
                "user.js",
                r#"
                /** @constructor */ function Later() {}
                this.result = identity(new API().read(1, new Later()));
            "#,
            );
            compiler.init(&[Arc::new(ext)], &[Arc::new(src)], options);
            let root = compiler.parse_inputs().unwrap();
            let script = compiler.get_script_node("extern.js").unwrap();
            assert!(
                script
                    .get_first_child(&compiler)
                    .unwrap()
                    .is_from_externs(&compiler)
            );
            let creator = TypedScopeCreator::new(&mut compiler);
            let interpreter = compiler.get_reverse_abstract_interpreter();
            let mut pass = TypeInferencePass::new(&mut compiler, interpreter, creator);
            if force_graph {
                pass.use_linear_flow = false;
            }
            pass.infer_all_scopes(&mut compiler, root);
            results(compiler, root, pass)
        }
        let direct = run(false);
        let unused: Vec<_> = direct
            .diagnostics
            .iter()
            .filter(|d| d.starts_with("JSC_INEXISTENT_PARAM"))
            .collect();
        assert_eq!(unused.len(), 2);
        assert!(unused[0].contains("missingFirst"));
        assert!(unused[1].contains("missingLast"));
        assert_eq!(direct, run(true));
    }

    #[test]
    fn module_import_declarations_are_skipped_without_changing_types_or_diagnostics() {
        use crate::{
            compiler_options::{CompilerOptions, LanguageMode},
            source_file::SourceFile,
            type_inference::module_import_cache_for_test as cache,
        };
        use std::sync::atomic::Ordering::Relaxed;
        let _modes = lock_modes();
        const SOURCES: [(&str, &str); 4] = [
            (
                "a.js",
                r#"
                export let x = 1;
                export function f() { return x; }
                /** @typedef {number} */
                export let T;
                export default class D {}
                for (let i = 0; i < 2; i++) { x = i ? 'two' : x; }
                export let late;
                late = x;
                "#,
            ),
            (
                "b.js",
                r#"
                import {x, f, late, T} from './a.js';
                import * as ns from './a.js';
                import D from './a.js';
                import {w} from './c.js';
                export let y = x;
                /** @type {T} */ let z = 3;
                while (y) { y = f() + w; z = y; }
                export {y as yy};
                const n = new D();
                const k = ns.late;
                let m = late;
                "#,
            ),
            (
                "c.js",
                r#"
                import {yy} from './b.js';
                export let w = yy;
                if (w) { w = 4; }
                "#,
            ),
            (
                "d.js",
                r#"
                import * as self from './d.js';
                export let s = 1;
                let t = self.s;
                s = 'a';
                for (;;) { t = self.s; if (t) break; }
                "#,
            ),
        ];
        type Nodes = Vec<(NodeId, Option<TypeId>, Option<String>)>;
        type Slots = Vec<(TypedScope, Option<TypeId>, String, bool)>;
        fn run(mode: u8) -> (Nodes, Slots, Vec<String>) {
            use crate::{
                compiler_pass::CompilerPass, deps::module_loader::ResolutionMode,
                gather_module_metadata::GatherModuleMetadata,
                modules::module_map_creator::ModuleMapCreator,
            };
            let mut compiler = Compiler::new();
            let mut options = CompilerOptions::new();
            options.set_language_in(LanguageMode::ECMASCRIPT_NEXT);
            options.set_check_types(true);
            let inputs: Vec<_> = SOURCES
                .iter()
                .map(|(name, code)| Arc::new(SourceFile::from_code(name, *code)))
                .collect();
            compiler.init(&[], &inputs, options);
            let root = compiler.parse_inputs().unwrap();
            let externs = root.get_first_child(&compiler).unwrap();
            let js = root.get_last_child(&compiler).unwrap();
            GatherModuleMetadata::new(false, ResolutionMode::BROWSER).process(
                &mut compiler,
                externs,
                js,
            );
            let metadata = compiler.get_module_metadata_map().unwrap().clone();
            ModuleMapCreator::new(metadata).process(&mut compiler, externs, js);
            let creator = TypedScopeCreator::new(&mut compiler);
            let interpreter = compiler.get_reverse_abstract_interpreter();
            let mut pass = TypeInferencePass::new(&mut compiler, interpreter, creator);
            cache::MODE.store(mode, Relaxed);
            pass.infer_all_scopes(&mut compiler, root);
            cache::MODE.store(0, Relaxed);
            let result = results(compiler, root, pass);
            // The declared vars differ in identity only.
            let slots = result
                .slots
                .into_iter()
                .map(|(_, scope, ty, name, inferred)| (scope, ty, name, inferred))
                .collect();
            (result.nodes, slots, result.diagnostics)
        }
        let declared_everywhere = run(2);
        assert!(
            declared_everywhere
                .0
                .iter()
                .any(|(_, _, ty)| ty.as_deref() == Some("(number|string)"))
        );
        cache::SKIPS.store(0, Relaxed);
        assert_eq!(run(1), declared_everywhere);
        assert!(cache::SKIPS.load(Relaxed) > 0);
        assert_eq!(run(3), declared_everywhere);
    }

    #[test]
    fn linear_flow_matches_graph_types_slots_and_diagnostics() {
        let _modes = lock_modes();
        let direct = infer_with_recording(false);
        assert!(
            direct
                .diagnostics
                .iter()
                .any(|d| d.starts_with("JSC_REASSIGN_CLASS_PROTOTYPE"))
        );
        assert_eq!(direct, infer_with_recording(true));
    }

    #[test]
    fn acyclic_inference_matches_cfg_on_unreachable_and_dynamic_bottom() {
        use crate::type_inference::acyclic_inference_for_test as mode_ctl;
        use std::sync::atomic::Ordering::Relaxed;

        let _modes = lock_modes();
        struct ResetMode;
        impl Drop for ResetMode {
            fn drop(&mut self) {
                mode_ctl::MODE.store(0, Relaxed);
            }
        }
        let _reset = ResetMode;

        const CODE: &str = r#"
            function unreachableAfterReturn(flag) {
                return 0;
                if (/^--?/.test()) 0;
            }
            function unreachableAndAfterReturn() {
                return;
                if (1 && 1) 0;
            }
            /** @constructor */
            function EventEmitter() {
                return;
                if (typeof this.options.onCloseStart) 0;
            }
            function unreachableAfterPropAssign() {
                this._dropTarget = 0;
                return;
                if (this._dropTarget) 0;
            }
            function unreachableInsideIfBlock(a, b) {
                if (a === 0 && b === 0) {
                    return;
                    if (this.stackPointers.length < 1) return;
                }
                return 1;
            }
            function unreachableAfterBothArmsTerminate(c, x) {
                if (c) {
                    return 1;
                } else {
                    throw new Error();
                }
                if (x && x.foo) 0;
            }
            function unreachableAfterNestedBlock(x) {
                {
                    return 1;
                }
                if (x) 0;
            }
            function dynamicBottomNestedIf(z) {
                /** @type {null} */ var y = null;
                if (y !== null && y.foo) {
                    if (z && z.bar) {
                        var inner = 1;
                    }
                }
                return z;
            }
            function dynamicBothArmsBottomThenIf(z) {
                /** @type {null} */ var y = null;
                var x = 0;
                if (y !== null && y.a) {
                    x = 1;
                } else if (y !== null && y.b) {
                    x = 2;
                } else {
                    return x;
                }
                if (z) {
                    x = 3;
                }
                return x;
            }
            function hoistedFnAfterReturn() {
                return helper();
                function helper() { return 42; }
            }
        "#;

        fn run(mode: u8) -> (InferenceResult, Vec<(String, bool)>) {
            let mut compiler = Compiler::new();
            let script = compiler.parse_test_code(CODE);
            let externs = IR::root(&mut compiler, &[]);
            let sources = IR::root(&mut compiler, &[script]);
            let root = IR::root(&mut compiler, &[externs, sources]);

            let mut classified = Vec::new();
            let mut child = script.get_first_child(&compiler);
            while let Some(n) = child {
                if n.is_function(&compiler) {
                    let name = n
                        .get_first_child(&compiler)
                        .unwrap()
                        .get_string(&compiler)
                        .to_string();
                    let is_acyclic =
                        TypeInference::classify_acyclic_function(&compiler, n).is_some();
                    classified.push((name, is_acyclic));
                }
                child = n.get_next(&compiler);
            }

            let interpreter = compiler.get_reverse_abstract_interpreter();
            let creator = TypedScopeCreator::new(&mut compiler);
            let mut pass = TypeInferencePass::new(&mut compiler, interpreter, creator);
            mode_ctl::MODE.store(mode, Relaxed);
            pass.infer_all_scopes(&mut compiler, root);
            mode_ctl::MODE.store(0, Relaxed);
            (results(compiler, root, pass), classified)
        }

        let (cfg_ref, classified) = run(2);
        let (acyclic_on, _) = run(1);
        let (acyclic_verify, _) = run(3);

        // Static dead code after return/throw/terminating-if/block must bail out to CFG, while
        // dynamically-bottom branches and hoisted `function` decls stay on the acyclic path.
        for (name, is_acyclic) in classified {
            match name.as_str() {
                "unreachableAfterReturn"
                | "unreachableAndAfterReturn"
                | "EventEmitter"
                | "unreachableAfterPropAssign"
                | "unreachableInsideIfBlock"
                | "unreachableAfterBothArmsTerminate"
                | "unreachableAfterNestedBlock" => {
                    assert!(!is_acyclic, "{name} has static dead code and must bail out");
                }
                "dynamicBottomNestedIf"
                | "dynamicBothArmsBottomThenIf"
                | "hoistedFnAfterReturn" => {
                    assert!(is_acyclic, "{name} should stay on the acyclic fast path");
                }
                other => panic!("unexpected function {other}"),
            }
        }

        assert_eq!(acyclic_on, cfg_ref);
        // `Verify` runs `fast`, undeclares newly added qualified vars, and runs `ref`, so
        // re-declared qualified vars get fresh `TypedVar` arena indices with identical content.
        assert_eq!(acyclic_verify.nodes, cfg_ref.nodes);
        assert_eq!(acyclic_verify.diagnostics, cfg_ref.diagnostics);
        let strip_var_id = |r: &InferenceResult| {
            r.slots
                .iter()
                .map(|(_, scope, ty, name, inferred)| (*scope, *ty, name.clone(), *inferred))
                .collect::<Vec<_>>()
        };
        assert_eq!(strip_var_id(&acyclic_verify), strip_var_id(&cfg_ref));
    }
}
