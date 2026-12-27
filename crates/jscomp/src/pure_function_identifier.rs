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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 9e36fe5:
//   src/com/google/javascript/jscomp/PureFunctionIdentifier.java.

//! Port of `PureFunctionIdentifier.java`: computes function purity and annotates invocation nodes
//! with those purities.
//!
//! A function is pure if it has no outside visible side effects, and the result of the
//! computation does not depend on external factors that are beyond the control of the
//! application; repeated calls to the function should return the same value as long as global
//! state hasn't changed.
//!
//! Functions are not tracked individually but rather in aggregate by their name. If *any*
//! function "foo" has a particular side-effect, *all* invocations "foo" are assumed to trigger
//! it.

use crate::abstract_compiler::AbstractCompiler;
use crate::abstract_scope::ImplicitVar;
use crate::accessor_summary::{AccessorSummary, PropertyAccessKind};
use crate::ast_analyzer::{AstAnalyzer, AstAnalyzerContext, TypedAstAnalyzerContext};
use crate::check_level::CheckLevel;
use crate::coding_convention::{Cache, CodingConvention};
use crate::compiler_pass::CompilerPass;
use crate::diagnostic_type::DiagnosticType;
use crate::js_error::JSError;
use crate::node_traversal::{Callback, NodeTraversal, ScopedCallback};
use crate::node_util::NodeUtil;
use crate::optimize_calls::{CallGraphCompilerPass, OptimizeCalls, ReferenceMap};
use crate::parallel_parse::{
    parallel_thread_count, parallel_thread_count_for_chars, root_source_chars, run_scoped_indexed,
};
use crate::scope::ScopeId;
use crate::syntactic_scope_creator::SyntacticScopeCreator;
use crate::var::VarId;
use crate::warnings_guard::WarningsGuard;
use closure_rhino::fast_hash::{IndexSet, LookupMap, LookupSet};
use closure_rhino::ir::IR;
use closure_rhino::java_lang::hash_map as java_hash_map;
use closure_rhino::js_string::JsString;
use closure_rhino::node::{Ast, NodeId, SideEffectFlags};
use closure_rhino::token::Token;
use closure_rhino::{check_argument, check_not_null, check_state};
use std::cmp::Ordering;
use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, OnceLock};

fn anonymous_summary_name() -> JsString {
    static NAME: OnceLock<JsString> = OnceLock::new();
    NAME.get_or_init(|| JsString::from("<anonymous>")).clone()
}

// port: PureFunctionIdentifier#UNUSED_ARTIFICIAL_PURE_ANNOTATION
// Enable this error if you are debugging why a `@nosideeffects` annotation seems to be ignored.
pub static UNUSED_ARTIFICIAL_PURE_ANNOTATION: DiagnosticType = DiagnosticType::disabled(
    "JSC_UNUSED_ARTIFICIAL_PURE_ANNOTATION",
    "Artificial @nosideeffects annotation cannot be enforced: found ambiguous definitions of {0}.\n\nSide-effectful definitions:\n  {1}",
);

/// Handle of an [`AmbiguatedFunctionSummary`] in `PureFunctionIdentifier::summaries`. Java keys
/// the reverse call graph and its maps by summary object identity; the handle is that identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SummaryId(usize);

impl fmt::Display for SummaryId {
    // Java's `AmbiguatedFunctionSummary#toString` is `@DoNotCall` (debugging only); the graph
    // only needs a value-to-string function, which this pass never invokes.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AmbiguatedFunctionSummary#{}", self.0)
    }
}

/// Java's `Predicate<Node>` over an LHS node.
type Predicate = fn(&Ast, NodeId) -> bool;

pub struct PureFunctionIdentifier {
    ast_analyzer: AstAnalyzer,
    validate_artificial_purity: bool,

    /// Arena of every summary of this instance, indexed by [`SummaryId`].
    summaries: Vec<AmbiguatedFunctionSummary>,

    /// Map of function names to the summary of the functions with that name.
    ///
    /// Variable names are recorded as-is. Property names are prefixed with
    /// `PROP_NAME_PREFIX` to differentiate them from variable names.
    /// Rust-only (performance divergence): lookup-only table (`LookupMap`); never iterated.
    summaries_by_name: LookupMap<JsString, SummaryId>,
    /// Rust-only (performance divergence): parallel lookup table for property names without
    /// `PROP_NAME_PREFIX`, avoiding a `"." + name` allocation on every method call lookup.
    summaries_by_prop_name: LookupMap<JsString, SummaryId>,

    /// Mapping from function node to summaries for all names associated with that node (Java's
    /// `ArrayListMultimap`).
    ///
    /// This is a multimap because you can construct situations in which a function node has
    /// multiple names, and therefore multiple associated summaries.
    /// Rust-only (performance divergence): lookup-only table (`LookupMap`); extern function keys
    /// are recorded in `extern_functions_with_summaries` for the extern fast path.
    summaries_for_all_names_of_function_by_node: LookupMap<NodeId, Vec<SummaryId>>,
    /// Rust-only (performance divergence): extern FUNCTION keys inserted into
    /// `summaries_for_all_names_of_function_by_node` in insertion order, so extern annotation
    /// analysis avoids iterating non-extern functions or needing an ordered map.
    extern_functions_with_summaries: Vec<NodeId>,

    /// Set of FUNCTION nodes which are artificially marked as pure, via a `@nosideeffects` JSDoc
    /// tag in source code, which triggers the compiler to ignore any actual side effects.
    artificially_pure_literals_for_debugging: IndexSet<NodeId>,

    // List of all function call sites. Storing them here during the function analysis traversal
    // prevents us from doing a second traversal to annotate them with side-effects. We can just
    // iterate the list.
    all_function_calls: Vec<NodeId>,

    /// A graph linking the summary of a function callee to the summaries of its callers.
    ///
    /// Each node represents an aggregate summary of every function with a particular name. The
    /// edge values indicate the details of the invocation necessary to propagate function
    /// impurity from callee to caller.
    /// Rust-only (performance divergence): dense adjacency list indexed by callee `SummaryId.0`,
    /// replacing `LinkedDirectedGraph` + `FixedPointGraphTraversal` to eliminate per-node/edge
    /// allocations and accelerate fixed-point propagation.
    reverse_call_edges: Vec<Vec<(SummaryId, SideEffectPropagation)>>,

    /// A summary for a function for which no definition was found.
    ///
    /// We assume it has all possible side-effects. It's useful for references like function
    /// parameters, or inner functions.
    unknown_function_summary: SummaryId,

    /// A function node representing a function implicit in the AST that is known to be pure.
    ///
    /// For example: `class C {}` would get this node. Java's `IMPLICIT_PURE_FN` is one static
    /// detached node; nodes live in a compiler's arena here, so each instance creates its own
    /// detached node there. Only its identity is used.
    implicit_pure_fn: NodeId,

    assume_getters_are_pure: bool,

    has_processed: bool,

    /// Arena of every [`FunctionStackEntry`] of the analysis traversal, indexed by
    /// [`FunctionEntryId`]. Java's call-graph edges keep their caller's entry alive after the
    /// traversal has popped it; the entries live here so that the edges can hold handles.
    function_stack_entries: Vec<FunctionStackEntry>,
}

impl PureFunctionIdentifier {
    // A prefix to differentiate property names from variable names.
    // TODO(nickreid): This pass could be made more efficient if props and variables were
    // maintained in separate datastructures. We wouldn't allocate a bunch of extra strings.
    const PROP_NAME_PREFIX: &'static str = ".";

    /// `new HashMap<>(Maps.capacity(12))` behind Guava's `ArrayListMultimap.create()`.
    const ARRAY_LIST_MULTIMAP_INITIAL_CAPACITY: i32 = 16;

    // port: PureFunctionIdentifier#RHS_IS_ALWAYS_LOCAL
    const RHS_IS_ALWAYS_LOCAL: Predicate = |_, _lhs| true;
    // port: PureFunctionIdentifier#RHS_IS_NEVER_LOCAL
    const RHS_IS_NEVER_LOCAL: Predicate = |_, _lhs| false;
    // port: PureFunctionIdentifier#FIND_RHS_AND_CHECK_FOR_LOCAL_VALUE
    const FIND_RHS_AND_CHECK_FOR_LOCAL_VALUE: Predicate = |ast, lhs| {
        let rhs = NodeUtil::get_r_value_of_l_value(ast, lhs);
        rhs.is_none_or(|rhs| NodeUtil::evaluates_to_local_value(ast, rhs))
    };

    // port: PureFunctionIdentifier#PureFunctionIdentifier
    pub fn new(
        compiler: &mut AbstractCompiler,
        assume_getters_are_pure: bool,
        validate_artificial_purity: bool,
    ) -> Self {
        // port: PureFunctionIdentifier#IMPLICIT_PURE_FN
        let implicit_pure_fn = {
            let name = IR::name(compiler, "");
            let params = IR::param_list(compiler, &[]);
            let body = IR::block(compiler);
            IR::function(compiler, name, params, body)
        };
        Self::new_with_implicit_pure_fn(
            compiler,
            assume_getters_are_pure,
            validate_artificial_purity,
            implicit_pure_fn,
        )
    }

    fn new_with_implicit_pure_fn(
        compiler: &AbstractCompiler,
        assume_getters_are_pure: bool,
        validate_artificial_purity: bool,
        implicit_pure_fn: NodeId,
    ) -> Self {
        let mut summaries = Vec::new();
        let mut reverse_call_edges = Vec::new();
        let unknown_function_summary = AmbiguatedFunctionSummary::create_in_graph(
            &mut summaries,
            &mut reverse_call_edges,
            JsString::from("<unknown>"),
        );
        summaries[unknown_function_summary.0]
            .set_mutates_global_state_and_all_other_flags(compiler, None);
        Self {
            ast_analyzer: compiler.get_ast_analyzer(),
            validate_artificial_purity,
            summaries,
            summaries_by_name: LookupMap::default(),
            summaries_by_prop_name: LookupMap::default(),
            summaries_for_all_names_of_function_by_node: LookupMap::default(),
            extern_functions_with_summaries: Vec::new(),
            artificially_pure_literals_for_debugging: IndexSet::<_>::default(),
            all_function_calls: Vec::new(),
            reverse_call_edges,
            unknown_function_summary,
            implicit_pure_fn,
            assume_getters_are_pure,
            has_processed: false,
            function_stack_entries: Vec::new(),
        }
    }

    /// Rust-only: an instance with the same parameters that has processed nothing.
    fn fresh(&self, compiler: &AbstractCompiler) -> Self {
        Self::new_with_implicit_pure_fn(
            compiler,
            self.assume_getters_are_pure,
            self.validate_artificial_purity,
            self.implicit_pure_fn,
        )
    }

    fn add_function_stack_entry(&mut self, entry: FunctionStackEntry) -> FunctionEntryId {
        let id = FunctionEntryId(self.function_stack_entries.len());
        self.function_stack_entries.push(entry);
        id
    }

    /// Java's `summariesForAllNamesOfFunctionByNode.get(node)`: an empty collection when absent.
    fn summaries_for_function(&self, function: NodeId) -> Vec<SummaryId> {
        self.summaries_for_all_names_of_function_by_node
            .get(&function)
            .cloned()
            .unwrap_or_default()
    }

    /// Java's `summariesForAllNamesOfFunctionByNode.put(node, summary)`.
    fn put_summary_for_function(&mut self, ast: &Ast, function: NodeId, summary: SummaryId) {
        if let Some(list) = self
            .summaries_for_all_names_of_function_by_node
            .get_mut(&function)
        {
            list.push(summary);
        } else {
            if function.is_from_externs(ast) {
                self.extern_functions_with_summaries.push(function);
            }
            self.summaries_for_all_names_of_function_by_node
                .insert(function, vec![summary]);
        }
    }

    /// Check whether any function literals marked as artificially pure still have an overall
    /// AmbiguatedFunctionSummary with some side-effects, for debugging purposes.
    ///
    /// This can happen when there are multiple definitions of the same function name, and one is
    /// marked as artificially pure but another is side-effect-full.
    // port: PureFunctionIdentifier#validateArtificialPurity
    fn validate_artificial_purity(&self, compiler: &mut AbstractCompiler) {
        if !self.validate_artificial_purity {
            // Avoid unnecessary computation.
            return;
        }
        for &function in &self.artificially_pure_literals_for_debugging {
            for summary in self.summaries_for_function(function) {
                let summary = &self.summaries[summary.0];
                if summary.has_no_flags_set() {
                    // no flags set == the function is successfully treated as pure.
                    continue;
                }
                if summary.name_is_prop && summary.name == "constructor" {
                    // .constructor is a special case - almost all the time, constructors get
                    // invoked by `new Foo();` instead of `new something.constructor();` and
                    // JSCompiler doesn't support this.constructor + property renaming well. So
                    // don't report this error, as it's not particularly helpful.
                    continue;
                }
                // Java streams the lazily initialized set, which is null when no reason was
                // collected (NullPointerException).
                let mut reasons: Vec<Option<NodeId>> =
                    check_not_null!(summary.impure_function_reasons_for_debugging.as_ref())
                        .iter()
                        .copied()
                        .collect();
                reasons.sort_by(|a, b| {
                    Self::source_location_comparator(
                        compiler,
                        check_not_null!(*a),
                        check_not_null!(*b),
                    )
                });
                let side_effectful_definitions = reasons
                    .iter()
                    .map(|node| Self::format_source_location(compiler, check_not_null!(*node)))
                    .collect::<Vec<_>>()
                    .join("\n  ");
                let name = summary.java_name().to_string_lossy();
                let error = JSError::make(
                    compiler,
                    function,
                    &UNUSED_ARTIFICIAL_PURE_ANNOTATION,
                    &[&name, &side_effectful_definitions],
                );
                compiler.report(error);
            }
        }
    }

    // port: PureFunctionIdentifier#SOURCE_LOCATION_COMPARATOR
    fn source_location_comparator(ast: &Ast, a: NodeId, b: NodeId) -> Ordering {
        // Comparator.comparing(Node::getSourceFileName): natural String order; a null key
        // throws.
        let a_name = JsString::from(check_not_null!(a.get_source_file_name(ast)));
        let b_name = JsString::from(check_not_null!(b.get_source_file_name(ast)));
        a_name
            .compare_to(&b_name)
            .cmp(&0)
            .then_with(|| a.get_lineno(ast).cmp(&b.get_lineno(ast)))
            .then_with(|| a.get_charno(ast).cmp(&b.get_charno(ast)))
    }

    // port: PureFunctionIdentifier#formatSourceLocation
    fn format_source_location(ast: &Ast, node: NodeId) -> String {
        format!(
            "{}:{}:{}",
            node.get_source_file_name(ast)
                .unwrap_or_else(|| "null".to_string()),
            node.get_lineno(ast),
            node.get_charno(ast)
        )
    }

    /// Traverses an `expr` to collect nodes representing potential callables that it may resolve
    /// to well known callables.
    ///
    /// Returns the discovered callables, or `None` if an unexpected possible value was found.
    /// `implicit_pure_fn` is Java's static `IMPLICIT_PURE_FN`.
    // port: PureFunctionIdentifier#collectCallableLeaves
    fn collect_callable_leaves<C: AstAnalyzerContext + ?Sized>(
        cx: &mut C,
        expr: NodeId,
        ast_analyzer: &AstAnalyzer,
        implicit_pure_fn: NodeId,
    ) -> Option<Vec<NodeId>> {
        let mut callables = Vec::new();
        let all_legal = Self::collect_callable_leaves_internal(
            cx,
            expr,
            &mut callables,
            ast_analyzer,
            implicit_pure_fn,
        );
        if all_legal { Some(callables) } else { None }
    }

    /// Traverses an `expr` to collect nodes representing potential callables that it may resolve
    /// to well known callables.
    ///
    /// For example:
    ///
    /// ```text
    ///   `a.c || b` => [a.c, b]
    ///   `x ? a.c : b` => [a.c, b]
    ///   `(function f() { }) && x || class Foo { constructor() { } }` => [function, x, constructor]`
    /// ```
    ///
    /// If a node that isn't understood is detected, false is returned and the caller is expected
    /// to invalidate the entire collection. If true is returned, this method is guaranteed to have
    /// added at least one result to the collection.
    // port: PureFunctionIdentifier#collectCallableLeavesInternal
    fn collect_callable_leaves_internal<C: AstAnalyzerContext + ?Sized>(
        cx: &mut C,
        expr: NodeId,
        results: &mut Vec<NodeId>,
        ast_analyzer: &AstAnalyzer,
        implicit_pure_fn: NodeId,
    ) -> bool {
        match expr.get_token(cx.get_ast()) {
            Token::FUNCTION | Token::GETPROP | Token::OPTCHAIN_GETPROP | Token::NAME => {
                results.push(expr);
                true
            }

            Token::SUPER => {
                // Pretend that `super` is an alias for the superclass reference.
                let ast = cx.get_ast();
                let clazz = check_not_null!(NodeUtil::get_enclosing_class(ast, expr));
                let superclass = clazz.get_second_child(ast).unwrap();
                Self::collect_callable_leaves_internal(
                    cx,
                    superclass,
                    results,
                    ast_analyzer,
                    implicit_pure_fn,
                )
            }

            Token::CLASS => {
                // Instance field initializers run when the constructor is invoked (during class
                // instantiation), so any side-effectful instance field initializers make the
                // constructor invocation impure. Static field initializers run when the class
                // definition itself is evaluated, not upon constructor invocation.
                let members = expr.get_last_child(cx.get_ast());
                if let Some(members) = members
                    && members.is_class_members(cx.get_ast())
                {
                    let mut member = members.get_first_child(cx.get_ast());
                    while let Some(m) = member {
                        let initializer = m.get_last_child(cx.get_ast());
                        if let Some(initializer) = initializer
                            && NodeUtil::is_non_static_class_field_initializer(
                                cx.get_ast(),
                                initializer,
                            )
                            && ast_analyzer.may_have_side_effects(cx, initializer)
                        {
                            return false;
                        }
                        member = m.get_next(cx.get_ast());
                    }
                }

                // Collect the constructor function, or failing that, the superclass reference.
                let ast = cx.get_ast();
                let ctor_def = NodeUtil::get_es6_class_constructor_member_function_def(ast, expr);
                if let Some(ctor_def) = ctor_def {
                    let ctor = ctor_def.get_only_child(ast);
                    Self::collect_callable_leaves_internal(
                        cx,
                        ctor,
                        results,
                        ast_analyzer,
                        implicit_pure_fn,
                    )
                } else if expr.get_second_child(ast).unwrap().is_empty(ast) {
                    results.push(implicit_pure_fn);
                    true // A class an implicit ctor is pure when there is no superclass.
                } else {
                    let superclass = expr.get_second_child(ast).unwrap();
                    Self::collect_callable_leaves_internal(
                        cx,
                        superclass,
                        results,
                        ast_analyzer,
                        implicit_pure_fn,
                    )
                }
            }

            Token::AND | Token::OR | Token::COALESCE => {
                let first = expr.get_first_child(cx.get_ast()).unwrap();
                Self::collect_callable_leaves_internal(
                    cx,
                    first,
                    results,
                    ast_analyzer,
                    implicit_pure_fn,
                ) && {
                    let second = expr.get_second_child(cx.get_ast()).unwrap();
                    Self::collect_callable_leaves_internal(
                        cx,
                        second,
                        results,
                        ast_analyzer,
                        implicit_pure_fn,
                    )
                }
            }

            Token::COMMA | Token::ASSIGN => {
                let second = expr.get_second_child(cx.get_ast()).unwrap();
                Self::collect_callable_leaves_internal(
                    cx,
                    second,
                    results,
                    ast_analyzer,
                    implicit_pure_fn,
                )
            }

            Token::HOOK => {
                let second = expr.get_second_child(cx.get_ast()).unwrap();
                Self::collect_callable_leaves_internal(
                    cx,
                    second,
                    results,
                    ast_analyzer,
                    implicit_pure_fn,
                ) && {
                    let third = expr.get_child_at_index(cx.get_ast(), 2).unwrap();
                    Self::collect_callable_leaves_internal(
                        cx,
                        third,
                        results,
                        ast_analyzer,
                        implicit_pure_fn,
                    )
                }
            }

            // These could be an alias to any function. Treat them as an unknown callable.
            Token::NEW_TARGET | Token::THIS => false,
            _ => false, // Unsupported call type.
        }
    }

    /// Return `true` only if `rvalue` is definitely a reference reading a value.
    ///
    /// For the most part it's sufficient to cover cases where a nominal function reference might
    /// reasonably be expected, since those are the values that matter to analysis.
    ///
    /// It's very important that this never returns `true` for an L-value, including when new
    /// syntax is added to the language. That would cause some impure functions to be considered
    /// pure. Therefore, this method explicitly lists the accepted parents. Anything that's
    /// unrecognized is considered not an R-value. This is insurance against new syntax.
    // port: PureFunctionIdentifier#isDefinitelyRValue
    pub(crate) fn is_definitely_r_value(ast: &Ast, rvalue: NodeId) -> bool {
        let parent = rvalue.get_parent(ast).unwrap();

        match parent.get_token(ast) {
            Token::AND
            | Token::ARRAYLIT
            | Token::CALL
            | Token::COALESCE
            | Token::COMMA
            | Token::EQ
            | Token::GETELEM
            | Token::GETPROP
            | Token::HOOK
            | Token::INSTANCEOF
            | Token::NEW
            | Token::NOT
            | Token::NAME
            | Token::OPTCHAIN_CALL
            | Token::OPTCHAIN_GETELEM
            | Token::OPTCHAIN_GETPROP
            | Token::OR
            | Token::RETURN
            | Token::SHEQ
            | Token::TAGGED_TEMPLATELIT
            | Token::TYPEOF
            | Token::YIELD => true,
            Token::CASE | Token::IF | Token::SWITCH | Token::WHILE => {
                rvalue.is_first_child_of(ast, Some(parent)) // the condition is always an r-value
            }
            Token::EXPR_RESULT => {
                // Extern declarations are sometimes stubs. These must be considered L-values with
                // no associated R-values.
                !rvalue.is_from_externs(ast)
            }
            // `extends` clause.
            Token::ASSIGN | Token::CLASS => rvalue.is_second_child_of(ast, Some(parent)),
            Token::STRING_KEY => {
                // Assignment to an object literal property. Excludes object destructuring.
                parent.get_parent(ast).unwrap().is_object_lit(ast)
            }
            _ => {
                // Anything not explicitly listed may not be an R-value. We only worry about the
                // likely cases for nominal function values since those are what interest us and
                // its safe to miss some R-values. It's more important that we correctly identify
                // L-values.
                false
            }
        }
    }

    // port: PureFunctionIdentifier#getGoogCacheCallableExpression
    fn get_goog_cache_callable_expression(
        &self,
        compiler: &mut AbstractCompiler,
        cache_call: Cache,
    ) -> Vec<NodeId> {
        // ImmutableList.Builder#addAll(null) throws NullPointerException.
        let mut builder = Vec::new();
        builder.extend(check_not_null!(Self::collect_callable_leaves(
            compiler,
            cache_call.value_fn,
            &self.ast_analyzer,
            self.implicit_pure_fn,
        )));
        if let Some(key_fn) = cache_call.key_fn {
            builder.extend(check_not_null!(Self::collect_callable_leaves(
                compiler,
                key_fn,
                &self.ast_analyzer,
                self.implicit_pure_fn,
            )));
        }
        builder
    }

    // port: PureFunctionIdentifier#getSummariesForCallee
    fn get_summaries_for_callee(
        &self,
        compiler: &mut AbstractCompiler,
        invocation: NodeId,
    ) -> Vec<SummaryId> {
        check_argument!(
            NodeUtil::is_invocation(compiler, invocation),
            "%s",
            invocation.to_string(compiler)
        );

        let cache_call = compiler
            .get_coding_convention()
            .describe_caching_call(compiler, invocation);

        let callees: Option<Vec<NodeId>> = if let Some(cache_call) = cache_call {
            Some(self.get_goog_cache_callable_expression(compiler, cache_call))
        } else if Self::is_invocation_via_call_or_apply(compiler, invocation) {
            Some(vec![invocation.get_first_first_child(compiler).unwrap()])
        } else {
            Self::collect_callable_leaves(
                compiler,
                invocation.get_first_child(compiler).unwrap(),
                &self.ast_analyzer,
                self.implicit_pure_fn,
            )
        };

        let Some(callees) = callees else {
            return vec![self.unknown_function_summary];
        };

        check_state!(
            !callees.is_empty(),
            "Unexpected empty callees for valid result"
        );
        let mut results = Vec::new();
        for callee in callees {
            if callee.is_function(compiler) {
                check_state!(
                    callee.is_function(compiler),
                    "%s",
                    callee.to_string(compiler)
                );

                let summaries_for_function = self.summaries_for_function(callee);
                check_state!(
                    !summaries_for_function.is_empty(),
                    "Function missed during analysis: %s",
                    callee.to_string(compiler)
                );

                results.extend(summaries_for_function);
            } else {
                results.push(self.lookup_summary_for_reference(compiler, callee));
            }
        }
        results
    }

    /// Fill all of the auxiliary data-structures used by this pass based on the results in
    /// `reference_map`.
    ///
    /// This is the first step of analysis. These structures will be used by a traversal that
    /// analyzes the bodies of located functions for side-effects. That traversal is separate
    /// because it needs access to scopes and also depends on global knowledge of functions.
    // port: PureFunctionIdentifier#populateDatastructuresForAnalysisTraversal
    fn populate_datastructures_for_analysis_traversal(
        &mut self,
        compiler: &mut AbstractCompiler,
        reference_map: &ReferenceMap,
        root_chars: usize,
        mode: PfiParallelMode,
    ) {
        // Merge the prop and name references into a single multimap since only the name matters.
        // (Java's ArrayListMultimap: `putAll` of an empty list adds no key.)
        //
        // Rust-only (performance divergence): Java builds the multimap with every property name
        // prefixed by `PROP_NAME_PREFIX` and copies every list into it. A variable name never
        // starts with ".", so the two key sets are disjoint and each key's list is the list of its
        // own map: the entries borrow those lists, and a property key is kept without the prefix,
        // with the hash code Java computes for the prefixed string (`prefixed_hash_code`).
        let mut references_by_name: Vec<(ReferenceKey<'_>, &[NodeId])> = Vec::with_capacity(
            reference_map.get_name_references().len() + reference_map.get_prop_references().len(),
        );
        for (key, value) in reference_map.get_name_references() {
            if !value.is_empty() {
                references_by_name.push((ReferenceKey::Name(key), value));
            }
        }
        for (key, value) in reference_map.get_prop_references() {
            if !value.is_empty() {
                references_by_name.push((ReferenceKey::Prop(key), value));
            }
        }
        // ArrayListMultimap.create() is backed by a HashMap (Guava's expected 12 keys: initial
        // capacity 16); its keySet() and asMap() iterate in Java's HashMap order.
        // Rust-only (performance divergence): summary creation order is only observable via
        // `validate_artificial_purity` diagnostics; skip Java HashMap reordering and O(len)
        // `prefixed_hash_code` hashing when artificial-purity validation is off.
        let references_by_name = if self.validate_artificial_purity {
            java_hash_map::iteration_order(
                references_by_name,
                |(key, _)| key.hash_code(),
                Self::ARRAY_LIST_MULTIMAP_INITIAL_CAPACITY,
            )
        } else {
            references_by_name
        };
        // Empty function names cause a crash during analysis that is better to detect here.
        // Additionally, functions require a name to be invoked in a statically analyzable way;
        // there's no value in tracking the set of anonymous functions.
        // (The keys "" and PROP_NAME_PREFIX: an empty variable or property name.)
        check_state!(
            !references_by_name
                .iter()
                .any(|(key, _)| matches!(key, ReferenceKey::Name(name) if name.is_empty()))
        );
        check_state!(
            !references_by_name
                .iter()
                .any(|(key, _)| matches!(key, ReferenceKey::Prop(name) if name.is_empty()))
        );

        // Rust-only (performance divergence): room for a summary per name, and as many again
        // for the summaries the traversal of the functions makes, so that the tables are not
        // copied each time they double; only capacity changes.
        let names = references_by_name.len();
        let props = references_by_name
            .iter()
            .filter(|(key, _)| matches!(key, ReferenceKey::Prop(_)))
            .count();
        self.summaries.reserve(2 * names + 1);
        self.reverse_call_edges.reserve(2 * names + 1);
        self.summaries_by_name.reserve(names - props);
        self.summaries_by_prop_name.reserve(props);
        // Create and store a summary for all known names.
        let mut summaries_for_names = Vec::with_capacity(references_by_name.len());
        for (key, _) in &references_by_name {
            let summary = match *key {
                ReferenceKey::Name(name) => {
                    let summary = AmbiguatedFunctionSummary::create_in_graph(
                        &mut self.summaries,
                        &mut self.reverse_call_edges,
                        name.clone(),
                    );
                    self.summaries_by_name.insert(name.clone(), summary);
                    summary
                }
                ReferenceKey::Prop(name) => {
                    let summary = AmbiguatedFunctionSummary::create_in_graph(
                        &mut self.summaries,
                        &mut self.reverse_call_edges,
                        name.clone(),
                    );
                    self.summaries[summary.0].name_is_prop = true;
                    self.summaries_by_prop_name.insert(name.clone(), summary);
                    summary
                }
            };
            summaries_for_names.push(summary);
        }

        let _ = root_chars;
        let pop_threads = match mode {
            PfiParallelMode::Off => 1,
            PfiParallelMode::Verify if references_by_name.len() >= 2 => {
                parallel_thread_count(references_by_name.len(), 1, 8).max(2)
            }
            PfiParallelMode::Verify => 1,
            // Rust-only (performance divergence): `references_by_name` includes all browser extern
            // globals/properties in addition to user code, so scale worker count with user program
            // size (single-threaded on small < 200K compiles to avoid per-thread mimalloc arena
            // RSS spikes, up to 8 threads on medium/large compiles).
            PfiParallelMode::On => parallel_thread_count_for_chars(
                references_by_name.len(),
                2_000,
                root_chars,
                500_000,
                8,
            ),
        };
        if pop_threads >= 2 {
            enum PopDefOutcome {
                InvalidOrEmpty,
                Single(NodeId),
                Callables(Vec<NodeId>),
                NeedsSerial,
            }
            let total = references_by_name.len();
            let chunk_size = (total / (pop_threads * 8)).clamp(64, 512);
            let mut ranges: Vec<(usize, usize)> = Vec::with_capacity(total.div_ceil(chunk_size));
            let mut s = 0;
            while s < total {
                let e = (s + chunk_size).min(total);
                ranges.push((s, e));
                s = e;
            }
            let mut chunk_outcomes: Vec<Vec<(PopDefOutcome, Vec<NodeId>)>> =
                (0..ranges.len()).map(|_| Vec::new()).collect();
            {
                let ast: &Ast = &compiler.ast;
                let ast_analyzer = &self.ast_analyzer;
                let implicit_pure_fn = self.implicit_pure_fn;
                let validate_artificial_purity = self.validate_artificial_purity;
                let use_types = compiler
                    .get_options()
                    .should_use_types_for_local_optimization();
                let refs_slice = &references_by_name;
                let batches =
                    run_scoped_indexed("pfi-pop-defs", pop_threads, &ranges, |_, &(start, end)| {
                        let mut out = Vec::with_capacity(end - start);
                        let mut callables_buf: Vec<NodeId> = Vec::with_capacity(8);
                        for (_, refs) in &refs_slice[start..end] {
                            let mut invalid = false;
                            let mut needs_serial = false;
                            let mut art_pure: Vec<NodeId> = Vec::new();
                            callables_buf.clear();
                            for &reference in *refs {
                                if !Self::is_definitely_r_value(ast, reference) {
                                    let Some(rvalue) =
                                        NodeUtil::get_r_value_of_l_value(ast, reference)
                                    else {
                                        invalid = true;
                                        break;
                                    };
                                    let prev_len = callables_buf.len();
                                    match collect_callable_leaves_readonly_ast(
                                        ast,
                                        ast_analyzer,
                                        implicit_pure_fn,
                                        use_types,
                                        rvalue,
                                        &mut callables_buf,
                                    ) {
                                        Ok(true) => {
                                            if validate_artificial_purity
                                                && !reference.is_from_externs(ast)
                                            {
                                                for &callable in &callables_buf[prev_len..] {
                                                    if NodeUtil::get_best_jsdoc_info(ast, callable)
                                                        .is_some_and(|j| j.is_no_side_effects())
                                                    {
                                                        art_pure.push(callable);
                                                    }
                                                }
                                            }
                                        }
                                        Ok(false) => {
                                            invalid = true;
                                            break;
                                        }
                                        Err(()) => {
                                            needs_serial = true;
                                            break;
                                        }
                                    }
                                }
                            }
                            let outcome = if needs_serial {
                                art_pure.clear();
                                PopDefOutcome::NeedsSerial
                            } else if invalid || callables_buf.is_empty() {
                                PopDefOutcome::InvalidOrEmpty
                            } else if callables_buf.len() == 1 {
                                PopDefOutcome::Single(callables_buf[0])
                            } else {
                                PopDefOutcome::Callables(callables_buf.clone())
                            };
                            out.push((outcome, art_pure));
                        }
                        Some(out)
                    });
                for batch in batches {
                    for (r_idx, out) in batch {
                        chunk_outcomes[r_idx] = out;
                    }
                }
            }

            let mut idx = 0usize;
            for chunk in chunk_outcomes {
                for (outcome, art_pure) in chunk {
                    let summary_for_name = summaries_for_names[idx];
                    if !art_pure.is_empty() {
                        for callable in art_pure {
                            self.artificially_pure_literals_for_debugging
                                .insert(callable);
                        }
                        self.summaries[summary_for_name.0].set_collect_impure_debugging_reason();
                    }
                    match outcome {
                        PopDefOutcome::InvalidOrEmpty => {
                            self.summaries[summary_for_name.0]
                                .set_mutates_global_state_and_all_other_flags(compiler, None);
                        }
                        PopDefOutcome::Single(rvalue) => {
                            if rvalue.is_function(compiler) {
                                self.put_summary_for_function(compiler, rvalue, summary_for_name);
                            } else if !NodeUtil::is_undefined(compiler, rvalue) {
                                let rvalue_summary =
                                    self.lookup_summary_for_reference(compiler, rvalue);
                                self.reverse_call_edges[rvalue_summary.0]
                                    .push((summary_for_name, SideEffectPropagation::for_alias()));
                            }
                        }
                        PopDefOutcome::Callables(callables) => {
                            for rvalue in callables {
                                if rvalue.is_function(compiler) {
                                    self.put_summary_for_function(
                                        compiler,
                                        rvalue,
                                        summary_for_name,
                                    );
                                } else if NodeUtil::is_undefined(compiler, rvalue) {
                                } else {
                                    let rvalue_summary =
                                        self.lookup_summary_for_reference(compiler, rvalue);
                                    self.reverse_call_edges[rvalue_summary.0].push((
                                        summary_for_name,
                                        SideEffectPropagation::for_alias(),
                                    ));
                                }
                            }
                        }
                        PopDefOutcome::NeedsSerial => {
                            let (_, refs) = references_by_name[idx];
                            self.populate_function_definitions(compiler, summary_for_name, refs);
                        }
                    }
                    idx += 1;
                }
            }
        } else {
            for ((_, references), summary) in references_by_name.iter().zip(summaries_for_names) {
                self.populate_function_definitions(compiler, summary, references);
            }
        }
        let implicit = AmbiguatedFunctionSummary::create_in_graph(
            &mut self.summaries,
            &mut self.reverse_call_edges,
            JsString::from("<implicit pure class ctor"),
        );
        self.put_summary_for_function(compiler, self.implicit_pure_fn, implicit);
    }

    /// For a name and its set of references, record the set of functions that may define that
    /// name or skiplist the name if there are unclear definitions.
    // port: PureFunctionIdentifier#populateFunctionDefinitions
    fn populate_function_definitions(
        &mut self,
        compiler: &mut AbstractCompiler,
        // Rust-only: the summary of the name (Java looks it up by name).
        summary_for_name: SummaryId,
        references: &[NodeId],
    ) {
        // Make sure we get absolutely every R-value assigned to `name` or at the very least detect
        // there are some we're missing. Overlooking a single R-value would invalidate the
        // analysis.

        let mut invalid = false;
        let mut rvalues_assigned_to_name: Vec<NodeId> = Vec::new();
        for &reference in references {
            // Eliminate any references that we're sure are R-values themselves. Otherwise
            // there's a high probability we'll inspect an R-value for futher R-values. We wouldn't
            // find any, and then we'd have to consider `name` impure.
            if !Self::is_definitely_r_value(compiler, reference) {
                // For anything that might be an L-reference, get the expression being assigned to
                // it.
                let rvalue = NodeUtil::get_r_value_of_l_value(compiler, reference);
                let Some(rvalue) = rvalue else {
                    invalid = true;
                    break;
                };
                // If the assigned R-value is an analyzable expression, collect all the possible
                // FUNCTIONs that could result from that expression. If the expression isn't
                // analyzable, represent that with `null` so we can skiplist `name`.
                let callables = Self::collect_callable_leaves(
                    compiler,
                    rvalue,
                    &self.ast_analyzer,
                    self.implicit_pure_fn,
                );
                let Some(callables) = callables else {
                    invalid = true;
                    break;
                };
                if self.validate_artificial_purity && !reference.is_from_externs(compiler) {
                    for &callable in &callables {
                        let jsdoc = NodeUtil::get_best_jsdoc_info(compiler, callable);
                        let is_artificially_pure =
                            jsdoc.is_some_and(|jsdoc| jsdoc.is_no_side_effects());
                        if is_artificially_pure {
                            self.artificially_pure_literals_for_debugging
                                .insert(callable);
                            self.summaries[summary_for_name.0]
                                .set_collect_impure_debugging_reason();
                        }
                    }
                }

                rvalues_assigned_to_name.extend(callables);
            }
        }

        if rvalues_assigned_to_name.is_empty() || invalid {
            // Any of:
            // - There are no L-values with this name.
            // - There's a an L-value and we can't find the associated R-values.
            // - There's a an L-value with R-values are not all known to be callable.
            self.summaries[summary_for_name.0]
                .set_mutates_global_state_and_all_other_flags(compiler, None);
        } else {
            for rvalue in rvalues_assigned_to_name {
                if rvalue.is_function(compiler) {
                    self.put_summary_for_function(compiler, rvalue, summary_for_name);
                } else if NodeUtil::is_undefined(compiler, rvalue) {
                } else {
                    let rvalue_summary = self.lookup_summary_for_reference(compiler, rvalue);

                    self.reverse_call_edges[rvalue_summary.0]
                        .push((summary_for_name, SideEffectPropagation::for_alias()));
                }
            }
        }
    }

    /// Propagate side effect information in `reverse_call_edges` from callees to callers.
    ///
    /// This is an iterative process executed until a fixed point, where no caller summary would
    /// be given new side-effects from any callee summary, is reached.
    // port: PureFunctionIdentifier#propagateSideEffects
    fn propagate_side_effects(&mut self, compiler: &mut AbstractCompiler) {
        let n = self.summaries.len();
        let mut queue = VecDeque::with_capacity(n);
        let mut in_queue = vec![false; n];
        for i in 0..n {
            if !self.reverse_call_edges[i].is_empty()
                && (self.summaries[i].bitmask != 0
                    || self.summaries[i].mutated_param_mask != 0
                    || self.summaries[i].returns_non_local)
            {
                in_queue[i] = true;
                queue.push_back(SummaryId(i));
            }
        }
        let summaries = &mut self.summaries;
        let entries = &self.function_stack_entries;
        let edges = &self.reverse_call_edges;
        while let Some(source) = queue.pop_front() {
            in_queue[source.0] = false;
            for &(dest, ref edge) in &edges[source.0] {
                if edge.propagate(compiler, entries, summaries, source, dest)
                    && !in_queue[dest.0]
                    && !edges[dest.0].is_empty()
                {
                    in_queue[dest.0] = true;
                    queue.push_back(dest);
                }
            }
        }
    }

    /// Rust-only (performance divergence): compute `SideEffectFlags` for one invocation without
    /// allocating a `Vec<NodeId>`/`Vec<SummaryId>` on the common single-NAME/GETPROP callee path.
    fn compute_call_side_effect_flags(
        &self,
        compiler: &mut AbstractCompiler,
        call_node: NodeId,
    ) -> SideEffectFlags {
        let mut flags = SideEffectFlags::new();
        let is_call_or_ttl = Self::is_call_or_tagged_template_lit(compiler, call_node);
        let first_child = call_node.get_first_child(compiler).unwrap();

        // Fast path: direct `f(...)` or `obj.m(...)` not via `.call`/`.apply` and not a
        // `goog.reflect.cache` call.
        let fast_summary = if matches!(
            first_child.get_token(compiler),
            Token::NAME | Token::GETPROP | Token::OPTCHAIN_GETPROP
        ) && !Self::is_invocation_via_call_or_apply(compiler, call_node)
            && compiler
                .get_coding_convention()
                .describe_caching_call(compiler, call_node)
                .is_none()
        {
            Some(self.lookup_summary_for_reference(compiler, first_child))
        } else {
            None
        };

        if let Some(callee_summary) = fast_summary {
            flags.clear_all_flags();
            let callee_summary = &self.summaries[callee_summary.0];
            if callee_summary.mutates_global_state() {
                flags.set_mutates_global_state();
            }
            if callee_summary.mutates_arguments() {
                flags.set_mutates_arguments();
            }
            if callee_summary.function_throws() {
                flags.set_throws();
            }
            if is_call_or_ttl {
                if callee_summary.mutates_this() {
                    flags.set_mutates_this();
                }
            } else if call_node.is_new(compiler) && callee_summary.returns_non_local() {
                flags.set_mutates_global_state();
            }
        } else {
            let callee_summaries = self.get_summaries_for_callee(compiler, call_node);

            // Default to side effects, non-local results
            if callee_summaries.is_empty() {
                flags.set_all_flags();
            } else {
                flags.clear_all_flags();
                let via_call_or_apply =
                    is_call_or_ttl && Self::is_invocation_via_call_or_apply(compiler, call_node);
                for callee_summary in callee_summaries {
                    let callee_summary = &self.summaries[callee_summary.0];
                    if callee_summary.mutates_global_state() {
                        flags.set_mutates_global_state();
                    }

                    if callee_summary.mutates_arguments() {
                        flags.set_mutates_arguments();
                    }

                    if callee_summary.function_throws() {
                        flags.set_throws();
                    }

                    if is_call_or_ttl {
                        if callee_summary.mutates_this() {
                            // A summary for "f" maps to both "f()" and "f.call()" nodes.
                            if via_call_or_apply {
                                flags.set_mutates_arguments(); // `this` is actually an argument.
                            } else {
                                flags.set_mutates_this();
                            }
                        }
                    } else if call_node.is_new(compiler) && callee_summary.returns_non_local() {
                        // A constructor (or its superclass) that returns a non-local value may
                        // cause subclass field initializers or `this` mutations to modify an
                        // existing object.
                        flags.set_mutates_global_state();
                    }
                }
            }
        }

        if first_child.is_super(compiler) {
            // All `super()` calls (i.e. from subclass constructors) implicitly mutate `this`;
            // they determine its value in the caller scope. Concretely, `super()` calls must
            // not be removed or reordered. Marking them this way ensures that without pinning
            // the enclosing function.
            flags.set_mutates_this();
        }

        // Handle special cases (Math, RegExp) — skip when `flags` is already cleared.
        if flags.value_of() != SideEffectFlags::NO_SIDE_EFFECTS {
            if is_call_or_ttl {
                if !self
                    .ast_analyzer
                    .function_call_has_side_effects(compiler, call_node)
                {
                    flags.clear_all_flags();
                }
            } else if call_node.is_new(compiler) {
                // Handle known cases now (Object, Date, RegExp, etc)
                if !self
                    .ast_analyzer
                    .constructor_call_has_side_effects(compiler, call_node)
                {
                    flags.clear_all_flags();
                }
            }
        }

        flags
    }

    /// Rust-only (performance divergence): `&Ast`-only version of `compute_call_side_effect_flags`
    /// for parallel `mark_pure_function_calls`. Returns `Err(())` (`NeedsSerial`) whenever
    /// computing flags could read `side_effect_flags` of another AST node (which serial post-order
    /// `mark_pure_function_calls` may have just updated) or access `JSTypeRegistry`.
    fn compute_call_side_effect_flags_readonly(
        &self,
        ast: &Ast,
        convention: &dyn CodingConvention,
        use_types: bool,
        call_node: NodeId,
    ) -> Result<SideEffectFlags, ()> {
        let mut flags = SideEffectFlags::new();
        let call_tok = call_node.get_token(ast);
        let is_call_or_ttl = matches!(
            call_tok,
            Token::CALL | Token::OPTCHAIN_CALL | Token::TAGGED_TEMPLATELIT
        );
        let first_child = call_node.get_first_child(ast).unwrap();
        let first_tok = first_child.get_token(ast);
        let is_via_call_or_apply =
            first_tok != Token::NAME && Self::is_invocation_via_call_or_apply(ast, call_node);

        let cache_call = if call_tok == Token::CALL {
            convention.describe_caching_call(ast, call_node)
        } else {
            None
        };
        let fast_summary = if matches!(
            first_tok,
            Token::NAME | Token::GETPROP | Token::OPTCHAIN_GETPROP
        ) && !is_via_call_or_apply
            && cache_call.is_none()
        {
            Some(self.lookup_summary_for_reference(ast, first_child))
        } else {
            None
        };

        if let Some(callee_summary) = fast_summary {
            flags.clear_all_flags();
            let callee_summary = &self.summaries[callee_summary.0];
            if callee_summary.mutates_global_state() {
                flags.set_mutates_global_state();
            }
            if callee_summary.mutates_arguments() {
                flags.set_mutates_arguments();
            }
            if callee_summary.function_throws() {
                flags.set_throws();
            }
            if is_call_or_ttl {
                if callee_summary.mutates_this() {
                    flags.set_mutates_this();
                }
            } else if call_tok == Token::NEW && callee_summary.returns_non_local() {
                flags.set_mutates_global_state();
            }
        } else {
            let mut leaves = Vec::new();
            let valid = if let Some(cache_call) = cache_call {
                let mut ok = collect_callable_leaves_readonly_ast_no_class(
                    ast,
                    cache_call.value_fn,
                    &mut leaves,
                )?;
                if ok && let Some(key_fn) = cache_call.key_fn {
                    ok = collect_callable_leaves_readonly_ast_no_class(ast, key_fn, &mut leaves)?;
                }
                if !ok {
                    return Err(());
                }
                true
            } else if is_via_call_or_apply {
                leaves.push(call_node.get_first_first_child(ast).unwrap());
                true
            } else {
                collect_callable_leaves_readonly_ast_no_class(ast, first_child, &mut leaves)?
            };

            flags.clear_all_flags();
            let via_call_or_apply = is_call_or_ttl && is_via_call_or_apply;
            let apply_summary = |flags: &mut SideEffectFlags, summary_id: SummaryId| {
                let callee_summary = &self.summaries[summary_id.0];
                if callee_summary.mutates_global_state() {
                    flags.set_mutates_global_state();
                }
                if callee_summary.mutates_arguments() {
                    flags.set_mutates_arguments();
                }
                if callee_summary.function_throws() {
                    flags.set_throws();
                }
                if is_call_or_ttl {
                    if callee_summary.mutates_this() {
                        if via_call_or_apply {
                            flags.set_mutates_arguments();
                        } else {
                            flags.set_mutates_this();
                        }
                    }
                } else if call_tok == Token::NEW && callee_summary.returns_non_local() {
                    flags.set_mutates_global_state();
                }
            };
            if !valid {
                apply_summary(&mut flags, self.unknown_function_summary);
            } else {
                if leaves.is_empty() {
                    return Err(());
                }
                for leaf in leaves {
                    if leaf.is_function(ast) {
                        let Some(list) =
                            self.summaries_for_all_names_of_function_by_node.get(&leaf)
                        else {
                            return Err(());
                        };
                        if list.is_empty() {
                            return Err(());
                        }
                        for &callee_summary in list {
                            apply_summary(&mut flags, callee_summary);
                        }
                    } else {
                        let callee_summary = self.lookup_summary_for_reference(ast, leaf);
                        apply_summary(&mut flags, callee_summary);
                    }
                }
            }
        }

        if first_child.is_super(ast) {
            flags.set_mutates_this();
        }

        if flags.value_of() != SideEffectFlags::NO_SIDE_EFFECTS {
            if is_call_or_ttl {
                if call_node.is_only_modifies_arguments_call(ast)
                    || call_node.is_only_modifies_this_call(ast)
                {
                    return Err(());
                }
                if use_types
                    && (first_child.is_get_prop(ast) || first_child.is_opt_chain_get_prop(ast))
                {
                    let receiver = first_child.get_first_child(ast).unwrap();
                    if receiver.has_jstype(ast) {
                        return Err(());
                    }
                }
                let mut cx = TypedAstAnalyzerContext {
                    ast,
                    type_registry: None,
                };
                if !self
                    .ast_analyzer
                    .function_call_has_side_effects(&mut cx, call_node)
                {
                    flags.clear_all_flags();
                }
            } else if call_node.is_new(ast) {
                if call_node.is_only_modifies_arguments_call(ast) {
                    return Err(());
                }
                if !self
                    .ast_analyzer
                    .constructor_call_has_side_effects(ast, call_node)
                {
                    flags.clear_all_flags();
                }
            }
        }

        Ok(flags)
    }

    /// Set no side effect property at pure-function call sites.
    // port: PureFunctionIdentifier#markPureFunctionCalls
    fn mark_pure_function_calls(
        &self,
        compiler: &mut AbstractCompiler,
        root_chars: usize,
        mode: PfiParallelMode,
    ) {
        let total = self.all_function_calls.len();
        let threads = match mode {
            PfiParallelMode::Off => 1,
            PfiParallelMode::Verify if total >= 2 => parallel_thread_count(total, 1, 8).max(2),
            PfiParallelMode::Verify => 1,
            PfiParallelMode::On => {
                parallel_thread_count_for_chars(total, 5_000, root_chars, 500_000, 8)
            }
        };

        if threads <= 1 {
            for &call_node in &self.all_function_calls {
                let flags = self.compute_call_side_effect_flags(compiler, call_node);

                if call_node.get_side_effect_flags(compiler) != flags.value_of() {
                    call_node.set_side_effect_flags_from_flags(compiler, &flags);
                    compiler.report_change_to_enclosing_scope(call_node);
                }
            }
            return;
        }

        let chunk_size = (total / (threads * 4)).clamp(128, 4096);
        let mut ranges: Vec<(usize, usize)> = Vec::with_capacity(total.div_ceil(chunk_size));
        let mut start = 0usize;
        while start < total {
            let end = (start + chunk_size).min(total);
            ranges.push((start, end));
            start = end;
        }

        if mode == PfiParallelMode::Verify {
            let mut par_chunks: Vec<Vec<Result<SideEffectFlags, ()>>> =
                (0..ranges.len()).map(|_| Vec::new()).collect();
            {
                let ast: &Ast = &compiler.ast;
                let convention = compiler.get_coding_convention();
                let use_types = compiler
                    .get_options()
                    .should_use_types_for_local_optimization();
                let calls = &self.all_function_calls;
                let batches =
                    run_scoped_indexed("pfi-mark-verify", threads, &ranges, |_, &(s, e)| {
                        let mut out = Vec::with_capacity(e - s);
                        for &call_node in &calls[s..e] {
                            out.push(self.compute_call_side_effect_flags_readonly(
                                ast, convention, use_types, call_node,
                            ));
                        }
                        Some(out)
                    });
                for batch in batches {
                    for (r_idx, out) in batch {
                        par_chunks[r_idx] = out;
                    }
                }
            }
            let mut idx = 0usize;
            for chunk in par_chunks {
                for par_res in chunk {
                    let call_node = self.all_function_calls[idx];
                    let ser_flags = self.compute_call_side_effect_flags(compiler, call_node);
                    if let Ok(par_flags) = par_res {
                        assert_eq!(
                            par_flags.value_of(),
                            ser_flags.value_of(),
                            "CLOSURE_RS_PFI_PARALLEL=verify: parallel mark_pure_function_calls mismatch for {} (par={:?}, ser={:?})",
                            call_node.to_string(compiler),
                            par_flags,
                            ser_flags
                        );
                    }
                    if call_node.get_side_effect_flags(compiler) != ser_flags.value_of() {
                        call_node.set_side_effect_flags_from_flags(compiler, &ser_flags);
                        compiler.report_change_to_enclosing_scope(call_node);
                    }
                    idx += 1;
                }
            }
            return;
        }

        let coalesce_changes = !compiler.get_change_tracker_ref().change_times_are_shown();
        type CallMarkUpdate = (NodeId, Option<SideEffectFlags>, Option<NodeId>);
        let mut chunk_updates: Vec<Vec<CallMarkUpdate>> =
            (0..ranges.len()).map(|_| Vec::new()).collect();
        {
            let ast: &Ast = &compiler.ast;
            let convention = compiler.get_coding_convention();
            let use_types = compiler
                .get_options()
                .should_use_types_for_local_optimization();
            let calls = &self.all_function_calls;
            let batches = run_scoped_indexed("pfi-mark", threads, &ranges, |_, &(s, e)| {
                let mut out: Vec<CallMarkUpdate> = Vec::new();
                for &call_node in &calls[s..e] {
                    match self.compute_call_side_effect_flags_readonly(
                        ast, convention, use_types, call_node,
                    ) {
                        Ok(flags) => {
                            if call_node.get_side_effect_flags(ast) != flags.value_of() {
                                let scope_root = if coalesce_changes {
                                    crate::change_tracker::ChangeTracker::get_enclosing_change_scope_root(
                                        ast,
                                        call_node.get_parent(ast),
                                    )
                                } else {
                                    None
                                };
                                out.push((call_node, Some(flags), scope_root));
                            }
                        }
                        Err(()) => out.push((call_node, None, None)),
                    }
                }
                Some(out)
            });
            for batch in batches {
                for (r_idx, out) in batch {
                    chunk_updates[r_idx] = out;
                }
            }
        }
        let mut pending_scope: Option<NodeId> = None;
        let mut pending_count = 0u32;
        for chunk in chunk_updates {
            for (call_node, maybe_flags, scope_root) in chunk {
                let (flags, scope_root) = match maybe_flags {
                    Some(f) => (f, scope_root),
                    None => {
                        let f = self.compute_call_side_effect_flags(compiler, call_node);
                        if call_node.get_side_effect_flags(compiler) == f.value_of() {
                            continue;
                        }
                        let sr = if coalesce_changes {
                            crate::change_tracker::ChangeTracker::get_enclosing_change_scope_root(
                                compiler,
                                call_node.get_parent(compiler),
                            )
                        } else {
                            None
                        };
                        (f, sr)
                    }
                };
                call_node.set_side_effect_flags_from_flags(compiler, &flags);
                if let Some(sr) = scope_root {
                    if pending_scope == Some(sr) {
                        pending_count += 1;
                    } else {
                        if let Some(prev) = pending_scope {
                            compiler.report_changes_to_change_scope(prev, pending_count);
                        }
                        pending_scope = Some(sr);
                        pending_count = 1;
                    }
                } else {
                    if let Some(prev) = pending_scope.take() {
                        compiler.report_changes_to_change_scope(prev, pending_count);
                        pending_count = 0;
                    }
                    compiler.report_change_to_enclosing_scope(call_node);
                }
            }
        }
        if let Some(prev) = pending_scope {
            compiler.report_changes_to_change_scope(prev, pending_count);
        }
    }

    /// Returns the index of `param` in the parameter list of its function.
    ///
    /// `param` must not be destructured (which includes rest parameters).
    // port: PureFunctionIdentifier#getParamIndex
    fn get_param_index(compiler: &AbstractCompiler, param: VarId) -> i32 {
        let node = if param.is_default_param(compiler) {
            param.get_parent_node(compiler)
        } else {
            param.get_name_node(compiler)
        }
        .unwrap();
        check_state!(
            node.get_parent(compiler).unwrap().is_param_list(compiler),
            "%s",
            node.to_string(compiler)
        );
        node.get_parent(compiler)
            .unwrap()
            .get_index_of_child(compiler, node)
    }

    // port: PureFunctionIdentifier#isInvocationViaCallOrApply
    fn is_invocation_via_call_or_apply(ast: &Ast, call_site: NodeId) -> bool {
        let receiver = call_site.get_first_first_child(ast);
        let Some(receiver) = receiver else {
            return false;
        };
        if !(receiver.is_name(ast)
            || receiver.is_get_prop(ast)
            || receiver.is_opt_chain_get_prop(ast))
        {
            return false;
        }

        NodeUtil::object_call_method_name(ast, call_site)
            .is_some_and(|name| name == "call" || name == "apply")
    }

    // port: PureFunctionIdentifier#isCallOrTaggedTemplateLit
    fn is_call_or_tagged_template_lit(ast: &Ast, invocation: NodeId) -> bool {
        invocation.is_call(ast)
            || invocation.is_opt_chain_call(ast)
            || invocation.is_tagged_template_lit(ast)
    }

    /// Rust-only (performance divergence): look up the summary for a `NAME` or `GETPROP` reference
    /// directly without allocating `JsString` or prepending `"."`.
    // port: PureFunctionIdentifier#nameForReference
    fn lookup_summary_for_reference(&self, ast: &Ast, name_ref: NodeId) -> SummaryId {
        match name_ref.get_token(ast) {
            Token::NAME => self
                .summaries_by_name
                .get(name_ref.get_string_ref(ast))
                .copied()
                .unwrap_or(self.unknown_function_summary),
            Token::GETPROP | Token::OPTCHAIN_GETPROP => self
                .summaries_by_prop_name
                .get(name_ref.get_string_ref(ast))
                .copied()
                .unwrap_or(self.unknown_function_summary),
            _ => panic!("Unexpected name reference: {}", name_ref.to_string(ast)),
        }
    }

    // port: PureFunctionIdentifier#getPropertyKind
    fn get_property_kind(
        &self,
        compiler: &AbstractCompiler,
        name: &JsString,
    ) -> PropertyAccessKind {
        if self.assume_getters_are_pure {
            PropertyAccessKind::NORMAL
        } else {
            check_not_null!(compiler.get_accessor_summary()).get_kind(name)
        }
    }
}

/// Rust-only (performance divergence): a key of Java's merged reference multimap in
/// `populate_datastructures_for_analysis_traversal`: a variable name, or a property name without
/// `PROP_NAME_PREFIX`.
#[derive(Clone, Copy)]
enum ReferenceKey<'r> {
    Name(&'r JsString),
    Prop(&'r JsString),
}

impl ReferenceKey<'_> {
    /// The `String#hashCode` of the key as Java spells it: for a property, of
    /// `PROP_NAME_PREFIX + name`, which is `'.' * 31^length + name.hashCode()`.
    fn hash_code(&self) -> i32 {
        match self {
            ReferenceKey::Name(name) => name.hash_code(),
            ReferenceKey::Prop(name) => {
                let mut power: i32 = 1;
                for _ in 0..name.length() {
                    power = power.wrapping_mul(31);
                }
                i32::from(b'.')
                    .wrapping_mul(power)
                    .wrapping_add(name.hash_code())
            }
        }
    }
}

impl CallGraphCompilerPass for PureFunctionIdentifier {
    // port: PureFunctionIdentifier#process
    fn process(
        &mut self,
        compiler: &mut AbstractCompiler,
        externs: NodeId,
        root: NodeId,
        references: &mut ReferenceMap,
    ) {
        check_state!(compiler.get_life_cycle_stage().is_normalized());
        if !self.assume_getters_are_pure {
            check_not_null!(compiler.get_accessor_summary());
        }
        check_state!(
            !self.has_processed,
            "PureFunctionIdentifier::process may only be called once per instance."
        );
        self.has_processed = true;

        let mode = *PFI_PARALLEL_MODE;
        let root_chars = root_source_chars(&compiler.ast, root);
        self.populate_datastructures_for_analysis_traversal(compiler, references, root_chars, mode);
        // Rust-only (performance divergence): the names that `references` lacks change the order
        // of the summaries, which is that of the UNUSED_ARTIFICIAL_PURE_ANNOTATION reports, and
        // an extern definition ends the search for artificially pure ones.
        if references.lacks_unused_externs()
            && !self.artificially_pure_literals_for_debugging.is_empty()
        {
            *references = ReferenceMap::with_all_externs(compiler, externs, root);
            *self = Self {
                has_processed: true,
                ..self.fresh(compiler)
            };
            self.populate_datastructures_for_analysis_traversal(
                compiler, references, root_chars, mode,
            );
        }
        self.analyze_externs(compiler, externs);

        let initial_summary_count = self.summaries.len();
        if mode != PfiParallelMode::Off && self.artificially_pure_literals_for_debugging.is_empty()
        {
            self.run_function_body_analysis_parallel(
                compiler,
                root,
                mode == PfiParallelMode::Verify,
            );
        } else {
            NodeTraversal::traverse(compiler, root, &mut FunctionBodyAnalyzer::new(self, true));
        }

        self.propagate_side_effects(compiler);

        if mode == PfiParallelMode::Verify
            && self.artificially_pure_literals_for_debugging.is_empty()
        {
            let mut serial = self.fresh(compiler);
            serial.populate_datastructures_for_analysis_traversal(
                compiler,
                references,
                root_chars,
                PfiParallelMode::Off,
            );
            serial.analyze_externs(compiler, externs);
            NodeTraversal::traverse(
                compiler,
                root,
                &mut FunctionBodyAnalyzer::new(&mut serial, true),
            );
            serial.propagate_side_effects(compiler);
            assert_eq!(
                self.all_function_calls, serial.all_function_calls,
                "CLOSURE_RS_PFI_PARALLEL=verify: all_function_calls mismatch"
            );
            for i in 0..initial_summary_count {
                let par_rnl = !self.summaries[i].mutates_global_state()
                    && self.summaries[i].returns_non_local;
                let ser_rnl = !serial.summaries[i].mutates_global_state()
                    && serial.summaries[i].returns_non_local;
                assert_eq!(
                    (
                        self.summaries[i].bitmask,
                        self.summaries[i].mutated_param_mask,
                        par_rnl,
                    ),
                    (
                        serial.summaries[i].bitmask,
                        serial.summaries[i].mutated_param_mask,
                        ser_rnl,
                    ),
                    "CLOSURE_RS_PFI_PARALLEL=verify: summary #{} ({}) mismatch",
                    i,
                    self.summaries[i].java_name().to_string_lossy()
                );
            }
            for &call_node in &self.all_function_calls {
                let par_flags = self.compute_call_side_effect_flags(compiler, call_node);
                let ser_flags = serial.compute_call_side_effect_flags(compiler, call_node);
                assert_eq!(
                    par_flags.value_of(),
                    ser_flags.value_of(),
                    "CLOSURE_RS_PFI_PARALLEL=verify: invocation {} flags mismatch (par={:?}, ser={:?})",
                    call_node.to_string(compiler),
                    par_flags,
                    ser_flags
                );
            }
        }

        if references.lacks_unused_externs() && *PFI_EXTERNS_MODE == PfiParallelMode::Verify {
            let all_references = ReferenceMap::with_all_externs(compiler, externs, root);
            let mut expected = self.fresh(compiler);
            expected.populate_datastructures_for_analysis_traversal(
                compiler,
                &all_references,
                root_chars,
                PfiParallelMode::Off,
            );
            expected.analyze_externs(compiler, externs);
            NodeTraversal::traverse(
                compiler,
                root,
                &mut FunctionBodyAnalyzer::new(&mut expected, true),
            );
            expected.propagate_side_effects(compiler);
            assert_eq!(self.all_function_calls, expected.all_function_calls);
            assert!(expected.artificially_pure_literals_for_debugging.is_empty());
            for &call_node in &self.all_function_calls {
                assert_eq!(
                    self.compute_call_side_effect_flags(compiler, call_node)
                        .value_of(),
                    expected
                        .compute_call_side_effect_flags(compiler, call_node)
                        .value_of(),
                    "CLOSURE_RS_PFI_EXTERNS=verify: {}",
                    call_node.to_string(compiler)
                );
            }
        }

        self.validate_artificial_purity(compiler);

        self.mark_pure_function_calls(compiler, root_chars, mode);
    }
}

impl PureFunctionIdentifier {
    fn analyze_externs(&mut self, compiler: &mut AbstractCompiler, externs: NodeId) {
        // Rust-only (performance divergence): when artificial-purity debugging reasons are not
        // collected, `update_side_effects_for_extern_function` only ORs side-effect bitmask flags
        // for extern FUNCTION nodes present in `summaries_for_all_names_of_function_by_node`
        // (order-independent). Iterate `extern_functions_with_summaries` directly instead of
        // traversing all ~250K extern AST nodes.
        if self.artificially_pure_literals_for_debugging.is_empty() {
            let extern_fns = std::mem::take(&mut self.extern_functions_with_summaries);
            let mut analyzer = ExternFunctionAnnotationAnalyzer { pfi: self };
            for &fn_node in &extern_fns {
                if !fn_node.is_function(compiler) || !fn_node.is_from_externs(compiler) {
                    continue;
                }
                let mut cur = Some(fn_node);
                let mut under_externs = false;
                while let Some(c) = cur {
                    if c == externs {
                        under_externs = true;
                        break;
                    }
                    cur = c.get_parent(compiler);
                }
                if !under_externs {
                    continue;
                }
                let summary_count = analyzer
                    .pfi
                    .summaries_for_all_names_of_function_by_node
                    .get(&fn_node)
                    .map_or(0, Vec::len);
                for j in 0..summary_count {
                    let summary = analyzer
                        .pfi
                        .summaries_for_all_names_of_function_by_node
                        .get(&fn_node)
                        .unwrap()[j];
                    analyzer.update_side_effects_for_extern_function(compiler, fn_node, summary);
                }
            }
            self.extern_functions_with_summaries = extern_fns;
        } else {
            NodeTraversal::traverse(
                compiler,
                externs,
                &mut ExternFunctionAnnotationAnalyzer { pfi: self },
            );
        }
    }
}

/// Inspects function JSDoc for side effects and applies them to the associated
/// [`AmbiguatedFunctionSummary`].
///
/// This callback is only meant for use on externs.
struct ExternFunctionAnnotationAnalyzer<'a> {
    // The enclosing PureFunctionIdentifier instance (Java inner class).
    pfi: &'a mut PureFunctionIdentifier,
}

impl ExternFunctionAnnotationAnalyzer<'_> {
    // port: PureFunctionIdentifier.ExternFunctionAnnotationAnalyzer#updateSideEffectsForExternFunction
    fn update_side_effects_for_extern_function(
        &mut self,
        ast: &Ast,
        extern_function: NodeId,
        summary: SummaryId,
    ) {
        check_argument!(extern_function.is_function(ast));
        check_argument!(extern_function.is_from_externs(ast));
        let summary = &mut self.pfi.summaries[summary.0];

        let info = NodeUtil::get_best_jsdoc_info(ast, extern_function);
        let Some(info) = info else {
            // We don't know anything about this function so we assume it has side effects.
            summary.set_mutates_global_state_and_all_other_flags(ast, Some(extern_function));
            return;
        };

        if info.modifies_this() {
            summary.set_mutates_this(ast, Some(extern_function));
        }
        if info.has_side_effects_arguments_annotation() {
            summary.set_mutates_arguments(ast, Some(extern_function));
        }
        if !info.get_throws_annotations().is_empty() {
            summary.set_throws(ast, Some(extern_function));
        }

        if !info.is_no_side_effects() && summary.has_no_flags_set() {
            // We don't know anything about this function so we assume it has side effects.
            summary.set_mutates_global_state_and_all_other_flags(ast, Some(extern_function));
        }
    }
}

impl Callback for ExternFunctionAnnotationAnalyzer<'_> {
    // port: PureFunctionIdentifier.ExternFunctionAnnotationAnalyzer#shouldTraverse
    fn should_traverse(
        &mut self,
        _traversal: &mut NodeTraversal<'_>,
        _node: NodeId,
        _parent: Option<NodeId>,
    ) -> bool {
        true
    }

    // port: PureFunctionIdentifier.ExternFunctionAnnotationAnalyzer#visit
    fn visit(&mut self, traversal: &mut NodeTraversal<'_>, node: NodeId, _parent: Option<NodeId>) {
        if !node.is_function(traversal) {
            return;
        }

        for definition_summary in self.pfi.summaries_for_function(node) {
            self.update_side_effects_for_extern_function(traversal, node, definition_summary);
        }
    }
}

/// Handle of a [`FunctionStackEntry`] in `PureFunctionIdentifier::function_stack_entries` (Java's
/// object identity of the entry).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FunctionEntryId(usize);

/// A single function literal definition and associated side-effect-related information.
///
/// We define separate objects for function literal to simplify handling of nested function
/// literal definitions - we push a new entry onto the stack when entering a new function
/// literal, and pop the entry when leaving the function literal.
struct FunctionStackEntry {
    root: Option<NodeId>,
    /// Rust-only (performance divergence): lookup-only sets (`LookupSet`); never iterated.
    skiplisted_vars: LookupSet<VarId>,
    tainted_vars: LookupSet<VarId>,
    // Whether this function was marked as artificially pure, i.e. had a `@nosideeffects`
    // annotation. This tells the compiler to ignore side effects from within the function body
    // when deciding whether the given function as a whole is pure. Note that within the function
    // body, we still record side effects on individual variables accesses. Also note that this
    // doesn't extend to nested function definitions: a nested function does not inherit
    // artificial purity from its enclosing function, which is why we need to track this on the
    // function stack.
    is_artificially_pure: bool,
    catch_depth: i32, // The number of try-catch blocks around the current node.
    /// Rust-only (performance divergence): `summariesForAllNamesOfFunctionByNode.get(root)`, which
    /// no longer changes once the traversal entered the function (`enter_scope`), kept here
    /// instead of being copied out of the map for every node.
    summaries: Vec<SummaryId>,
}

impl FunctionStackEntry {
    // port: PureFunctionIdentifier.FunctionBodyAnalyzer.FunctionStackEntry#FunctionStackEntry
    fn new(root: Option<NodeId>, is_artificially_pure: bool) -> Self {
        Self {
            root,
            skiplisted_vars: LookupSet::default(),
            tainted_vars: LookupSet::default(),
            is_artificially_pure,
            catch_depth: 0,
            summaries: Vec::new(),
        }
    }

    /// Whether `v`, as seen from `scope`, is a variable of this function that only holds values
    /// local to the current invocation, so that mutating them is invisible to the callers.
    // port: PureFunctionIdentifier.FunctionBodyAnalyzer.FunctionStackEntry#isLocalVar
    fn is_local_var(&self, compiler: &AbstractCompiler, v: Option<VarId>, scope: ScopeId) -> bool {
        FunctionBodyAnalyzer::is_var_declared_in_same_container_scope(compiler, v, scope) && {
            let v = v.unwrap();
            !self.skiplisted_vars.contains(&v)
                // Parameters and catch values can come from other scopes.
                && !v.is_param(compiler)
                && !v.is_catch(compiler)
        }
    }
}

/// Inspects function bodies for side effects and applies them to the associated
/// [`AmbiguatedFunctionSummary`].
///
/// This callback also fills `all_function_calls`.
struct FunctionBodyAnalyzer<'a> {
    // The enclosing PureFunctionIdentifier instance (Java inner class).
    pfi: &'a mut PureFunctionIdentifier,
    // Preloaded with an entry to represent the global scope.
    function_scope_stack: Vec<FunctionEntryId>,
    /// Rust-only: whether to append invocations to `pfi.all_function_calls` (false during
    /// single-function serial fallback after the parallel phase already collected invocations).
    collect_calls: bool,
}

impl<'a> FunctionBodyAnalyzer<'a> {
    fn new(pfi: &'a mut PureFunctionIdentifier, collect_calls: bool) -> Self {
        let global = pfi.add_function_stack_entry(FunctionStackEntry::new(None, false));
        Self {
            pfi,
            function_scope_stack: vec![global],
            collect_calls,
        }
    }

    fn entry(&self, id: FunctionEntryId) -> &FunctionStackEntry {
        &self.pfi.function_stack_entries[id.0]
    }

    /// Java's `functionScopeStack.getLast()`.
    fn last_entry(&mut self) -> &mut FunctionStackEntry {
        let id = *self.function_scope_stack.last().unwrap();
        &mut self.pfi.function_stack_entries[id.0]
    }

    fn summary(&mut self, summary: SummaryId) -> &mut AmbiguatedFunctionSummary {
        &mut self.pfi.summaries[summary.0]
    }

    /// Java's `NodeUtil.visitLhsNodesInNode(node, lhsNode -> visitLhsNode(...))`: the LHS nodes
    /// are collected in visiting order (the visitor does not change the AST) and then visited in
    /// that order.
    fn lhs_nodes_in_node(compiler: &mut AbstractCompiler, node: NodeId) -> Vec<NodeId> {
        let mut lhs_nodes = Vec::new();
        NodeUtil::visit_lhs_nodes_in_node_readonly(compiler, node, &mut |lhs_node: NodeId| {
            lhs_nodes.push(lhs_node)
        });
        lhs_nodes
    }

    /// Updates the side effects of summary based on a given node.
    ///
    /// This node should be known to (possibly have) side effects. This method does not check if
    /// the node (possibly) has side effects.
    // port: PureFunctionIdentifier.FunctionBodyAnalyzer#updateSideEffectsForNode
    fn update_side_effects_for_node(
        &mut self,
        encloser_summary: SummaryId,
        traversal: &mut NodeTraversal<'_>,
        node: NodeId,
    ) {
        if self.summary(encloser_summary).mutates_global_state() {
            return; // Functions with MUTATES_GLOBAL_STATE already have all side-effects set.
        }

        match node.get_token(traversal) {
            Token::ASSIGN => {
                // e.g.
                // lhs = rhs;
                // ({x, y} = object);
                let lhs = node.get_first_child(traversal).unwrap();
                // Rust-only (performance divergence): zero-alloc fast path for direct
                // non-destructuring `NAME`/`GETPROP`/`GETELEM` assignments.
                if matches!(
                    lhs.get_token(traversal),
                    Token::NAME | Token::GETPROP | Token::GETELEM
                ) {
                    let scope = traversal.get_scope();
                    self.visit_lhs_node(
                        traversal.get_compiler(),
                        encloser_summary,
                        scope,
                        lhs,
                        PureFunctionIdentifier::FIND_RHS_AND_CHECK_FOR_LOCAL_VALUE,
                    );
                } else {
                    // Consider destructured properties or values to be nonlocal.
                    let rhs_locality = if lhs.is_destructuring_pattern(traversal) {
                        PureFunctionIdentifier::RHS_IS_NEVER_LOCAL
                    } else {
                        PureFunctionIdentifier::FIND_RHS_AND_CHECK_FOR_LOCAL_VALUE
                    };
                    for lhs_node in Self::lhs_nodes_in_node(traversal.get_compiler(), node) {
                        let scope = traversal.get_scope();
                        self.visit_lhs_node(
                            traversal.get_compiler(),
                            encloser_summary,
                            scope,
                            lhs_node,
                            rhs_locality,
                        );
                    }
                }
            }

            // e.g. x++;
            Token::INC | Token::DEC | Token::DELPROP => {
                let scope = traversal.get_scope();
                let only_child = node.get_only_child(traversal);
                self.visit_lhs_node(
                    traversal.get_compiler(),
                    encloser_summary,
                    scope,
                    only_child,
                    // The value assigned by a unary op is always local.
                    PureFunctionIdentifier::RHS_IS_ALWAYS_LOCAL,
                );
            }

            token @ (Token::FOR_AWAIT_OF | Token::FOR_OF) => {
                if token == Token::FOR_AWAIT_OF {
                    // Control is lost during await.
                    self.deprecated_set_side_effects_for_control_loss(
                        traversal.get_compiler(),
                        encloser_summary,
                    );
                    // Fall through.
                }
                // e.g.
                // for (const {prop1, prop2} of iterable) {...}
                // for ({prop1: x.p1, prop2: x.p2} of iterable) {...}
                for lhs_node in Self::lhs_nodes_in_node(traversal.get_compiler(), node) {
                    let scope = traversal.get_scope();
                    self.visit_lhs_node(
                        traversal.get_compiler(),
                        encloser_summary,
                        scope,
                        lhs_node,
                        // The RHS of a for-of must always be an iterable, making it a container,
                        // so we can't consider its contents to be local
                        PureFunctionIdentifier::RHS_IS_NEVER_LOCAL,
                    );
                }
                self.check_iterates_impure_iterable(
                    traversal.get_compiler(),
                    node,
                    encloser_summary,
                );
            }

            Token::FOR_IN => {
                // e.g.
                // for (prop in obj) {...}
                // Also this, though not very useful or readable.
                // for ([char1, char2, ...x.rest] in obj) {...}
                for lhs_node in Self::lhs_nodes_in_node(traversal.get_compiler(), node) {
                    let scope = traversal.get_scope();
                    self.visit_lhs_node(
                        traversal.get_compiler(),
                        encloser_summary,
                        scope,
                        lhs_node,
                        // A for-in always assigns a string, which is a local value by definition.
                        PureFunctionIdentifier::RHS_IS_ALWAYS_LOCAL,
                    );
                }
            }

            Token::OPTCHAIN_CALL | Token::CALL | Token::NEW | Token::TAGGED_TEMPLATELIT => {
                let scope = traversal.get_scope();
                self.visit_call(traversal.get_compiler(), encloser_summary, scope, node);
            }

            Token::DESTRUCTURING_LHS => {
                let parent = node.get_parent(traversal).unwrap();
                if NodeUtil::is_any_for(traversal, parent) {
                    // This case is handled when visiting the enclosing for loop.
                    return;
                }
                // Assume the value assigned to each item is potentially global state. This is
                // overly conservative but necessary because in the common case the rhs is not a
                // literal.
                for lhs_node in Self::lhs_nodes_in_node(traversal.get_compiler(), parent) {
                    let scope = traversal.get_scope();
                    self.visit_lhs_node(
                        traversal.get_compiler(),
                        encloser_summary,
                        scope,
                        lhs_node,
                        PureFunctionIdentifier::RHS_IS_NEVER_LOCAL,
                    );
                }
            }

            Token::NAME => {
                // Local variable declarations are not a side-effect, but we do want to track them.
                if NodeUtil::is_name_declaration(traversal, node.get_parent(traversal)) {
                    let value = node.get_first_child(traversal);
                    // Assignment to local, if the value isn't a safe local value,
                    // new object creation or literal or known primitive result
                    // value, add it to the local skiplist.
                    if let Some(value) = value
                        && !NodeUtil::evaluates_to_local_value(traversal, value)
                    {
                        let scope = traversal.get_scope();
                        let var = scope.get_var_of_node(traversal.get_compiler(), node);
                        // Java adds the possibly-null var; a null entry never matches a lookup.
                        if let Some(var) = var {
                            self.last_entry().skiplisted_vars.insert(var);
                        }
                    }
                }
            }

            Token::THROW => {
                self.record_throws_based_on_context(traversal.get_compiler(), encloser_summary);
            }

            Token::RETURN => {
                if node.has_children(traversal) {
                    let return_value = node.get_only_child(traversal);
                    if !return_value.is_this(traversal)
                        && !NodeUtil::evaluates_to_local_value(traversal, return_value)
                    {
                        self.summary(encloser_summary).set_returns_non_local();
                    }
                }
            }

            Token::YIELD => {
                // `yield*` triggers iteration.
                self.check_iterates_impure_iterable(
                    traversal.get_compiler(),
                    node,
                    encloser_summary,
                );
                // 'yield' throws if the caller calls `.throw` on the generator object.
                self.deprecated_set_side_effects_for_control_loss(
                    traversal.get_compiler(),
                    encloser_summary,
                );
            }

            Token::AWAIT => {
                // 'await' throws if the promise it's waiting on is rejected.
                self.deprecated_set_side_effects_for_control_loss(
                    traversal.get_compiler(),
                    encloser_summary,
                );
            }

            Token::OBJECT_REST | Token::OBJECT_SPREAD => {
                if !self.pfi.assume_getters_are_pure {
                    // May trigger a getter.
                    let compiler = traversal.get_compiler();
                    self.summary(encloser_summary)
                        .set_mutates_global_state_and_all_other_flags(compiler, Some(node));
                }
            }

            Token::ITER_REST | Token::ITER_SPREAD => {
                self.check_iterates_impure_iterable(
                    traversal.get_compiler(),
                    node,
                    encloser_summary,
                );
            }

            Token::STRING_KEY => {
                if node
                    .get_parent(traversal)
                    .unwrap()
                    .is_object_pattern(traversal)
                {
                    // This is an l-value STRING_KEY.
                    // Assumption: GETELEM (via a COMPUTED_PROP) is never side-effectful.
                    let compiler = traversal.get_compiler();
                    if self
                        .pfi
                        .get_property_kind(compiler, node.get_string_ref(compiler))
                        .has_getter()
                    {
                        self.summary(encloser_summary)
                            .set_mutates_global_state_and_all_other_flags(compiler, Some(node));
                    }
                }
            }

            Token::OPTCHAIN_GETPROP | Token::GETPROP => {
                // Assumption: GETELEM and OPTCHAIN_GETELEM are never side-effectful.
                let compiler = traversal.get_compiler();
                if self
                    .pfi
                    .get_property_kind(compiler, node.get_string_ref(compiler))
                    .has_getter_or_setter()
                {
                    self.summary(encloser_summary)
                        .set_mutates_global_state_and_all_other_flags(compiler, Some(node));
                }
            }

            Token::DYNAMIC_IMPORT => {
                // Modules may be imported for side-effects only. This is frequently
                // a pattern used to load polyfills.
                let compiler = traversal.get_compiler();
                self.summary(encloser_summary)
                    .set_mutates_global_state_and_all_other_flags(compiler, Some(node));
            }

            _ => {
                if NodeUtil::is_compound_assignment_op(traversal, node) {
                    // e.g.
                    // x += 3;
                    let scope = traversal.get_scope();
                    let first_child = node.get_first_child(traversal).unwrap();
                    self.visit_lhs_node(
                        traversal.get_compiler(),
                        encloser_summary,
                        scope,
                        first_child,
                        // The update assignments (e.g. `+=) always assign primitive, and
                        // therefore local, values.
                        PureFunctionIdentifier::RHS_IS_ALWAYS_LOCAL,
                    );
                    return;
                }

                let compiler = traversal.get_compiler();
                // Rust-only (performance divergence): Java asks `compiler.getAstAnalyzer()`, which
                // makes a new analyzer for every node that reaches this branch; the one this pass
                // made from the same options and compiler state (which the pass does not change)
                // answers the same.
                if self
                    .pfi
                    .ast_analyzer
                    .node_type_may_have_side_effects(compiler, node)
                {
                    // Java: throw new IllegalArgumentException(...)
                    panic!(
                        "Unhandled side effect node type {}",
                        node.to_string(compiler)
                    );
                }
            }
        }
    }

    /// Inspect `node` for impure iteration and assign the appropriate side-effects to
    /// `encloser_summary` if so.
    // port: PureFunctionIdentifier.FunctionBodyAnalyzer#checkIteratesImpureIterable
    fn check_iterates_impure_iterable(
        &mut self,
        ast: &Ast,
        node: NodeId,
        encloser_summary: SummaryId,
    ) {
        if !NodeUtil::iterates_impure_iterable(ast, node) {
            return;
        }
        self.summary(encloser_summary)
            .set_mutates_global_state_and_all_other_flags(ast, Some(node));
    }

    /// Assigns the set of side-effects associated with an arbitrary loss of control flow to
    /// `encloser_summary`.
    ///
    /// This function is kept to retain behaviour but marks places where the analysis is
    /// inaccurate (b/135475880).
    // port: PureFunctionIdentifier.FunctionBodyAnalyzer#deprecatedSetSideEffectsForControlLoss
    fn deprecated_set_side_effects_for_control_loss(
        &mut self,
        ast: &Ast,
        encloser_summary: SummaryId,
    ) {
        self.record_throws_based_on_context(ast, encloser_summary);
    }

    // port: PureFunctionIdentifier.FunctionBodyAnalyzer#recordThrowsBasedOnContext
    fn record_throws_based_on_context(&mut self, ast: &Ast, encloser_summary: SummaryId) {
        if self.last_entry().catch_depth == 0 {
            let root = self.last_entry().root;
            self.summary(encloser_summary).set_throws(ast, root);
        }
    }

    // port: PureFunctionIdentifier.FunctionBodyAnalyzer#isVarDeclaredInSameContainerScope
    fn is_var_declared_in_same_container_scope(
        compiler: &AbstractCompiler,
        v: Option<VarId>,
        scope: ScopeId,
    ) -> bool {
        v.is_some_and(|v| {
            v.get_scope(compiler)
                .has_same_container_scope(compiler, scope)
        })
    }

    /// Record information about the side effects caused by assigning a value to a given LHS.
    ///
    /// If the operation modifies this or taints global state, mark the enclosing function as
    /// having those side effects.
    // port: PureFunctionIdentifier.FunctionBodyAnalyzer#visitLhsNode
    fn visit_lhs_node(
        &mut self,
        compiler: &mut AbstractCompiler,
        encloser_summary: SummaryId,
        scope: ScopeId,
        lhs: NodeId,
        has_local_rhs: Predicate,
    ) {
        if NodeUtil::is_normal_or_opt_chain_get(compiler, lhs) {
            // Although OPTCHAIN_GETPROP can not be an LHS of an assign, it can be a child to
            // DELPROP. e.g. `delete obj?.prop` <==> `obj == null ?  true : delete obj.prop;`
            // Hence the enclosing function's side effects must be recorded.
            if lhs.get_first_child(compiler).unwrap().is_this(compiler) {
                if self.last_entry().root.unwrap().is_arrow_function(compiler) {
                    // `this` in an arrow function is the `this` of the enclosing function, which
                    // is not the receiver the arrow function is called with.
                    self.summary(encloser_summary)
                        .set_mutates_global_state_and_all_other_flags(compiler, Some(lhs));
                } else {
                    self.summary(encloser_summary)
                        .set_mutates_this(compiler, Some(lhs));
                }
            } else {
                let object_node = lhs.get_first_child(compiler).unwrap();
                if object_node.is_name(compiler) {
                    let var = scope.get_var_of_node(compiler, object_node);
                    if Self::is_var_declared_in_same_container_scope(compiler, var, scope) {
                        // Maybe a local object modification.  We won't know for sure until
                        // we exit the scope and can validate the value of the local.
                        self.last_entry().tainted_vars.insert(var.unwrap());
                    } else {
                        self.summary(encloser_summary)
                            .set_mutates_global_state_and_all_other_flags(compiler, Some(lhs));
                    }
                } else {
                    // Don't track multi level locals: local.prop.prop2++;
                    self.summary(encloser_summary)
                        .set_mutates_global_state_and_all_other_flags(compiler, Some(lhs));
                }
            }
        } else {
            check_state!(lhs.is_name(compiler), "%s", lhs.to_string(compiler));
            let var = scope.get_var_of_node(compiler, lhs);
            if Self::is_var_declared_in_same_container_scope(compiler, var, scope) {
                if !has_local_rhs(compiler, lhs) {
                    // Assigned value is not guaranteed to be a local value,
                    // so if we see any property assignments on this variable,
                    // they could be tainting a non-local value.
                    self.last_entry().skiplisted_vars.insert(var.unwrap());
                }
            } else {
                self.summary(encloser_summary)
                    .set_mutates_global_state_and_all_other_flags(compiler, Some(lhs));
            }
        }
    }

    /// Record information about a call site.
    // port: PureFunctionIdentifier.FunctionBodyAnalyzer#visitCall
    fn visit_call(
        &mut self,
        compiler: &mut AbstractCompiler,
        caller_info: SummaryId,
        scope: ScopeId,
        invocation: NodeId,
    ) {
        // Handle special cases (Math, RegExp)
        // TODO: This logic can probably be replaced with @nosideeffects annotations in externs.
        if invocation.is_call(compiler)
            && !self
                .pfi
                .ast_analyzer
                .function_call_has_side_effects(compiler, invocation)
        {
            return;
        }

        // Handle known cases now (Object, Date, RegExp, etc)
        if invocation.is_new(compiler)
            && !self
                .pfi
                .ast_analyzer
                .constructor_call_has_side_effects(compiler, invocation)
        {
            return;
        }

        let callee_summaries = self.pfi.get_summaries_for_callee(compiler, invocation);
        if callee_summaries.is_empty() {
            self.summary(caller_info)
                .set_mutates_global_state_and_all_other_flags(compiler, None);
            return;
        }

        let enclosing_function = *self.function_scope_stack.last().unwrap();
        let propagates_throws = self.entry(enclosing_function).catch_depth == 0;
        let caller_is_arrow_function = self
            .entry(enclosing_function)
            .root
            .unwrap()
            .is_arrow_function(compiler);
        let arguments_match_parameters = self.arguments_match_parameters(compiler, invocation);
        for callee_info in callee_summaries {
            let edge = SideEffectPropagation::for_invocation(
                compiler,
                invocation,
                scope,
                enclosing_function,
                caller_is_arrow_function,
                arguments_match_parameters,
                propagates_throws,
            );
            self.pfi.reverse_call_edges[callee_info.0].push((caller_info, edge));
        }
    }

    /// Whether the i-th argument of `invocation` is passed as the i-th parameter of the callee,
    /// in the absence of spread arguments.
    // port: PureFunctionIdentifier.FunctionBodyAnalyzer#argumentsMatchParameters
    fn arguments_match_parameters(&self, compiler: &AbstractCompiler, invocation: NodeId) -> bool {
        !invocation.is_tagged_template_lit(compiler)
            && !PureFunctionIdentifier::is_invocation_via_call_or_apply(compiler, invocation)
            // For caching calls like `goog.reflect.cache(cacheObj, key, valueFn)`, the analyzed
            // callee is `valueFn(key)`, whose 0th parameter is the 2nd argument (`key`).
            && compiler
                .get_coding_convention()
                .describe_caching_call(compiler, invocation)
                .is_none()
    }

    // port: PureFunctionIdentifier.FunctionBodyAnalyzer#addToCatchDepthIfTryBlock
    fn add_to_catch_depth_if_try_block(&mut self, ast: &Ast, n: NodeId, delta: i32) {
        let parent = n.get_parent(ast);
        if !n.is_block(ast) || !parent.unwrap().is_try(ast) || !n.is_first_child_of(ast, parent) {
            return;
        }

        let js_catch = n.get_next(ast).unwrap().get_first_child(ast);
        if js_catch.is_none() {
            return;
        }

        self.last_entry().catch_depth += delta;
    }
}

impl Callback for FunctionBodyAnalyzer<'_> {
    // port: PureFunctionIdentifier.FunctionBodyAnalyzer#shouldTraverse
    fn should_traverse(
        &mut self,
        traversal: &mut NodeTraversal<'_>,
        node: NodeId,
        _parent: Option<NodeId>,
    ) -> bool {
        self.add_to_catch_depth_if_try_block(traversal, node, 1);
        true
    }

    // port: PureFunctionIdentifier.FunctionBodyAnalyzer#visit
    fn visit(&mut self, traversal: &mut NodeTraversal<'_>, node: NodeId, _parent: Option<NodeId>) {
        self.add_to_catch_depth_if_try_block(traversal, node, -1);

        if self.collect_calls && NodeUtil::is_invocation(traversal, node) {
            // We collect these after filtering for side-effects because there's no point
            // re-processing a known pure call. This analysis is run multiple times, but no
            // optimization will make a pure function impure.
            self.pfi.all_function_calls.push(node);
        }

        let enclosing_id = *self.function_scope_stack.last().unwrap();
        let enclosing_function = self.entry(enclosing_id);
        let root = enclosing_function.root;
        let is_artificially_pure = enclosing_function.is_artificially_pure;
        let Some(_root) = root.filter(|_| !is_artificially_pure) else {
            // Within artificially pure function literal bodies, we do not ever need to call
            // updateSideEffectsForNode because we intentionally ignore any side effects, and
            // still consider the function as a whole to be pure.
            // Note: this doesn't mean that individual invocations within the function body are
            // always considered pure - those will still be marked in a later stage of
            // PureFunctionIdentifier. We just don't propagate any impurity to the enclosing
            // function literal.
            return;
        };

        // Rust-only: the root's summaries kept on its entry (`FunctionStackEntry::summaries`).
        for i in 0..self.entry(enclosing_id).summaries.len() {
            let summary = self.entry(enclosing_id).summaries[i];
            self.update_side_effects_for_node(summary, traversal, node);
        }
    }

    fn as_scoped_callback(&mut self) -> Option<&mut dyn ScopedCallback> {
        Some(self)
    }
}

impl ScopedCallback for FunctionBodyAnalyzer<'_> {
    // port: PureFunctionIdentifier.FunctionBodyAnalyzer#enterScope
    fn enter_scope(&mut self, t: &mut NodeTraversal<'_>) {
        let scope = t.get_scope();
        if !scope.is_function_scope(t.get_compiler()) {
            return;
        }

        let function = t.get_scope_root().unwrap();
        check_state!(function.is_function(t), "%s", function.to_string(t));
        let jsdoc = NodeUtil::get_best_jsdoc_info(t, function);
        let is_artificially_pure = jsdoc.is_some_and(|jsdoc| jsdoc.is_no_side_effects());

        let entry = self.pfi.add_function_stack_entry(FunctionStackEntry::new(
            Some(function),
            is_artificially_pure,
        ));
        self.function_scope_stack.push(entry);
        if !self
            .pfi
            .summaries_for_all_names_of_function_by_node
            .contains_key(&function)
        {
            // This function was not part of a definition which is why it was not created by
            // populateDatastructuresForAnalysisTraversal. For example, an anonymous function.
            let summary = AmbiguatedFunctionSummary::create_in_graph(
                &mut self.pfi.summaries,
                &mut self.pfi.reverse_call_edges,
                anonymous_summary_name(),
            );
            self.pfi.put_summary_for_function(t, function, summary);
        }
        self.pfi.function_stack_entries[entry.0].summaries =
            self.pfi.summaries_for_function(function);
    }

    // port: PureFunctionIdentifier.FunctionBodyAnalyzer#exitScope
    fn exit_scope(&mut self, t: &mut NodeTraversal<'_>) {
        // We want to process block scope as well as function scopes
        let scope = t.get_scope();
        let function_scope = scope.get_closest_container_scope(t.get_compiler());
        if !function_scope.is_function_scope(t.get_compiler()) {
            return;
        }

        let function_scope_root = function_scope.get_root_node(t.get_compiler());
        let function_entry = *self.function_scope_stack.last().unwrap();
        check_state!(
            Some(function_scope_root) == self.entry(function_entry).root,
            "%s",
            function_scope_root.to_string(t)
        );
        if t.get_scope_root() == self.entry(function_entry).root {
            self.function_scope_stack.pop();
        }
        let function_entry = &self.pfi.function_stack_entries[function_entry.0];
        let summaries = &mut self.pfi.summaries;

        // Handle deferred local variable modifications:
        for &side_effect_info in &function_entry.summaries {
            let side_effect_info = &mut summaries[side_effect_info.0];

            if side_effect_info.mutates_global_state() {
                continue;
            }

            let scope = t.get_scope();
            let compiler = t.get_compiler();
            for v in scope.get_var_iterable(compiler) {
                let is_from_destructuring =
                    NodeUtil::is_lhs_by_destructuring(compiler, v.get_name_node(compiler).unwrap());
                if v.is_param(compiler)
                    // Ignore destructuring parameters because they don't directly correspond to
                    // an argument passed to the function for the purposes of
                    // "setMutatesArguments"
                    && !is_from_destructuring
                    && !function_entry.skiplisted_vars.contains(&v)
                    && function_entry.tainted_vars.contains(&v)
                {
                    side_effect_info.set_mutates_argument_at(
                        compiler,
                        PureFunctionIdentifier::get_param_index(compiler, v),
                        v.get_node(compiler),
                    );
                    continue;
                }

                // Take care of locals that might have been tainted.
                if !function_entry.is_local_var(compiler, Some(v), scope)
                    && function_entry.tainted_vars.contains(&v)
                {
                    // If the function has global side-effects
                    // don't bother with the local side-effects.
                    side_effect_info.set_mutates_global_state_and_all_other_flags(
                        compiler,
                        v.get_node(compiler),
                    );
                    break;
                }
            }
        }
    }
}

/// Rust-only (performance divergence): call-site argument and receiver locality precomputed on an
/// `&Ast` worker once the enclosing function's `skiplisted_vars` set is final, so
/// `propagate_side_effects` evaluates locality without arena `SyntacticScope`s or AST arg walks.
#[derive(Clone, Copy, Debug, PartialEq)]
struct PrecomputedCallLocality {
    /// Bit `i` (0..64) is 1 iff argument `i` does NOT hold a local value.
    non_local_arg_mask: u64,
    /// True if `!arguments_match_parameters && !all_args_unescaped_local`, OR any arg is SPREAD,
    /// OR any arg at index >= 64 does not hold a local value.
    args_always_non_local: bool,
    /// Precomputed `receiver_is_local`.
    receiver_is_local: bool,
}

/// This class stores all the information about a connection between functions needed to
/// propagate side effects from one instance of [`AmbiguatedFunctionSummary`] to another.
#[derive(Clone, Copy, Debug, PartialEq)]
struct SideEffectPropagation {
    // Whether this propagation represents an aliasing of one name by another. In that case, all
    // side effects of the "callee" just need to be copied onto the "caller".
    caller_is_alias: bool,

    /*
     * If you call a function with apply or call, one of the arguments at the call site will be
     * used as 'this' inside the implementation. If this is pass into apply like so:
     * function.apply(this, ...) then 'this' in the caller is tainted.
     */
    callee_this_equals_caller_this: bool,

    /// Whether this propagation includes the "throws" bit.
    ///
    /// In some contexts, such as an invocation inside a "try", the caller is uneffected by the
    /// callee throwing.
    propagate_throws: bool,

    // The token used to invoke the callee by the caller.
    invocation: Option<NodeId>,

    // The scope containing the invocation.
    call_scope: Option<ScopeId>,

    // The function containing the invocation.
    caller_entry: Option<FunctionEntryId>,

    // Whether the i-th argument of the invocation is passed as the i-th parameter of the callee,
    // in the absence of spread arguments.
    arguments_match_parameters: bool,

    /// Rust-only (performance divergence): precomputed locality when created by the parallel
    /// `&Ast` analyzer (`call_scope` and `caller_entry` are `None`).
    precomputed: Option<PrecomputedCallLocality>,
}

impl SideEffectPropagation {
    /// `ast` reads the invocation for Java's argument check; it is `None` only when
    /// `invocation` is `None` (Java's `invocation == null` branch).
    // port: PureFunctionIdentifier.SideEffectPropagation#SideEffectPropagation
    #[allow(clippy::too_many_arguments)]
    fn new(
        ast: Option<&Ast>,
        caller_is_alias: bool,
        callee_this_equals_caller_this: bool,
        propagate_throws: bool,
        invocation: Option<NodeId>,
        call_scope: Option<ScopeId>,
        caller_entry: Option<FunctionEntryId>,
        arguments_match_parameters: bool,
    ) -> Self {
        if let (Some(ast), Some(invocation)) = (ast, invocation) {
            check_argument!(
                NodeUtil::is_invocation(ast, invocation),
                "%s",
                invocation.to_string(ast)
            );
        }

        Self {
            caller_is_alias,
            callee_this_equals_caller_this,
            propagate_throws,
            invocation,
            call_scope,
            caller_entry,
            arguments_match_parameters,
            precomputed: None,
        }
    }

    fn for_precomputed_invocation(
        invocation: NodeId,
        callee_this_equals_caller_this: bool,
        propagate_throws: bool,
        arguments_match_parameters: bool,
        precomputed: PrecomputedCallLocality,
    ) -> Self {
        Self {
            caller_is_alias: false,
            callee_this_equals_caller_this,
            propagate_throws,
            invocation: Some(invocation),
            call_scope: None,
            caller_entry: None,
            arguments_match_parameters,
            precomputed: Some(precomputed),
        }
    }

    // port: PureFunctionIdentifier.SideEffectPropagation#forAlias
    fn for_alias() -> Self {
        Self::new(None, true, false, true, None, None, None, false)
    }

    /// `caller_is_arrow_function` is Java's `callerEntry.root.isArrowFunction()`, read by the
    /// caller, which holds the entry.
    // port: PureFunctionIdentifier.SideEffectPropagation#forInvocation
    fn for_invocation(
        ast: &Ast,
        invocation: NodeId,
        call_scope: ScopeId,
        caller_entry: FunctionEntryId,
        caller_is_arrow_function: bool,
        arguments_match_parameters: bool,
        propagate_throws: bool,
    ) -> Self {
        check_argument!(
            NodeUtil::is_invocation(ast, invocation),
            "%s",
            invocation.to_string(ast)
        );

        Self::new(
            Some(ast),
            false,
            // `this` in an arrow function is the `this` of the enclosing function, which is not
            // tracked.
            Self::callee_and_caller_share_this(ast, invocation) && !caller_is_arrow_function,
            propagate_throws,
            Some(invocation),
            Some(call_scope),
            Some(caller_entry),
            arguments_match_parameters,
        )
    }

    /// Whether `expr`, passed to the callee, holds a value that is local to the caller.
    ///
    /// Must only be called once the caller has been fully traversed.
    // port: PureFunctionIdentifier.SideEffectPropagation#holdsLocalValue
    fn holds_local_value(
        &self,
        compiler: &mut AbstractCompiler,
        entries: &[FunctionStackEntry],
        expr: NodeId,
    ) -> bool {
        NodeUtil::evaluates_to_local_value(compiler, expr)
            || (expr.is_name(compiler) && {
                let call_scope = self.call_scope.unwrap();
                let v = call_scope.get_var_of_node(compiler, expr);
                entries[self.caller_entry.unwrap().0].is_local_var(compiler, v, call_scope)
            })
    }

    /// Whether all the arguments that may be mutated by the callee are local to the caller.
    // port: PureFunctionIdentifier.SideEffectPropagation#mutatedArgumentsAreLocal
    fn mutated_arguments_are_local(
        &self,
        compiler: &mut AbstractCompiler,
        entries: &[FunctionStackEntry],
        mutated_param_mask: i64,
    ) -> bool {
        if let Some(pre) = self.precomputed {
            if !self.arguments_match_parameters {
                return !pre.args_always_non_local;
            }
            return !pre.args_always_non_local
                && (pre.non_local_arg_mask & (mutated_param_mask as u64)) == 0;
        }
        let invocation = self.invocation.unwrap();
        if !self.arguments_match_parameters {
            return NodeUtil::all_args_unescaped_local(compiler, invocation);
        }
        let mut index: i32 = 0;
        let mut arg = invocation.get_second_child(compiler);
        while let Some(a) = arg {
            if a.is_spread(compiler) {
                return false;
            }
            if (index >= i64::BITS as i32 || (mutated_param_mask & (1i64 << index)) != 0)
                && !self.holds_local_value(compiler, entries, a)
            {
                return false;
            }
            arg = a.get_next(compiler);
            index += 1;
        }
        true
    }

    /// Whether the receiver of the invocation is local to the caller, e.g. `o` in `o.m()`.
    // port: PureFunctionIdentifier.SideEffectPropagation#receiverIsLocal
    fn receiver_is_local(
        &self,
        compiler: &mut AbstractCompiler,
        entries: &[FunctionStackEntry],
    ) -> bool {
        if let Some(pre) = self.precomputed {
            return pre.receiver_is_local;
        }
        let invocation = self.invocation.unwrap();
        let callee = invocation.get_first_child(compiler).unwrap();
        !PureFunctionIdentifier::is_invocation_via_call_or_apply(compiler, invocation)
            && NodeUtil::is_normal_or_opt_chain_get_prop(compiler, callee)
            && self.holds_local_value(compiler, entries, callee.get_first_child(compiler).unwrap())
    }

    // port: PureFunctionIdentifier.SideEffectPropagation#calleeAndCallerShareThis
    fn callee_and_caller_share_this(ast: &Ast, invocation: NodeId) -> bool {
        if !PureFunctionIdentifier::is_call_or_tagged_template_lit(ast, invocation) {
            return false; // Calling a constructor creates a new object bound to `this`.
        }

        let callee = invocation.get_first_child(ast).unwrap();
        if callee.is_super(ast) {
            return true;
        }

        let this_arg: Option<NodeId> =
            if PureFunctionIdentifier::is_invocation_via_call_or_apply(ast, invocation) {
                // If the call site is actually a `.call` or `.apply`, then `this` will be an
                // argument.
                invocation.get_second_child(ast)
            } else if callee.is_get_prop(ast) || callee.is_opt_chain_get_prop(ast) {
                callee.get_first_child(ast)
            } else {
                None
            };

        let Some(this_arg) = this_arg else {
            return false; // No `this` is being passed.
        };
        if this_arg.is_this(ast) || this_arg.is_super(ast) {
            return true;
        }

        // TODO(nickreid): If `thisArg` is a known local or known arg we could say something more
        // specific about the effect of the callee mutating `this`.

        // We're not sure what `this` is being passed, so make a conservative choice.
        false
    }

    /// Propagate the side effects from the callee to the caller.
    ///
    /// Returns true if the propagation changed the side effects on the caller.
    // port: PureFunctionIdentifier.SideEffectPropagation#propagate
    fn propagate(
        &self,
        compiler: &mut AbstractCompiler,
        entries: &[FunctionStackEntry],
        summaries: &mut [AmbiguatedFunctionSummary],
        callee: SummaryId,
        caller: SummaryId,
    ) -> bool {
        // `callee` and `caller` may be the same summary (a self-edge), so the callee's state is
        // read through its handle at each use, as Java reads the shared object.
        let initial_caller_flags = summaries[caller.0].bitmask;
        let initial_caller_param_mask = summaries[caller.0].mutated_param_mask;
        let initial_caller_returns_non_local = summaries[caller.0].returns_non_local;

        if self.caller_is_alias {
            let callee_bitmask = summaries[callee.0].bitmask;
            summaries[caller.0].set_mask(callee_bitmask);
            summaries[caller.0].mutated_param_mask |= summaries[callee.0].mutated_param_mask;
            if summaries[callee.0].returns_non_local() {
                summaries[caller.0].set_returns_non_local();
            }
        } else if summaries[callee.0].mutates_global_state() {
            // If the callee modifies global state then so does that caller.
            summaries[caller.0]
                .set_mutates_global_state_and_all_other_flags(compiler, self.invocation);
        } else {
            if self.propagate_throws && summaries[callee.0].function_throws() {
                // If the callee throws an exception then so does the caller.
                summaries[caller.0].set_throws(compiler, self.invocation);
            }
            if summaries[callee.0].mutates_arguments()
                && !self.mutated_arguments_are_local(
                    compiler,
                    entries,
                    summaries[callee.0].mutated_param_mask,
                )
            {
                // If the callee mutates its input arguments and the arguments escape the caller
                // then it has unbounded side effects.
                summaries[caller.0]
                    .set_mutates_global_state_and_all_other_flags(compiler, self.invocation);
            }
            if summaries[callee.0].returns_non_local() {
                let invocation = self.invocation.unwrap();
                if invocation
                    .get_first_child(compiler)
                    .unwrap()
                    .is_super(compiler)
                {
                    summaries[caller.0].set_returns_non_local();
                } else if invocation.is_new(compiler) {
                    summaries[caller.0]
                        .set_mutates_global_state_and_all_other_flags(compiler, self.invocation);
                }
            }
            if summaries[callee.0].mutates_this() {
                if self.invocation.unwrap().is_new(compiler) {
                    // NEWing a constructor provide a unescaped "this" making side-effects
                    // impossible.
                } else if self.callee_this_equals_caller_this {
                    summaries[caller.0].set_mutates_this(compiler, self.invocation);
                } else if self.receiver_is_local(compiler, entries) {
                    // The callee mutates an object local to the caller, e.g.
                    // `const o = new Foo(); o.m();`.
                } else {
                    summaries[caller.0]
                        .set_mutates_global_state_and_all_other_flags(compiler, self.invocation);
                }
            }
        }

        summaries[caller.0].bitmask != initial_caller_flags
            || summaries[caller.0].mutated_param_mask != initial_caller_param_mask
            || summaries[caller.0].returns_non_local != initial_caller_returns_non_local
    }
}

/// A summary for the set of functions that share a particular name.
///
/// Side-effects of the functions are the most significant aspect of this summary. Because the
/// functions are "ambiguated", the recorded side-effects are the union of all side effects
/// detected in any member of the set.
///
/// Name in this context refers to a short name, not a qualified name; only the last segment of a
/// qualified name is used.
struct AmbiguatedFunctionSummary {
    // The name shared by the set of functions that defined this summary.
    name: JsString,
    /// Rust-only (performance divergence): `name` is a property name, which Java's name carries
    /// with `PROP_NAME_PREFIX` (see `populate_datastructures_for_analysis_traversal`).
    name_is_prop: bool,
    // The dense index holding this summary in `PureFunctionIdentifier::summaries` and
    // `reverse_call_edges`.
    id: SummaryId,
    // The side effect flags for this set of functions.
    // TODO(nickreid): Replace this with a `Node.SideEffectFlags`.
    bitmask: i32,
    // The indices of the parameters (0..63) mutated by this function, if MUTATES_ARGUMENTS is set.
    mutated_param_mask: i64,
    // Whether this function (or a superclass constructor it invokes via `super()`) may return a
    // non-local value other than `this`. Ignored for regular calls, but marks `new` invocations as
    // impure because subclass field initializers or `this` mutations would modify the returned
    // object.
    returns_non_local: bool,
    collect_impure_debugging_reason: bool,
    // FUNCTION nodes with a name corresponding to this summary that are impure.
    // Only ever initialized if `collect_impure_debugging_reason` is true, and if
    // PureFunctionIdentifier finds that this summary has a non-extern function that's
    // "artificially pure", i.e. has a @nosideeffects annotation. Entries are Java's
    // possibly-null `NodeUtil.getEnclosingFunction` results.
    impure_function_reasons_for_debugging: Option<IndexSet<Option<NodeId>>>, // lazily initialized
}

impl AmbiguatedFunctionSummary {
    // Side effect types:
    const THROWS: i32 = 1 << 0;
    const MUTATES_GLOBAL_STATE: i32 = 1 << 1;
    const MUTATES_THIS: i32 = 1 << 2;
    const MUTATES_ARGUMENTS: i32 = 1 << 3;

    /// Adds a new summary slot to `summaries` and `reverse_call_edges`.
    // port: PureFunctionIdentifier.AmbiguatedFunctionSummary#createInGraph
    fn create_in_graph(
        summaries: &mut Vec<AmbiguatedFunctionSummary>,
        reverse_call_edges: &mut Vec<Vec<(SummaryId, SideEffectPropagation)>>,
        name: JsString,
    ) -> SummaryId {
        let id = SummaryId(summaries.len());
        summaries.push(Self::new(id, name));
        reverse_call_edges.push(Vec::new());
        id
    }

    // port: PureFunctionIdentifier.AmbiguatedFunctionSummary#AmbiguatedFunctionSummary
    fn new(id: SummaryId, name: JsString) -> Self {
        Self {
            name,
            name_is_prop: false,
            id,
            bitmask: 0,
            mutated_param_mask: 0,
            returns_non_local: false,
            collect_impure_debugging_reason: false,
            impure_function_reasons_for_debugging: None,
        }
    }

    // port: PureFunctionIdentifier.AmbiguatedFunctionSummary#setMask
    fn set_mask(&mut self, mask: i32) -> &mut Self {
        self.bitmask |= mask;
        self
    }

    // port: PureFunctionIdentifier.AmbiguatedFunctionSummary#getMask
    fn get_mask(&self, mask: i32) -> bool {
        (self.bitmask & mask) != 0
    }

    // port: PureFunctionIdentifier.AmbiguatedFunctionSummary#maybeCollectImpureDebuggingReason
    fn maybe_collect_impure_debugging_reason(
        &mut self,
        ast: &Ast,
        debugging_reason: Option<NodeId>,
    ) {
        if !self.collect_impure_debugging_reason {
            return;
        }
        let Some(debugging_reason) = debugging_reason else {
            return;
        };
        self.impure_function_reasons_for_debugging
            .get_or_insert_with(IndexSet::<_>::default)
            .insert(NodeUtil::get_enclosing_function(ast, debugging_reason));
    }

    // port: PureFunctionIdentifier.AmbiguatedFunctionSummary#mutatesThis
    fn mutates_this(&self) -> bool {
        // MUTATES_GLOBAL_STATE implies MUTATES_THIS
        self.get_mask(Self::MUTATES_THIS)
    }

    /// Marks the function as having "modifies this" side effects.
    // port: PureFunctionIdentifier.AmbiguatedFunctionSummary#setMutatesThis
    fn set_mutates_this(&mut self, ast: &Ast, debugging_reason: Option<NodeId>) -> &mut Self {
        self.maybe_collect_impure_debugging_reason(ast, debugging_reason);
        self.set_mask(Self::MUTATES_THIS)
    }

    /// Returns true if function has an explicit "throw".
    // port: PureFunctionIdentifier.AmbiguatedFunctionSummary#functionThrows
    fn function_throws(&self) -> bool {
        // MUTATES_GLOBAL_STATE implies THROWS
        self.get_mask(Self::THROWS)
    }

    /// Marks the function as having "throw" side effects.
    // port: PureFunctionIdentifier.AmbiguatedFunctionSummary#setThrows
    fn set_throws(&mut self, ast: &Ast, debugging_reason: Option<NodeId>) -> &mut Self {
        self.maybe_collect_impure_debugging_reason(ast, debugging_reason);
        self.set_mask(Self::THROWS)
    }

    /// Returns true if function mutates global state.
    // port: PureFunctionIdentifier.AmbiguatedFunctionSummary#mutatesGlobalState
    fn mutates_global_state(&self) -> bool {
        self.get_mask(Self::MUTATES_GLOBAL_STATE)
    }

    /// Marks the function as having "modifies globals" side effects.
    // port: PureFunctionIdentifier.AmbiguatedFunctionSummary#setMutatesGlobalStateAndAllOtherFlags
    fn set_mutates_global_state_and_all_other_flags(
        &mut self,
        ast: &Ast,
        debugging_reason: Option<NodeId>,
    ) -> &mut Self {
        self.maybe_collect_impure_debugging_reason(ast, debugging_reason);
        self.mutated_param_mask = !0;
        self.set_mask(
            Self::THROWS
                | Self::MUTATES_THIS
                | Self::MUTATES_ARGUMENTS
                | Self::MUTATES_GLOBAL_STATE,
        )
    }

    /// Returns true if function mutates its arguments.
    // port: PureFunctionIdentifier.AmbiguatedFunctionSummary#mutatesArguments
    fn mutates_arguments(&self) -> bool {
        // MUTATES_GLOBAL_STATE implies MUTATES_ARGUMENTS
        self.get_mask(Self::MUTATES_ARGUMENTS)
    }

    /// Marks the function as having "modifies arguments" side effects.
    // port: PureFunctionIdentifier.AmbiguatedFunctionSummary#setMutatesArguments
    fn set_mutates_arguments(&mut self, ast: &Ast, debugging_reason: Option<NodeId>) -> &mut Self {
        self.maybe_collect_impure_debugging_reason(ast, debugging_reason);
        self.mutated_param_mask = !0;
        self.set_mask(Self::MUTATES_ARGUMENTS)
    }

    // port: PureFunctionIdentifier.AmbiguatedFunctionSummary#returnsNonLocal
    fn returns_non_local(&self) -> bool {
        self.returns_non_local
    }

    // port: PureFunctionIdentifier.AmbiguatedFunctionSummary#setReturnsNonLocal
    fn set_returns_non_local(&mut self) {
        self.returns_non_local = true;
    }

    /// Marks the function as mutating the parameter at `param_index`.
    // port: PureFunctionIdentifier.AmbiguatedFunctionSummary#setMutatesArgumentAt
    fn set_mutates_argument_at(
        &mut self,
        ast: &Ast,
        param_index: i32,
        debugging_reason: Option<NodeId>,
    ) -> &mut Self {
        check_argument!(param_index >= 0, "%s", param_index);
        self.maybe_collect_impure_debugging_reason(ast, debugging_reason);
        // A parameter that doesn't fit in the mask is approximated by all the parameters.
        let param_bit: i64 = if param_index < i64::BITS as i32 {
            1i64 << param_index
        } else {
            !0
        };
        self.mutated_param_mask |= param_bit;
        self.set_mask(Self::MUTATES_ARGUMENTS)
    }

    // port: PureFunctionIdentifier.AmbiguatedFunctionSummary#hasNoFlagsSet
    fn has_no_flags_set(&self) -> bool {
        self.bitmask == 0
    }

    // port: PureFunctionIdentifier.AmbiguatedFunctionSummary#setCollectImpureDebuggingReason
    fn set_collect_impure_debugging_reason(&mut self) {
        self.collect_impure_debugging_reason = true;
    }
}

impl fmt::Display for AmbiguatedFunctionSummary {
    // Java's toString is @DoNotCall (debugging only): MoreObjects.toStringHelper with the name,
    // the graph node's hash code (here its arena index) and the side effects.
    // port: PureFunctionIdentifier.AmbiguatedFunctionSummary#toString
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "AmbiguatedFunctionSummary{{name={}, graphNode={}, sideEffects={}}}",
            self.java_name().to_string_lossy(),
            self.id.0,
            self.side_effects_to_string()
        )
    }
}

impl AmbiguatedFunctionSummary {
    /// Rust-only: the name as Java holds it (a property name with `PROP_NAME_PREFIX`).
    fn java_name(&self) -> JsString {
        if self.name_is_prop {
            JsString::from(PureFunctionIdentifier::PROP_NAME_PREFIX).concat(&self.name)
        } else {
            self.name.clone()
        }
    }

    // port: PureFunctionIdentifier.AmbiguatedFunctionSummary#sideEffectsToString
    fn side_effects_to_string(&self) -> String {
        let mut status = Vec::new();
        if self.mutates_this() {
            status.push("this");
        }

        if self.mutates_global_state() {
            status.push("global");
        }

        if self.mutates_arguments() {
            status.push("args");
        }

        if self.function_throws() {
            status.push("throw");
        }

        // List#toString
        format!("[{}]", status.join(", "))
    }
}

/// A compiler pass that constructs a reference graph and drives the PureFunctionIdentifier
/// across it.
#[derive(Default)]
pub struct Driver;

impl Driver {
    // port: PureFunctionIdentifier.Driver#Driver
    pub fn new() -> Self {
        Self
    }
}

impl CompilerPass for Driver {
    // port: PureFunctionIdentifier.Driver#process
    fn process(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, root: NodeId) {
        let should_validate =
            compiler
                .get_options()
                .get_warnings_guard()
                .level(&JSError::make_without_location(
                    &UNUSED_ARTIFICIAL_PURE_ANNOTATION,
                    &["", ""],
                ));
        let assume_getters_are_pure = compiler.get_options().get_assume_getters_are_pure();
        let pass = PureFunctionIdentifier::new(
            compiler,
            assume_getters_are_pure,
            should_validate != Some(CheckLevel::OFF),
        );
        OptimizeCalls::builder()
            .set_compiler(compiler)
            .set_consider_externs(true)
            .leave_out_unused_externs(*PFI_EXTERNS_MODE != PfiParallelMode::Off)
            .add_pass(Box::new(pass))
            .build()
            .process(compiler, externs, root);
    }
}

// ============================================================================
// Rust-only (performance divergence): parallel `&Ast` function-body analysis
// ============================================================================

#[derive(Clone, Copy, PartialEq, Eq)]
enum PfiParallelMode {
    Off,
    On,
    Verify,
}

/// Rust-only (performance divergence): `CLOSURE_RS_PFI_EXTERNS=off` collects every reference in the
/// bundled externs instead of those that make a difference (`ReferenceMap::lacks_unused_externs`);
/// `=verify` does both and asserts that the calls get the same `SideEffectFlags`.
static PFI_EXTERNS_MODE: std::sync::LazyLock<PfiParallelMode> =
    std::sync::LazyLock::new(
        || match std::env::var("CLOSURE_RS_PFI_EXTERNS").as_deref() {
            Ok("off") => PfiParallelMode::Off,
            Ok("verify") => PfiParallelMode::Verify,
            _ => PfiParallelMode::On,
        },
    );

/// Rust-only (performance divergence): `CLOSURE_RS_PFI_PARALLEL=off` runs serial
/// `FunctionBodyAnalyzer` via `NodeTraversal`; `=verify` runs both and asserts identical
/// summaries, `all_function_calls`, and invocation `SideEffectFlags`.
static PFI_PARALLEL_MODE: std::sync::LazyLock<PfiParallelMode> =
    std::sync::LazyLock::new(
        || match std::env::var("CLOSURE_RS_PFI_PARALLEL").as_deref() {
            Ok("off") => PfiParallelMode::Off,
            Ok("verify") => PfiParallelMode::Verify,
            _ => PfiParallelMode::On,
        },
    );

const PFI_IIFE_CHUNK_STMTS: usize = 64;
const PFI_IIFE_CHUNK_CHARS: usize = 24_000;
const PFI_GLOBAL_CHUNK_STMTS: usize = 64;
const PFI_GLOBAL_CHUNK_CHARS: usize = 24_000;
const PFI_SCOPE_LINEAR_LIMIT: usize = 16;

fn collect_callable_leaves_readonly_ast(
    ast: &Ast,
    ast_analyzer: &AstAnalyzer,
    implicit_pure_fn: NodeId,
    use_types_for_local_optimization: bool,
    expr: NodeId,
    results: &mut Vec<NodeId>,
) -> Result<bool, ()> {
    match expr.get_token(ast) {
        Token::FUNCTION | Token::GETPROP | Token::OPTCHAIN_GETPROP | Token::NAME => {
            results.push(expr);
            Ok(true)
        }
        Token::SUPER => {
            let clazz = check_not_null!(NodeUtil::get_enclosing_class(ast, expr));
            let superclass = clazz.get_second_child(ast).unwrap();
            collect_callable_leaves_readonly_ast(
                ast,
                ast_analyzer,
                implicit_pure_fn,
                use_types_for_local_optimization,
                superclass,
                results,
            )
        }
        Token::CLASS => {
            let members = expr.get_last_child(ast);
            if let Some(members) = members
                && members.is_class_members(ast)
            {
                let mut member = members.get_first_child(ast);
                while let Some(m) = member {
                    let initializer = m.get_last_child(ast);
                    if let Some(initializer) = initializer
                        && NodeUtil::is_non_static_class_field_initializer(ast, initializer)
                    {
                        if use_types_for_local_optimization {
                            return Err(());
                        }
                        let mut cx = TypedAstAnalyzerContext {
                            ast,
                            type_registry: None,
                        };
                        if ast_analyzer.may_have_side_effects(&mut cx, initializer) {
                            return Ok(false);
                        }
                    }
                    member = m.get_next(ast);
                }
            }
            let ctor_def = NodeUtil::get_es6_class_constructor_member_function_def(ast, expr);
            if let Some(ctor_def) = ctor_def {
                let ctor = ctor_def.get_only_child(ast);
                collect_callable_leaves_readonly_ast(
                    ast,
                    ast_analyzer,
                    implicit_pure_fn,
                    use_types_for_local_optimization,
                    ctor,
                    results,
                )
            } else if expr.get_second_child(ast).unwrap().is_empty(ast) {
                results.push(implicit_pure_fn);
                Ok(true)
            } else {
                let superclass = expr.get_second_child(ast).unwrap();
                collect_callable_leaves_readonly_ast(
                    ast,
                    ast_analyzer,
                    implicit_pure_fn,
                    use_types_for_local_optimization,
                    superclass,
                    results,
                )
            }
        }
        Token::AND | Token::OR | Token::COALESCE => {
            let first = expr.get_first_child(ast).unwrap();
            let second = expr.get_second_child(ast).unwrap();
            Ok(collect_callable_leaves_readonly_ast(
                ast,
                ast_analyzer,
                implicit_pure_fn,
                use_types_for_local_optimization,
                first,
                results,
            )? && collect_callable_leaves_readonly_ast(
                ast,
                ast_analyzer,
                implicit_pure_fn,
                use_types_for_local_optimization,
                second,
                results,
            )?)
        }
        Token::COMMA | Token::ASSIGN => {
            let second = expr.get_second_child(ast).unwrap();
            collect_callable_leaves_readonly_ast(
                ast,
                ast_analyzer,
                implicit_pure_fn,
                use_types_for_local_optimization,
                second,
                results,
            )
        }
        Token::HOOK => {
            let second = expr.get_second_child(ast).unwrap();
            let third = expr.get_child_at_index(ast, 2).unwrap();
            Ok(collect_callable_leaves_readonly_ast(
                ast,
                ast_analyzer,
                implicit_pure_fn,
                use_types_for_local_optimization,
                second,
                results,
            )? && collect_callable_leaves_readonly_ast(
                ast,
                ast_analyzer,
                implicit_pure_fn,
                use_types_for_local_optimization,
                third,
                results,
            )?)
        }
        Token::NEW_TARGET | Token::THIS => Ok(false),
        _ => Ok(false),
    }
}

/// Variant of `collect_callable_leaves_readonly_ast` for parallel `mark_pure_function_calls`:
/// returns `Err(())` on `Token::CLASS` because checking class field initializers calls
/// `may_have_side_effects`, which can read `side_effect_flags` updated on preceding call sites.
fn collect_callable_leaves_readonly_ast_no_class(
    ast: &Ast,
    expr: NodeId,
    results: &mut Vec<NodeId>,
) -> Result<bool, ()> {
    match expr.get_token(ast) {
        Token::FUNCTION | Token::GETPROP | Token::OPTCHAIN_GETPROP | Token::NAME => {
            results.push(expr);
            Ok(true)
        }
        Token::SUPER => {
            let clazz = check_not_null!(NodeUtil::get_enclosing_class(ast, expr));
            let superclass = clazz.get_second_child(ast).unwrap();
            collect_callable_leaves_readonly_ast_no_class(ast, superclass, results)
        }
        Token::CLASS => Err(()),
        Token::AND | Token::OR | Token::COALESCE => {
            let first = expr.get_first_child(ast).unwrap();
            let second = expr.get_second_child(ast).unwrap();
            Ok(
                collect_callable_leaves_readonly_ast_no_class(ast, first, results)?
                    && collect_callable_leaves_readonly_ast_no_class(ast, second, results)?,
            )
        }
        Token::COMMA | Token::ASSIGN => {
            let second = expr.get_second_child(ast).unwrap();
            collect_callable_leaves_readonly_ast_no_class(ast, second, results)
        }
        Token::HOOK => {
            let second = expr.get_second_child(ast).unwrap();
            let third = expr.get_child_at_index(ast, 2).unwrap();
            Ok(
                collect_callable_leaves_readonly_ast_no_class(ast, second, results)?
                    && collect_callable_leaves_readonly_ast_no_class(ast, third, results)?,
            )
        }
        Token::NEW_TARGET | Token::THIS => Ok(false),
        _ => Ok(false),
    }
}
const PFI_ALL_FLAGS: i32 = AmbiguatedFunctionSummary::THROWS
    | AmbiguatedFunctionSummary::MUTATES_THIS
    | AmbiguatedFunctionSummary::MUTATES_ARGUMENTS
    | AmbiguatedFunctionSummary::MUTATES_GLOBAL_STATE;

#[inline]
fn pfi_name_bit(name: &JsString) -> u64 {
    let units = name.as_units();
    let mut h: u64 = 0x9e37_79b9_7f4a_7c15 ^ (units.len() as u64);
    if let Some(&first) = units.first() {
        h = h.wrapping_mul(0x517c_c1b7_2722_0a95) ^ u64::from(first);
    }
    if let Some(&last) = units.last() {
        h = h.wrapping_mul(0x517c_c1b7_2722_0a95) ^ u64::from(last);
    }
    1u64 << ((h >> 58) as u32)
}

const PFI_BLOOM32K_WORDS: usize = 512;

#[inline]
fn pfi_bloom32k_hashes(s: &JsString) -> (usize, u64, usize, u64) {
    let h1 = (s.hash_code() as u32).wrapping_mul(0x9e37_79b1);
    let h2 = h1.rotate_right(17).wrapping_mul(0x85eb_ca6b);
    (
        ((h1 >> 23) & 511) as usize,
        1u64 << ((h1 >> 17) & 63),
        ((h2 >> 23) & 511) as usize,
        1u64 << ((h2 >> 17) & 63),
    )
}

#[inline]
fn pfi_bloom32k_insert(bloom: &mut [u64; PFI_BLOOM32K_WORDS], s: &JsString) {
    let (w1, b1, w2, b2) = pfi_bloom32k_hashes(s);
    bloom[w1] |= b1;
    bloom[w2] |= b2;
}

#[inline]
fn pfi_bloom32k_contains(bloom: &[u64; PFI_BLOOM32K_WORDS], s: &JsString) -> bool {
    let (w1, b1, w2, b2) = pfi_bloom32k_hashes(s);
    (bloom[w1] & b1) != 0 && (bloom[w2] & b2) != 0
}

struct PfiShared<'a> {
    ast: &'a Ast,
    convention: &'a dyn CodingConvention,
    ast_analyzer: &'a AstAnalyzer,
    accessor_summary: Option<&'a AccessorSummary>,
    has_accessors: bool,
    accessor_bloom: Box<[u64; PFI_BLOOM32K_WORDS]>,
    assume_getters_are_pure: bool,
    use_types_for_local_optimization: bool,
    implicit_pure_fn: NodeId,
    unknown_function_summary: SummaryId,
    summaries_by_name: &'a LookupMap<JsString, SummaryId>,
    summaries_by_prop_name: &'a LookupMap<JsString, SummaryId>,
    summaries_for_fn: &'a LookupMap<NodeId, Vec<SummaryId>>,
    summary_already_global: Vec<bool>,
}

impl PfiShared<'_> {
    #[inline]
    fn get_property_kind(&self, name: &JsString) -> PropertyAccessKind {
        if self.assume_getters_are_pure
            || !self.has_accessors
            || !pfi_bloom32k_contains(&self.accessor_bloom, name)
        {
            PropertyAccessKind::NORMAL
        } else {
            self.accessor_summary
                .expect("accessor_summary required when !assume_getters_are_pure")
                .get_kind(name)
        }
    }

    #[inline]
    fn fn_already_global(&self, fn_node: NodeId) -> bool {
        self.summaries_for_fn.get(&fn_node).is_some_and(|list| {
            !list.is_empty() && list.iter().all(|s| self.summary_already_global[s.0])
        })
    }

    #[inline]
    fn lookup_summary_for_reference(&self, name_ref: NodeId) -> SummaryId {
        match name_ref.get_token(self.ast) {
            Token::NAME => self
                .summaries_by_name
                .get(name_ref.get_string_ref(self.ast))
                .copied()
                .unwrap_or(self.unknown_function_summary),
            Token::GETPROP | Token::OPTCHAIN_GETPROP => self
                .summaries_by_prop_name
                .get(name_ref.get_string_ref(self.ast))
                .copied()
                .unwrap_or(self.unknown_function_summary),
            _ => panic!(
                "Unexpected name reference: {}",
                name_ref.to_string(self.ast)
            ),
        }
    }
}

#[derive(Clone)]
struct PfiLocalVar {
    name: JsString,
    is_param: bool,
    is_catch: bool,
    is_from_destructuring: bool,
    param_index: i32,
}

struct PfiScopeFrame {
    var_start: usize,
    var_end: usize,
    is_function_block: bool,
    map: Option<LookupMap<JsString, usize>>,
}

#[derive(Clone, Copy)]
enum CalleeTarget {
    Summary(SummaryId),
    Function(NodeId),
}

struct FinishedCallEdge {
    invocation: NodeId,
    callee: CalleeTarget,
    callee_this_equals_caller_this: bool,
    propagate_throws: bool,
    arguments_match_parameters: bool,
    precomputed: PrecomputedCallLocality,
}

struct FinishedFunctionResult {
    function: NodeId,
    needs_anonymous_summary: bool,
    fallback: bool,
    direct_bitmask: i32,
    direct_mutated_param_mask: i64,
    direct_returns_non_local: bool,
    edges: Vec<FinishedCallEdge>,
}

struct PendingCall {
    invocation: NodeId,
    callee_start: usize,
    callee_len: usize,
    callee_this_equals_caller_this: bool,
    propagate_throws: bool,
    arguments_match_parameters: bool,
    receiver_always_local: bool,
    receiver_local_var: Option<usize>,
    args_always_non_local: bool,
    base_non_local_arg_mask: u64,
    arg_var_start: usize,
    arg_var_len: usize,
}

struct IifeDeferredCall {
    invocation: NodeId,
    callees: Vec<CalleeTarget>,
    callee_this_equals_caller_this: bool,
    propagate_throws: bool,
    arguments_match_parameters: bool,
    receiver_always_local: bool,
    receiver_header_var: Option<usize>,
    args_always_non_local: bool,
    base_non_local_arg_mask: u64,
    arg_header_vars: Vec<(u32, usize)>,
}

struct IifePfiHeader {
    /// Enclosing top-level statement, used if any chunk of this IIFE falls back serially.
    stmt_node: NodeId,
    fn_node: NodeId,
    call_node: NodeId,
    /// Nodes inside `stmt_node` visited in post-order before `fn_node` (e.g. `assign_lhs`, UMD
    /// callee and preceding arguments).
    pre_nodes: Vec<NodeId>,
    /// Nodes inside `stmt_node` visited in post-order after `fn_node` (e.g. trailing call args).
    post_nodes: Vec<NodeId>,
    needs_anonymous_summary: bool,
    skip_body_analysis: bool,
    vars: Vec<PfiLocalVar>,
    scope0_end: usize,
    scope1_end: usize,
    scope0_map: Option<LookupMap<JsString, usize>>,
    scope1_map: Option<LookupMap<JsString, usize>>,
    name_mask: u64,
}

enum PfiWorkUnit {
    WholeNode {
        node: NodeId,
        weight: u32,
    },
    GlobalChunk {
        first: NodeId,
        count: usize,
        weight: u32,
    },
    IifePre {
        header_idx: usize,
        weight: u32,
    },
    IifeBodyChunk {
        header_idx: usize,
        first: NodeId,
        count: usize,
        weight: u32,
    },
    IifePost {
        header_idx: usize,
        weight: u32,
    },
}

impl PfiWorkUnit {
    #[inline]
    fn weight(&self) -> u32 {
        match *self {
            PfiWorkUnit::WholeNode { weight, .. }
            | PfiWorkUnit::GlobalChunk { weight, .. }
            | PfiWorkUnit::IifePre { weight, .. }
            | PfiWorkUnit::IifeBodyChunk { weight, .. }
            | PfiWorkUnit::IifePost { weight, .. } => weight,
        }
    }
}

struct PfiUnitOutput {
    unit_idx: usize,
    results: Vec<FinishedFunctionResult>,
    all_function_calls: Vec<NodeId>,
    /// Populated only for `IifeBodyChunk` when `!header.skip_body_analysis`.
    iife_direct_bitmask: i32,
    iife_direct_mutated_param_mask: i64,
    iife_direct_returns_non_local: bool,
    iife_header_skiplisted: Vec<usize>,
    iife_header_tainted: Vec<usize>,
    iife_deferred_calls: Vec<IifeDeferredCall>,
}

struct PfiFnFrame {
    is_arrow: bool,
    /// Non-zero only for the synthetic bottom frame of an `IifeBodyChunk`.
    iife_header_var_len: usize,
    scope_base: usize,
    catch_depth: i32,
    name_mask: u64,
    direct_bitmask: i32,
    direct_mutated_param_mask: i64,
    direct_returns_non_local: bool,
    hit_global_mutation: bool,
}

struct PfiWorker<'a> {
    shared: &'a PfiShared<'a>,
    iife_header: Option<&'a IifePfiHeader>,
    fn_stack: Vec<PfiFnFrame>,
    scopes: Vec<PfiScopeFrame>,
    vars: Vec<PfiLocalVar>,
    skiplisted: Vec<bool>,
    tainted: Vec<bool>,
    header_skiplisted: Vec<bool>,
    header_tainted: Vec<bool>,
    pending_calls: Vec<PendingCall>,
    pending_callees: Vec<CalleeTarget>,
    pending_arg_vars: Vec<(u32, usize)>,
    results: Vec<FinishedFunctionResult>,
    all_function_calls: Vec<NodeId>,
}

impl<'a> PfiWorker<'a> {
    fn new(shared: &'a PfiShared<'a>, iife_header: Option<&'a IifePfiHeader>) -> Self {
        let header_len = iife_header.map_or(0, |h| h.vars.len());
        Self {
            shared,
            iife_header,
            fn_stack: Vec::with_capacity(8),
            scopes: Vec::with_capacity(16),
            vars: Vec::with_capacity(64),
            skiplisted: Vec::with_capacity(64),
            tainted: Vec::with_capacity(64),
            header_skiplisted: vec![false; header_len],
            header_tainted: vec![false; header_len],
            pending_calls: Vec::with_capacity(32),
            pending_callees: Vec::with_capacity(32),
            pending_arg_vars: Vec::with_capacity(32),
            results: Vec::new(),
            all_function_calls: Vec::new(),
        }
    }

    fn reset(&mut self, iife_header: Option<&'a IifePfiHeader>) {
        self.iife_header = iife_header;
        self.fn_stack.clear();
        self.scopes.clear();
        self.vars.clear();
        self.skiplisted.clear();
        self.tainted.clear();
        let header_len = iife_header.map_or(0, |h| h.vars.len());
        self.header_skiplisted.clear();
        self.header_skiplisted.resize(header_len, false);
        self.header_tainted.clear();
        self.header_tainted.resize(header_len, false);
        self.pending_calls.clear();
        self.pending_callees.clear();
        self.pending_arg_vars.clear();
        self.results.clear();
        self.all_function_calls.clear();
    }

    #[inline]
    fn ast(&self) -> &'a Ast {
        self.shared.ast
    }

    #[inline]
    fn traversal_creates_block_scope_for_token(
        ast: &Ast,
        n: NodeId,
        token: Token,
    ) -> Result<bool, ()> {
        Ok(match token {
            Token::BLOCK => {
                if n.is_synthetic_block(ast) {
                    return Err(());
                }
                n.get_parent(ast)
                    .is_some_and(|p| !NodeUtil::is_switch_case(ast, p) && !p.is_catch(ast))
            }
            Token::FOR
            | Token::FOR_IN
            | Token::FOR_OF
            | Token::FOR_AWAIT_OF
            | Token::SWITCH_BODY => true,
            _ => false,
        })
    }

    #[inline]
    fn is_try_block_with_catch(&self, block_node: NodeId) -> bool {
        let ast = self.ast();
        let Some(parent) = block_node.get_parent(ast) else {
            return false;
        };
        if !parent.is_try(ast) || !block_node.is_first_child_of(ast, Some(parent)) {
            return false;
        }
        block_node
            .get_next(ast)
            .unwrap()
            .get_first_child(ast)
            .is_some()
    }

    /// Exact post-order invocation collector matching `NodeTraversal` (including `CLASS` and
    /// `CLASS_MEMBERS` child ordering).
    fn collect_calls_only(&mut self, n: NodeId) {
        let ast = self.ast();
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
            Token::NAME => {
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    self.collect_calls_only(c);
                    child = c.get_next(ast);
                }
                return;
            }
            Token::CLASS => {
                let class_name = n.get_first_child(ast).unwrap();
                let extends_clause = class_name.get_next(ast).unwrap();
                let body = extends_clause.get_next(ast).unwrap();
                self.collect_calls_only(extends_clause);
                self.collect_calls_only(class_name);
                self.collect_calls_only_class_members(body);
                return;
            }
            Token::CLASS_MEMBERS => {
                self.collect_calls_only_class_members(n);
                return;
            }
            _ => {
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    self.collect_calls_only(c);
                    child = c.get_next(ast);
                }
            }
        }
        if matches!(
            token,
            Token::CALL | Token::OPTCHAIN_CALL | Token::NEW | Token::TAGGED_TEMPLATELIT
        ) {
            self.all_function_calls.push(n);
        }
    }

    fn collect_calls_only_class_members(&mut self, n: NodeId) {
        let ast = self.ast();
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            if c.is_computed_prop(ast) || c.is_computed_field_def(ast) {
                self.collect_calls_only(c.get_first_child(ast).unwrap());
            }
            child = c.get_next(ast);
        }
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            match c.get_token(ast) {
                Token::COMPUTED_PROP => {
                    self.collect_calls_only(c.get_last_child(ast).unwrap());
                }
                Token::COMPUTED_FIELD_DEF => {
                    if c.has_two_children(ast) {
                        self.collect_calls_only(c.get_last_child(ast).unwrap());
                    }
                }
                Token::MEMBER_FIELD_DEF => {
                    if let Some(first) = c.get_first_child(ast) {
                        self.collect_calls_only(first);
                    }
                }
                _ => self.collect_calls_only(c),
            }
            child = c.get_next(ast);
        }
    }

    fn walk_global_node(&mut self, n: NodeId) {
        let ast = self.ast();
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
            Token::NAME => {
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    self.walk_global_node(c);
                    child = c.get_next(ast);
                }
                return;
            }
            Token::FUNCTION => {
                self.walk_function(n);
                return;
            }
            Token::CLASS => {
                let class_name = n.get_first_child(ast).unwrap();
                let extends_clause = class_name.get_next(ast).unwrap();
                let body = extends_clause.get_next(ast).unwrap();
                self.walk_global_node(extends_clause);
                self.walk_global_node(class_name);
                self.walk_global_class_members(body);
                return;
            }
            Token::CLASS_MEMBERS => {
                self.walk_global_class_members(n);
                return;
            }
            _ => {}
        }
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            self.walk_global_node(c);
            child = c.get_next(ast);
        }
        if matches!(
            token,
            Token::CALL | Token::OPTCHAIN_CALL | Token::NEW | Token::TAGGED_TEMPLATELIT
        ) {
            self.all_function_calls.push(n);
        }
    }

    fn walk_global_class_members(&mut self, n: NodeId) {
        let ast = self.ast();
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            if c.is_computed_prop(ast) || c.is_computed_field_def(ast) {
                self.walk_global_node(c.get_first_child(ast).unwrap());
            }
            child = c.get_next(ast);
        }
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            match c.get_token(ast) {
                Token::COMPUTED_PROP => {
                    self.walk_global_node(c.get_last_child(ast).unwrap());
                }
                Token::COMPUTED_FIELD_DEF => {
                    if c.has_two_children(ast) {
                        self.walk_global_node(c.get_last_child(ast).unwrap());
                    }
                }
                Token::MEMBER_FIELD_DEF => {
                    if let Some(first) = c.get_first_child(ast) {
                        self.walk_global_node(first);
                    }
                }
                _ => self.walk_global_node(c),
            }
            child = c.get_next(ast);
        }
    }

    fn walk_function(&mut self, fn_node: NodeId) {
        let ast = self.ast();
        let is_artificially_pure =
            NodeUtil::get_best_jsdoc_info(ast, fn_node).is_some_and(|j| j.is_no_side_effects());
        let needs_anonymous_summary = !self.shared.summaries_for_fn.contains_key(&fn_node);
        let skip_body_analysis = is_artificially_pure
            || (!needs_anonymous_summary && self.shared.fn_already_global(fn_node));

        let fn_res_idx = self.results.len();
        self.results.push(FinishedFunctionResult {
            function: fn_node,
            needs_anonymous_summary,
            fallback: false,
            direct_bitmask: 0,
            direct_mutated_param_mask: 0,
            direct_returns_non_local: false,
            edges: Vec::new(),
        });

        let calls_start = self.all_function_calls.len();
        let scope_base = self.scopes.len();
        let var_base = self.vars.len();
        let pending_call_base = self.pending_calls.len();
        let pending_callee_base = self.pending_callees.len();
        let pending_arg_var_base = self.pending_arg_vars.len();

        let fn_name = fn_node.get_first_child(ast).unwrap();
        let params = fn_name.get_next(ast).unwrap();
        let body = params.get_next(ast).unwrap();

        if skip_body_analysis {
            // Still traverse params and body to collect `all_function_calls` and analyze nested
            // functions (which do not inherit artificial purity or global-mutation status).
            self.fn_stack.push(PfiFnFrame {
                is_arrow: fn_node.is_arrow_function(ast),
                iife_header_var_len: 0,
                scope_base,
                catch_depth: 0,
                name_mask: 0,
                direct_bitmask: 0,
                direct_mutated_param_mask: 0,
                direct_returns_non_local: false,
                hit_global_mutation: false,
            });
            let _ = self.walk_skip_node(params);
            let _ = self.walk_skip_node(body);
            self.fn_stack.pop();
            return;
        }

        self.fn_stack.push(PfiFnFrame {
            is_arrow: fn_node.is_arrow_function(ast),
            iife_header_var_len: 0,
            scope_base,
            catch_depth: 0,
            name_mask: 0,
            direct_bitmask: 0,
            direct_mutated_param_mask: 0,
            direct_returns_non_local: false,
            hit_global_mutation: false,
        });

        let res = self.analyze_fn_body(fn_node, fn_name, params, body);
        let frame = self.fn_stack.pop().unwrap();

        match res {
            Ok(()) => {
                let mut direct_bitmask = frame.direct_bitmask;
                let mut direct_mutated_param_mask = frame.direct_mutated_param_mask;
                let mut hit_global = frame.hit_global_mutation;

                if !hit_global {
                    // Finalize deferred local variable modifications (`exit_scope`).
                    for idx in var_base..self.vars.len() {
                        if !self.tainted[idx] {
                            continue;
                        }
                        let v = &self.vars[idx];
                        let is_skip = self.skiplisted[idx];
                        if v.is_param && !v.is_from_destructuring && !is_skip {
                            let param_bit: i64 = if v.param_index < i64::BITS as i32 {
                                1i64 << v.param_index
                            } else {
                                !0
                            };
                            direct_mutated_param_mask |= param_bit;
                            direct_bitmask |= AmbiguatedFunctionSummary::MUTATES_ARGUMENTS;
                        } else if is_skip || v.is_param || v.is_catch {
                            direct_bitmask |= PFI_ALL_FLAGS;
                            direct_mutated_param_mask = !0;
                            hit_global = true;
                            break;
                        }
                    }
                }

                let mut edges = Vec::new();
                if !hit_global && pending_call_base < self.pending_calls.len() {
                    edges.reserve(self.pending_callees.len() - pending_callee_base);
                    for pc in &self.pending_calls[pending_call_base..] {
                        let receiver_is_local = pc.receiver_always_local
                            || pc.receiver_local_var.is_some_and(|v| !self.skiplisted[v]);
                        let mut args_always_non_local = pc.args_always_non_local;
                        let mut non_local_arg_mask = pc.base_non_local_arg_mask;
                        if !args_always_non_local {
                            for &(arg_idx, var_idx) in &self.pending_arg_vars
                                [pc.arg_var_start..pc.arg_var_start + pc.arg_var_len]
                            {
                                if self.skiplisted[var_idx] {
                                    if arg_idx >= 64 {
                                        args_always_non_local = true;
                                        break;
                                    }
                                    non_local_arg_mask |= 1u64 << arg_idx;
                                }
                            }
                        }
                        let precomputed = PrecomputedCallLocality {
                            non_local_arg_mask,
                            args_always_non_local,
                            receiver_is_local,
                        };
                        for &callee in
                            &self.pending_callees[pc.callee_start..pc.callee_start + pc.callee_len]
                        {
                            edges.push(FinishedCallEdge {
                                invocation: pc.invocation,
                                callee,
                                callee_this_equals_caller_this: pc.callee_this_equals_caller_this,
                                propagate_throws: pc.propagate_throws,
                                arguments_match_parameters: pc.arguments_match_parameters,
                                precomputed,
                            });
                        }
                    }
                }

                let slot = &mut self.results[fn_res_idx];
                slot.direct_bitmask = direct_bitmask;
                slot.direct_mutated_param_mask = direct_mutated_param_mask;
                slot.direct_returns_non_local = frame.direct_returns_non_local;
                slot.edges = edges;
            }
            Err(()) => {
                // Fall back just this single function to serial `FunctionBodyAnalyzer`.
                // Discard any nested function results inside this function and collect its
                // exact post-order `all_function_calls` so the caller stays unaffected.
                self.results.truncate(fn_res_idx);
                self.results.push(FinishedFunctionResult {
                    function: fn_node,
                    needs_anonymous_summary,
                    fallback: true,
                    direct_bitmask: 0,
                    direct_mutated_param_mask: 0,
                    direct_returns_non_local: false,
                    edges: Vec::new(),
                });
                self.all_function_calls.truncate(calls_start);
                self.collect_calls_only(fn_node);
            }
        }

        // Restore flat worker buffers.
        self.scopes.truncate(scope_base);
        self.vars.truncate(var_base);
        self.skiplisted.truncate(var_base);
        self.tainted.truncate(var_base);
        self.pending_calls.truncate(pending_call_base);
        self.pending_callees.truncate(pending_callee_base);
        self.pending_arg_vars.truncate(pending_arg_var_base);
    }

    fn walk_skip_node(&mut self, n: NodeId) -> Result<(), ()> {
        let ast = self.ast();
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
            | Token::DEBUGGER => return Ok(()),
            Token::NAME => {
                if let Some(mut c) = n.get_first_child(ast) {
                    loop {
                        self.walk_skip_node(c)?;
                        let Some(next) = c.get_next(ast) else {
                            break;
                        };
                        c = next;
                    }
                }
                return Ok(());
            }
            Token::GETPROP | Token::OPTCHAIN_GETPROP => {
                if let Some(c) = n.get_first_child(ast) {
                    self.walk_skip_node(c)?;
                }
                return Ok(());
            }
            Token::FUNCTION => {
                self.walk_function(n);
                return Ok(());
            }
            Token::CLASS => {
                let class_name = n.get_first_child(ast).unwrap();
                let extends_clause = class_name.get_next(ast).unwrap();
                let body = extends_clause.get_next(ast).unwrap();
                self.walk_skip_node(extends_clause)?;
                self.walk_skip_node(class_name)?;
                self.walk_skip_class_members(body)?;
                return Ok(());
            }
            Token::CLASS_MEMBERS => {
                self.walk_skip_class_members(n)?;
                return Ok(());
            }
            _ => {}
        }
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            self.walk_skip_node(c)?;
            child = c.get_next(ast);
        }
        if matches!(
            token,
            Token::CALL | Token::OPTCHAIN_CALL | Token::NEW | Token::TAGGED_TEMPLATELIT
        ) {
            self.all_function_calls.push(n);
        }
        Ok(())
    }

    fn walk_skip_class_members(&mut self, n: NodeId) -> Result<(), ()> {
        let ast = self.ast();
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            if c.is_computed_prop(ast) || c.is_computed_field_def(ast) {
                self.walk_skip_node(c.get_first_child(ast).unwrap())?;
            }
            child = c.get_next(ast);
        }
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            match c.get_token(ast) {
                Token::COMPUTED_PROP => {
                    self.walk_skip_node(c.get_last_child(ast).unwrap())?;
                }
                Token::COMPUTED_FIELD_DEF => {
                    if c.has_two_children(ast) {
                        self.walk_skip_node(c.get_last_child(ast).unwrap())?;
                    }
                }
                Token::MEMBER_FIELD_DEF => {
                    if let Some(first) = c.get_first_child(ast) {
                        self.walk_skip_node(first)?;
                    }
                }
                _ => self.walk_skip_node(c)?,
            }
            child = c.get_next(ast);
        }
        Ok(())
    }

    fn analyze_fn_body(
        &mut self,
        fn_node: NodeId,
        fn_name: NodeId,
        params: NodeId,
        body: NodeId,
    ) -> Result<(), ()> {
        let ast = self.ast();
        // Push function scope (scope 0): parameters + named function expression name.
        let s0 = self.push_empty_scope(false);
        if !params.is_param_list(ast) {
            return Err(());
        }
        self.declare_lhs(s0, params)?;
        if !fn_name.get_string_ref(ast).is_empty() && NodeUtil::is_function_expression(ast, fn_node)
        {
            self.declare_var(s0, fn_name)?;
        }

        // Walk params (may contain default values / destructuring expressions).
        self.walk_fn_node(params)?;
        // Walk body (if BLOCK, `walk_fn_node` enters the function block scope).
        self.walk_fn_node(body)?;
        Ok(())
    }

    fn push_empty_scope(&mut self, is_function_block: bool) -> usize {
        let var_start = self.vars.len();
        self.scopes.push(PfiScopeFrame {
            var_start,
            var_end: var_start,
            is_function_block,
            map: None,
        });
        self.scopes.len() - 1
    }

    fn scope_has_name(&self, scope_idx: usize, name: &JsString) -> bool {
        let sc = &self.scopes[scope_idx];
        if let Some(map) = &sc.map {
            map.contains_key(name)
        } else {
            self.vars[sc.var_start..sc.var_end]
                .iter()
                .any(|v| &v.name == name)
        }
    }

    fn scope_has_param(&self, scope_idx: usize, name: &JsString) -> bool {
        let sc = &self.scopes[scope_idx];
        if let Some(map) = &sc.map {
            map.get(name).is_some_and(|&i| self.vars[i].is_param)
        } else {
            self.vars[sc.var_start..sc.var_end]
                .iter()
                .any(|v| &v.name == name && v.is_param)
        }
    }

    fn declare_lhs(&mut self, scope_idx: usize, n: NodeId) -> Result<(), ()> {
        let ast = self.ast();
        if n.has_one_child(ast)
            && let Some(first) = n.get_first_child(ast)
            && first.is_name(ast)
        {
            return self.declare_var(scope_idx, first);
        }
        // Fast path for plain `PARAM_LIST(NAME, NAME, ...)` without allocating a `Vec`.
        if n.is_param_list(ast) {
            let mut all_plain = true;
            let mut c = n.get_first_child(ast);
            while let Some(ch) = c {
                if !ch.is_name(ast) {
                    all_plain = false;
                    break;
                }
                c = ch.get_next(ast);
            }
            if all_plain {
                let mut c = n.get_first_child(ast);
                while let Some(ch) = c {
                    self.declare_var(scope_idx, ch)?;
                    c = ch.get_next(ast);
                }
                return Ok(());
            }
        }
        let mut lhs_nodes = Vec::new();
        NodeUtil::visit_lhs_nodes_in_node_readonly(ast, n, &mut |lhs| lhs_nodes.push(lhs));
        for lhs in lhs_nodes {
            self.declare_var(scope_idx, lhs)?;
        }
        Ok(())
    }

    fn declare_var(&mut self, scope_idx: usize, name_node: NodeId) -> Result<(), ()> {
        let ast = self.ast();
        if !name_node.is_name(ast) {
            return Err(());
        }
        let name_ref = name_node.get_string_ref(ast);
        if ImplicitVar::of(name_ref).is_some() {
            return Err(());
        }
        if self.scope_has_name(scope_idx, name_ref) {
            return Ok(());
        }
        // `SyntacticScopeCreator.ScopeScanner#isShadowingAllowed`: a var in the function block
        // scope with the same name as a parameter redeclares the parameter instead of adding a
        // new variable.
        let fn_scope_base = self.fn_stack.last().unwrap().scope_base;
        if self.scopes[scope_idx].is_function_block && self.scope_has_param(fn_scope_base, name_ref)
        {
            return Ok(());
        }
        let decl_type = pfi_declaration_type(ast, name_node).ok_or(())?;
        let is_param = decl_type == Token::PARAM_LIST;
        let is_catch = decl_type == Token::CATCH;
        let is_from_destructuring = is_param && NodeUtil::is_lhs_by_destructuring(ast, name_node);
        let param_index = if is_param && !is_from_destructuring {
            let is_default_param = name_node.get_parent(ast).is_some_and(|p| {
                p.is_default_value(ast)
                    && p.get_first_child(ast) == Some(name_node)
                    && p.get_parent(ast).is_some_and(|gp| gp.is_param_list(ast))
            });
            let node = if is_default_param {
                name_node.get_parent(ast).unwrap()
            } else {
                name_node
            };
            node.get_parent(ast).unwrap().get_index_of_child(ast, node)
        } else {
            -1
        };

        let name = name_ref.clone();
        let bit = pfi_name_bit(&name);
        let var_idx = self.vars.len();
        self.vars.push(PfiLocalVar {
            name: name.clone(),
            is_param,
            is_catch,
            is_from_destructuring,
            param_index,
        });
        self.skiplisted.push(false);
        self.tainted.push(false);
        self.fn_stack.last_mut().unwrap().name_mask |= bit;

        let sc = &mut self.scopes[scope_idx];
        sc.var_end = self.vars.len();
        if let Some(map) = &mut sc.map {
            map.insert(name, var_idx);
        } else if sc.var_end - sc.var_start > PFI_SCOPE_LINEAR_LIMIT {
            let mut map = LookupMap::with_capacity((sc.var_end - sc.var_start) * 2);
            for (i, var) in self.vars[sc.var_start..sc.var_end].iter().enumerate() {
                map.insert(var.name.clone(), sc.var_start + i);
            }
            sc.map = Some(map);
        }
        Ok(())
    }

    fn scan_vars(
        &mut self,
        n: NodeId,
        hoist_scope: Option<usize>,
        block_scope: Option<usize>,
        block_root: NodeId,
    ) -> Result<(), ()> {
        let ast = self.ast();
        match n.get_token(ast) {
            Token::EXPR_RESULT
            | Token::RETURN
            | Token::THROW
            | Token::BREAK
            | Token::CONTINUE
            | Token::EMPTY
            | Token::DEBUGGER => return Ok(()),
            Token::VAR => {
                if let Some(hs) = hoist_scope {
                    self.declare_lhs(hs, n)?;
                }
                return Ok(());
            }
            Token::LET | Token::CONST => {
                if let Some(bs) = block_scope {
                    self.declare_lhs(bs, n)?;
                }
                return Ok(());
            }
            Token::IMPORT | Token::EXPORT | Token::SCRIPT | Token::MODULE_BODY | Token::CLASS => {
                return Err(());
            }
            Token::FUNCTION => {
                if NodeUtil::is_function_expression(ast, n) || block_scope.is_none() {
                    return Ok(());
                }
                let fn_name = n.get_first_child(ast).ok_or(())?;
                if fn_name.get_string_ref(ast).is_empty() {
                    return Ok(());
                }
                return self.declare_var(block_scope.unwrap(), fn_name);
            }
            Token::CATCH => {
                if !n.has_two_children(ast) {
                    return Err(());
                }
                if let Some(bs) = block_scope {
                    self.declare_lhs(bs, n)?;
                }
                let block = n.get_second_child(ast).ok_or(())?;
                return self.scan_vars(block, hoist_scope, block_scope, block_root);
            }
            _ => {}
        }

        let is_block_start = block_scope.is_some() && n == block_root;
        let entering_new_block = !is_block_start && NodeUtil::creates_block_scope(ast, n);
        if entering_new_block && hoist_scope.is_none() {
            return Ok(());
        }
        if NodeUtil::is_shallow_statement_tree(ast, Some(n)) {
            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                if entering_new_block {
                    self.scan_vars(c, hoist_scope, None, block_root)?;
                } else {
                    self.scan_vars(c, hoist_scope, block_scope, block_root)?;
                }
                child = c.get_next(ast);
            }
        }
        Ok(())
    }

    /// Resolves `name_node` in the current function's scopes.
    /// Returns:
    /// - `Err(())` if `name` is an `ImplicitVar` (falls back to serial).
    /// - `Ok(Some(idx))` where:
    ///   - For an `IifeBodyChunk` bottom frame (`iife_header_var_len > 0`):
    ///     `idx < iife_header_var_len` indexes into `iife_header.vars`, and
    ///     `idx >= iife_header_var_len` indexes into `self.vars[idx - iife_header_var_len]`.
    ///   - For a regular function frame (`iife_header_var_len == 0`):
    ///     `idx` indexes directly into `self.vars[idx]`.
    /// - `Ok(None)` if not declared in the current function's container scope.
    fn resolve_local_var(&self, name_node: NodeId) -> Result<Option<usize>, ()> {
        let ast = self.ast();
        let name = name_node.get_string_ref(ast);
        if ImplicitVar::of(name).is_some() {
            return Err(());
        }
        let frame = self.fn_stack.last().unwrap();
        if (frame.name_mask & pfi_name_bit(name)) == 0 {
            return Ok(None);
        }
        let offset = frame.iife_header_var_len;
        for sc in self.scopes[frame.scope_base..].iter().rev() {
            if let Some(map) = &sc.map {
                if let Some(&idx) = map.get(name) {
                    return Ok(Some(offset + idx));
                }
            } else {
                for (i, var) in self.vars[sc.var_start..sc.var_end].iter().enumerate() {
                    if &var.name == name {
                        return Ok(Some(offset + sc.var_start + i));
                    }
                }
            }
        }
        if offset > 0
            && let Some(header) = self.iife_header
        {
            // Check header scope 1 (function block), then header scope 0 (params).
            if let Some(map) = &header.scope1_map {
                if let Some(&idx) = map.get(name) {
                    return Ok(Some(idx));
                }
            } else {
                for (i, var) in header.vars[header.scope0_end..header.scope1_end]
                    .iter()
                    .enumerate()
                {
                    if &var.name == name {
                        return Ok(Some(header.scope0_end + i));
                    }
                }
            }
            if let Some(map) = &header.scope0_map {
                if let Some(&idx) = map.get(name) {
                    return Ok(Some(idx));
                }
            } else {
                for (i, var) in header.vars[..header.scope0_end].iter().enumerate() {
                    if &var.name == name {
                        return Ok(Some(i));
                    }
                }
            }
        }
        Ok(None)
    }

    #[inline]
    fn var_is_param_or_catch(&self, var_idx: usize) -> bool {
        let offset = self.fn_stack.last().unwrap().iife_header_var_len;
        if var_idx < offset {
            let v = &self.iife_header.unwrap().vars[var_idx];
            v.is_param || v.is_catch
        } else {
            let v = &self.vars[var_idx - offset];
            v.is_param || v.is_catch
        }
    }

    #[inline]
    fn mark_skiplisted(&mut self, var_idx: usize) {
        let offset = self.fn_stack.last().unwrap().iife_header_var_len;
        if var_idx < offset {
            self.header_skiplisted[var_idx] = true;
        } else {
            self.skiplisted[var_idx - offset] = true;
        }
    }

    #[inline]
    fn mark_tainted(&mut self, var_idx: usize) {
        let offset = self.fn_stack.last().unwrap().iife_header_var_len;
        if var_idx < offset {
            self.header_tainted[var_idx] = true;
        } else {
            self.tainted[var_idx - offset] = true;
        }
    }

    #[inline]
    fn set_global_mutation(&mut self) {
        let frame = self.fn_stack.last_mut().unwrap();
        frame.direct_bitmask |= PFI_ALL_FLAGS;
        frame.direct_mutated_param_mask = !0;
        frame.hit_global_mutation = true;
    }

    fn walk_fn_node(&mut self, n: NodeId) -> Result<(), ()> {
        let ast = self.ast();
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
            | Token::DEBUGGER => return Ok(()),
            Token::NAME => {
                let Some(value) = n.get_first_child(ast) else {
                    return Ok(());
                };
                let mut child = Some(value);
                while let Some(c) = child {
                    self.walk_fn_node(c)?;
                    child = c.get_next(ast);
                }
                if !self.fn_stack.last().unwrap().hit_global_mutation
                    && NodeUtil::is_name_declaration(ast, n.get_parent(ast))
                    && !NodeUtil::evaluates_to_local_value(ast, value)
                    && let Some(var_idx) = self.resolve_local_var(n)?
                {
                    self.mark_skiplisted(var_idx);
                }
                return Ok(());
            }
            Token::GETPROP | Token::OPTCHAIN_GETPROP => {
                if let Some(c) = n.get_first_child(ast) {
                    self.walk_fn_node(c)?;
                }
                if !self.fn_stack.last().unwrap().hit_global_mutation
                    && self
                        .shared
                        .get_property_kind(n.get_string_ref(ast))
                        .has_getter_or_setter()
                {
                    self.set_global_mutation();
                }
                return Ok(());
            }
            Token::FUNCTION => {
                self.walk_function(n);
                return Ok(());
            }
            Token::CLASS => {
                if self.fn_stack.last().unwrap().hit_global_mutation {
                    return self.walk_skip_node(n);
                }
                return Err(());
            }
            Token::RETURN => {
                if let Some(return_value) = n.get_first_child(ast) {
                    if self.fn_stack.last().unwrap().hit_global_mutation {
                        self.walk_skip_node(return_value)?;
                    } else {
                        self.walk_fn_node(return_value)?;
                        if !self.fn_stack.last().unwrap().hit_global_mutation
                            && !self.fn_stack.last().unwrap().direct_returns_non_local
                            && !return_value.is_this(ast)
                            && !NodeUtil::evaluates_to_local_value(ast, return_value)
                        {
                            self.fn_stack.last_mut().unwrap().direct_returns_non_local = true;
                        }
                    }
                }
                return Ok(());
            }
            Token::EXPR_RESULT
            | Token::IF
            | Token::WHILE
            | Token::DO
            | Token::LABEL
            | Token::TRY
            | Token::COMMA
            | Token::HOOK
            | Token::AND
            | Token::OR
            | Token::COALESCE
            | Token::ADD
            | Token::SUB
            | Token::MUL
            | Token::DIV
            | Token::MOD
            | Token::EXPONENT
            | Token::EQ
            | Token::NE
            | Token::SHEQ
            | Token::SHNE
            | Token::LT
            | Token::LE
            | Token::GT
            | Token::GE
            | Token::NOT
            | Token::NEG
            | Token::POS
            | Token::BITNOT
            | Token::BITAND
            | Token::BITOR
            | Token::BITXOR
            | Token::LSH
            | Token::RSH
            | Token::URSH
            | Token::TYPEOF
            | Token::VOID
            | Token::INSTANCEOF
            | Token::IN
            | Token::ARRAYLIT
            | Token::OBJECTLIT
            | Token::GETELEM
            | Token::OPTCHAIN_GETELEM
            | Token::PARAM_LIST
            | Token::CASE
            | Token::DEFAULT_CASE
            | Token::SWITCH
            | Token::VAR
            | Token::LET
            | Token::CONST => {
                let mut child = n.get_first_child(ast);
                if self.fn_stack.last().unwrap().hit_global_mutation {
                    while let Some(c) = child {
                        self.walk_skip_node(c)?;
                        child = c.get_next(ast);
                    }
                } else {
                    while let Some(c) = child {
                        self.walk_fn_node(c)?;
                        child = c.get_next(ast);
                    }
                }
                return Ok(());
            }
            _ => {}
        }

        if self.fn_stack.last().unwrap().hit_global_mutation {
            return self.walk_skip_node(n);
        }

        let is_try_block = token == Token::BLOCK && self.is_try_block_with_catch(n);
        if is_try_block {
            self.fn_stack.last_mut().unwrap().catch_depth += 1;
        }

        let creates_scope = Self::traversal_creates_block_scope_for_token(ast, n, token)?;
        let pushed_scope = if creates_scope {
            let is_fn_block = token == Token::BLOCK && NodeUtil::is_function_block(ast, n);
            let sc_idx = self.push_empty_scope(is_fn_block);
            let hoist = is_fn_block.then_some(sc_idx);
            self.scan_vars(n, hoist, Some(sc_idx), n)?;
            Some(sc_idx)
        } else {
            None
        };

        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            self.walk_fn_node(c)?;
            child = c.get_next(ast);
        }

        if let Some(sc_idx) = pushed_scope {
            // Match `NodeTraversal::traverse_branch`: pop the block scope (including `FOR_IN` /
            // `FOR_OF` / `FOR_AWAIT_OF`) BEFORE calling `visit(n)`. Keep block-scope vars in
            // `self.vars` until function/chunk exit so any `PendingCall` indices stay valid.
            debug_assert_eq!(sc_idx, self.scopes.len() - 1);
            self.scopes.pop();
        }

        if is_try_block {
            self.fn_stack.last_mut().unwrap().catch_depth -= 1;
        }

        if matches!(
            token,
            Token::CALL | Token::OPTCHAIN_CALL | Token::NEW | Token::TAGGED_TEMPLATELIT
        ) {
            self.all_function_calls.push(n);
        }

        if !self.fn_stack.last().unwrap().hit_global_mutation {
            self.visit_node_in_fn(n, token)?;
        }
        Ok(())
    }

    fn visit_node_in_fn(&mut self, node: NodeId, token: Token) -> Result<(), ()> {
        let ast = self.ast();
        match token {
            Token::ASSIGN => {
                let lhs = node.get_first_child(ast).unwrap();
                if matches!(
                    lhs.get_token(ast),
                    Token::NAME | Token::GETPROP | Token::GETELEM
                ) {
                    self.visit_lhs_node_in_fn(
                        lhs,
                        PureFunctionIdentifier::FIND_RHS_AND_CHECK_FOR_LOCAL_VALUE,
                    )?;
                } else {
                    let rhs_locality = if lhs.is_destructuring_pattern(ast) {
                        PureFunctionIdentifier::RHS_IS_NEVER_LOCAL
                    } else {
                        PureFunctionIdentifier::FIND_RHS_AND_CHECK_FOR_LOCAL_VALUE
                    };
                    let mut lhs_nodes = Vec::new();
                    NodeUtil::visit_lhs_nodes_in_node_readonly(ast, node, &mut |l| {
                        lhs_nodes.push(l)
                    });
                    for lhs_node in lhs_nodes {
                        self.visit_lhs_node_in_fn(lhs_node, rhs_locality)?;
                        if self.fn_stack.last().unwrap().hit_global_mutation {
                            break;
                        }
                    }
                }
            }

            Token::INC | Token::DEC | Token::DELPROP => {
                let only_child = node.get_only_child(ast);
                self.visit_lhs_node_in_fn(only_child, PureFunctionIdentifier::RHS_IS_ALWAYS_LOCAL)?;
            }

            token @ (Token::FOR_AWAIT_OF | Token::FOR_OF) => {
                if token == Token::FOR_AWAIT_OF {
                    self.record_throws_in_fn();
                }
                let mut lhs_nodes = Vec::new();
                NodeUtil::visit_lhs_nodes_in_node_readonly(ast, node, &mut |l| lhs_nodes.push(l));
                for lhs_node in lhs_nodes {
                    self.visit_lhs_node_in_fn(
                        lhs_node,
                        PureFunctionIdentifier::RHS_IS_NEVER_LOCAL,
                    )?;
                    if self.fn_stack.last().unwrap().hit_global_mutation {
                        return Ok(());
                    }
                }
                if NodeUtil::iterates_impure_iterable(ast, node) {
                    self.set_global_mutation();
                }
            }

            Token::FOR_IN => {
                let first = node.get_first_child(ast).unwrap();
                if matches!(
                    first.get_token(ast),
                    Token::NAME | Token::GETPROP | Token::GETELEM
                ) {
                    self.visit_lhs_node_in_fn(first, PureFunctionIdentifier::RHS_IS_ALWAYS_LOCAL)?;
                } else if NodeUtil::is_name_declaration(ast, Some(first))
                    && first.has_one_child(ast)
                    && first.get_first_child(ast).unwrap().is_name(ast)
                {
                    let name_node = first.get_first_child(ast).unwrap();
                    self.visit_lhs_node_in_fn(
                        name_node,
                        PureFunctionIdentifier::RHS_IS_ALWAYS_LOCAL,
                    )?;
                } else {
                    let mut lhs_nodes = Vec::new();
                    NodeUtil::visit_lhs_nodes_in_node_readonly(ast, node, &mut |l| {
                        lhs_nodes.push(l)
                    });
                    for lhs_node in lhs_nodes {
                        self.visit_lhs_node_in_fn(
                            lhs_node,
                            PureFunctionIdentifier::RHS_IS_ALWAYS_LOCAL,
                        )?;
                        if self.fn_stack.last().unwrap().hit_global_mutation {
                            break;
                        }
                    }
                }
            }

            Token::OPTCHAIN_CALL | Token::CALL | Token::NEW | Token::TAGGED_TEMPLATELIT => {
                self.visit_call_in_fn(node)?;
            }

            Token::DESTRUCTURING_LHS => {
                let parent = node.get_parent(ast).unwrap();
                if NodeUtil::is_any_for(ast, parent) {
                    return Ok(());
                }
                let mut lhs_nodes = Vec::new();
                NodeUtil::visit_lhs_nodes_in_node_readonly(ast, parent, &mut |l| lhs_nodes.push(l));
                for lhs_node in lhs_nodes {
                    self.visit_lhs_node_in_fn(
                        lhs_node,
                        PureFunctionIdentifier::RHS_IS_NEVER_LOCAL,
                    )?;
                    if self.fn_stack.last().unwrap().hit_global_mutation {
                        break;
                    }
                }
            }

            Token::NAME => {
                if NodeUtil::is_name_declaration(ast, node.get_parent(ast))
                    && let Some(value) = node.get_first_child(ast)
                    && !NodeUtil::evaluates_to_local_value(ast, value)
                    && let Some(var_idx) = self.resolve_local_var(node)?
                {
                    self.mark_skiplisted(var_idx);
                }
            }

            Token::THROW | Token::AWAIT => {
                self.record_throws_in_fn();
            }

            Token::RETURN => {
                if node.has_children(ast) {
                    let return_value = node.get_only_child(ast);
                    if !return_value.is_this(ast)
                        && !NodeUtil::evaluates_to_local_value(ast, return_value)
                    {
                        self.fn_stack.last_mut().unwrap().direct_returns_non_local = true;
                    }
                }
            }

            Token::YIELD => {
                if NodeUtil::iterates_impure_iterable(ast, node) {
                    self.set_global_mutation();
                } else {
                    self.record_throws_in_fn();
                }
            }

            Token::OBJECT_REST | Token::OBJECT_SPREAD => {
                if !self.shared.assume_getters_are_pure {
                    self.set_global_mutation();
                }
            }

            Token::ITER_REST | Token::ITER_SPREAD => {
                if NodeUtil::iterates_impure_iterable(ast, node) {
                    self.set_global_mutation();
                }
            }

            Token::STRING_KEY => {
                if node.get_parent(ast).unwrap().is_object_pattern(ast)
                    && self
                        .shared
                        .get_property_kind(node.get_string_ref(ast))
                        .has_getter()
                {
                    self.set_global_mutation();
                }
            }

            Token::OPTCHAIN_GETPROP | Token::GETPROP => {
                if self
                    .shared
                    .get_property_kind(node.get_string_ref(ast))
                    .has_getter_or_setter()
                {
                    self.set_global_mutation();
                }
            }

            Token::DYNAMIC_IMPORT => {
                self.set_global_mutation();
            }

            _ => {
                if NodeUtil::is_compound_assignment_op(ast, node) {
                    let first_child = node.get_first_child(ast).unwrap();
                    self.visit_lhs_node_in_fn(
                        first_child,
                        PureFunctionIdentifier::RHS_IS_ALWAYS_LOCAL,
                    )?;
                }
            }
        }
        Ok(())
    }

    #[inline]
    fn record_throws_in_fn(&mut self) {
        let frame = self.fn_stack.last_mut().unwrap();
        if frame.catch_depth == 0 {
            frame.direct_bitmask |= AmbiguatedFunctionSummary::THROWS;
        }
    }

    fn visit_lhs_node_in_fn(&mut self, lhs: NodeId, has_local_rhs: Predicate) -> Result<(), ()> {
        let ast = self.ast();
        if NodeUtil::is_normal_or_opt_chain_get(ast, lhs) {
            let object_node = lhs.get_first_child(ast).unwrap();
            if object_node.is_this(ast) {
                if self.fn_stack.last().unwrap().is_arrow {
                    self.set_global_mutation();
                } else {
                    self.fn_stack.last_mut().unwrap().direct_bitmask |=
                        AmbiguatedFunctionSummary::MUTATES_THIS;
                }
            } else if object_node.is_name(ast) {
                if let Some(var_idx) = self.resolve_local_var(object_node)? {
                    self.mark_tainted(var_idx);
                } else {
                    self.set_global_mutation();
                }
            } else {
                self.set_global_mutation();
            }
        } else {
            check_state!(lhs.is_name(ast), "%s", lhs.to_string(ast));
            if let Some(var_idx) = self.resolve_local_var(lhs)? {
                if !has_local_rhs(ast, lhs) {
                    self.mark_skiplisted(var_idx);
                }
            } else {
                self.set_global_mutation();
            }
        }
        Ok(())
    }

    fn collect_callable_leaves_readonly(
        &self,
        expr: NodeId,
        results: &mut Vec<NodeId>,
    ) -> Result<bool, ()> {
        collect_callable_leaves_readonly_ast(
            self.shared.ast,
            self.shared.ast_analyzer,
            self.shared.implicit_pure_fn,
            self.shared.use_types_for_local_optimization,
            expr,
            results,
        )
    }

    fn visit_call_in_fn(&mut self, invocation: NodeId) -> Result<(), ()> {
        let ast = self.ast();
        let callee = invocation.get_first_child(ast).unwrap();

        if invocation.is_call(ast) {
            if self.shared.use_types_for_local_optimization
                && (callee.is_get_prop(ast) || callee.is_opt_chain_get_prop(ast))
            {
                let receiver = callee.get_first_child(ast).unwrap();
                if receiver.has_jstype(ast) {
                    return Err(());
                }
            }
            let mut cx = TypedAstAnalyzerContext {
                ast,
                type_registry: None,
            };
            if !self
                .shared
                .ast_analyzer
                .function_call_has_side_effects(&mut cx, invocation)
            {
                return Ok(());
            }
        }

        if invocation.is_new(ast)
            && !self
                .shared
                .ast_analyzer
                .constructor_call_has_side_effects(ast, invocation)
        {
            return Ok(());
        }

        let cache_call = self
            .shared
            .convention
            .describe_caching_call(ast, invocation);
        let is_via_call_or_apply =
            PureFunctionIdentifier::is_invocation_via_call_or_apply(ast, invocation);

        let callee_start = self.pending_callees.len();
        if cache_call.is_none()
            && !is_via_call_or_apply
            && matches!(
                callee.get_token(ast),
                Token::NAME | Token::GETPROP | Token::OPTCHAIN_GETPROP
            )
        {
            let summary = self.shared.lookup_summary_for_reference(callee);
            self.pending_callees.push(CalleeTarget::Summary(summary));
        } else {
            let mut leaves = Vec::new();
            let valid = if let Some(cache_call) = cache_call {
                let mut ok =
                    self.collect_callable_leaves_readonly(cache_call.value_fn, &mut leaves)?;
                if ok && let Some(key_fn) = cache_call.key_fn {
                    ok = self.collect_callable_leaves_readonly(key_fn, &mut leaves)?;
                }
                if !ok {
                    // `get_goog_cache_callable_expression` panics on None; fall back to serial.
                    return Err(());
                }
                true
            } else if is_via_call_or_apply {
                leaves.push(invocation.get_first_first_child(ast).unwrap());
                true
            } else {
                self.collect_callable_leaves_readonly(callee, &mut leaves)?
            };

            if !valid {
                self.pending_callees
                    .push(CalleeTarget::Summary(self.shared.unknown_function_summary));
            } else {
                for leaf in leaves {
                    if leaf.is_function(ast) {
                        self.pending_callees.push(CalleeTarget::Function(leaf));
                    } else {
                        let summary = self.shared.lookup_summary_for_reference(leaf);
                        self.pending_callees.push(CalleeTarget::Summary(summary));
                    }
                }
            }
        }
        let callee_len = self.pending_callees.len() - callee_start;

        let frame = self.fn_stack.last().unwrap();
        let propagate_throws = frame.catch_depth == 0;
        let caller_is_arrow = frame.is_arrow;
        let callee_this_equals_caller_this =
            SideEffectPropagation::callee_and_caller_share_this(ast, invocation)
                && !caller_is_arrow;
        let arguments_match_parameters = !invocation.is_tagged_template_lit(ast)
            && !is_via_call_or_apply
            && cache_call.is_none();

        let (receiver_always_local, receiver_local_var) = if !is_via_call_or_apply
            && NodeUtil::is_normal_or_opt_chain_get_prop(ast, callee)
        {
            let recv = callee.get_first_child(ast).unwrap();
            if NodeUtil::evaluates_to_local_value(ast, recv) {
                (true, None)
            } else if recv.is_name(ast) {
                match self.resolve_local_var(recv)? {
                    Some(var_idx) if !self.var_is_param_or_catch(var_idx) => (false, Some(var_idx)),
                    _ => (false, None),
                }
            } else {
                (false, None)
            }
        } else {
            (false, None)
        };

        let mut args_always_non_local = false;
        let mut base_non_local_arg_mask = 0u64;
        let arg_var_start = self.pending_arg_vars.len();
        if !arguments_match_parameters {
            args_always_non_local = !NodeUtil::all_args_unescaped_local(ast, invocation);
        } else {
            let mut index: u32 = 0;
            let mut arg = invocation.get_second_child(ast);
            while let Some(a) = arg {
                if a.is_spread(ast) {
                    args_always_non_local = true;
                    break;
                }
                if !NodeUtil::evaluates_to_local_value(ast, a) {
                    if a.is_name(ast) {
                        match self.resolve_local_var(a)? {
                            Some(var_idx) if !self.var_is_param_or_catch(var_idx) => {
                                self.pending_arg_vars.push((index, var_idx));
                            }
                            _ => {
                                if index >= 64 {
                                    args_always_non_local = true;
                                    break;
                                }
                                base_non_local_arg_mask |= 1u64 << index;
                            }
                        }
                    } else if index >= 64 {
                        args_always_non_local = true;
                        break;
                    } else {
                        base_non_local_arg_mask |= 1u64 << index;
                    }
                }
                arg = a.get_next(ast);
                index += 1;
            }
        }
        let arg_var_len = self.pending_arg_vars.len() - arg_var_start;

        self.pending_calls.push(PendingCall {
            invocation,
            callee_start,
            callee_len,
            callee_this_equals_caller_this,
            propagate_throws,
            arguments_match_parameters,
            receiver_always_local,
            receiver_local_var,
            args_always_non_local,
            base_non_local_arg_mask,
            arg_var_start,
            arg_var_len,
        });
        Ok(())
    }

    fn run_iife_chunk(&mut self, first: NodeId, count: usize) -> Result<PfiUnitOutput, ()> {
        let ast = self.ast();
        let header = self.iife_header.unwrap();
        let header_len = header.vars.len();
        self.fn_stack.push(PfiFnFrame {
            is_arrow: header.fn_node.is_arrow_function(ast),
            iife_header_var_len: header_len,
            scope_base: 0,
            catch_depth: 0,
            name_mask: header.name_mask,
            direct_bitmask: 0,
            direct_mutated_param_mask: 0,
            direct_returns_non_local: false,
            hit_global_mutation: header.skip_body_analysis,
        });

        let mut cur = Some(first);
        let mut rem = count;
        while rem > 0
            && let Some(stmt) = cur
        {
            if header.skip_body_analysis {
                self.walk_skip_node(stmt)?;
            } else {
                self.walk_fn_node(stmt)?;
            }
            cur = stmt.get_next(ast);
            rem -= 1;
        }

        let frame = self.fn_stack.pop().unwrap();
        if header.skip_body_analysis {
            return Ok(PfiUnitOutput {
                unit_idx: 0,
                results: std::mem::take(&mut self.results),
                all_function_calls: std::mem::take(&mut self.all_function_calls),
                iife_direct_bitmask: 0,
                iife_direct_mutated_param_mask: 0,
                iife_direct_returns_non_local: false,
                iife_header_skiplisted: Vec::new(),
                iife_header_tainted: Vec::new(),
                iife_deferred_calls: Vec::new(),
            });
        }

        let mut direct_bitmask = frame.direct_bitmask;
        let mut direct_mutated_param_mask = frame.direct_mutated_param_mask;
        let mut hit_global = frame.hit_global_mutation;

        // Finalize chunk-local block variables (not shared across chunks).
        if !hit_global {
            for idx in 0..self.vars.len() {
                if !self.tainted[idx] {
                    continue;
                }
                let v = &self.vars[idx];
                if self.skiplisted[idx] || v.is_param || v.is_catch {
                    direct_bitmask |= PFI_ALL_FLAGS;
                    direct_mutated_param_mask = !0;
                    hit_global = true;
                    break;
                }
            }
        }

        let mut iife_header_skiplisted = Vec::new();
        let mut iife_header_tainted = Vec::new();
        for (i, &s) in self.header_skiplisted.iter().enumerate() {
            if s {
                iife_header_skiplisted.push(i);
            }
        }
        for (i, &t) in self.header_tainted.iter().enumerate() {
            if t {
                iife_header_tainted.push(i);
            }
        }

        let mut iife_deferred_calls = Vec::new();
        if !hit_global {
            for pc in &self.pending_calls {
                let mut receiver_always_local = pc.receiver_always_local;
                let mut receiver_header_var = None;
                if let Some(v) = pc.receiver_local_var {
                    if v < header_len {
                        receiver_header_var = Some(v);
                    } else if !self.skiplisted[v - header_len] {
                        receiver_always_local = true;
                    }
                }
                let mut args_always_non_local = pc.args_always_non_local;
                let mut base_non_local_arg_mask = pc.base_non_local_arg_mask;
                let mut arg_header_vars = Vec::new();
                if !args_always_non_local {
                    for &(arg_idx, var_idx) in
                        &self.pending_arg_vars[pc.arg_var_start..pc.arg_var_start + pc.arg_var_len]
                    {
                        if var_idx < header_len {
                            arg_header_vars.push((arg_idx, var_idx));
                        } else if self.skiplisted[var_idx - header_len] {
                            if arg_idx >= 64 {
                                args_always_non_local = true;
                                break;
                            }
                            base_non_local_arg_mask |= 1u64 << arg_idx;
                        }
                    }
                }
                iife_deferred_calls.push(IifeDeferredCall {
                    invocation: pc.invocation,
                    callees: self.pending_callees[pc.callee_start..pc.callee_start + pc.callee_len]
                        .to_vec(),
                    callee_this_equals_caller_this: pc.callee_this_equals_caller_this,
                    propagate_throws: pc.propagate_throws,
                    arguments_match_parameters: pc.arguments_match_parameters,
                    receiver_always_local,
                    receiver_header_var,
                    args_always_non_local,
                    base_non_local_arg_mask,
                    arg_header_vars,
                });
            }
        }

        Ok(PfiUnitOutput {
            unit_idx: 0,
            results: std::mem::take(&mut self.results),
            all_function_calls: std::mem::take(&mut self.all_function_calls),
            iife_direct_bitmask: direct_bitmask,
            iife_direct_mutated_param_mask: direct_mutated_param_mask,
            iife_direct_returns_non_local: frame.direct_returns_non_local,
            iife_header_skiplisted,
            iife_header_tainted,
            iife_deferred_calls,
        })
    }
}

fn pfi_declaration_type(ast: &Ast, name_node: NodeId) -> Option<Token> {
    let mut current = Some(name_node);
    while let Some(n) = current {
        let token = n.get_token(ast);
        if matches!(
            token,
            Token::VAR
                | Token::LET
                | Token::CONST
                | Token::FUNCTION
                | Token::CLASS
                | Token::CATCH
                | Token::IMPORT
                | Token::PARAM_LIST
        ) {
            return Some(token);
        }
        current = n.get_parent(ast);
    }
    None
}

type IifePfiSplit = (Arc<IifePfiHeader>, Vec<(NodeId, usize, u32)>);

#[derive(Clone, Copy)]
struct PfiSplitParams {
    split_threshold: usize,
    chunk_chars: usize,
    chunk_stmts: usize,
    global_chunk_chars: usize,
    global_chunk_stmts: usize,
}

#[allow(clippy::too_many_arguments)]
fn try_build_iife_pfi_header_for_fn(
    shared: &PfiShared<'_>,
    stmt_node: NodeId,
    fn_node: NodeId,
    call_node: NodeId,
    pre_nodes: Vec<NodeId>,
    post_nodes: Vec<NodeId>,
    params: PfiSplitParams,
) -> Option<IifePfiSplit> {
    let ast = shared.ast;
    if (fn_node.get_length(ast).max(0) as usize) < params.split_threshold {
        return None;
    }
    let fn_name = fn_node.get_first_child(ast)?;
    let fn_params = fn_name.get_next(ast)?;
    if !fn_params.is_param_list(ast) {
        return None;
    }
    // Only split when params are plain identifier NAMEs (no default values / destructuring).
    let mut p = fn_params.get_first_child(ast);
    while let Some(param) = p {
        if !param.is_name(ast) || param.has_children(ast) {
            return None;
        }
        p = param.get_next(ast);
    }
    let body = fn_params.get_next(ast)?;
    if !body.is_block(ast) || body.is_synthetic_block(ast) {
        return None;
    }

    let mut chunks: Vec<(NodeId, usize, u32)> = Vec::new();
    let mut cur = body.get_first_child(ast);
    while let Some(stmt) = cur {
        let chunk_first = stmt;
        let mut count = 0usize;
        let mut chunk_chars = 0usize;
        while let Some(s) = cur {
            let slen = s.get_length(ast).max(0) as usize;
            if count > 0
                && (count >= params.chunk_stmts || chunk_chars + slen >= params.chunk_chars)
            {
                break;
            }
            count += 1;
            chunk_chars += slen.max(64);
            cur = s.get_next(ast);
            if chunk_chars >= params.chunk_chars {
                break;
            }
        }
        chunks.push((
            chunk_first,
            count,
            chunk_chars.min(u32::MAX as usize) as u32,
        ));
    }
    if chunks.len() < 2 {
        return None;
    }

    let is_artificially_pure =
        NodeUtil::get_best_jsdoc_info(ast, fn_node).is_some_and(|j| j.is_no_side_effects());
    let needs_anonymous_summary = !shared.summaries_for_fn.contains_key(&fn_node);
    let skip_body_analysis =
        is_artificially_pure || (!needs_anonymous_summary && shared.fn_already_global(fn_node));

    let mut worker = PfiWorker::new(shared, None);
    let (vars, scope0_end, scope1_end, scope0_map, scope1_map, name_mask) = if skip_body_analysis {
        (Vec::new(), 0, 0, None, None, 0)
    } else {
        worker.fn_stack.push(PfiFnFrame {
            is_arrow: fn_node.is_arrow_function(ast),
            iife_header_var_len: 0,
            scope_base: 0,
            catch_depth: 0,
            name_mask: 0,
            direct_bitmask: 0,
            direct_mutated_param_mask: 0,
            direct_returns_non_local: false,
            hit_global_mutation: false,
        });
        let s0 = worker.push_empty_scope(false);
        worker.declare_lhs(s0, fn_params).ok()?;
        if !fn_name.get_string_ref(ast).is_empty() && NodeUtil::is_function_expression(ast, fn_node)
        {
            worker.declare_var(s0, fn_name).ok()?;
        }
        let s1 = worker.push_empty_scope(true);
        worker.scan_vars(body, Some(s1), Some(s1), body).ok()?;
        let frame = worker.fn_stack.pop().unwrap();
        let sc1 = worker.scopes.pop().unwrap();
        let sc0 = worker.scopes.pop().unwrap();
        (
            worker.vars,
            sc0.var_end,
            sc1.var_end,
            sc0.map,
            sc1.map,
            frame.name_mask,
        )
    };

    Some((
        Arc::new(IifePfiHeader {
            stmt_node,
            fn_node,
            call_node,
            pre_nodes,
            post_nodes,
            needs_anonymous_summary,
            skip_body_analysis,
            vars,
            scope0_end,
            scope1_end,
            scope0_map,
            scope1_map,
            name_mask,
        }),
        chunks,
    ))
}

/// Rust-only (performance divergence): generalizes top-level IIFE splitting to multi-statement
/// scripts and common wrappers (`(function(){})()`, `!function(){}()`, `var x = (function(){})()`,
/// `x = (function(){})()`, `(function(){}).call(...)`, and UMD factory arguments).
fn try_split_iife_statement(
    shared: &PfiShared<'_>,
    stmt: NodeId,
    params: PfiSplitParams,
) -> Option<IifePfiSplit> {
    let ast = shared.ast;
    if (stmt.get_length(ast).max(0) as usize) < params.split_threshold {
        return None;
    }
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
            Token::ASSIGN if assign_lhs.is_none() => {
                assign_lhs = cur.get_first_child(ast);
                cur = cur.get_last_child(ast)?;
            }
            Token::CALL | Token::OPTCHAIN_CALL => break,
            _ => return None,
        }
    }
    if !cur.is_call(ast) && !cur.is_opt_chain_call(ast) {
        return None;
    }
    let callee = cur.get_first_child(ast)?;

    // Case 1: direct `(function(){})()` or `(function(){}).call(...)` / `.apply(...)`.
    let direct_fn = if callee.is_function(ast) {
        Some(callee)
    } else if callee.is_get_prop(ast) || callee.is_opt_chain_get_prop(ast) {
        let prop = callee.get_string_ref(ast);
        if prop == "call" || prop == "apply" {
            callee.get_first_child(ast).filter(|r| r.is_function(ast))
        } else {
            None
        }
    } else {
        None
    };
    if let Some(fn_node) = direct_fn {
        let mut pre_nodes = Vec::new();
        if let Some(lhs) = assign_lhs {
            pre_nodes.push(lhs);
        }
        let mut post_nodes = Vec::new();
        let mut arg = callee.get_next(ast);
        while let Some(a) = arg {
            post_nodes.push(a);
            arg = a.get_next(ast);
        }
        if let Some(split) = try_build_iife_pfi_header_for_fn(
            shared, stmt, fn_node, cur, pre_nodes, post_nodes, params,
        ) {
            return Some(split);
        }
    }

    // Case 2: UMD factory argument `(function(g, f){...})(this, function(e){ ... })`.
    let mut pre_nodes = Vec::new();
    if let Some(lhs) = assign_lhs {
        pre_nodes.push(lhs);
    }
    pre_nodes.push(callee);
    let mut arg = callee.get_next(ast);
    while let Some(a) = arg {
        if a.is_function(ast) {
            let mut post_nodes = Vec::new();
            let mut rest = a.get_next(ast);
            while let Some(r) = rest {
                post_nodes.push(r);
                rest = r.get_next(ast);
            }
            if let Some(split) = try_build_iife_pfi_header_for_fn(
                shared,
                stmt,
                a,
                cur,
                pre_nodes.clone(),
                post_nodes,
                params,
            ) {
                return Some(split);
            }
        }
        pre_nodes.push(a);
        arg = a.get_next(ast);
    }

    None
}

struct IifeAccum {
    bitmask: i32,
    param_mask: i64,
    returns_non_local: bool,
    skiplisted: Vec<bool>,
    tainted: Vec<bool>,
    deferred: Vec<IifeDeferredCall>,
}

impl PureFunctionIdentifier {
    fn run_function_body_analysis_parallel(
        &mut self,
        compiler: &mut AbstractCompiler,
        root: NodeId,
        verify: bool,
    ) {
        let scripts: Vec<NodeId> = if root.is_root(compiler) {
            let mut s = Vec::new();
            let mut cur = root.get_first_child(compiler);
            while let Some(c) = cur {
                s.push(c);
                cur = c.get_next(compiler);
            }
            s
        } else {
            vec![root]
        };

        let root_chars = root_source_chars(&compiler.ast, root);
        let max_threads = if verify {
            parallel_thread_count(16, 1, 8).max(2)
        } else {
            parallel_thread_count_for_chars(16, 2, root_chars, 500_000, 8)
        };
        let allow_split = verify || max_threads >= 2;
        let split_params = if verify {
            PfiSplitParams {
                split_threshold: 0,
                chunk_chars: PFI_IIFE_CHUNK_CHARS,
                chunk_stmts: PFI_IIFE_CHUNK_STMTS,
                global_chunk_chars: PFI_GLOBAL_CHUNK_CHARS,
                global_chunk_stmts: PFI_GLOBAL_CHUNK_STMTS,
            }
        } else {
            let split_threshold = (root_chars / (max_threads.max(2) * 3)).clamp(120_000, 1_000_000);
            let chunk_chars = (split_threshold / 2).clamp(64_000, 512_000);
            PfiSplitParams {
                split_threshold,
                chunk_chars,
                chunk_stmts: 256,
                global_chunk_chars: chunk_chars,
                global_chunk_stmts: 256,
            }
        };

        let summary_already_global: Vec<bool> = self
            .summaries
            .iter()
            .map(AmbiguatedFunctionSummary::mutates_global_state)
            .collect();

        let accessor_summary = compiler.get_accessor_summary().map(|v| &**v);
        let mut accessor_bloom = Box::new([0u64; PFI_BLOOM32K_WORDS]);
        let has_accessors = if !self.assume_getters_are_pure
            && let Some(acc) = accessor_summary
            && !acc.get_accessors().is_empty()
        {
            for k in acc.get_accessors().keys() {
                pfi_bloom32k_insert(&mut accessor_bloom, k);
            }
            true
        } else {
            false
        };

        let shared = PfiShared {
            ast: &compiler.ast,
            convention: compiler.get_coding_convention(),
            ast_analyzer: &self.ast_analyzer,
            accessor_summary,
            has_accessors,
            accessor_bloom,
            assume_getters_are_pure: self.assume_getters_are_pure,
            use_types_for_local_optimization: compiler
                .get_options()
                .should_use_types_for_local_optimization(),
            implicit_pure_fn: self.implicit_pure_fn,
            unknown_function_summary: self.unknown_function_summary,
            summaries_by_name: &self.summaries_by_name,
            summaries_by_prop_name: &self.summaries_by_prop_name,
            summaries_for_fn: &self.summaries_for_all_names_of_function_by_node,
            summary_already_global,
        };

        let mut headers: Vec<Arc<IifePfiHeader>> = Vec::new();
        let mut header_chunk_counts: Vec<usize> = Vec::new();
        let mut header_has_post: Vec<bool> = Vec::new();
        let mut units: Vec<PfiWorkUnit> = Vec::with_capacity(scripts.len());

        {
            let ast = shared.ast;
            for &script in &scripts {
                let script_len = script.get_length(ast).max(0) as usize;
                if !allow_split
                    || !script.is_script(ast)
                    || script_len < split_params.split_threshold
                {
                    units.push(PfiWorkUnit::WholeNode {
                        node: script,
                        weight: script_len.max(64).min(u32::MAX as usize) as u32,
                    });
                    continue;
                }
                let container = if script.has_one_child(ast)
                    && let Some(first) = script.get_first_child(ast)
                    && first.is_module_body(ast)
                {
                    first
                } else {
                    script
                };
                let mut chunk_first: Option<NodeId> = None;
                let mut chunk_count = 0usize;
                let mut chunk_chars = 0usize;
                let flush_global = |units: &mut Vec<PfiWorkUnit>,
                                    first: &mut Option<NodeId>,
                                    count: &mut usize,
                                    chars: &mut usize| {
                    if let Some(f) = first.take() {
                        units.push(PfiWorkUnit::GlobalChunk {
                            first: f,
                            count: *count,
                            weight: (*chars).max(64).min(u32::MAX as usize) as u32,
                        });
                        *count = 0;
                        *chars = 0;
                    }
                };
                let mut st = container.get_first_child(ast);
                while let Some(stmt) = st {
                    if let Some((header, chunks)) =
                        try_split_iife_statement(&shared, stmt, split_params)
                    {
                        flush_global(
                            &mut units,
                            &mut chunk_first,
                            &mut chunk_count,
                            &mut chunk_chars,
                        );
                        let header_idx = headers.len();
                        let has_pre = !header.pre_nodes.is_empty();
                        let has_post = !header.post_nodes.is_empty();
                        let pre_weight: u32 = header
                            .pre_nodes
                            .iter()
                            .map(|&n| n.get_length(ast).max(64) as usize)
                            .sum::<usize>()
                            .min(u32::MAX as usize)
                            as u32;
                        let post_weight: u32 = header
                            .post_nodes
                            .iter()
                            .map(|&n| n.get_length(ast).max(64) as usize)
                            .sum::<usize>()
                            .min(u32::MAX as usize)
                            as u32;
                        header_chunk_counts.push(chunks.len());
                        header_has_post.push(has_post);
                        headers.push(header);
                        if has_pre {
                            units.push(PfiWorkUnit::IifePre {
                                header_idx,
                                weight: pre_weight.max(64),
                            });
                        }
                        for (first, count, weight) in chunks {
                            units.push(PfiWorkUnit::IifeBodyChunk {
                                header_idx,
                                first,
                                count,
                                weight: weight.max(64),
                            });
                        }
                        if has_post {
                            units.push(PfiWorkUnit::IifePost {
                                header_idx,
                                weight: post_weight.max(64),
                            });
                        }
                    } else {
                        let slen = stmt.get_length(ast).max(0) as usize;
                        if chunk_first.is_some()
                            && (chunk_count >= split_params.global_chunk_stmts
                                || chunk_chars + slen >= split_params.global_chunk_chars)
                        {
                            flush_global(
                                &mut units,
                                &mut chunk_first,
                                &mut chunk_count,
                                &mut chunk_chars,
                            );
                        }
                        if chunk_first.is_none() {
                            chunk_first = Some(stmt);
                        }
                        chunk_count += 1;
                        chunk_chars += slen.max(64);
                        if chunk_chars >= split_params.global_chunk_chars {
                            flush_global(
                                &mut units,
                                &mut chunk_first,
                                &mut chunk_count,
                                &mut chunk_chars,
                            );
                        }
                    }
                    st = stmt.get_next(ast);
                }
                flush_global(
                    &mut units,
                    &mut chunk_first,
                    &mut chunk_count,
                    &mut chunk_chars,
                );
            }
        }

        let threads = if verify && units.len() >= 2 {
            max_threads.min(units.len()).max(2)
        } else {
            max_threads.min(units.len()).max(1)
        };
        if !verify && threads <= 1 && units.len() <= 1 {
            drop(shared);
            NodeTraversal::traverse(compiler, root, &mut FunctionBodyAnalyzer::new(self, true));
            return;
        }

        // LPT scheduling: dispatch heaviest units first to eliminate tail stragglers while
        // storing outputs by original `unit_idx` for exact AST-order merging.
        let mut dispatch_order: Vec<usize> = (0..units.len()).collect();
        if threads >= 2 && units.len() > 2 {
            dispatch_order.sort_unstable_by_key(|&i| std::cmp::Reverse(units[i].weight()));
        }

        fn run_pfi_unit<'a>(
            worker: &mut PfiWorker<'a>,
            headers: &'a [Arc<IifePfiHeader>],
            idx: usize,
            unit: &PfiWorkUnit,
        ) -> Result<PfiUnitOutput, usize> {
            match *unit {
                PfiWorkUnit::WholeNode { node, .. } => {
                    worker.reset(None);
                    worker.walk_global_node(node);
                    Ok(PfiUnitOutput {
                        unit_idx: idx,
                        results: std::mem::take(&mut worker.results),
                        all_function_calls: std::mem::take(&mut worker.all_function_calls),
                        iife_direct_bitmask: 0,
                        iife_direct_mutated_param_mask: 0,
                        iife_direct_returns_non_local: false,
                        iife_header_skiplisted: Vec::new(),
                        iife_header_tainted: Vec::new(),
                        iife_deferred_calls: Vec::new(),
                    })
                }
                PfiWorkUnit::GlobalChunk { first, count, .. } => {
                    worker.reset(None);
                    let mut cur = Some(first);
                    let mut rem = count;
                    while rem > 0
                        && let Some(stmt) = cur
                    {
                        worker.walk_global_node(stmt);
                        cur = stmt.get_next(worker.ast());
                        rem -= 1;
                    }
                    Ok(PfiUnitOutput {
                        unit_idx: idx,
                        results: std::mem::take(&mut worker.results),
                        all_function_calls: std::mem::take(&mut worker.all_function_calls),
                        iife_direct_bitmask: 0,
                        iife_direct_mutated_param_mask: 0,
                        iife_direct_returns_non_local: false,
                        iife_header_skiplisted: Vec::new(),
                        iife_header_tainted: Vec::new(),
                        iife_deferred_calls: Vec::new(),
                    })
                }
                PfiWorkUnit::IifePre { header_idx, .. } => {
                    worker.reset(None);
                    for &n in &headers[header_idx].pre_nodes {
                        worker.walk_global_node(n);
                    }
                    Ok(PfiUnitOutput {
                        unit_idx: idx,
                        results: std::mem::take(&mut worker.results),
                        all_function_calls: std::mem::take(&mut worker.all_function_calls),
                        iife_direct_bitmask: 0,
                        iife_direct_mutated_param_mask: 0,
                        iife_direct_returns_non_local: false,
                        iife_header_skiplisted: Vec::new(),
                        iife_header_tainted: Vec::new(),
                        iife_deferred_calls: Vec::new(),
                    })
                }
                PfiWorkUnit::IifePost { header_idx, .. } => {
                    worker.reset(None);
                    for &n in &headers[header_idx].post_nodes {
                        worker.walk_global_node(n);
                    }
                    Ok(PfiUnitOutput {
                        unit_idx: idx,
                        results: std::mem::take(&mut worker.results),
                        all_function_calls: std::mem::take(&mut worker.all_function_calls),
                        iife_direct_bitmask: 0,
                        iife_direct_mutated_param_mask: 0,
                        iife_direct_returns_non_local: false,
                        iife_header_skiplisted: Vec::new(),
                        iife_header_tainted: Vec::new(),
                        iife_deferred_calls: Vec::new(),
                    })
                }
                PfiWorkUnit::IifeBodyChunk {
                    header_idx,
                    first,
                    count,
                    ..
                } => {
                    let header = &headers[header_idx];
                    worker.reset(Some(header));
                    match worker.run_iife_chunk(first, count) {
                        Ok(mut out) => {
                            out.unit_idx = idx;
                            Ok(out)
                        }
                        Err(()) => Err(header_idx),
                    }
                }
            }
        }

        let mut per_unit: Vec<Option<PfiUnitOutput>> = (0..units.len()).map(|_| None).collect();
        let mut fallback_header: Vec<bool> = vec![false; headers.len()];

        if threads <= 1 {
            let mut worker = PfiWorker::new(&shared, None);
            for &unit_idx in &dispatch_order {
                match run_pfi_unit(&mut worker, &headers, unit_idx, &units[unit_idx]) {
                    Ok(out) => {
                        let u = out.unit_idx;
                        per_unit[u] = Some(out);
                    }
                    Err(header_idx) => fallback_header[header_idx] = true,
                }
            }
        } else {
            let next_pos = std::sync::atomic::AtomicUsize::new(0);
            let dispatch_ref = &dispatch_order;
            let units_ref = &units;
            let shared_ref = &shared;
            let headers_ref = &headers;
            let run_loop = || -> Vec<Result<PfiUnitOutput, usize>> {
                let mut worker = PfiWorker::new(shared_ref, None);
                let mut local = Vec::new();
                loop {
                    let pos = next_pos.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if pos >= dispatch_ref.len() {
                        break;
                    }
                    let unit_idx = dispatch_ref[pos];
                    local.push(run_pfi_unit(
                        &mut worker,
                        headers_ref,
                        unit_idx,
                        &units_ref[unit_idx],
                    ));
                }
                local
            };
            let batches = closure_rhino::helper_threads::run_on_threads(
                threads,
                || std::thread::Builder::new().name("pfi-body".into()),
                run_loop,
            );
            for batch in batches {
                for res in batch {
                    match res {
                        Ok(out) => {
                            let u = out.unit_idx;
                            per_unit[u] = Some(out);
                        }
                        Err(header_idx) => fallback_header[header_idx] = true,
                    }
                }
            }
        }

        drop(shared);

        // Merge pass 1: create `<anonymous>` summaries, apply direct flags, collect calls in
        // exact post-order, run any per-IIFE serial fallbacks inline at their exact AST position,
        // and collect edges & fallback functions.
        let mut pending_fn_edges: Vec<(NodeId, Vec<FinishedCallEdge>)> = Vec::new();
        let mut fallback_functions: Vec<NodeId> = Vec::new();
        let mut iife_accums: Vec<Option<IifeAccum>> = (0..headers.len()).map(|_| None).collect();
        let mut iife_chunks_rem = header_chunk_counts;
        let mut fallback_header_done = vec![false; headers.len()];
        let mut lazy_scope_creator: Option<(SyntacticScopeCreator, ScopeId)> = None;

        for (unit_idx, unit) in units.iter().enumerate() {
            match *unit {
                PfiWorkUnit::WholeNode { .. } | PfiWorkUnit::GlobalChunk { .. } => {
                    if let Some(mut out) = per_unit[unit_idx].take() {
                        self.all_function_calls.extend(out.all_function_calls);
                        self.merge_finished_functions(
                            compiler,
                            std::mem::take(&mut out.results),
                            &mut pending_fn_edges,
                            &mut fallback_functions,
                        );
                    }
                }
                PfiWorkUnit::IifePre { header_idx, .. } => {
                    if fallback_header[header_idx] {
                        if !fallback_header_done[header_idx] {
                            fallback_header_done[header_idx] = true;
                            let (sc, gs) = lazy_scope_creator.get_or_insert_with(|| {
                                let sc = SyntacticScopeCreator::new();
                                let gs = ScopeId::create_global_scope(compiler, root);
                                (sc, gs)
                            });
                            let mut analyzer = FunctionBodyAnalyzer::new(self, true);
                            NodeTraversal::builder()
                                .set_compiler(compiler)
                                .set_callback(&mut analyzer)
                                .set_scope_creator(sc)
                                .traverse_with_scope(headers[header_idx].stmt_node, *gs);
                        }
                        continue;
                    }
                    if let Some(mut out) = per_unit[unit_idx].take() {
                        self.all_function_calls.extend(out.all_function_calls);
                        self.merge_finished_functions(
                            compiler,
                            std::mem::take(&mut out.results),
                            &mut pending_fn_edges,
                            &mut fallback_functions,
                        );
                    }
                }
                PfiWorkUnit::IifeBodyChunk { header_idx, .. } => {
                    if fallback_header[header_idx] {
                        if !fallback_header_done[header_idx] {
                            fallback_header_done[header_idx] = true;
                            let (sc, gs) = lazy_scope_creator.get_or_insert_with(|| {
                                let sc = SyntacticScopeCreator::new();
                                let gs = ScopeId::create_global_scope(compiler, root);
                                (sc, gs)
                            });
                            let mut analyzer = FunctionBodyAnalyzer::new(self, true);
                            NodeTraversal::builder()
                                .set_compiler(compiler)
                                .set_callback(&mut analyzer)
                                .set_scope_creator(sc)
                                .traverse_with_scope(headers[header_idx].stmt_node, *gs);
                        }
                        continue;
                    }
                    let header = &headers[header_idx];
                    let accum = iife_accums[header_idx].get_or_insert_with(|| {
                        if header.needs_anonymous_summary
                            && !self
                                .summaries_for_all_names_of_function_by_node
                                .contains_key(&header.fn_node)
                        {
                            let summary = AmbiguatedFunctionSummary::create_in_graph(
                                &mut self.summaries,
                                &mut self.reverse_call_edges,
                                anonymous_summary_name(),
                            );
                            self.put_summary_for_function(compiler, header.fn_node, summary);
                        }
                        IifeAccum {
                            bitmask: 0,
                            param_mask: 0,
                            returns_non_local: false,
                            skiplisted: vec![false; header.vars.len()],
                            tainted: vec![false; header.vars.len()],
                            deferred: Vec::new(),
                        }
                    });
                    if let Some(mut out) = per_unit[unit_idx].take() {
                        self.all_function_calls.extend(out.all_function_calls);
                        if !header.skip_body_analysis {
                            accum.bitmask |= out.iife_direct_bitmask;
                            accum.param_mask |= out.iife_direct_mutated_param_mask;
                            accum.returns_non_local |= out.iife_direct_returns_non_local;
                            for v in out.iife_header_skiplisted {
                                accum.skiplisted[v] = true;
                            }
                            for v in out.iife_header_tainted {
                                accum.tainted[v] = true;
                            }
                            if (accum.bitmask & AmbiguatedFunctionSummary::MUTATES_GLOBAL_STATE)
                                == 0
                            {
                                accum.deferred.extend(out.iife_deferred_calls);
                            }
                        }
                        self.merge_finished_functions(
                            compiler,
                            std::mem::take(&mut out.results),
                            &mut pending_fn_edges,
                            &mut fallback_functions,
                        );
                    }
                    iife_chunks_rem[header_idx] -= 1;
                    if iife_chunks_rem[header_idx] == 0 {
                        let accum = iife_accums[header_idx].take().unwrap();
                        if !header.skip_body_analysis {
                            let mut iife_bitmask = accum.bitmask;
                            let mut iife_param_mask = accum.param_mask;
                            let mut hit_global = (iife_bitmask
                                & AmbiguatedFunctionSummary::MUTATES_GLOBAL_STATE)
                                != 0;
                            if !hit_global {
                                for (idx, v) in header.vars.iter().enumerate() {
                                    if !accum.tainted[idx] {
                                        continue;
                                    }
                                    let is_skip = accum.skiplisted[idx];
                                    if v.is_param && !v.is_from_destructuring && !is_skip {
                                        let param_bit: i64 = if v.param_index < i64::BITS as i32 {
                                            1i64 << v.param_index
                                        } else {
                                            !0
                                        };
                                        iife_param_mask |= param_bit;
                                        iife_bitmask |=
                                            AmbiguatedFunctionSummary::MUTATES_ARGUMENTS;
                                    } else if is_skip || v.is_param || v.is_catch {
                                        iife_bitmask |= PFI_ALL_FLAGS;
                                        iife_param_mask = !0;
                                        hit_global = true;
                                        break;
                                    }
                                }
                            }

                            self.apply_direct_flags(
                                header.fn_node,
                                iife_bitmask,
                                iife_param_mask,
                                accum.returns_non_local,
                            );

                            if !hit_global && !accum.deferred.is_empty() {
                                let mut edges = Vec::new();
                                for dc in accum.deferred {
                                    let receiver_is_local = dc.receiver_always_local
                                        || dc
                                            .receiver_header_var
                                            .is_some_and(|v| !accum.skiplisted[v]);
                                    let mut args_always_non_local = dc.args_always_non_local;
                                    let mut non_local_arg_mask = dc.base_non_local_arg_mask;
                                    if !args_always_non_local {
                                        for (arg_idx, var_idx) in dc.arg_header_vars {
                                            if accum.skiplisted[var_idx] {
                                                if arg_idx >= 64 {
                                                    args_always_non_local = true;
                                                    break;
                                                }
                                                non_local_arg_mask |= 1u64 << arg_idx;
                                            }
                                        }
                                    }
                                    let precomputed = PrecomputedCallLocality {
                                        non_local_arg_mask,
                                        args_always_non_local,
                                        receiver_is_local,
                                    };
                                    for callee in dc.callees {
                                        edges.push(FinishedCallEdge {
                                            invocation: dc.invocation,
                                            callee,
                                            callee_this_equals_caller_this: dc
                                                .callee_this_equals_caller_this,
                                            propagate_throws: dc.propagate_throws,
                                            arguments_match_parameters: dc
                                                .arguments_match_parameters,
                                            precomputed,
                                        });
                                    }
                                }
                                if !edges.is_empty() {
                                    pending_fn_edges.push((header.fn_node, edges));
                                }
                            }
                        }
                        if !header_has_post[header_idx] {
                            self.all_function_calls.push(header.call_node);
                        }
                    }
                }
                PfiWorkUnit::IifePost { header_idx, .. } => {
                    if fallback_header[header_idx] {
                        continue;
                    }
                    if let Some(mut out) = per_unit[unit_idx].take() {
                        self.all_function_calls.extend(out.all_function_calls);
                        self.merge_finished_functions(
                            compiler,
                            std::mem::take(&mut out.results),
                            &mut pending_fn_edges,
                            &mut fallback_functions,
                        );
                    }
                    self.all_function_calls.push(headers[header_idx].call_node);
                }
            }
        }

        // Run any per-function serial fallbacks before connecting edges so all `<anonymous>`
        // summaries exist for any `CalleeTarget::Function`.
        if !fallback_functions.is_empty() {
            let (sc, gs) = lazy_scope_creator.get_or_insert_with(|| {
                let sc = SyntacticScopeCreator::new();
                let gs = ScopeId::create_global_scope(compiler, root);
                (sc, gs)
            });
            for &fn_node in &fallback_functions {
                let mut analyzer = FunctionBodyAnalyzer::new(self, false);
                NodeTraversal::builder()
                    .set_compiler(compiler)
                    .set_callback(&mut analyzer)
                    .set_scope_creator(sc)
                    .traverse_with_scope(fn_node, *gs);
            }
        }

        // Merge pass 2: connect reverse call graph edges for summaries that do not already have
        // `MUTATES_GLOBAL_STATE`.
        for (caller_fn, edges) in pending_fn_edges {
            let Some(caller_summaries) = self
                .summaries_for_all_names_of_function_by_node
                .get(&caller_fn)
            else {
                continue;
            };
            for &caller_summary in caller_summaries {
                if self.summaries[caller_summary.0].mutates_global_state() {
                    continue;
                }
                for edge in &edges {
                    let prop = SideEffectPropagation::for_precomputed_invocation(
                        edge.invocation,
                        edge.callee_this_equals_caller_this,
                        edge.propagate_throws,
                        edge.arguments_match_parameters,
                        edge.precomputed,
                    );
                    match edge.callee {
                        CalleeTarget::Summary(callee_summary) => {
                            self.reverse_call_edges[callee_summary.0].push((caller_summary, prop));
                        }
                        CalleeTarget::Function(callee_fn) => {
                            let callee_summaries = self
                                .summaries_for_all_names_of_function_by_node
                                .get(&callee_fn);
                            check_state!(
                                callee_summaries.is_some_and(|s| !s.is_empty()),
                                "Function missed during analysis: %s",
                                callee_fn.to_string(compiler)
                            );
                            for &callee_summary in callee_summaries.unwrap() {
                                self.reverse_call_edges[callee_summary.0]
                                    .push((caller_summary, prop));
                            }
                        }
                    }
                }
            }
        }
    }

    fn apply_direct_flags(
        &mut self,
        fn_node: NodeId,
        bitmask: i32,
        mutated_param_mask: i64,
        returns_non_local: bool,
    ) {
        if bitmask == 0 && mutated_param_mask == 0 && !returns_non_local {
            return;
        }
        let Some(list) = self
            .summaries_for_all_names_of_function_by_node
            .get(&fn_node)
        else {
            return;
        };
        for &summary_id in list {
            let summary = &mut self.summaries[summary_id.0];
            if summary.mutates_global_state() {
                continue;
            }
            summary.bitmask |= bitmask;
            summary.mutated_param_mask |= mutated_param_mask;
            summary.returns_non_local |= returns_non_local;
        }
    }

    fn merge_finished_functions(
        &mut self,
        ast: &Ast,
        results: Vec<FinishedFunctionResult>,
        pending_fn_edges: &mut Vec<(NodeId, Vec<FinishedCallEdge>)>,
        fallback_functions: &mut Vec<NodeId>,
    ) {
        for res in results {
            if res.fallback {
                fallback_functions.push(res.function);
                continue;
            }
            if res.needs_anonymous_summary
                && !self
                    .summaries_for_all_names_of_function_by_node
                    .contains_key(&res.function)
            {
                let summary = AmbiguatedFunctionSummary::create_in_graph(
                    &mut self.summaries,
                    &mut self.reverse_call_edges,
                    anonymous_summary_name(),
                );
                self.put_summary_for_function(ast, res.function, summary);
            }
            self.apply_direct_flags(
                res.function,
                res.direct_bitmask,
                res.direct_mutated_param_mask,
                res.direct_returns_non_local,
            );
            if !res.edges.is_empty() {
                pending_fn_edges.push((res.function, res.edges));
            }
        }
    }
}
