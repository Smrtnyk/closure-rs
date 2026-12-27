/*
 * Copyright 2005 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/InlineFunctions.java.

//! Port of `com.google.javascript.jscomp.InlineFunctions`.
//!
//! Inlines functions that are divided into two types: "direct call node replacement" (aka
//! "direct") and as a block of statements (aka block). Function that can be inlined "directly"
//! functions consist of a single return statement, everything else is must be inlined as a
//! "block". These functions must meet these general requirements: - it is not recursive - the
//! function does not contain another function -- these may be intentional to to limit the scope
//! of closures. - function is called only once OR the size of the inline function is smaller
//! than the call itself. - the function name is not referenced in any other manner
//!
//! "directly" inlined functions must meet these additional requirements: - consists of a single
//! return statement
use crate::{
    abstract_compiler::AbstractCompiler,
    compiler_options::{CompilerOptions, InstrumentOption, PropertyCollapseLevel, Reach},
    compiler_pass::CompilerPass,
    diagnostic_type::DiagnosticType,
    function_argument_injector::FunctionArgumentInjector,
    function_injector::{self, CanInlineResult, FunctionInjector, InliningMode},
    js_chunk::JSChunk,
    js_error::JSError,
    node_traversal::NodeTraversal,
    node_util::{MatchDeclaration, MatchShallowStatement, NodeUtil},
    scope::Scope,
    syntactic_scope_cache::{DeepFunctionStamp, SyntacticScopeCache},
    syntactic_scope_creator::{SyntacticScopeCreator, ensure_ancestor_scope},
};
use closure_rhino::fast_hash::{IndexMap, IndexSet, LookupMap, LookupSet};
use closure_rhino::{
    check_argument, check_state,
    ir::IR,
    js_string::JsString,
    node::{Ast, NodeId, TokenSet},
    token::Token,
};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::LazyLock;
use std::{rc::Rc, sync::Arc};

/// `CLOSURE_RS_INLINE_FUNCTION_FACTS`: `off` computes the facts of every candidate function on
/// every run (`FunctionFactsCache`), `verify` computes them anew on every hit and compares.
static FUNCTION_FACTS_MODE: LazyLock<Option<bool>> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_INLINE_FUNCTION_FACTS").as_deref() {
            Ok("off") => None,
            Ok("verify") => Some(true),
            _ => Some(false),
        },
    );

/// `CLOSURE_RS_INLINE_DECOMPOSER_READS=off` keeps no answer whose computation made an expression
/// decomposer; `=verify` computes every answer kept under decomposer reads again and compares
/// (`KeptSite::decomposer_reads`).
static DECOMPOSER_READS_MODE: LazyLock<Option<bool>> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_INLINE_DECOMPOSER_READS").as_deref() {
            Ok("off") => None,
            Ok("verify") => Some(true),
            _ => Some(false),
        },
    );

/// `CLOSURE_RS_INLINE_FACTS_PREFILL=off` computes every fact of `FunctionFacts` on the compiler
/// thread when the pass asks for it; `=verify` also computes each prefilled fact there and
/// compares (`InlineFunctions::prefill_function_facts`).
static FACTS_PREFILL_MODE: LazyLock<Option<bool>> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_INLINE_FACTS_PREFILL").as_deref() {
            Ok("off") => None,
            Ok("verify") => Some(true),
            _ => Some(false),
        },
    );

#[derive(Clone, Copy, PartialEq, Eq)]
enum UnitCacheMode {
    Off,
    On,
    Verify,
}

/// `CLOSURE_RS_INLINE_FUNCTIONS_UNIT_CACHE=off` walks the whole program for candidate functions
/// in every run (`FunctionFactsCache::candidate_units`); `=verify` scans every unit and compares
/// with the kept events.
static UNIT_CACHE_MODE: LazyLock<UnitCacheMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_INLINE_FUNCTIONS_UNIT_CACHE").as_deref() {
            Ok("off") => UnitCacheMode::Off,
            Ok("verify") => UnitCacheMode::Verify,
            _ => UnitCacheMode::On,
        },
    );

#[derive(Clone, Copy, PartialEq, Eq)]
enum CallsitePrescreenMode {
    Off,
    On,
    Verify,
}

/// `CLOSURE_RS_INLINE_CALLSITE_PRESCREEN=off` disables read-only call-site pre-screening and
/// containing-function AST size caching; `=verify` verifies every pre-screened call site and
/// cached AST size against a fresh serial computation.
static CALLSITE_PRESCREEN_MODE: LazyLock<CallsitePrescreenMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_INLINE_CALLSITE_PRESCREEN").as_deref() {
            Ok("off") => CallsitePrescreenMode::Off,
            Ok("verify") => CallsitePrescreenMode::Verify,
            _ => CallsitePrescreenMode::On,
        },
    );

/// Rust-only (performance divergence): cached result of `inner_function_of_fast` for a caller
/// function, persisted across runs under its `DeepFunctionStamp`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CachedInnerFunction {
    NoFunctions,
    MultipleFunctions,
    One(NodeId),
}

/// Rust-only (performance divergence): cached read-only caller-function properties used by
/// `call_meets_block_inlining_requirements` (`inner_function_of_fast` and `references_eval`).
#[derive(Clone, Copy)]
struct CallerFnFacts {
    stamp: DeepFunctionStamp,
    inner_fn: CachedInnerFunction,
    references_eval: Option<bool>,
}

/// Rust-only (performance divergence): what `updateFunctionStateForInlining` computes from a
/// candidate function's subtree and name, kept between runs of the pass (each computed when the
/// pass first asks for it). These are functions of the subtree (nested functions included:
/// the size, the minimum requirements and the parameter uses look into them) and of the
/// function's name, so they hold while `DeepFunctionStamp` (with in-place JSDoc and side-effect
/// flags) is current and the name and the size limit are the same.
/// Rust-only (performance divergence): O(1) structural deep-subtree change stamp for one
/// `InlineFnUnit`, replacing `UnitStamps`'s per-nested-function stamp list with
/// `SyntacticScopeCache::recorded_deep_stamp` on the unit's root node(s).
struct DeepUnitStamp {
    parent: Option<NodeId>,
    first: DeepFunctionStamp,
    rest: Option<Box<[(NodeId, DeepFunctionStamp)]>>,
}

impl DeepUnitStamp {
    #[inline]
    fn of(ast: &Ast, scope_cache: &SyntacticScopeCache, unit: &InlineFnUnit) -> Self {
        let node0 = unit.nodes[0];
        let rest = if unit.nodes.len() > 1 {
            Some(
                unit.nodes[1..]
                    .iter()
                    .map(|&n| (n, scope_cache.recorded_deep_stamp(n)))
                    .collect::<Vec<_>>()
                    .into_boxed_slice(),
            )
        } else {
            None
        };
        Self {
            parent: node0.get_parent(ast),
            first: scope_cache.recorded_deep_stamp(node0),
            rest,
        }
    }

    #[inline]
    fn is_current(
        &self,
        ast: &Ast,
        scope_cache: &SyntacticScopeCache,
        unit: &InlineFnUnit,
    ) -> bool {
        let node0 = unit.nodes[0];
        if self.parent != node0.get_parent(ast)
            || !self
                .first
                .structural_eq(scope_cache.recorded_deep_stamp(node0))
        {
            return false;
        }
        match &self.rest {
            None => unit.nodes.len() == 1,
            Some(rest) => {
                rest.len() + 1 == unit.nodes.len()
                    && rest.iter().zip(&unit.nodes[1..]).all(|(&(id, st), &n)| {
                        id == n && st.structural_eq(scope_cache.recorded_deep_stamp(n))
                    })
            }
        }
    }
}

struct CachedCandidateUnit {
    stamp: DeepUnitStamp,
    reach_includes_globals: bool,
    in_global_hoist_scope: bool,
    events: Box<[CandidateFnEvent]>,
}

struct CachedRefUnitEntry {
    stamp: DeepUnitStamp,
    enclosing_fn: Option<NodeId>,
    scope_root: NodeId,
    includes_non_lvalue_names: bool,
    cached: CachedReferenceUnit,
}

struct CachedContainerUnits {
    stamp: DeepFunctionStamp,
    parent: Option<NodeId>,
    ctx: SplitCtx,
    units: Vec<InlineFnUnit>,
}

/// Rust-only (performance divergence): cached `CostQuery::lowers_cost` entry keyed by `fn_node`.
struct KeptCost {
    stamp: DeepFunctionStamp,
    parent: Option<NodeId>,
    parent_tok: Option<Token>,
    query: function_injector::CostQuery,
    answer: bool,
}

#[derive(Default)]
pub(crate) struct FunctionFactsCache {
    functions: LookupMap<NodeId, FunctionFacts>,
    /// Rust-only (performance divergence): the answers of `maybeAddReferenceUsingMode` for call
    /// sites, by call node, candidate function and whether the mode is DIRECT (`KeptSite`).
    kept_sites: LookupMap<(NodeId, NodeId, bool), KeptSite>,
    /// Rust-only (performance divergence): cached `CostQuery::lowers_cost` answers keyed by
    /// `fn_node` under `(DeepFunctionStamp, parent, parent_token, CostQuery)`, avoiding repeated
    /// `CompiledSizeEstimator` prints of unchanged candidate functions across runs.
    kept_costs: LookupMap<NodeId, KeptCost>,
    /// Rust-only (performance divergence): cached `count_ast_size_up_to_limit(ast, node, limit)`
    /// by `(node, stamp)` for `ast_size_limit`, avoiding repeated recounts of giant containing
    /// functions on every call site.
    ast_size_limit: i32,
    ast_sizes: LookupMap<NodeId, (DeepFunctionStamp, i32)>,
    /// Rust-only (performance divergence): cached `(inner_fn, references_eval)` per caller
    /// function under `DeepFunctionStamp`, persisted across runs for call-site pre-screening.
    caller_facts: LookupMap<NodeId, CallerFnFacts>,
    /// Rust-only (performance divergence): cached `InlineFnUnit` partitions per unchanged script
    /// or split block container (`DeepFunctionStamp::structural_eq`), avoiding re-scanning all
    /// top-level statements and split IIFE bodies on every run.
    container_units: LookupMap<NodeId, CachedContainerUnits>,
    /// Rust-only (performance divergence): the `FindCandidateFunctions` events of each cached
    /// unit (`scan_candidate_functions_unit`) under O(1) `DeepUnitStamp`.
    candidate_units: LookupMap<NodeId, CachedCandidateUnit>,
    /// Rust-only (performance divergence): what `FindCandidatesReferences` visits in each
    /// cached unit (`scan_reference_visits`) under O(1) `DeepUnitStamp`, with non-lvalue `NAME`
    /// occurrences deduplicated into `unremovable_names` when debug logging is off.
    reference_units: LookupMap<NodeId, CachedRefUnitEntry>,
}

/// Rust-only (performance divergence): cached reference-visit events of one unit plus a 64-bit
/// fast Bloom mask and optional 4096-bit Bloom mask (`[u64; 64]`) over all `Name` events,
/// `unremovable_names`, and named `Call` callees, plus flags for anonymous-function calls and
/// tagged template literals.
#[derive(PartialEq, Eq, Debug)]
struct CachedReferenceUnit {
    events: Box<[CandidateRefEvent]>,
    /// Rust-only (performance divergence): deduplicated non-lvalue `NAME` strings encountered in
    /// the unit (when debug logging is off and the unit's parent cannot turn descendants into
    /// l-values). Filtering checks `cand_filter.contains(name)` directly without touching `Ast`.
    unremovable_names: Box<[JsString]>,
    small_bloom: u64,
    large_bloom: Option<Box<[u64; 64]>>,
    has_anon_call: bool,
    has_tagged_template: bool,
    /// True if a `TAGGED_TEMPLATELIT` appeared directly inside the unit's `enclosing_fn`
    /// (outside any nested function), so a split enclosing IIFE emits `TaggedTemplateFn` on exit.
    tagged_enclosing_fn: bool,
}

/// Rust-only (performance divergence): what `maybeAddReferenceUsingMode` found for a call site
/// and candidate function: that it could not inline it there (`NO`, the size limit or
/// `canInlineReferenceToFunction`), or how it can (the reference it added). The answer is a
/// function of the call site's surroundings up to the function around it (the size limit counts
/// that function, nested functions included; the scope, loops, the statement and the arguments
/// are inside it), or up to the statement of the script it is in, and of the candidate's subtree
/// and facts (`FunctionFacts`), so it holds while the root is the same node and both
/// `DeepFunctionStamp`s are current. A
/// statement of a script that moves stays outside loops and functions. An answer whose
/// computation asked the compiler for a unique name is not kept (`supplier_calls`). An answer
/// whose computation needed an expression decomposer also read the declarations of names in the
/// call's statement, which may lie outside the root, and the known constant functions (empty
/// while the references are found): it is kept with what the decomposer read there
/// (`decomposer_reads`) and holds only while each of those reads gives the same answer again.
struct KeptSite {
    /// The root the answer was computed under (`site_root`). A call site that moved, with its
    /// node, out of the function around it (the function was inlined in place) has another
    /// root: its scope may now be the global one, which the answer reads.
    root: NodeId,
    site: DeepFunctionStamp,
    target: DeepFunctionStamp,
    result: CanInlineResult,
    /// Rust-only (performance divergence): the answers of
    /// `ExpressionDecomposer::is_side_effected_tree_unsafe` the computation's decomposers gave,
    /// in order, for trees in the call's statement (`FunctionInjector::take_decomposer_reads`).
    /// Asked again in the call's scope, they read again every name declaration and known
    /// constant the computation read outside the stamps; everything else they read lies in the
    /// root's subtree.
    decomposer_reads: Option<Arc<[(NodeId, bool)]>>,
}

#[derive(Clone, PartialEq)]
struct BodyFacts {
    modified_parameters: Option<Arc<IndexSet<JsString>>>,
    references_receiver: bool,
    has_inner_closures: bool,
}

impl BodyFacts {
    fn from_inspected(facts: crate::function_argument_injector::FunctionBodyFacts) -> Self {
        Self {
            modified_parameters: (!facts.modified_parameters.is_empty())
                .then(|| Arc::new(facts.modified_parameters)),
            references_receiver: facts.references_receiver,
            has_inner_closures: facts.has_inner_closures,
        }
    }
}

/// Rust-only (performance divergence): cached final inlining eligibility outcome computed purely
/// from `(fn_node, name, DeepFunctionStamp, max_size_after_inlining)` (excluding the enclosing
/// declaring-block `let`/`const` capture check, which is memoized separately per block per run).
#[derive(Clone)]
enum CachedFnOutcome {
    Disallowed,
    Allowed {
        inline_directly: bool,
        names_to_alias: Option<Arc<IndexSet<JsString>>>,
        references_this: bool,
        has_inner_closures: bool,
    },
}

struct FunctionFacts {
    stamp: DeepFunctionStamp,
    name: JsString,
    max_size_after_inlining: i32,
    size_reaches_limit: Option<bool>,
    direct_replacement: Option<bool>,
    non_inlinable_param: Option<bool>,
    meets_minimum_requirements: Option<bool>,
    body: Option<BodyFacts>,
    local_names: Option<bool>,
    has_inner_closures_fast: Option<bool>,
    body_has_declarations: Option<bool>,
    outcome: Option<CachedFnOutcome>,
}

impl FunctionFacts {
    /// The kept facts of `fn_node` if still current (using already-drained `recorded_deep_stamp`),
    /// else empty ones.
    fn take(
        compiler: &mut AbstractCompiler,
        fn_node: NodeId,
        name: &JsString,
        max_size_after_inlining: i32,
        now_stamp: DeepFunctionStamp,
    ) -> Option<Self> {
        (*FUNCTION_FACTS_MODE)?;
        let kept = compiler.inline_functions_facts.functions.remove(&fn_node);
        if let Some(mut kept) = kept
            && kept.max_size_after_inlining == max_size_after_inlining
            && kept.stamp == now_stamp
        {
            if kept.name != *name {
                // Only `meets_minimum_requirements` and `outcome` depend on `name`; keep the
                // name-independent facts even when an anonymous IIFE's synthetic counter shifts.
                kept.name = name.clone();
                kept.meets_minimum_requirements = None;
                kept.outcome = None;
            }
            return Some(kept);
        }
        Some(Self {
            stamp: now_stamp,
            name: name.clone(),
            max_size_after_inlining,
            size_reaches_limit: None,
            direct_replacement: None,
            non_inlinable_param: None,
            meets_minimum_requirements: None,
            body: None,
            local_names: None,
            has_inner_closures_fast: None,
            body_has_declarations: None,
            outcome: None,
        })
    }

    fn keep(self, compiler: &mut AbstractCompiler, fn_node: NodeId) {
        compiler
            .inline_functions_facts
            .functions
            .insert(fn_node, self);
    }

    /// The kept fact, or `compute`d and kept; with `CLOSURE_RS_INLINE_FUNCTION_FACTS=verify` a
    /// kept fact is computed again and compared.
    fn fact<T: Clone + PartialEq>(
        slot: &mut Option<T>,
        what: &str,
        compute: impl FnOnce() -> T,
    ) -> T {
        match slot {
            Some(kept) => {
                if *FUNCTION_FACTS_MODE == Some(true) {
                    assert!(
                        compute() == *kept,
                        "InlineFunctions: the kept {what} of a function differs from a new computation"
                    );
                }
                kept.clone()
            }
            None => slot.insert(compute()).clone(),
        }
    }

    fn size_reaches_limit(&mut self, ast: &Ast, fn_node: NodeId) -> bool {
        let max = self.max_size_after_inlining;
        Self::fact(&mut self.size_reaches_limit, "size", || {
            max <= count_ast_size_up_to_limit_readonly(ast, fn_node, max)
        })
    }

    fn direct_replacement(&mut self, ast: &Ast, fn_node: NodeId) -> bool {
        Self::fact(&mut self.direct_replacement, "direct replacement", || {
            FunctionInjector::is_direct_call_node_replacement_possible(ast, fn_node)
        })
    }

    fn non_inlinable_param(&mut self, ast: &Ast, fn_node: NodeId) -> bool {
        Self::fact(&mut self.non_inlinable_param, "parameters", || {
            InlineFunctions::has_non_inlinable_param(
                ast,
                NodeUtil::get_function_parameters(ast, fn_node),
            )
        })
    }

    fn meets_minimum_requirements(
        &mut self,
        ast: &Ast,
        injector: &FunctionInjector,
        fn_node: NodeId,
    ) -> bool {
        let name = &self.name;
        Self::fact(
            &mut self.meets_minimum_requirements,
            "minimum requirements",
            || injector.does_function_meet_minimum_requirements(ast, name, fn_node),
        )
    }

    fn body(
        &mut self,
        ast: &Ast,
        injector: &FunctionArgumentInjector,
        fn_node: NodeId,
    ) -> BodyFacts {
        Self::fact(&mut self.body, "parameter uses", || {
            BodyFacts::from_inspected(injector.inspect_function::<true>(ast, fn_node))
        })
    }

    fn local_names(&mut self, ast: &Ast, fn_node: NodeId) -> bool {
        Self::fact(&mut self.local_names, "local names", || {
            InlineFunctions::has_local_names(ast, fn_node)
        })
    }

    fn has_inner_closures_fast(&mut self, ast: &Ast, fn_node: NodeId) -> bool {
        Self::fact(&mut self.has_inner_closures_fast, "inner closures", || {
            InlineFunctions::has_inner_closures_fast(ast, fn_node)
        })
    }
}

/// Rust-only (performance divergence): read-only equivalent of `NodeUtil::count_ast_size_up_to_limit`
/// (exact pre-order visit matching `visit_pre_order_with_predicate`), callable from `&Ast` workers.
fn count_ast_size_up_to_limit_readonly(ast: &Ast, n: NodeId, limit: i32) -> i32 {
    fn walk(ast: &Ast, node: NodeId, limit: i32, size: &mut i32) {
        *size = size.wrapping_add(1);
        if *size < limit {
            let mut c = node.get_first_child(ast);
            while let Some(current) = c {
                walk(ast, current, limit, size);
                c = current.get_next(ast);
            }
        }
    }
    let mut size = 0i32;
    walk(ast, n, limit, &mut size);
    size
}

/// Rust-only: minimum user-code source characters required before spawning parallel helper threads.
const PARALLEL_USER_CHARS_THRESHOLD: usize = 1_000_000;

/// Rust-only: facts of one candidate function computed by `prefill_function_facts`.
#[derive(Default)]
struct PrefilledFacts {
    size_reaches_limit: Option<bool>,
    direct_replacement: Option<bool>,
    non_inlinable_param: Option<bool>,
    local_names: Option<bool>,
    has_inner_closures_fast: Option<bool>,
    meets_minimum_requirements: Option<bool>,
    body: Option<BodyFacts>,
}

/// Rust-only: work item for `prefill_function_facts`.
struct PrefillTask {
    fn_node: NodeId,
    name: JsString,
    is_named: bool,
    need_size: bool,
    need_direct: bool,
    need_non_inlinable_param: bool,
    need_local_names: bool,
    need_inner_closures: bool,
    need_minimum: bool,
    need_body: bool,
}

/// Rust-only: the answers of `InlineFunctions::prefill_costs`, by function node.
type PrefilledCosts = IndexMap<NodeId, (function_injector::CostQuery, bool)>;

pub static MISSED_REQUIRED_INLINING: DiagnosticType = DiagnosticType::warning(
    "JSC_MISSED_REQUIRED_INLINING",
    "function {1} annotated @requireInlining could not be inlined here",
);

pub struct InlineFunctions {
    // TODO(nicksantos): This needs to be completely rewritten to use scopes
    // to do variable lookups. Right now, it assumes that all functions are
    // uniquely named variables. There's currently a stopgap scope-check
    // to ensure that this doesn't produce invalid code. But in the long run,
    // this needs a major refactor.
    fns: IndexMap<JsString, FunctionState>,
    anon_fns: IndexMap<NodeId, JsString>,

    injector: FunctionInjector,
    function_argument_injector: Rc<FunctionArgumentInjector>,

    reach: Reach,
    assume_strict_this: bool,

    enforce_max_size_after_inlining: bool,
    max_size_after_inlining: i32,
    /// Rust-only: how often the injector asked the compiler's unique name supplier for a name
    /// (`FindCandidatesReferences::maybe_add_reference_using_mode` keeps no answer whose
    /// computation asked: a kept answer skips the computation, and the names asked for later
    /// would differ).
    supplier_calls: Arc<std::sync::atomic::AtomicU64>,
}

impl InlineFunctions {
    // port: InlineFunctions#InlineFunctions
    pub fn new(
        compiler: &AbstractCompiler,
        safe_name_id_supplier: Arc<dyn Fn() -> String + Send + Sync>,
        reach: Reach,
        assume_strict_this: bool,
        max_size_after_inlining: i32,
    ) -> Self {
        check_argument!(reach != Reach::NONE);

        // TODO(b/124253050): Update bookkeeping logic and reenable method call inliing.
        // Method call decomposition creates new call nodes after all the analysis
        // is done, which would cause such calls to function to be left behind after
        // the function itself is removed.  The function inliner need to be made
        // aware of these new calls in order to enable it.

        let function_argument_injector =
            Rc::new(FunctionArgumentInjector::new(compiler.get_ast_analyzer()));
        // Rust-only: counts the names asked for (`supplier_calls`).
        let supplier_calls = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let safe_name_id_supplier: Arc<dyn Fn() -> String + Send + Sync> = {
            let supplier_calls = Arc::clone(&supplier_calls);
            Arc::new(move || {
                supplier_calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                safe_name_id_supplier()
            })
        };
        let injector = function_injector::Builder::new(compiler)
            .safe_name_id_supplier(safe_name_id_supplier)
            .assume_strict_this(assume_strict_this)
            .function_argument_injector(function_argument_injector.clone())
            .build(compiler);
        Self {
            fns: IndexMap::<_, _>::default(),
            anon_fns: IndexMap::<_, _>::default(),
            injector,
            function_argument_injector,
            reach,
            assume_strict_this,
            enforce_max_size_after_inlining: max_size_after_inlining
                != CompilerOptions::UNLIMITED_FUN_SIZE_AFTER_INLINING,
            max_size_after_inlining,
            supplier_calls,
        }
    }

    /// Rust-only (performance divergence): prefills all read-only `FunctionFacts`
    /// (`size_reaches_limit`, `local_names`, `has_inner_closures_fast`, `direct_replacement`,
    /// `non_inlinable_param`, `meets_minimum_requirements`, and `body`) on worker threads in
    /// large batches for candidate functions (both subtree events and split top-level/nested
    /// functions) whose cached facts are missing or stale, strictly gated on user-code size.
    fn prefill_function_facts(
        &self,
        compiler: &mut AbstractCompiler,
        root: NodeId,
        units: &[InlineFnUnit],
        cache: &LookupMap<NodeId, CachedCandidateUnit>,
        failed_units: &LookupSet<NodeId>,
    ) {
        let Some(verify) = *FACTS_PREFILL_MODE else {
            return;
        };
        if FUNCTION_FACTS_MODE.is_none() {
            return;
        }
        let root_chars = crate::parallel_parse::root_source_chars(&compiler.ast, root);
        if root_chars < PARALLEL_USER_CHARS_THRESHOLD {
            return;
        }
        SyntacticScopeCache::drain_changes(compiler);
        let max = self.max_size_after_inlining;
        let enforce_max_size = self.enforce_max_size_after_inlining;
        let reach_includes_globals = self.reach.includes_globals();
        let fast_closure_reject =
            !compiler.is_debug_logging_enabled() && *FUNCTION_FACTS_MODE != Some(true);
        let ast = &compiler.ast;
        let scope_cache = &compiler.syntactic_scope_cache;
        let kept_fns = &compiler.inline_functions_facts.functions;

        let mut todo: Vec<PrefillTask> = Vec::new();
        let mut push_candidate = |fn_node: NodeId, name: Option<&JsString>| {
            let is_named = name.is_some();
            let now_stamp = scope_cache.recorded_deep_stamp(fn_node);
            let kept = kept_fns
                .get(&fn_node)
                .filter(|k| k.max_size_after_inlining == max && k.stamp == now_stamp);
            if fast_closure_reject
                && kept.is_some_and(|k| k.outcome.is_some() && name.is_none_or(|n| k.name == *n))
            {
                return;
            }
            if Self::has_no_inline_annotation(ast, fn_node) {
                return;
            }
            if enforce_max_size && kept.is_some_and(|k| k.size_reaches_limit == Some(true)) {
                return;
            }
            if fast_closure_reject
                && kept.is_some_and(|k| {
                    k.local_names == Some(true) && k.has_inner_closures_fast == Some(true)
                })
            {
                return;
            }
            let need_size = enforce_max_size && kept.is_none_or(|k| k.size_reaches_limit.is_none());
            let need_direct = kept.is_none_or(|k| k.direct_replacement.is_none());
            let need_non_inlinable_param = kept.is_none_or(|k| k.non_inlinable_param.is_none());
            let need_local_names = kept.is_none_or(|k| k.local_names.is_none());
            let need_inner_closures = fast_closure_reject
                && kept.is_none_or(|k| k.body.is_none() && k.has_inner_closures_fast.is_none());
            let need_minimum = name.is_some_and(|n| {
                kept.is_none_or(|k| k.name != *n || k.meets_minimum_requirements.is_none())
            });
            let failed_minimum = name.is_some_and(|n| {
                kept.is_some_and(|k| k.name == *n && k.meets_minimum_requirements == Some(false))
            });
            let need_body = !failed_minimum
                && kept.is_none_or(|k| k.body.is_none() && k.non_inlinable_param != Some(true));
            if need_size || need_direct || need_non_inlinable_param || need_minimum || need_body {
                todo.push(PrefillTask {
                    fn_node,
                    name: name.cloned().unwrap_or_else(|| JsString::from("")),
                    is_named,
                    need_size,
                    need_direct,
                    need_non_inlinable_param,
                    need_local_names,
                    need_inner_closures,
                    need_minimum,
                    need_body,
                });
            }
        };

        let resolve_named = |node: NodeId| -> Option<(NodeId, &JsString)> {
            match node.get_token(ast) {
                Token::VAR | Token::LET | Token::CONST => {
                    let name_node = node.get_first_child(ast)?;
                    let f = name_node.get_first_child(ast)?;
                    (name_node.is_name(ast) && f.is_function(ast))
                        .then(|| (f, name_node.get_string_ref(ast)))
                }
                Token::FUNCTION => {
                    Some((node, node.get_first_child(ast).unwrap().get_string_ref(ast)))
                }
                _ => None,
            }
        };

        let resolve_expr = |call_node: NodeId| -> Option<NodeId> {
            let first = call_node.get_first_child(ast)?;
            if first.is_function(ast) {
                Some(first)
            } else if NodeUtil::is_function_object_call(ast, call_node)
                && let Some(recv) = first.get_first_child(ast)
                && recv.is_function(ast)
            {
                Some(recv)
            } else {
                None
            }
        };

        for unit in units {
            match unit.kind {
                CacheUnitKind::SplitFnExit {
                    fn_node,
                    emit_named_decl,
                    ..
                } => {
                    if emit_named_decl
                        && (reach_includes_globals || !unit.in_global_hoist_scope)
                        && let Some((f, name)) = resolve_named(fn_node)
                    {
                        push_candidate(f, Some(name));
                    }
                }
                CacheUnitKind::SplitNamedExit { node } => {
                    if (reach_includes_globals || !unit.in_global_hoist_scope)
                        && let Some((f, name)) = resolve_named(node)
                    {
                        push_candidate(f, Some(name));
                    }
                }
                CacheUnitKind::SplitCallExit { call_node } => {
                    if (reach_includes_globals || !unit.in_global_hoist_scope)
                        && let Some(f) = resolve_expr(call_node)
                    {
                        push_candidate(f, None);
                    }
                }
                CacheUnitKind::Subtree => {
                    let node0 = unit.nodes[0];
                    if !failed_units.contains(&node0)
                        && let Some(entry) = cache.get(&node0)
                    {
                        for event in entry.events.iter() {
                            match *event {
                                CandidateFnEvent::Named { node, .. } => {
                                    if let Some((f, name)) = resolve_named(node) {
                                        push_candidate(f, Some(name));
                                    }
                                }
                                CandidateFnEvent::Expr { call_node, .. } => {
                                    if let Some(f) = resolve_expr(call_node) {
                                        push_candidate(f, None);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        let threads = crate::parallel_parse::parallel_thread_count_for_chars(
            todo.len(),
            256,
            root_chars,
            500_000,
            8,
        );
        if threads < 2 {
            return;
        }
        // Large pieces: a few batches per thread, merged in order.
        let batch = todo.len().div_ceil(threads * 2);
        let batches: Vec<&[PrefillTask]> = todo.chunks(batch).collect();
        let mut computed: Vec<Option<Vec<PrefilledFacts>>> =
            (0..batches.len()).map(|_| None).collect();
        {
            let ast = &compiler.ast;
            for results in crate::parallel_parse::run_scoped_indexed(
                "closure-inlinefacts",
                threads,
                &batches,
                |_, items| {
                    catch_unwind(AssertUnwindSafe(|| {
                        items
                            .iter()
                            .map(|task| {
                                let fn_node = task.fn_node;
                                let mut out = PrefilledFacts::default();
                                if task.need_size && !Self::is_always_inlinable(ast, fn_node) {
                                    let reaches = max
                                        <= count_ast_size_up_to_limit_readonly(ast, fn_node, max);
                                    out.size_reaches_limit = Some(reaches);
                                    if reaches {
                                        return out;
                                    }
                                }
                                if fast_closure_reject
                                    && task.need_inner_closures
                                    && !Self::has_require_inlining_annotation(ast, fn_node)
                                {
                                    let has_local = Self::has_local_names(ast, fn_node);
                                    out.local_names = Some(has_local);
                                    if has_local {
                                        let has_inner = Self::has_inner_closures_fast(ast, fn_node);
                                        out.has_inner_closures_fast = Some(has_inner);
                                        if has_inner {
                                            return out;
                                        }
                                    }
                                }
                                if task.need_direct {
                                    out.direct_replacement = Some(
                                        FunctionInjector::is_direct_call_node_replacement_possible(
                                            ast, fn_node,
                                        ),
                                    );
                                }
                                if task.need_non_inlinable_param {
                                    out.non_inlinable_param = Some(Self::has_non_inlinable_param(
                                        ast,
                                        NodeUtil::get_function_parameters(ast, fn_node),
                                    ));
                                }
                                if task.need_minimum {
                                    out.meets_minimum_requirements = Some(
                                        FunctionInjector::function_meets_minimum_requirements(
                                            ast, &task.name, fn_node,
                                        ),
                                    );
                                }
                                if task.need_body
                                    && out.non_inlinable_param != Some(true)
                                    && out.meets_minimum_requirements != Some(false)
                                {
                                    let facts = FunctionArgumentInjector::inspect_function_body::<
                                        true,
                                    >(ast, fn_node);
                                    let has_inner = facts.has_inner_closures;
                                    out.body = Some(BodyFacts::from_inspected(facts));
                                    if has_inner
                                        && out.local_names.is_none()
                                        && task.need_local_names
                                    {
                                        out.local_names = Some(Self::has_local_names(ast, fn_node));
                                    }
                                }
                                out
                            })
                            .collect::<Vec<_>>()
                    }))
                    .ok()
                },
            ) {
                for (index, result) in results {
                    computed[index] = Some(result);
                }
            }
        }
        for (items, results) in batches.iter().zip(computed) {
            // A batch whose computation failed is left to the pass, where the failure surfaces.
            let Some(results) = results else {
                continue;
            };
            for (task, pf) in items.iter().zip(results) {
                let fn_node = task.fn_node;
                if verify {
                    if let Some(reaches) = pf.size_reaches_limit {
                        assert!(
                            reaches
                                == (max
                                    <= NodeUtil::count_ast_size_up_to_limit(
                                        compiler, fn_node, max
                                    )),
                            "InlineFunctions: the prefilled size_reaches_limit of {} differs",
                            task.name.to_string_lossy()
                        );
                    }
                    if let Some(direct) = pf.direct_replacement {
                        assert!(
                            direct
                                == FunctionInjector::is_direct_call_node_replacement_possible(
                                    compiler, fn_node
                                ),
                            "InlineFunctions: the prefilled direct_replacement of {} differs",
                            task.name.to_string_lossy()
                        );
                    }
                    if let Some(non_inlinable) = pf.non_inlinable_param {
                        assert!(
                            non_inlinable
                                == Self::has_non_inlinable_param(
                                    compiler,
                                    NodeUtil::get_function_parameters(compiler, fn_node),
                                ),
                            "InlineFunctions: the prefilled non_inlinable_param of {} differs",
                            task.name.to_string_lossy()
                        );
                    }
                    if let Some(local_names) = pf.local_names {
                        assert!(
                            local_names == Self::has_local_names(compiler, fn_node),
                            "InlineFunctions: the prefilled local_names of {} differs",
                            task.name.to_string_lossy()
                        );
                    }
                    if let Some(has_inner) = pf.has_inner_closures_fast {
                        assert!(
                            has_inner == Self::has_inner_closures_fast(compiler, fn_node),
                            "InlineFunctions: the prefilled has_inner_closures_fast of {} differs",
                            task.name.to_string_lossy()
                        );
                    }
                    if let Some(minimum) = pf.meets_minimum_requirements {
                        assert!(
                            minimum
                                == self.injector.does_function_meet_minimum_requirements(
                                    compiler, &task.name, fn_node
                                ),
                            "InlineFunctions: the prefilled minimum requirements of {} differ",
                            task.name.to_string_lossy()
                        );
                    }
                    if let Some(body) = &pf.body {
                        let facts = self
                            .function_argument_injector
                            .inspect_function::<true>(compiler, fn_node);
                        let expected_mods = body.modified_parameters.as_deref();
                        let mods_match = match expected_mods {
                            None => facts.modified_parameters.is_empty(),
                            Some(set) => *set == facts.modified_parameters,
                        };
                        assert!(
                            mods_match
                                && body.references_receiver == facts.references_receiver
                                && body.has_inner_closures == facts.has_inner_closures,
                            "InlineFunctions: the prefilled parameter uses of {} differ",
                            task.name.to_string_lossy()
                        );
                    }
                }
                let now_stamp = compiler.syntactic_scope_cache.recorded_deep_stamp(fn_node);
                let kept_entry = compiler.inline_functions_facts.functions.get_mut(&fn_node);
                let facts = match kept_entry {
                    Some(kept)
                        if kept.max_size_after_inlining == max && kept.stamp == now_stamp =>
                    {
                        if task.is_named && kept.name != task.name {
                            kept.name = task.name.clone();
                            kept.meets_minimum_requirements = None;
                            kept.outcome = None;
                        }
                        kept
                    }
                    _ => {
                        let fresh = FunctionFacts {
                            stamp: now_stamp,
                            name: task.name.clone(),
                            max_size_after_inlining: max,
                            size_reaches_limit: None,
                            direct_replacement: None,
                            non_inlinable_param: None,
                            meets_minimum_requirements: None,
                            body: None,
                            local_names: None,
                            has_inner_closures_fast: None,
                            body_has_declarations: None,
                            outcome: None,
                        };
                        compiler
                            .inline_functions_facts
                            .functions
                            .insert(fn_node, fresh);
                        compiler
                            .inline_functions_facts
                            .functions
                            .get_mut(&fn_node)
                            .unwrap()
                    }
                };
                if facts.size_reaches_limit.is_none() {
                    facts.size_reaches_limit = pf.size_reaches_limit;
                }
                if facts.direct_replacement.is_none() {
                    facts.direct_replacement = pf.direct_replacement;
                }
                if facts.non_inlinable_param.is_none() {
                    facts.non_inlinable_param = pf.non_inlinable_param;
                }
                if facts.local_names.is_none() {
                    facts.local_names = pf.local_names;
                }
                if facts.has_inner_closures_fast.is_none() {
                    facts.has_inner_closures_fast = pf.has_inner_closures_fast;
                }
                if facts.meets_minimum_requirements.is_none() {
                    facts.meets_minimum_requirements = pf.meets_minimum_requirements;
                }
                if facts.body.is_none() {
                    facts.body = pf.body;
                }
            }
        }
    }

    // port: InlineFunctions#getOrCreateFunctionState
    fn get_or_create_function_state(&mut self, fn_name: &JsString) -> &mut FunctionState {
        self.fns
            .entry(fn_name.clone())
            .or_insert_with(FunctionState::new)
    }

    // port: InlineFunctions#isAlwaysInlinable
    fn is_always_inlinable(ast: &Ast, r#fn: NodeId) -> bool {
        check_argument!(r#fn.is_function(ast));
        let body = NodeUtil::get_function_body(ast, r#fn);
        (!body.has_children(ast))
            || (body.has_one_child(ast) && body.get_first_child(ast).unwrap().is_return(ast))
    }

    /// Rust-only (performance divergence): cached `NodeUtil::count_ast_size_up_to_limit` by
    /// `(node, DeepFunctionStamp)` so giant containing functions are counted once across call
    /// sites and across passes while unchanged.
    fn cached_ast_size_up_to_limit(
        compiler: &mut AbstractCompiler,
        node: NodeId,
        limit: i32,
    ) -> i32 {
        let mode = *CALLSITE_PRESCREEN_MODE;
        if mode == CallsitePrescreenMode::Off || FUNCTION_FACTS_MODE.is_none() {
            return NodeUtil::count_ast_size_up_to_limit(compiler, node, limit);
        }
        let stamp = SyntacticScopeCache::deep_function_stamp(compiler, node);
        let cache = &mut compiler.inline_functions_facts;
        if cache.ast_size_limit != limit {
            cache.ast_sizes.clear();
            cache.ast_size_limit = limit;
        }
        if let Some(&(kept_stamp, kept_size)) = cache.ast_sizes.get(&node)
            && kept_stamp == stamp
        {
            if mode == CallsitePrescreenMode::Verify || *FUNCTION_FACTS_MODE == Some(true) {
                let fresh = NodeUtil::count_ast_size_up_to_limit(compiler, node, limit);
                assert_eq!(
                    kept_size,
                    fresh,
                    "InlineFunctions: cached ast_size_up_to_limit differs for {}",
                    node.to_string(&compiler.ast)
                );
            }
            return kept_size;
        }
        let size = count_ast_size_up_to_limit_readonly(&compiler.ast, node, limit);
        compiler
            .inline_functions_facts
            .ast_sizes
            .insert(node, (stamp, size));
        size
    }

    // port: InlineFunctions#targetSizeAfterInlineExceedsLimit
    fn target_size_after_inline_exceeds_limit(
        max_size_after_inlining: i32,
        compiler: &mut AbstractCompiler,
        containing_function: Option<NodeId>,
        function_state: &FunctionState,
    ) -> bool {
        // Always inline at the top level,
        // unless maybeAddFunction has marked functionState as not inlinable.
        let Some(containing_function) = containing_function else {
            return false;
        };
        let inlined_fun = function_state.get_fn().get_function_node(compiler);
        if Self::is_always_inlinable(compiler, inlined_fun) {
            return false;
        }

        let inlined_fun_body = NodeUtil::get_function_body(compiler, inlined_fun);
        let inlined_fun_size =
            Self::cached_ast_size_up_to_limit(compiler, inlined_fun_body, max_size_after_inlining);
        let target_fun_size = Self::cached_ast_size_up_to_limit(
            compiler,
            containing_function,
            max_size_after_inlining,
        );
        inlined_fun_size + target_fun_size > max_size_after_inlining
    }

    /// Updates the FunctionState object for the given function. Checks if the given function
    /// matches the criteria for an inlinable function.
    // port: InlineFunctions#maybeAddFunction
    #[allow(clippy::nonminimal_bool)] // Java's checkState expression.
    fn maybe_add_function(
        &mut self,
        compiler: &mut AbstractCompiler,
        r#fn: Function,
        chunk: Option<JSChunk>,
        block_has_let_const: &mut LookupMap<NodeId, bool>,
    ) {
        let name = r#fn.get_name(compiler);
        self.get_or_create_function_state(&name);
        // Rust-only: `fn` moves into the FunctionState below; its FUNCTION node is read first.
        let fn_node = r#fn.get_function_node(compiler);
        let skip_require_check = self.update_function_state_for_inlining(
            compiler,
            r#fn,
            chunk,
            &name,
            block_has_let_const,
        );
        if !skip_require_check {
            let function_state = &self.fns[&name];
            check_state!(
                !(Self::has_require_inlining_annotation(compiler, fn_node)
                    && !function_state.can_inline())
            );
        }
    }

    /// Rust-only (performance divergence): memoized per-run check of whether `block` contains any
    /// `let` or `const` declaration, eliminating O(N^2) re-walks of giant top-level blocks holding
    /// hundreds of `var f = function(){}` declarations.
    #[inline]
    fn block_contains_let_or_const(
        ast: &Ast,
        block: NodeId,
        memo: &mut LookupMap<NodeId, bool>,
    ) -> bool {
        if let Some(&cached) = memo.get(&block) {
            return cached;
        }
        static LET_CONST: TokenSet = TokenSet::of(&[Token::LET, Token::CONST]);
        let found = block.subtree_has(ast, &LET_CONST, |_, _| true);
        memo.insert(block, found);
        found
    }

    /// Updates the FunctionState object for the given function. Checks if the given function
    /// matches the criteria for an inlinable function.
    ///
    /// Java passes the FunctionState of `name`; here it is looked up in `fns`. Rust-only: borrows
    /// cached `CachedFnOutcome` in place when unchanged (returning `true` if `@requireInlining`
    /// was already verified when computing that cached outcome), else takes `FunctionFacts`
    /// around the Java method's body.
    fn update_function_state_for_inlining(
        &mut self,
        compiler: &mut AbstractCompiler,
        r#fn: Function,
        chunk: Option<JSChunk>,
        name: &JsString,
        block_has_let_const: &mut LookupMap<NodeId, bool>,
    ) -> bool {
        // Rust-only (performance divergence): see `FunctionFactsCache`.
        let fn_node = r#fn.get_function_node(compiler);
        let now_stamp = compiler.syntactic_scope_cache.recorded_deep_stamp(fn_node);
        let debug_logging = compiler.is_debug_logging_enabled();
        let can_use_cached_outcome = *FUNCTION_FACTS_MODE == Some(false) && !debug_logging;

        if can_use_cached_outcome {
            let function_state = self.fns.get_mut(name).unwrap();
            if function_state.has_existing_function_definition() {
                function_state.disallow_inlining(
                    compiler,
                    DisallowInliningReason::MULTIPLE_FUNCTION_DEFINITIONS,
                );
                return false;
            }
            if let Some(kept) = compiler.inline_functions_facts.functions.get(&fn_node)
                && kept.max_size_after_inlining == self.max_size_after_inlining
                && kept.stamp == now_stamp
                && kept.name == *name
                && let Some(outcome) = kept.outcome.clone()
            {
                match outcome {
                    CachedFnOutcome::Disallowed => {
                        function_state.inline = false;
                        function_state.references = None;
                        function_state.remove = false;
                        return true;
                    }
                    CachedFnOutcome::Allowed {
                        inline_directly,
                        names_to_alias,
                        references_this,
                        has_inner_closures,
                    } => {
                        if function_state.can_inline() {
                            function_state.set_fn(r#fn);
                            if inline_directly {
                                function_state.inline_directly(true);
                            }
                            function_state.set_chunk(chunk);
                            if let Some(modified_parameters) = names_to_alias {
                                function_state.set_names_to_alias(modified_parameters);
                            }
                            if references_this {
                                function_state.set_references_this(true);
                            }
                            if has_inner_closures {
                                function_state.set_has_inner_closures(true);
                            }
                            if fn_node
                                .get_grandparent(compiler)
                                .is_some_and(|gp| gp.is_var(compiler))
                            {
                                let block = function_state
                                    .get_fn()
                                    .get_declaring_block(compiler)
                                    .unwrap();
                                if block.is_block(compiler)
                                    && !block.get_parent(compiler).unwrap().is_function(compiler)
                                    && Self::block_contains_let_or_const(
                                        compiler,
                                        block,
                                        block_has_let_const,
                                    )
                                {
                                    function_state.disallow_inlining(
                                        compiler,
                                        DisallowInliningReason::CAPTURED_VARIABLE_NOT_IN_SCOPE,
                                    );
                                    return false;
                                }
                            }
                        }
                        return true;
                    }
                }
            }
        }

        let mut facts = FunctionFacts::take(
            compiler,
            fn_node,
            name,
            self.max_size_after_inlining,
            now_stamp,
        );
        self.update_function_state_with_facts(
            compiler,
            r#fn,
            chunk,
            name,
            &mut facts,
            block_has_let_const,
        );
        if let Some(facts) = facts {
            facts.keep(compiler, fn_node);
        }
        false
    }

    // port: InlineFunctions#updateFunctionStateForInlining
    fn update_function_state_with_facts(
        &mut self,
        compiler: &mut AbstractCompiler,
        r#fn: Function,
        chunk: Option<JSChunk>,
        name: &JsString,
        facts: &mut Option<FunctionFacts>,
        block_has_let_const: &mut LookupMap<NodeId, bool>,
    ) {
        // TODO(johnlenz): Maybe "smarten" FunctionState by adding this logic to it?
        let Self {
            fns,
            injector,
            function_argument_injector,
            enforce_max_size_after_inlining,
            max_size_after_inlining,
            ..
        } = self;
        let function_state = fns.get_mut(name).unwrap();

        // If the function has multiple definitions, don't inline it.
        if function_state.has_existing_function_definition() {
            function_state.disallow_inlining(
                compiler,
                DisallowInliningReason::MULTIPLE_FUNCTION_DEFINITIONS,
            );
            return;
        }
        let fn_node = r#fn.get_function_node(compiler);
        let debug_logging = compiler.is_debug_logging_enabled();
        let started_can_inline = function_state.can_inline();

        if Self::has_no_inline_annotation(compiler, fn_node) {
            function_state
                .disallow_inlining(compiler, DisallowInliningReason::NO_INLINE_ANNOTATION);
            if let Some(facts) = facts
                && !Self::has_require_inlining_annotation(compiler, fn_node)
            {
                facts.outcome = Some(CachedFnOutcome::Disallowed);
            }
            return;
        }

        if *enforce_max_size_after_inlining
            && !Self::is_always_inlinable(compiler, fn_node)
            && match facts {
                Some(facts) => facts.size_reaches_limit(compiler, fn_node),
                None => {
                    *max_size_after_inlining
                        <= NodeUtil::count_ast_size_up_to_limit(
                            compiler,
                            fn_node,
                            *max_size_after_inlining,
                        )
                }
            }
        {
            function_state
                .disallow_inlining(compiler, DisallowInliningReason::TARGET_SIZE_EXCEEDS_LIMIT);
            if let Some(facts) = facts
                && !Self::has_require_inlining_annotation(compiler, fn_node)
            {
                facts.outcome = Some(CachedFnOutcome::Disallowed);
            }
            return;
        }

        // verify the function hasn't already been marked as "don't inline"
        if started_can_inline {
            // store it for use when inlining.
            function_state.set_fn(r#fn);

            // Rust-only (performance divergence): a function with both local names (parameters or
            // shallow declarations) and an inner closure is always rejected below with
            // `HAS_LOCAL_NAMES` (or an earlier `disallow_inlining` reason), leaving
            // `inline=false, remove=false, references=None`. Checking this short-circuiting
            // predicate first avoids walking giant multi-hundred-KB IIFEs three times in
            // `doesFunctionMeetMinimumRequirements` and `inspectFunction`. Skipped when debug
            // logging is enabled (which reports the exact `DisallowInliningReason` on
            // `@requireInlining` functions) or under `CLOSURE_RS_INLINE_FUNCTION_FACTS=verify`.
            if !debug_logging
                && *FUNCTION_FACTS_MODE != Some(true)
                && !Self::has_require_inlining_annotation(compiler, fn_node)
                && facts.as_ref().is_none_or(|f| f.body.is_none())
            {
                let has_local = match facts {
                    Some(facts) => facts.local_names(compiler, fn_node),
                    None => Self::has_local_names(compiler, fn_node),
                };
                if has_local {
                    let has_inner = match facts {
                        Some(facts) => facts.has_inner_closures_fast(compiler, fn_node),
                        None => Self::has_inner_closures_fast(compiler, fn_node),
                    };
                    if has_inner {
                        function_state
                            .disallow_inlining(compiler, DisallowInliningReason::HAS_LOCAL_NAMES);
                        if let Some(facts) = facts {
                            facts.outcome = Some(CachedFnOutcome::Disallowed);
                        }
                        return;
                    }
                }
            }

            if match facts {
                Some(facts) => facts.direct_replacement(compiler, fn_node),
                None => FunctionInjector::is_direct_call_node_replacement_possible(
                    compiler,
                    function_state.get_fn().get_function_node(compiler),
                ),
            } {
                function_state.inline_directly(true);
            }

            if match facts {
                Some(facts) => facts.non_inlinable_param(compiler, fn_node),
                None => Self::has_non_inlinable_param(
                    compiler,
                    NodeUtil::get_function_parameters(compiler, fn_node),
                ),
            } {
                function_state
                    .disallow_inlining(compiler, DisallowInliningReason::NON_INLINABLE_PARAM);
            }

            // verify the function meets all the requirements.
            // TODO(johnlenz): Minimum requirement checks are about 5% of the
            // run-time cost of this pass.
            if !Self::is_candidate_function(compiler, injector, function_state.get_fn(), facts) {
                // It doesn't meet the requirements.
                function_state
                    .disallow_inlining(compiler, DisallowInliningReason::NOT_CANDIDATE_FUNCTION);
            }

            // Set the chunk and gather names that need temporaries.
            if function_state.can_inline() {
                function_state.set_chunk(chunk);

                let body = match facts {
                    Some(facts) => facts.body(compiler, function_argument_injector, fn_node),
                    None => BodyFacts::from_inspected(
                        function_argument_injector.inspect_function::<true>(compiler, fn_node),
                    ),
                };
                if let Some(modified_parameters) = body.modified_parameters {
                    function_state.inline_directly(false);
                    function_state.set_names_to_alias(modified_parameters);
                }
                if body.references_receiver {
                    function_state.set_references_this(true);
                }
                if body.has_inner_closures {
                    function_state.set_has_inner_closures(true);
                    // If there are inner functions, we can inline into global scope
                    // if there are no local vars or named functions.
                    // TODO(johnlenz): this can be improved by looking at the possible
                    // values for locals.  If there are simple values, or constants
                    // we could still inline.
                    if match facts {
                        Some(facts) => facts.local_names(compiler, fn_node),
                        None => Self::has_local_names(compiler, fn_node),
                    } {
                        function_state
                            .disallow_inlining(compiler, DisallowInliningReason::HAS_LOCAL_NAMES);
                    }
                }
            }

            if fn_node.is_generator_function(compiler) {
                function_state
                    .disallow_inlining(compiler, DisallowInliningReason::GENERATOR_FUNCTION);
            }

            if fn_node.is_async_function(compiler) {
                function_state.disallow_inlining(compiler, DisallowInliningReason::ASYNC_FUNCTION);
            }

            // Record the pure fn-local outcome before checking the enclosing declaring block.
            if let Some(facts) = facts {
                if function_state.can_inline() {
                    facts.outcome = Some(CachedFnOutcome::Allowed {
                        inline_directly: function_state.can_inline_directly(),
                        names_to_alias: function_state.names_to_alias.clone(),
                        references_this: function_state.get_references_this(),
                        has_inner_closures: function_state.has_inner_closures(),
                    });
                } else if !Self::has_require_inlining_annotation(compiler, fn_node) {
                    facts.outcome = Some(CachedFnOutcome::Disallowed);
                }
            }

            if (function_state.can_inline() || debug_logging)
                && fn_node.get_grandparent(compiler).unwrap().is_var(compiler)
            {
                let block = function_state
                    .get_fn()
                    .get_declaring_block(compiler)
                    .unwrap();
                if block.is_block(compiler)
                    && !block.get_parent(compiler).unwrap().is_function(compiler)
                    && Self::block_contains_let_or_const(compiler, block, block_has_let_const)
                {
                    // The function might capture a variable that's not in scope at the call
                    // site, so don't inline.
                    function_state.disallow_inlining(
                        compiler,
                        DisallowInliningReason::CAPTURED_VARIABLE_NOT_IN_SCOPE,
                    );
                }
            }
        }
    }

    // port: InlineFunctions#hasNoInlineAnnotation
    fn has_no_inline_annotation(ast: &Ast, fn_node: NodeId) -> bool {
        let js_doc_info = NodeUtil::get_best_jsdoc_info(ast, fn_node);
        js_doc_info.is_some_and(|js_doc_info| js_doc_info.is_no_inline())
    }

    // port: InlineFunctions#hasEncourageInliningAnnotation
    fn has_encourage_inlining_annotation(ast: &Ast, fn_node: NodeId) -> bool {
        let js_doc_info = NodeUtil::get_best_jsdoc_info(ast, fn_node);
        js_doc_info.is_some_and(|js_doc_info| js_doc_info.is_encourage_inlining())
    }

    // port: InlineFunctions#hasRequireInliningAnnotation
    fn has_require_inlining_annotation(ast: &Ast, fn_node: NodeId) -> bool {
        let js_doc_info = NodeUtil::get_best_jsdoc_info(ast, fn_node);
        js_doc_info.is_some_and(|js_doc_info| js_doc_info.is_require_inlining())
    }

    /// Rust-only (performance divergence): short-circuiting check equivalent to
    /// `FunctionArgumentInjector::inspect_function_body::<true>(ast, fn_node).has_inner_closures`.
    fn has_inner_closures_fast(ast: &Ast, fn_node: NodeId) -> bool {
        static CLOSURES: TokenSet = TokenSet::of(&[
            Token::FUNCTION,
            Token::MEMBER_FIELD_DEF,
            Token::COMPUTED_FIELD_DEF,
        ]);
        let body = fn_node.get_last_child(ast).unwrap();
        body.subtree_has(ast, &CLOSURES, |n, token| {
            token == Token::FUNCTION
                || NodeUtil::non_static_class_field_initializer(ast, n).is_some()
        })
    }

    fn body_has_declarations(ast: &Ast, fn_node: NodeId) -> bool {
        let block = NodeUtil::get_function_body(ast, fn_node);
        NodeUtil::has(
            ast,
            block,
            &|ast, n| MatchDeclaration.apply(ast, n),
            &|ast, n| MatchShallowStatement.apply(ast, n),
        )
    }

    /// `fn_node` is the function to inspect. Returns whether the function has parameters,
    /// var/const/let, class, or function declarations.
    // port: InlineFunctions#hasLocalNames
    fn has_local_names(ast: &Ast, fn_node: NodeId) -> bool {
        NodeUtil::get_function_parameters(ast, fn_node).has_children(ast)
            || Self::body_has_declarations(ast, fn_node)
    }

    /// Checks if the given function matches the criteria for an inlinable function.
    // port: InlineFunctions#isCandidateFunction
    fn is_candidate_function(
        compiler: &AbstractCompiler,
        injector: &FunctionInjector,
        r#fn: &Function,
        facts: &mut Option<FunctionFacts>,
    ) -> bool {
        // Don't inline exported functions.
        let fn_name = r#fn.get_name(compiler);
        if compiler.get_coding_convention().is_exported_name(&fn_name) {
            // TODO(johnlenz): Should we allow internal references to be inlined?
            // An exported name can be replaced externally, any inlined instance
            // would not reflect this change.
            // To allow inlining we need to be able to distinguish between exports
            // that are used in a read-only fashion and those that can be replaced
            // by external definitions.
            return false;
        }

        // Don't inline this special function
        if compiler
            .get_coding_convention()
            .is_property_rename_function(compiler, r#fn.get_name_node(compiler))
        {
            return false;
        }

        let fn_node = r#fn.get_function_node(compiler);
        match facts {
            // The facts are kept for this name.
            Some(facts) => facts.meets_minimum_requirements(compiler, injector, fn_node),
            None => injector.does_function_meet_minimum_requirements(compiler, &fn_name, fn_node),
        }
    }

    /// Returns whether the name is used in a way that might be a candidate for inlining.
    // port: InlineFunctions#isCandidateUsage
    #[inline]
    fn is_candidate_usage(ast: &Ast, name: NodeId) -> bool {
        let parent = name.get_parent(ast).unwrap();
        Self::is_candidate_usage_with_parent(ast, name, parent)
    }

    /// Rust-only (performance divergence): single-dispatch `is_candidate_usage` taking the
    /// already-known `parent` node from the walker.
    #[inline]
    fn is_candidate_usage_with_parent(ast: &Ast, name: NodeId, parent: NodeId) -> bool {
        check_state!(name.is_name(ast));
        match parent.get_token(ast) {
            Token::VAR | Token::LET | Token::CONST | Token::FUNCTION => true,
            Token::CALL | Token::OPTCHAIN_CALL => parent.get_first_child(ast) == Some(name),
            Token::GETPROP => {
                if parent.get_string_ref(ast) == "call" {
                    let grandparent = parent.get_parent(ast).unwrap();
                    grandparent.is_call(ast) && grandparent.get_first_child(ast) == Some(parent)
                } else {
                    false
                }
            }
            Token::GETELEM => {
                if Some(name) == parent.get_first_child(ast)
                    && let Some(second) = name.get_next(ast)
                    && second.is_string_lit(ast)
                    && second.get_string_ref(ast) == "call"
                {
                    let grandparent = parent.get_parent(ast).unwrap();
                    grandparent.is_call(ast) && grandparent.get_first_child(ast) == Some(parent)
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    /// Remove entries that aren't a valid inline candidates, from the list of encountered names.
    // port: InlineFunctions#trimCandidatesNotMeetingMinimumRequirements
    fn trim_candidates_not_meeting_minimum_requirements(&mut self) {
        self.fns.retain(|_, function_state| {
            !(!function_state.has_existing_function_definition() || !function_state.can_inline())
        });
    }

    /// Remove entries from the list of candidates that can't be inlined.
    // port: InlineFunctions#trimCandidatesUsingOnCost
    fn trim_candidates_using_on_cost(&mut self, compiler: &mut AbstractCompiler, root: NodeId) {
        if FUNCTION_FACTS_MODE.is_some() {
            SyntacticScopeCache::drain_changes(compiler);
        }
        let mut costs = self.prefill_costs(compiler, root);
        let injector = &self.injector;
        self.fns.retain(|_, function_state| {
            if function_state.has_references() {
                if Self::would_duplicate_tagged_template_lit(function_state) {
                    function_state.disallow_inlining(
                        compiler,
                        DisallowInliningReason::TAGGED_TEMPLATE_LITERAL,
                    );
                    return false;
                }
                // Only inline function if it decreases the code size.
                let lowers_cost =
                    Self::minimize_cost(compiler, injector, function_state, &mut costs);
                if !lowers_cost {
                    // It shouldn't be inlined; remove it from the list.
                    return false;
                }
            } else if !function_state.can_remove() {
                // Don't bother tracking functions without references that can't be
                // removed.
                return false;
            }
            true
        });
    }

    /// Returns whether inlining `function_state` would leave more than one copy of a tagged
    /// template literal in the AST, breaking ECMA-262 `GetTemplateObject` call-site identity.
    // port: InlineFunctions#wouldDuplicateTaggedTemplateLit
    fn would_duplicate_tagged_template_lit(function_state: &FunctionState) -> bool {
        let ref_count = function_state.get_references().count();
        (ref_count > 1 || (ref_count == 1 && !function_state.can_remove()))
            && function_state.has_tagged_template_lit()
    }

    /// Determines if the function is worth inlining and potentially trims references that
    /// increase the cost.
    ///
    /// Returns whether inlining the references lowers the overall cost.
    // port: InlineFunctions#minimizeCost
    fn minimize_cost(
        compiler: &mut AbstractCompiler,
        injector: &FunctionInjector,
        function_state: &mut FunctionState,
        costs: &mut PrefilledCosts,
    ) -> bool {
        if !Self::inlining_lowers_cost(compiler, injector, function_state, costs) {
            // Try again without Block inlining references
            if function_state.has_block_inlining_references() {
                function_state.set_remove(
                    false,
                    compiler,
                    CannotRemoveReason::BLOCK_INLINING_REFERENCE,
                    ShouldWarnWhenRequireInliningCannotInline::YES,
                );
                function_state.remove_block_inlining_references();
                if !function_state.has_references()
                    || !Self::inlining_lowers_cost(compiler, injector, function_state, costs)
                {
                    return false;
                }
            } else {
                return false;
            }
        }
        true
    }

    /// Returns whether inlining the function reduces code size.
    // port: InlineFunctions#inliningLowersCost
    fn inlining_lowers_cost(
        compiler: &mut AbstractCompiler,
        _injector: &FunctionInjector,
        function_state: &mut FunctionState,
        costs: &mut PrefilledCosts,
    ) -> bool {
        function_state.require_inlining(compiler)
            || function_state.encourage_inlining(compiler)
            || {
                // Rust-only (performance divergence): `injector.inliningLowersCost` in two
                // steps, the second one answered by `prefill_costs` or `kept_costs` where it has
                // the same query and `DeepFunctionStamp`.
                match Self::cost_query(compiler, function_state) {
                    Ok(answer) => answer,
                    Err(query) => {
                        let fn_node = query.fn_node();
                        if let Some((prefilled, answer)) = costs.swap_remove(&fn_node)
                            && prefilled == query
                        {
                            if *FACTS_PREFILL_MODE == Some(true) {
                                assert!(
                                    answer == query.lowers_cost(compiler),
                                    "InlineFunctions: the prefilled cost answer for {:?} differs",
                                    query
                                );
                            }
                            return answer;
                        }
                        if FUNCTION_FACTS_MODE.is_some() {
                            let now_stamp =
                                SyntacticScopeCache::deep_function_stamp(compiler, fn_node);
                            let parent = fn_node.get_parent(&compiler.ast);
                            let parent_tok = parent.map(|p| p.get_token(&compiler.ast));
                            if let Some(kept) =
                                compiler.inline_functions_facts.kept_costs.get(&fn_node)
                                && kept.stamp == now_stamp
                                && kept.parent == parent
                                && kept.parent_tok == parent_tok
                                && kept.query == query
                            {
                                let answer = kept.answer;
                                if *FUNCTION_FACTS_MODE == Some(true)
                                    || *FACTS_PREFILL_MODE == Some(true)
                                {
                                    assert!(
                                        answer == query.lowers_cost(&compiler.ast),
                                        "InlineFunctions: the cached cost answer for {:?} differs",
                                        query
                                    );
                                }
                                return answer;
                            }
                            let answer = query.lowers_cost(&compiler.ast);
                            compiler.inline_functions_facts.kept_costs.insert(
                                fn_node,
                                KeptCost {
                                    stamp: now_stamp,
                                    parent,
                                    parent_tok,
                                    query,
                                    answer,
                                },
                            );
                            return answer;
                        }
                        query.lowers_cost(compiler)
                    }
                }
            }
    }

    /// Rust-only: `FunctionInjector::cost_query` for a function's state.
    fn cost_query(
        compiler: &AbstractCompiler,
        function_state: &FunctionState,
    ) -> Result<bool, function_injector::CostQuery> {
        let refs: Vec<&function_injector::Reference> =
            function_state.get_references().map(|r| &r.base).collect();
        FunctionInjector::cost_query(
            compiler,
            function_state.get_chunk(),
            function_state.get_fn().get_function_node(compiler),
            &refs,
            &function_state.get_names_to_alias(),
            function_state.can_remove(),
            function_state.get_references_this(),
        )
    }

    /// Rust-only (performance divergence): the answers `trim_candidates_using_on_cost` will need
    /// from the function subtrees (`CostQuery::lowers_cost`, which prints each function to
    /// measure it), served from `kept_costs` on stamp match or computed on worker threads in a
    /// few large batches for misses. The retain loop takes an answer only for the same query.
    fn prefill_costs(&mut self, compiler: &mut AbstractCompiler, root: NodeId) -> PrefilledCosts {
        let mut costs = PrefilledCosts::default();
        let root_chars = crate::parallel_parse::root_source_chars(&compiler.ast, root);
        if FACTS_PREFILL_MODE.is_none() || root_chars < PARALLEL_USER_CHARS_THRESHOLD {
            return costs;
        }
        let referenced = self.fns.values().filter(|f| f.has_references()).count();
        if crate::parallel_parse::parallel_thread_count_for_chars(
            referenced, 128, root_chars, 500_000, 8,
        ) < 2
        {
            return costs;
        }
        let use_cache = FUNCTION_FACTS_MODE.is_some();
        let mut queries = Vec::new();
        for function_state in self.fns.values_mut() {
            if !function_state.has_references()
                || function_state.require_inlining(compiler)
                || function_state.encourage_inlining(compiler)
            {
                continue;
            }
            if let Err(query) = Self::cost_query(compiler, function_state) {
                let fn_node = query.fn_node();
                if use_cache {
                    let now_stamp = compiler.syntactic_scope_cache.recorded_deep_stamp(fn_node);
                    let parent = fn_node.get_parent(&compiler.ast);
                    let parent_tok = parent.map(|p| p.get_token(&compiler.ast));
                    if let Some(kept) = compiler.inline_functions_facts.kept_costs.get(&fn_node)
                        && kept.stamp == now_stamp
                        && kept.parent == parent
                        && kept.parent_tok == parent_tok
                        && kept.query == query
                    {
                        costs.insert(fn_node, (query, kept.answer));
                        continue;
                    }
                }
                queries.push(query);
            }
        }
        let threads = crate::parallel_parse::parallel_thread_count_for_chars(
            queries.len(),
            128,
            root_chars,
            500_000,
            8,
        );
        if threads < 2 {
            return costs;
        }
        let batch = queries.len().div_ceil(threads * 2);
        let batches: Vec<&[function_injector::CostQuery]> = queries.chunks(batch).collect();
        let ast = &compiler.ast;
        let mut answers: Vec<Option<Vec<bool>>> = (0..batches.len()).map(|_| None).collect();
        for results in crate::parallel_parse::run_scoped_indexed(
            "closure-inlinecost",
            threads,
            &batches,
            |_, items| {
                catch_unwind(AssertUnwindSafe(|| {
                    items.iter().map(|q| q.lowers_cost(ast)).collect::<Vec<_>>()
                }))
                .ok()
            },
        ) {
            for (index, result) in results {
                answers[index] = Some(result);
            }
        }
        for (items, answers) in batches.iter().zip(answers) {
            let Some(answers) = answers else {
                continue;
            };
            for (query, answer) in items.iter().zip(answers) {
                let fn_node = query.fn_node();
                if use_cache {
                    let now_stamp = compiler.syntactic_scope_cache.recorded_deep_stamp(fn_node);
                    let parent = fn_node.get_parent(&compiler.ast);
                    let parent_tok = parent.map(|p| p.get_token(&compiler.ast));
                    compiler.inline_functions_facts.kept_costs.insert(
                        fn_node,
                        KeptCost {
                            stamp: now_stamp,
                            parent,
                            parent_tok,
                            query: *query,
                            answer,
                        },
                    );
                }
                costs.insert(fn_node, (*query, answer));
            }
        }
        costs
    }

    /// Size base inlining calculations are thrown off when a function that is being inlined also
    /// contains calls to functions that are slated for inlining.
    ///
    /// Specifically, a clone of the FUNCTION node tree is used when the function is inlined.
    /// Calls in this new tree are not included in the list of function references so they won't
    /// be inlined (which is what we want). Here we mark those functions as non-removable (as they
    /// will have new references in the cloned node trees).
    ///
    /// This prevents a function that would only be inlined because it is referenced once from
    /// being inlined into multiple call sites because the calling function has been inlined in
    /// multiple locations or the function being removed while there are still references.
    // port: InlineFunctions#resolveInlineConflicts
    fn resolve_inline_conflicts(&mut self, compiler: &mut AbstractCompiler) {
        // Rust-only (performance divergence): precompute an exact `CandNameFilter` over active
        // candidates in `self.fns` so `find_called_functions` skips all non-candidate names (and
        // skips `clone_tree` when a candidate body neither references a candidate in `self.fns` /
        // `self.anon_fns` nor lies inside a statement that `decompose_expressions` will rewrite,
        // where e.g. `ExpressionDecomposer::build_result_expression` calls `srcref_tree` on the
        // live IIFE node if Java's `findCalledFunctions` was non-empty and cloned it first).
        let mut cand_bloom = [0u64; 64];
        let mut cand_pool_bits: Vec<u64> = Vec::new();
        let mut cand_has_non_interned = false;
        let mut candidate_names: LookupSet<JsString> = LookupSet::with_capacity(self.fns.len());
        let mut decomposed_stmts: LookupSet<NodeId> = LookupSet::default();
        for (name, fs) in &self.fns {
            let h = name.hash_bits_u32() as usize;
            cand_bloom[(h >> 6) & 63] |= 1u64 << (h & 63);
            if let Some(pid) = name.interned_pool_id() {
                let word = (pid >> 6) as usize;
                if word >= cand_pool_bits.len() {
                    cand_pool_bits.resize(word + 1, 0);
                }
                cand_pool_bits[word] |= 1u64 << (pid & 63);
            } else {
                cand_has_non_interned = true;
            }
            candidate_names.insert(name.clone());
            if fs.can_inline() {
                for r#ref in fs.get_references() {
                    if r#ref.requires_decomposition
                        && let Some(stmt) =
                            crate::expression_decomposer::ExpressionDecomposer::find_expression_root(
                                compiler,
                                r#ref.base.call_node,
                            )
                    {
                        decomposed_stmts.insert(stmt);
                    }
                }
            }
        }
        let cand_filter = CandNameFilter {
            bloom: &cand_bloom,
            pool_bits: &cand_pool_bits,
            has_non_interned: cand_has_non_interned,
            names: &candidate_names,
        };
        let mut names: IndexSet<JsString> = IndexSet::default();
        // Rust-only: the function states are visited by index, as the conflicts of one function
        // update the states of the functions it calls.
        for function_state in 0..self.fns.len() {
            self.resolve_inline_conflicts_for_function(
                compiler,
                function_state,
                &cand_filter,
                &decomposed_stmts,
                &mut names,
            );
        }
    }

    /// Returns whether the function has any parameters that would stop the compiler from
    /// inlining. Currently this includes object patterns, array patterns, and default values.
    // port: InlineFunctions#hasNonInlinableParam
    fn has_non_inlinable_param(ast: &Ast, node: NodeId) -> bool {
        let pred = |_ast: &Ast, input: NodeId| -> bool {
            input.is_default_value(_ast) || input.is_destructuring_pattern(_ast)
        };
        NodeUtil::has(ast, node, &pred, &|_, _| true)
    }

    /// See `resolve_inline_conflicts`. `function_state` is the index of the FunctionState in
    /// `fns`.
    // port: InlineFunctions#resolveInlineConflictsForFunction
    fn resolve_inline_conflicts_for_function(
        &mut self,
        compiler: &mut AbstractCompiler,
        function_state: usize,
        cand_filter: &CandNameFilter<'_>,
        decomposed_stmts: &LookupSet<NodeId>,
        names: &mut IndexSet<JsString>,
    ) {
        // Functions that aren't referenced don't cause conflicts.
        if !self.fns[function_state].has_references() || !self.fns[function_state].can_inline() {
            return;
        }

        let fn_node = self.fns[function_state]
            .get_fn()
            .get_function_node(compiler);
        let inside_decomposed = !decomposed_stmts.is_empty() && {
            let ast: &Ast = &compiler.ast;
            let mut hit = false;
            let mut cur = fn_node.get_parent(ast);
            while let Some(anc) = cur {
                if decomposed_stmts.contains(&anc) {
                    hit = true;
                    break;
                }
                if anc.is_script(ast) {
                    break;
                }
                cur = anc.get_parent(ast);
            }
            hit
        };
        names.clear();
        let (has_inner_anon, has_any_usage) = Self::find_called_functions_filtered(
            compiler,
            fn_node,
            cand_filter,
            &self.anon_fns,
            inside_decomposed,
            names,
        );
        if !names.is_empty() || has_inner_anon || (inside_decomposed && has_any_usage) {
            // Prevent the removal of the referenced functions unless they will be immediately
            // inlined.
            for name in names.iter() {
                let fs_called = self.fns.get_mut(name);
                if let Some(fs_called) = fs_called
                    && fs_called.can_remove()
                {
                    fs_called.set_remove(
                        false,
                        compiler,
                        CannotRemoveReason::CALLED_BY_INLINED_FUNCTION,
                        ShouldWarnWhenRequireInliningCannotInline::NO,
                    );
                    // For functions that can no longer be removed, check if they should
                    // still be inlined.
                    if Self::would_duplicate_tagged_template_lit(fs_called) {
                        fs_called.disallow_inlining_with_warning(
                            compiler,
                            DisallowInliningReason::TAGGED_TEMPLATE_LITERAL,
                            ShouldWarnWhenRequireInliningCannotInline::NO,
                        );
                    } else if !Self::minimize_cost(
                        compiler,
                        &self.injector,
                        fs_called,
                        &mut PrefilledCosts::default(),
                    ) && !fs_called.require_inlining(compiler)
                        && !fs_called.encourage_inlining(compiler)
                    {
                        // It can't be inlined remove it from the list.
                        fs_called.disallow_inlining(compiler, DisallowInliningReason::COST);
                    }
                }
            }

            // Make a copy of the Node, so it isn't changed by other inlines.
            let safe_fn_node = self.fns[function_state]
                .get_fn()
                .get_function_node(compiler)
                .clone_tree(compiler);
            self.fns[function_state].set_safe_fn_node(safe_fn_node);
        }
    }

    /// Rust-only (performance divergence): filtered `findCalledFunctions` that only collects
    /// candidate names present in `cand_filter` and checks whether the body contains any inner
    /// anonymous candidate in `anon_fns`, preserving exact pre-order insertion into `changed`.
    /// When `check_any_usage` is true (only for functions inside a statement slated for
    /// `decompose_expressions`), also reports whether Java's unfiltered `findCalledFunctions`
    /// would be non-empty.
    // port: InlineFunctions#findCalledFunctions(Node)
    fn find_called_functions_filtered(
        ast: &Ast,
        node: NodeId,
        cand_filter: &CandNameFilter<'_>,
        anon_fns: &IndexMap<NodeId, JsString>,
        check_any_usage: bool,
        changed: &mut IndexSet<JsString>,
    ) -> (bool, bool) {
        let body = NodeUtil::get_function_body(ast, node);
        let mut has_inner_anon = false;
        let mut has_any_usage = false;
        if anon_fns.is_empty() {
            static NAMES: TokenSet = TokenSet::of(&[Token::NAME]);
            body.skim_subtree(ast, &NAMES, |n, _| {
                let s = n.get_string_ref(ast);
                if cand_filter.contains(s) {
                    if Self::is_candidate_usage(ast, n) {
                        has_any_usage = true;
                        changed.insert(s.clone());
                    }
                } else if check_any_usage && !has_any_usage && Self::is_candidate_usage(ast, n) {
                    has_any_usage = true;
                }
                true
            });
        } else {
            static NAMES_AND_FNS: TokenSet = TokenSet::of(&[Token::NAME, Token::FUNCTION]);
            body.skim_subtree(ast, &NAMES_AND_FNS, |n, token| {
                if token == Token::NAME {
                    let s = n.get_string_ref(ast);
                    if cand_filter.contains(s) {
                        if Self::is_candidate_usage(ast, n) {
                            has_any_usage = true;
                            changed.insert(s.clone());
                        }
                    } else if check_any_usage && !has_any_usage && Self::is_candidate_usage(ast, n)
                    {
                        has_any_usage = true;
                    }
                } else if anon_fns.contains_key(&n) {
                    has_inner_anon = true;
                }
                true
            });
        }
        (has_inner_anon, has_any_usage)
    }

    /// Rust-only (performance divergence): materializes deferred scopes on surviving references
    /// that require decomposition or block inlining right before `decompose_expressions` mutates
    /// the AST, avoiding creating tens of thousands of scopes for call sites of candidates that
    /// are later trimmed by cost or inlined directly.
    fn materialize_reference_scopes(
        &mut self,
        compiler: &mut AbstractCompiler,
        root: NodeId,
        scope_creator: &mut SyntacticScopeCreator<'static>,
        scope_memo: &mut IndexMap<NodeId, Scope>,
    ) {
        for function_state in self.fns.values_mut() {
            if !function_state.can_inline() {
                continue;
            }
            if let Some(references) = function_state.references.as_mut() {
                for r#ref in references.values_mut() {
                    if let Some(scope_root) = r#ref.scope_root.take()
                        && (r#ref.requires_decomposition || r#ref.base.mode == InliningMode::BLOCK)
                    {
                        r#ref.base.scope = ensure_ancestor_scope(
                            compiler,
                            scope_creator,
                            scope_memo,
                            root,
                            scope_root,
                        );
                    }
                }
            }
        }
    }

    /// For any call-site that needs it, prepare the call-site for inlining by rewriting the
    /// containing expression.
    // port: InlineFunctions#decomposeExpressions
    fn decompose_expressions(&self, compiler: &mut AbstractCompiler) {
        for function_state in self.fns.values() {
            if function_state.can_inline() {
                for r#ref in function_state.get_references() {
                    if r#ref.requires_decomposition {
                        self.injector.maybe_prepare_call(compiler, &r#ref.base);
                    }
                }
            }
        }
    }

    /// Removed inlined functions that no longer have any references.
    // port: InlineFunctions#removeInlinedFunctions
    fn remove_inlined_functions(&self, compiler: &mut AbstractCompiler) {
        for (name, function_state) in &self.fns {
            if function_state.can_remove() {
                let r#fn = function_state.r#fn.as_ref();
                check_state!(function_state.can_inline());
                check_state!(r#fn.is_some());
                let r#fn = r#fn.unwrap();
                Self::verify_all_references_inlined(compiler, name, function_state);
                r#fn.remove(compiler);
                let fn_node = r#fn.get_function_node(compiler);
                NodeUtil::mark_functions_deleted(compiler, fn_node);
            }
        }
    }

    /// Check to verify that expression rewriting didn't make a call inaccessible.
    // port: InlineFunctions#verifyAllReferencesInlined
    fn verify_all_references_inlined(ast: &Ast, name: &JsString, function_state: &FunctionState) {
        for r#ref in function_state.get_references() {
            if !r#ref.inlined {
                let parent = r#ref.base.call_node.get_parent(ast);
                panic!(
                    "Call site missed ({}).\n call: {}\n parent:  {}",
                    name,
                    r#ref.base.call_node.to_string_tree(ast),
                    match parent {
                        None => "null".to_string(),
                        Some(parent) => parent.to_string_tree(ast),
                    }
                );
            }
        }
    }

    // port: InlineFunctions#checkOptimizationLevelSupportsRequireInlining
    pub fn check_optimization_level_supports_require_inlining(
        options: &CompilerOptions,
    ) -> ShouldRequireInlining {
        // Non-optimized code might not perform all required inlinings.
        let mut problems: Vec<String> = Vec::new();
        if !options.should_optimize() {
            problems.push("non-optimized code".into());
        }
        // Required inlinings don't make sense without inlining. If we don't inline
        // properties we might not be able to inline functions defined on namespaces.
        if !options.should_inline_properties() {
            problems.push("missing shouldInlineProperties".into());
        }
        if !options.should_inline_constant_vars() {
            problems.push("missing inlineConstantVars".into());
        }
        if !options.get_smart_name_removal() {
            problems.push("missing smartNameRemoval".into());
        }
        if !options.get_inline_functions_level().is_on() {
            problems.push("missing inlineFunctions".into());
        }
        if !options.get_inline_functions_level().includes_globals() {
            problems.push("inlineFunctions does not include globals".into());
        }
        // Coverage runs may break some inlining.
        if options.get_instrument_for_coverage_option() != InstrumentOption::NONE {
            problems.push("instrumentForCoverageOption enabled".into());
        }
        // We need to collapse properties or functions might be retained due to
        // being written on an exported namespace.
        if options.get_property_collapse_level() != PropertyCollapseLevel::ALL {
            problems.push("missing property collapsing".into());
        }
        // Avoid inlining failures due to asserts.
        if !options.should_remove_closure_asserts() {
            problems.push("missing removeClosureAsserts".into());
        }
        // Avoid inlining failures due to being unable to devirtualize a method.
        if !options.should_devirtualize_methods() {
            problems.push("missing devirtualizeMethods".into());
        }
        // We need more than one inlining pass for most required inlinings to work. This
        // eliminates 'fast' mode.
        if options.get_max_optimization_loop_iterations() == 1 {
            problems.push(format!(
                "optimizationLoopMaxIterations should be >= 2, but is: {}",
                options.get_max_optimization_loop_iterations()
            ));
        }
        if problems.is_empty() {
            return ShouldRequireInlining::new(true, String::new());
        }
        ShouldRequireInlining::new(false, format!("[{}]", problems.join(", ")))
    }
}

impl InlineFunctions {
    /// Rust-only (performance divergence): `FindCandidateFunctions` with the events of the units
    /// unchanged since the last run taken from `FunctionFactsCache::candidate_units`; the others
    /// are scanned (on worker threads when there are many), and every unit's events are replayed
    /// in unit order, as the parallel walk replays its runs of statements. The units are the
    /// statements of the scripts (a script with a module body is one unit), each the only node of
    /// an `InlineFnUnit` as `collect_inline_fn_units` makes them.
    fn find_candidate_functions_with_unit_cache(
        &mut self,
        compiler: &mut AbstractCompiler,
        root: NodeId,
        units: &[InlineFnUnit],
    ) {
        let reach_includes_globals = self.reach.includes_globals();
        SyntacticScopeCache::drain_changes(compiler);
        let mut cache = std::mem::take(&mut compiler.inline_functions_facts.candidate_units);
        let verify = *UNIT_CACHE_MODE == UnitCacheMode::Verify;
        let stale: Vec<usize> = {
            let ast = &compiler.ast;
            let scope_cache = &compiler.syntactic_scope_cache;
            (0..units.len())
                .filter(|&i| {
                    let unit = &units[i];
                    if unit.kind != CacheUnitKind::Subtree {
                        return false;
                    }
                    if verify {
                        return true;
                    }
                    let node0 = unit.nodes[0];
                    !cache.get(&node0).is_some_and(|entry| {
                        entry.reach_includes_globals == reach_includes_globals
                            && entry.in_global_hoist_scope == unit.in_global_hoist_scope
                            && entry.stamp.is_current(ast, scope_cache, unit)
                    })
                })
                .collect()
        };
        type Scanned = Result<Box<[CandidateFnEvent]>, ()>;
        let stale_chars: usize = stale
            .iter()
            .flat_map(|&i| units[i].nodes.iter())
            .map(|&n| n.get_length(&compiler.ast).max(0) as usize)
            .sum();
        let threads = crate::parallel_parse::parallel_thread_count_for_chars(
            stale.len(),
            4,
            stale_chars,
            500_000,
            8,
        );
        let mut scanned: Vec<Option<Scanned>> = (0..stale.len()).map(|_| None).collect();
        {
            let ast = &compiler.ast;
            let scan_one = |i: usize| -> Scanned {
                let mut events = Vec::new();
                let ok = catch_unwind(AssertUnwindSafe(|| {
                    scan_candidate_functions_unit(
                        ast,
                        &units[i],
                        reach_includes_globals,
                        &mut events,
                    );
                }))
                .is_ok();
                if ok {
                    Ok(events.into_boxed_slice())
                } else {
                    Err(())
                }
            };
            if threads < 2 {
                for (slot, &i) in scanned.iter_mut().zip(&stale) {
                    *slot = Some(scan_one(i));
                }
            } else {
                let num_batches = (threads * 4).min(stale.len());
                let batch_size = stale.len().div_ceil(num_batches);
                let batches: Vec<&[usize]> = stale.chunks(batch_size).collect();
                for worker_out in crate::parallel_parse::run_scoped_indexed(
                    "closure-inlinefn1",
                    threads,
                    &batches,
                    |_, slice| {
                        let mut out = Vec::with_capacity(slice.len());
                        for &i in *slice {
                            out.push(scan_one(i));
                        }
                        Some(out)
                    },
                ) {
                    for (batch_idx, out) in worker_out {
                        let base = batch_idx * batch_size;
                        for (k, item) in out.into_iter().enumerate() {
                            scanned[base + k] = Some(item);
                        }
                    }
                }
            }
        }
        let mut failed_units: LookupSet<NodeId> = LookupSet::default();
        for (&i, res) in stale.iter().zip(scanned) {
            let unit = &units[i];
            let node0 = unit.nodes[0];
            match res.unwrap() {
                Ok(events) => {
                    if verify
                        && let Some(prev) = cache.get(&node0)
                        && prev.reach_includes_globals == reach_includes_globals
                        && prev.in_global_hoist_scope == unit.in_global_hoist_scope
                        && prev.stamp.is_current(
                            &compiler.ast,
                            &compiler.syntactic_scope_cache,
                            unit,
                        )
                    {
                        assert!(
                            prev.events == events,
                            "CLOSURE_RS_INLINE_FUNCTIONS_UNIT_CACHE=verify: the kept events \
                             of {} differ from a new scan\nkept {:?}\nnew  {:?}",
                            node0.to_string(&compiler.ast),
                            prev.events,
                            events
                        );
                    }
                    let stamp =
                        DeepUnitStamp::of(&compiler.ast, &compiler.syntactic_scope_cache, unit);
                    cache.insert(
                        node0,
                        CachedCandidateUnit {
                            stamp,
                            reach_includes_globals,
                            in_global_hoist_scope: unit.in_global_hoist_scope,
                            events,
                        },
                    );
                }
                Err(()) => {
                    cache.remove(&node0);
                    failed_units.insert(node0);
                }
            }
        }
        self.prefill_function_facts(compiler, root, units, &cache, &failed_units);
        let mut finder = FindCandidateFunctions::new(self, compiler, root);
        let res = catch_unwind(AssertUnwindSafe(|| {
            for unit in units {
                match unit.kind {
                    CacheUnitKind::SplitFnExit {
                        fn_node,
                        emit_named_decl,
                        ..
                    } => {
                        if emit_named_decl
                            && (reach_includes_globals || !unit.in_global_hoist_scope)
                        {
                            finder.replay_event(
                                compiler,
                                CandidateFnEvent::Named {
                                    node: fn_node,
                                    parent: unit.parent,
                                    script: unit.script,
                                },
                            );
                        }
                    }
                    CacheUnitKind::SplitNamedExit { node } => {
                        if reach_includes_globals || !unit.in_global_hoist_scope {
                            finder.replay_event(
                                compiler,
                                CandidateFnEvent::Named {
                                    node,
                                    parent: unit.parent,
                                    script: unit.script,
                                },
                            );
                        }
                    }
                    CacheUnitKind::SplitCallExit { call_node } => {
                        if reach_includes_globals || !unit.in_global_hoist_scope {
                            finder.replay_event(
                                compiler,
                                CandidateFnEvent::Expr {
                                    call_node,
                                    script: unit.script,
                                },
                            );
                        }
                    }
                    CacheUnitKind::Subtree => {
                        let node0 = unit.nodes[0];
                        if !failed_units.contains(&node0)
                            && let Some(entry) = cache.get(&node0)
                        {
                            for event in entry.events.iter() {
                                finder.replay_event(compiler, event.clone());
                            }
                        } else {
                            finder.current_script = unit.script;
                            finder.current_chunk =
                                unit.script.and_then(|s| chunk_of_script(compiler, s));
                            for &node in unit.nodes.iter() {
                                finder.walk_node(
                                    compiler,
                                    node,
                                    unit.parent,
                                    unit.in_global_hoist_scope,
                                );
                            }
                        }
                    }
                }
            }
        }));
        if let Err(payload) = res {
            NodeTraversal::throw_unexpected_exception_at(
                compiler,
                finder.current_script,
                finder.current_node,
                payload,
            );
        }
        if cache.len() > units.len() * 2 + 256 {
            let live: LookupSet<NodeId> = units
                .iter()
                .filter(|u| u.kind == CacheUnitKind::Subtree)
                .map(|u| u.nodes[0])
                .collect();
            cache.retain(|k, _| live.contains(k));
        }
        compiler.inline_functions_facts.candidate_units = cache;
    }

    /// Rust-only (performance divergence): `FindCandidatesReferences` with what its visit may act
    /// on in the units unchanged since the last run taken from
    /// `FunctionFactsCache::reference_units`; the others are scanned (`scan_reference_visits`, on
    /// worker threads when there are many). Before serial replay, cached units are filtered in
    /// parallel across `&Ast` workers using each unit's 4096-bit name Bloom mask, exact
    /// `interned_pool_id` bitset, and deduplicated `unremovable_names`, and uncached call sites
    /// (including read-only decomposition checks) are pre-screened in parallel across workers.
    fn find_candidate_references_with_unit_cache(
        &mut self,
        compiler: &mut AbstractCompiler,
        root: NodeId,
        units: &[InlineFnUnit],
        scope_creator: &mut SyntacticScopeCreator<'static>,
        scope_memo: &mut IndexMap<NodeId, Scope>,
    ) {
        SyntacticScopeCache::drain_changes(compiler);
        let debug_logging = compiler.is_debug_logging_enabled();
        let mut cache = std::mem::take(&mut compiler.inline_functions_facts.reference_units);
        let verify = *UNIT_CACHE_MODE == UnitCacheMode::Verify;
        let mut stale: Vec<(usize, usize)> = Vec::new();
        {
            let ast = &compiler.ast;
            let scope_cache = &compiler.syntactic_scope_cache;
            for (i, unit) in units.iter().enumerate() {
                if unit.kind != CacheUnitKind::Subtree {
                    continue;
                }
                let node0 = unit.nodes[0];
                let prev = cache.get(&node0);
                let is_hit = !verify
                    && prev.is_some_and(|entry| {
                        entry.enclosing_fn == unit.enclosing_fn
                            && entry.scope_root == unit.scope_root
                            && entry.includes_non_lvalue_names == debug_logging
                            && entry.stamp.is_current(ast, scope_cache, unit)
                    });
                if !is_hit {
                    let prev_cap = prev.map_or(0, |e| e.cached.events.len());
                    stale.push((i, prev_cap));
                }
            }
        }
        type Scanned = Result<CachedReferenceUnit, ()>;
        let stale_chars: usize = stale
            .iter()
            .flat_map(|&(i, _)| units[i].nodes.iter())
            .map(|&n| n.get_length(&compiler.ast).max(0) as usize)
            .sum();
        let threads = crate::parallel_parse::parallel_thread_count_for_chars(
            stale.len(),
            4,
            stale_chars,
            500_000,
            8,
        );
        let mut scanned: Vec<Option<Scanned>> = (0..stale.len()).map(|_| None).collect();
        {
            let ast = &compiler.ast;
            let scan_one = |i: usize, cap_hint: usize| -> Scanned {
                catch_unwind(AssertUnwindSafe(|| {
                    scan_reference_visits(ast, root, &units[i], cap_hint, debug_logging)
                }))
                .map_err(|_| ())
            };
            if threads < 2 {
                for (slot, &(i, cap)) in scanned.iter_mut().zip(&stale) {
                    *slot = Some(scan_one(i, cap));
                }
            } else {
                let num_batches = (threads * 4).min(stale.len());
                let batch_size = stale.len().div_ceil(num_batches);
                let batches: Vec<&[(usize, usize)]> = stale.chunks(batch_size).collect();
                for worker_out in crate::parallel_parse::run_scoped_indexed(
                    "closure-inlinefn2",
                    threads,
                    &batches,
                    |_, slice| {
                        let mut out = Vec::with_capacity(slice.len());
                        for &(i, cap) in *slice {
                            out.push(scan_one(i, cap));
                        }
                        Some(out)
                    },
                ) {
                    for (batch_idx, out) in worker_out {
                        let base = batch_idx * batch_size;
                        for (k, item) in out.into_iter().enumerate() {
                            scanned[base + k] = Some(item);
                        }
                    }
                }
            }
        }
        let mut failed_units: LookupSet<NodeId> = LookupSet::default();
        for (&(i, _), res) in stale.iter().zip(scanned) {
            let unit = &units[i];
            let node0 = unit.nodes[0];
            match res.unwrap() {
                Ok(cached) => {
                    if verify
                        && let Some(prev) = cache.get(&node0)
                        && prev.enclosing_fn == unit.enclosing_fn
                        && prev.scope_root == unit.scope_root
                        && prev.includes_non_lvalue_names == debug_logging
                        && prev.stamp.is_current(
                            &compiler.ast,
                            &compiler.syntactic_scope_cache,
                            unit,
                        )
                    {
                        assert!(
                            prev.cached == cached,
                            "CLOSURE_RS_INLINE_FUNCTIONS_UNIT_CACHE=verify: the kept visits \
                             of {} differ from a new scan\nkept {:?}\nnew  {:?}",
                            node0.to_string(&compiler.ast),
                            prev.cached,
                            cached
                        );
                    }
                    let stamp =
                        DeepUnitStamp::of(&compiler.ast, &compiler.syntactic_scope_cache, unit);
                    cache.insert(
                        node0,
                        CachedRefUnitEntry {
                            stamp,
                            enclosing_fn: unit.enclosing_fn,
                            scope_root: unit.scope_root,
                            includes_non_lvalue_names: debug_logging,
                            cached,
                        },
                    );
                }
                Err(()) => {
                    cache.remove(&node0);
                    failed_units.insert(node0);
                }
            }
        }

        let mut total_items = 0usize;
        let cached_refs: Vec<Option<&CachedReferenceUnit>> = units
            .iter()
            .map(|unit| {
                if unit.kind != CacheUnitKind::Subtree {
                    return None;
                }
                let node0 = unit.nodes[0];
                if failed_units.contains(&node0) {
                    return None;
                }
                let cached = &cache.get(&node0)?.cached;
                total_items += cached.events.len() + cached.unremovable_names.len();
                Some(cached)
            })
            .collect();

        // Rust-only (performance divergence): filter cached units in parallel across `&Ast`
        // workers against `(cand_bloom, cand_small_bloom, candidate_names, anon_fns)` containing
        // only active (`can_inline()`) candidates (all candidates when debug logging is enabled,
        // so `@requireInlining` diagnostics stay exact). Disjoint units skip in O(1) and serial
        // `replay_event` sees only matched events in exact post-order.
        let mut cand_bloom = [0u64; 64];
        let mut cand_small_bloom = 0u64;
        let mut cand_pool_bits: Vec<u64> = Vec::new();
        let mut cand_has_non_interned = false;
        let mut candidate_names: LookupSet<JsString> = LookupSet::with_capacity(self.fns.len());
        for (name, fs) in &self.fns {
            if debug_logging || fs.can_inline() {
                let h = name.hash_bits_u32() as usize;
                let bit = 1u64 << (h & 63);
                cand_small_bloom |= bit;
                cand_bloom[(h >> 6) & 63] |= bit;
                if let Some(pid) = name.interned_pool_id() {
                    let word = (pid >> 6) as usize;
                    if word >= cand_pool_bits.len() {
                        cand_pool_bits.resize(word + 1, 0);
                    }
                    cand_pool_bits[word] |= 1u64 << (pid & 63);
                } else {
                    cand_has_non_interned = true;
                }
                candidate_names.insert(name.clone());
            }
        }
        let cand_filter = CandNameFilter {
            bloom: &cand_bloom,
            pool_bits: &cand_pool_bits,
            has_non_interned: cand_has_non_interned,
            names: &candidate_names,
        };
        let has_active_anon_fns = self
            .anon_fns
            .values()
            .any(|name| cand_filter.contains(name));
        enum FilteredRefItem {
            Event(CandidateRefEvent),
            /// Rust-only (performance divergence): deduplicated non-lvalue `Name` event when
            /// debug logging is off (only marks the candidate non-removable, independent of
            /// call order and idempotent across repeated occurrences).
            UnremovableName(JsString),
            FallbackUnit(usize),
        }
        let root_chars = crate::parallel_parse::root_source_chars(&compiler.ast, root);
        let filter_threads = if total_items >= 50_000 && root_chars >= PARALLEL_USER_CHARS_THRESHOLD
        {
            crate::parallel_parse::parallel_thread_count(total_items, 25_000, 8)
        } else {
            1
        };
        let filtered_batches: Vec<Vec<FilteredRefItem>> = {
            let ast = &compiler.ast;
            let anon_fns = &self.anon_fns;
            let cand_filter_ref = &cand_filter;
            let units_ref = units;
            let cached_refs_slice = &cached_refs;
            let filter_range = |start: usize, end: usize| -> Vec<FilteredRefItem> {
                let mut out = Vec::new();
                let mut seen_unremovable: LookupSet<JsString> = LookupSet::default();
                for i in start..end {
                    let unit = &units_ref[i];
                    match unit.kind {
                        CacheUnitKind::SplitFnExit {
                            fn_node,
                            body_unit_count,
                            ..
                        } => {
                            let body_start_idx = i - body_unit_count;
                            let has_tagged = cached_refs_slice[body_start_idx..i]
                                .iter()
                                .any(|c| c.is_some_and(|c| c.tagged_enclosing_fn));
                            if has_tagged {
                                out.push(FilteredRefItem::Event(
                                    CandidateRefEvent::TaggedTemplateFn { fn_node },
                                ));
                            }
                        }
                        CacheUnitKind::SplitNamedExit { .. } => {}
                        CacheUnitKind::SplitCallExit { call_node } => {
                            let ev = CandidateRefEvent::Call {
                                call_node,
                                enclosing_fn: unit.enclosing_fn,
                                scope_root: unit.scope_root,
                                script: unit.script,
                            };
                            if ref_event_matches_candidates(ast, &ev, cand_filter_ref, anon_fns) {
                                out.push(FilteredRefItem::Event(ev));
                            }
                        }
                        CacheUnitKind::Subtree => match cached_refs_slice[i] {
                            Some(cached) => {
                                let may_match = (cached.has_anon_call && has_active_anon_fns)
                                    || cached.has_tagged_template
                                    || ((cached.small_bloom & cand_small_bloom) != 0
                                        && cached.large_bloom.as_ref().is_none_or(|b| {
                                            (0..64).any(|w| (b[w] & cand_bloom[w]) != 0)
                                        }));
                                if !may_match {
                                    if verify {
                                        for ev in cached.events.iter() {
                                            assert!(
                                                !ref_event_matches_candidates(
                                                    ast,
                                                    ev,
                                                    cand_filter_ref,
                                                    anon_fns,
                                                ),
                                                "CLOSURE_RS_INLINE_FUNCTIONS_UNIT_CACHE=verify: \
                                                 Bloom skipped matching event {ev:?}"
                                            );
                                        }
                                        for name in cached.unremovable_names.iter() {
                                            assert!(
                                                !cand_filter_ref.contains(name),
                                                "CLOSURE_RS_INLINE_FUNCTIONS_UNIT_CACHE=verify: \
                                                 Bloom skipped matching unremovable name {}",
                                                name.to_string_lossy()
                                            );
                                        }
                                    }
                                    continue;
                                }
                                for name in cached.unremovable_names.iter() {
                                    if cand_filter_ref.contains(name)
                                        && seen_unremovable.insert(name.clone())
                                    {
                                        out.push(FilteredRefItem::UnremovableName(name.clone()));
                                    }
                                }
                                for ev in cached.events.iter() {
                                    if ref_event_matches_candidates(
                                        ast,
                                        ev,
                                        cand_filter_ref,
                                        anon_fns,
                                    ) {
                                        if !debug_logging
                                            && let CandidateRefEvent::Name { node, .. } = *ev
                                            && !NodeUtil::is_l_value(ast, node)
                                        {
                                            let name = node.get_string(ast);
                                            if seen_unremovable.insert(name.clone()) {
                                                out.push(FilteredRefItem::UnremovableName(name));
                                            }
                                            continue;
                                        }
                                        out.push(FilteredRefItem::Event(ev.clone()));
                                    }
                                }
                            }
                            None => out.push(FilteredRefItem::FallbackUnit(i)),
                        },
                    }
                }
                out
            };

            if filter_threads < 2 {
                vec![filter_range(0, units.len())]
            } else {
                // Partition `0..units.len()` into ~4x threads contiguous item-balanced slices.
                let target_per_slice = (total_items / (filter_threads * 4)).max(512);
                let mut ranges: Vec<(usize, usize)> = Vec::with_capacity(filter_threads * 4 + 1);
                let mut start = 0usize;
                let mut acc = 0usize;
                for (i, cached) in cached_refs.iter().enumerate() {
                    acc +=
                        cached.map_or(1, |c| (c.events.len() + c.unremovable_names.len()).max(1));
                    if acc >= target_per_slice && i + 1 < units.len() {
                        ranges.push((start, i + 1));
                        start = i + 1;
                        acc = 0;
                    }
                }
                if start < units.len() {
                    ranges.push((start, units.len()));
                }
                let mut ordered: Vec<Option<Vec<FilteredRefItem>>> =
                    (0..ranges.len()).map(|_| None).collect();
                for batch in crate::parallel_parse::run_scoped_indexed(
                    "closure-inlinefn2-filt",
                    filter_threads,
                    &ranges,
                    |_, &(s, e)| {
                        let out = filter_range(s, e);
                        (!out.is_empty()).then_some(out)
                    },
                ) {
                    for (idx, out) in batch {
                        ordered[idx] = Some(out);
                    }
                }
                ordered.into_iter().flatten().collect()
            }
        };

        let prescreened = if *CALLSITE_PRESCREEN_MODE != CallsitePrescreenMode::Off {
            let calls_iter = filtered_batches.iter().flat_map(|batch| {
                batch.iter().filter_map(|item| match item {
                    FilteredRefItem::Event(CandidateRefEvent::Call {
                        call_node,
                        enclosing_fn,
                        scope_root,
                        ..
                    }) => Some((*call_node, *enclosing_fn, *scope_root)),
                    _ => None,
                })
            });
            self.prescreen_call_sites(compiler, root, root_chars, calls_iter)
        } else {
            LookupMap::default()
        };

        let mut ref_finder = FindCandidatesReferences::new(
            compiler,
            root,
            &mut self.fns,
            &self.anon_fns,
            &mut self.injector,
            self.enforce_max_size_after_inlining,
            self.max_size_after_inlining,
            Arc::clone(&self.supplier_calls),
            scope_creator,
            scope_memo,
            prescreened,
        );
        let res = catch_unwind(AssertUnwindSafe(|| {
            for batch in filtered_batches {
                for item in batch {
                    match item {
                        FilteredRefItem::Event(ev) => {
                            ref_finder.replay_event(compiler, ev);
                        }
                        FilteredRefItem::UnremovableName(name) => {
                            if let Some(fs) = ref_finder.function_map.get_mut(&name) {
                                fs.remove = false;
                            }
                        }
                        FilteredRefItem::FallbackUnit(i) => {
                            let unit = &units[i];
                            ref_finder.current_script = unit.script;
                            ref_finder.current_chunk =
                                unit.script.and_then(|s| chunk_of_script(compiler, s));
                            for &node in unit.nodes.iter() {
                                ref_finder.walk_node(
                                    compiler,
                                    node,
                                    unit.parent,
                                    unit.enclosing_fn,
                                    unit.scope_root,
                                );
                            }
                        }
                    }
                }
            }
        }));
        if let Err(payload) = res {
            NodeTraversal::throw_unexpected_exception_at(
                compiler,
                ref_finder.current_script,
                ref_finder.current_node,
                payload,
            );
        }
        if cache.len() > units.len() * 2 + 256 {
            let live: LookupSet<NodeId> = units
                .iter()
                .filter(|u| u.kind == CacheUnitKind::Subtree)
                .map(|u| u.nodes[0])
                .collect();
            cache.retain(|k, _| live.contains(k));
        }
        compiler.inline_functions_facts.reference_units = cache;
    }

    /// Rust-only (performance divergence): pre-screens uncached non-decomposer call sites in
    /// parallel across `&Ast` worker threads (strictly user-code gated; runs single-threaded on
    /// small jobs), evaluating `target_size_after_inline_exceeds_limit` and read-only
    /// `can_inline_reference_to_function` checks (`DIRECT` and non-decomposer `BLOCK`) without
    /// creating `Scope` objects or mutating the AST. Call sites needing `ExpressionDecomposer`
    /// or `safe_name_id_supplier` are left for serial replay in exact post-order.
    fn prescreen_call_sites(
        &self,
        compiler: &mut AbstractCompiler,
        root: NodeId,
        root_chars: usize,
        calls: impl Iterator<Item = (NodeId, Option<NodeId>, NodeId)>,
    ) -> LookupMap<(NodeId, NodeId, bool), PrescreenResult> {
        SyntacticScopeCache::drain_changes(compiler);
        let ast = &compiler.ast;
        let scope_cache = &compiler.syntactic_scope_cache;
        let max_size = self.max_size_after_inlining;
        let enforce_max_size = self.enforce_max_size_after_inlining;
        let use_facts_cache = FUNCTION_FACTS_MODE.is_some();

        // Snapshot per-candidate metadata for active candidates; workers read the persistent
        // `ast_sizes` and `caller_facts` tables directly via `&SyntacticScopeCache` with zero copy.
        let mut fn_infos: LookupMap<NodeId, PrescreenFnInfo> = LookupMap::default();
        let shared_ast_sizes = if enforce_max_size
            && use_facts_cache
            && compiler.inline_functions_facts.ast_size_limit == max_size
        {
            Some(&compiler.inline_functions_facts.ast_sizes)
        } else {
            None
        };
        let shared_caller_facts =
            use_facts_cache.then_some(&compiler.inline_functions_facts.caller_facts);

        let kept_sites = &compiler.inline_functions_facts.kept_sites;
        let kept_fns = &compiler.inline_functions_facts.functions;
        let mut items: Vec<PrescreenCallItem> = Vec::new();
        let mut seen_calls: LookupSet<(NodeId, NodeId)> = LookupSet::default();

        for (call_node, enclosing_fn, scope_root) in calls {
            let Some(child) = call_node.get_first_child(ast) else {
                continue;
            };
            let fn_state = if child.is_name(ast) {
                self.fns.get(child.get_string_ref(ast))
            } else if child.is_function(ast) {
                self.anon_fns.get(&child).and_then(|n| self.fns.get(n))
            } else if NodeUtil::is_function_object_call(ast, call_node) {
                let Some(fn_id) = child.get_first_child(ast) else {
                    continue;
                };
                if fn_id.is_name(ast) {
                    self.fns.get(fn_id.get_string_ref(ast))
                } else if fn_id.is_function(ast) {
                    self.anon_fns.get(&fn_id).and_then(|n| self.fns.get(n))
                } else {
                    None
                }
            } else {
                None
            };
            let Some(fs) = fn_state.filter(|fs| fs.can_inline()) else {
                continue;
            };
            let fn_node = fs.get_fn().get_function_node(ast);
            if !seen_calls.insert((call_node, fn_node)) {
                continue;
            }
            let site_root = FindCandidatesReferences::site_root(ast, call_node, enclosing_fn);
            let is_cached_hit = |is_direct: bool| -> Option<CanInlineResult> {
                if !use_facts_cache {
                    return None;
                }
                let sroot = site_root?;
                let kept = kept_sites.get(&(call_node, fn_node, is_direct))?;
                if kept.root == sroot
                    && scope_cache.recorded_deep_stamp(sroot) == kept.site
                    && scope_cache.recorded_deep_stamp(fn_node) == kept.target
                {
                    Some(kept.result)
                } else {
                    None
                }
            };
            let (try_direct, try_block) = if fs.can_inline_directly() {
                match is_cached_hit(true) {
                    Some(CanInlineResult::NO) => (false, is_cached_hit(false).is_none()),
                    Some(_) => (false, false),
                    None => (true, is_cached_hit(false).is_none()),
                }
            } else {
                (false, is_cached_hit(false).is_none())
            };
            if !try_direct && !try_block {
                continue;
            }
            fn_infos.entry(fn_node).or_insert_with(|| {
                let fn_stamp = scope_cache.recorded_deep_stamp(fn_node);
                let body_has_declarations = kept_fns
                    .get(&fn_node)
                    .filter(|k| k.stamp == fn_stamp)
                    .and_then(|k| k.body_has_declarations);
                let is_always_inlinable = Self::is_always_inlinable(ast, fn_node);
                let body_size_up_to_limit = if enforce_max_size && !is_always_inlinable {
                    let body = NodeUtil::get_function_body(ast, fn_node);
                    shared_ast_sizes.and_then(|m| {
                        m.get(&body)
                            .filter(|&&(st, _)| st == scope_cache.recorded_deep_stamp(body))
                            .map(|&(_, sz)| sz)
                    })
                } else {
                    None
                };
                PrescreenFnInfo {
                    references_this: fs.get_references_this(),
                    has_inner_closures: fs.has_inner_closures(),
                    has_names_to_alias: fs.names_to_alias.as_ref().is_some_and(|s| !s.is_empty()),
                    is_always_inlinable,
                    body_has_declarations,
                    body_size_up_to_limit,
                }
            });
            items.push(PrescreenCallItem {
                call_node,
                fn_node,
                enclosing_fn,
                scope_root,
                try_direct,
                try_block,
            });
        }

        if items.is_empty() {
            return LookupMap::default();
        }

        let threads = if root_chars >= PARALLEL_USER_CHARS_THRESHOLD {
            crate::parallel_parse::parallel_thread_count_for_chars(
                items.len(),
                256,
                root_chars,
                500_000,
                8,
            )
        } else {
            1
        };
        let ast_analyzer = compiler.get_ast_analyzer();
        let coding_convention = compiler.get_coding_convention();
        let assume_strict_this = self.assume_strict_this;
        let fai = FunctionArgumentInjector::new(ast_analyzer.clone());
        let env = PrescreenEnv {
            ast,
            scope_cache,
            root,
            assume_strict_this,
            allow_decomposition: self.injector.allow_decomposition(),
            enforce_max_size,
            max_size,
            ast_analyzer: &ast_analyzer,
            fai: &fai,
            coding_convention,
            fn_infos: &fn_infos,
            shared_caller_facts,
            shared_ast_sizes,
        };

        let run_batch = |slice: &[PrescreenCallItem]| -> PrescreenWorkerOut {
            let mut state = PrescreenWorkerState::default();
            let mut answers = Vec::with_capacity(slice.len());
            for item in slice {
                let mut try_block = item.try_block;
                if item.try_direct {
                    if let Some(res) = prescreen_call_site(&env, &mut state, item, true) {
                        answers.push(((item.call_node, item.fn_node, true), res));
                        if !matches!(res, PrescreenResult::Answer(CanInlineResult::NO)) {
                            try_block = false;
                        }
                    } else {
                        // Direct result unknown; wait for serial evaluation before trying block.
                        try_block = false;
                    }
                }
                if try_block && let Some(res) = prescreen_call_site(&env, &mut state, item, false) {
                    answers.push(((item.call_node, item.fn_node, false), res));
                }
            }
            PrescreenWorkerOut {
                answers,
                new_caller_facts: state.local_caller_facts,
                new_ast_sizes: state.local_ast_sizes,
                new_body_decls: state.local_body_decls,
            }
        };

        let worker_outputs: Vec<PrescreenWorkerOut> = if threads < 2 {
            vec![run_batch(&items)]
        } else {
            let batch_size = items.len().div_ceil(threads * 2).max(32);
            let batches: Vec<&[PrescreenCallItem]> = items.chunks(batch_size).collect();
            let mut outs = Vec::with_capacity(batches.len());
            for worker_batch in crate::parallel_parse::run_scoped_indexed(
                "closure-inlinecall",
                threads,
                &batches,
                |_, slice| catch_unwind(AssertUnwindSafe(|| run_batch(slice))).ok(),
            ) {
                for (_, out) in worker_batch {
                    outs.push(out);
                }
            }
            outs
        };

        let mut prescreened: LookupMap<(NodeId, NodeId, bool), PrescreenResult> =
            LookupMap::with_capacity(items.len());
        let facts_cache = &mut compiler.inline_functions_facts;
        if enforce_max_size && use_facts_cache && facts_cache.ast_size_limit != max_size {
            facts_cache.ast_sizes.clear();
            facts_cache.ast_size_limit = max_size;
        }
        let scope_cache = &compiler.syntactic_scope_cache;
        for out in worker_outputs {
            for (k, v) in out.answers {
                prescreened.insert(k, v);
            }
            if use_facts_cache {
                for (caller_fn, (inner_fn, references_eval)) in out.new_caller_facts {
                    let stamp = scope_cache.recorded_deep_stamp(caller_fn);
                    facts_cache
                        .caller_facts
                        .entry(caller_fn)
                        .and_modify(|cf| {
                            if cf.stamp != stamp {
                                *cf = CallerFnFacts {
                                    stamp,
                                    inner_fn,
                                    references_eval,
                                };
                            } else if cf.references_eval.is_none() && references_eval.is_some() {
                                cf.references_eval = references_eval;
                            }
                        })
                        .or_insert(CallerFnFacts {
                            stamp,
                            inner_fn,
                            references_eval,
                        });
                }
                if enforce_max_size {
                    for (node, sz) in out.new_ast_sizes {
                        let stamp = scope_cache.recorded_deep_stamp(node);
                        facts_cache.ast_sizes.insert(node, (stamp, sz));
                    }
                }
                for (fn_node, has_decls) in out.new_body_decls {
                    if let Some(ff) = facts_cache.functions.get_mut(&fn_node)
                        && ff.stamp == scope_cache.recorded_deep_stamp(fn_node)
                    {
                        ff.body_has_declarations = Some(has_decls);
                    }
                }
            }
        }
        prescreened
    }
}

impl CompilerPass for InlineFunctions {
    // port: InlineFunctions#process
    fn process(&mut self, compiler: &mut AbstractCompiler, _externs: NodeId, root: NodeId) {
        check_state!(compiler.get_life_cycle_stage().is_normalized());

        // Rust-only (performance divergence): direct AST walks for Walk 1 (FindCandidateFunctions)
        // and Walk 2 (FindCandidatesReferences), fanning out read-only scans across scoped worker
        // threads on large inputs and replaying matched events in exact post-order on the main
        // thread while materializing scopes lazily via `ensure_ancestor_scope`.
        let use_unit_cache = *UNIT_CACHE_MODE != UnitCacheMode::Off && root.is_root(compiler);
        let cached_units = if use_unit_cache {
            cache_units_cached(compiler, root)
        } else {
            Vec::new()
        };
        let parallel_units = if !use_unit_cache && compiler.ast.node_count() >= 20_000 {
            collect_inline_fn_units(compiler, root)
        } else {
            Vec::new()
        };
        let threads = if use_unit_cache {
            1
        } else {
            let root_chars = crate::parallel_parse::root_source_chars(&compiler.ast, root);
            crate::parallel_parse::parallel_thread_count_for_chars(
                parallel_units.len(),
                4,
                root_chars,
                500_000,
                8,
            )
        };
        if use_unit_cache {
            self.find_candidate_functions_with_unit_cache(compiler, root, &cached_units);
        } else if threads >= 2 {
            let reach_includes_globals = self.reach.includes_globals();
            let ast = &compiler.ast;
            let worker_batches = crate::parallel_parse::run_scoped_indexed(
                "closure-inlinefn1",
                threads,
                &parallel_units,
                |_idx, unit| {
                    let mut events = Vec::new();
                    let ok = catch_unwind(AssertUnwindSafe(|| {
                        scan_candidate_functions_unit(
                            ast,
                            unit,
                            reach_includes_globals,
                            &mut events,
                        );
                    }))
                    .is_ok();
                    if !ok {
                        Some(Err(()))
                    } else if !events.is_empty() {
                        Some(Ok(events))
                    } else {
                        None
                    }
                },
            );
            let mut ordered: Vec<Option<Result<Vec<CandidateFnEvent>, ()>>> =
                (0..parallel_units.len()).map(|_| None).collect();
            for batch in worker_batches {
                for (idx, item) in batch {
                    ordered[idx] = Some(item);
                }
            }
            let mut finder = FindCandidateFunctions::new(self, compiler, root);
            let res = catch_unwind(AssertUnwindSafe(|| {
                for (idx, item) in ordered.into_iter().enumerate() {
                    match item {
                        None => {}
                        Some(Err(())) => {
                            let unit = &parallel_units[idx];
                            finder.current_script = unit.script;
                            finder.current_chunk =
                                unit.script.and_then(|s| chunk_of_script(compiler, s));
                            for &node in unit.nodes.iter() {
                                finder.walk_node(compiler, node, unit.parent, true);
                            }
                        }
                        Some(Ok(events)) => {
                            for event in events {
                                finder.replay_event(compiler, event);
                            }
                        }
                    }
                }
            }));
            if let Err(payload) = res {
                NodeTraversal::throw_unexpected_exception_at(
                    compiler,
                    finder.current_script,
                    finder.current_node,
                    payload,
                );
            }
        } else {
            let mut finder = FindCandidateFunctions::new(self, compiler, root);
            let res = catch_unwind(AssertUnwindSafe(|| {
                finder.walk_node(compiler, root, None, true);
            }));
            if let Err(payload) = res {
                NodeTraversal::throw_unexpected_exception_at(
                    compiler,
                    finder.current_script,
                    finder.current_node,
                    payload,
                );
            }
        }
        if self.fns.is_empty() {
            return; // Nothing left to do.
        }
        let mut scope_creator = SyntacticScopeCreator::new();
        let mut scope_memo: IndexMap<NodeId, Scope> = IndexMap::default();
        if use_unit_cache {
            self.find_candidate_references_with_unit_cache(
                compiler,
                root,
                &cached_units,
                &mut scope_creator,
                &mut scope_memo,
            );
        } else if threads >= 2 {
            let debug_logging = compiler.is_debug_logging_enabled();
            let mut name_bloom = [0u64; 64];
            let mut candidate_names: LookupSet<JsString> = LookupSet::with_capacity(self.fns.len());
            for (name, fs) in &self.fns {
                if debug_logging || fs.can_inline() {
                    let h = name.hash_bits_u32() as usize;
                    name_bloom[(h >> 6) & 63] |= 1u64 << (h & 63);
                    candidate_names.insert(name.clone());
                }
            }
            let anon_fns_ref = &self.anon_fns;
            let candidate_names_ref = &candidate_names;
            let ast = &compiler.ast;
            let worker_batches = crate::parallel_parse::run_scoped_indexed(
                "closure-inlinefn2",
                threads,
                &parallel_units,
                |_idx, unit| {
                    let mut events = Vec::new();
                    let ok = catch_unwind(AssertUnwindSafe(|| {
                        scan_candidate_refs_unit(
                            ast,
                            root,
                            unit,
                            name_bloom,
                            candidate_names_ref,
                            anon_fns_ref,
                            &mut events,
                        );
                    }))
                    .is_ok();
                    if !ok {
                        Some(Err(()))
                    } else if !events.is_empty() {
                        Some(Ok(events))
                    } else {
                        None
                    }
                },
            );
            let mut ordered: Vec<Option<Result<Vec<CandidateRefEvent>, ()>>> =
                (0..parallel_units.len()).map(|_| None).collect();
            for batch in worker_batches {
                for (idx, item) in batch {
                    ordered[idx] = Some(item);
                }
            }
            let mut ref_finder = FindCandidatesReferences::new(
                compiler,
                root,
                &mut self.fns,
                &self.anon_fns,
                &mut self.injector,
                self.enforce_max_size_after_inlining,
                self.max_size_after_inlining,
                Arc::clone(&self.supplier_calls),
                &mut scope_creator,
                &mut scope_memo,
                LookupMap::default(),
            );
            let res = catch_unwind(AssertUnwindSafe(|| {
                for (idx, item) in ordered.into_iter().enumerate() {
                    match item {
                        None => {}
                        Some(Err(())) => {
                            let unit = &parallel_units[idx];
                            ref_finder.current_script = unit.script;
                            ref_finder.current_chunk =
                                unit.script.and_then(|s| chunk_of_script(compiler, s));
                            for &node in unit.nodes.iter() {
                                ref_finder.walk_node(compiler, node, unit.parent, None, root);
                            }
                        }
                        Some(Ok(events)) => {
                            for event in events {
                                ref_finder.replay_event(compiler, event);
                            }
                        }
                    }
                }
            }));
            if let Err(payload) = res {
                NodeTraversal::throw_unexpected_exception_at(
                    compiler,
                    ref_finder.current_script,
                    ref_finder.current_node,
                    payload,
                );
            }
        } else {
            let mut ref_finder = FindCandidatesReferences::new(
                compiler,
                root,
                &mut self.fns,
                &self.anon_fns,
                &mut self.injector,
                self.enforce_max_size_after_inlining,
                self.max_size_after_inlining,
                Arc::clone(&self.supplier_calls),
                &mut scope_creator,
                &mut scope_memo,
                LookupMap::default(),
            );
            let res = catch_unwind(AssertUnwindSafe(|| {
                ref_finder.walk_node(compiler, root, None, None, root);
            }));
            if let Err(payload) = res {
                NodeTraversal::throw_unexpected_exception_at(
                    compiler,
                    ref_finder.current_script,
                    ref_finder.current_node,
                    payload,
                );
            }
        }
        self.trim_candidates_not_meeting_minimum_requirements();
        if self.fns.is_empty() {
            return; // Nothing left to do.
        }

        // Store the set of function names eligible for inlining and use this to
        // prevent function names from being moved into temporaries during
        // expression decomposition. If this movement were allowed it would prevent
        // the Inline callback from finding the function calls.
        //
        // This pass already assumes these are constants, so this is safe for anyone
        // using function inlining.
        //
        let fn_names: IndexSet<JsString> = self.fns.keys().cloned().collect();
        self.injector.set_known_constant_functions(fn_names);

        self.trim_candidates_using_on_cost(compiler, root);
        if self.fns.is_empty() {
            return; // Nothing left to do.
        }
        self.resolve_inline_conflicts(compiler);
        self.materialize_reference_scopes(compiler, root, &mut scope_creator, &mut scope_memo);
        self.decompose_expressions(compiler);
        // Rust-only (performance divergence): walk only the ancestor paths of surviving inlinable
        // call sites directly in exact `NodeTraversal` post-order (skipping `NodeTraversal`,
        // `CallVisitor` Bloom/name lookups, and duplicate change-scope reports when change times
        // are not shown).
        let mut allowed_nodes = LookupSet::<NodeId>::default();
        let mut call_to_fn = LookupMap::<NodeId, usize>::default();
        for (idx, function_state) in self.fns.values().enumerate() {
            if function_state.can_inline() {
                for r#ref in function_state.get_references() {
                    let call_node = r#ref.base.call_node;
                    call_to_fn.insert(call_node, idx);
                    let mut cur = Some(call_node);
                    while let Some(node) = cur {
                        if !allowed_nodes.insert(node) {
                            break;
                        }
                        if node == root {
                            break;
                        }
                        cur = node.get_parent(compiler);
                    }
                }
            }
        }
        if !allowed_nodes.is_empty() {
            let show_change_times = compiler.get_change_tracker_ref().change_times_are_shown();
            inline_calls_in_postorder(
                compiler,
                root,
                &allowed_nodes,
                &call_to_fn,
                &mut self.fns,
                &self.anon_fns,
                &self.injector,
                show_change_times,
            );
        }

        self.remove_inlined_functions(compiler);
    }
}

/// Rust-only (performance divergence): direct pruned post-order Walk 3 matching
/// `NodeTraversal::traverse` child order (`CLASS` and `CLASS_MEMBERS` special ordering; `next`
/// saved before recursing so in-place block/return replacements do not disrupt sibling iteration).
#[allow(clippy::too_many_arguments)]
fn inline_calls_in_postorder(
    compiler: &mut AbstractCompiler,
    n: NodeId,
    allowed_nodes: &LookupSet<NodeId>,
    call_to_fn: &LookupMap<NodeId, usize>,
    fns: &mut IndexMap<JsString, FunctionState>,
    anon_fns: &IndexMap<NodeId, JsString>,
    injector: &FunctionInjector,
    show_change_times: bool,
) {
    if !allowed_nodes.contains(&n) {
        return;
    }
    match n.get_token(compiler) {
        Token::CLASS => {
            let class_name = n.get_first_child(compiler).unwrap();
            let extends_clause = class_name.get_next(compiler).unwrap();
            let body = extends_clause.get_next(compiler).unwrap();
            inline_calls_in_postorder(
                compiler,
                extends_clause,
                allowed_nodes,
                call_to_fn,
                fns,
                anon_fns,
                injector,
                show_change_times,
            );
            inline_calls_in_postorder(
                compiler,
                class_name,
                allowed_nodes,
                call_to_fn,
                fns,
                anon_fns,
                injector,
                show_change_times,
            );
            inline_calls_in_postorder(
                compiler,
                body,
                allowed_nodes,
                call_to_fn,
                fns,
                anon_fns,
                injector,
                show_change_times,
            );
        }
        Token::CLASS_MEMBERS => {
            let mut child = n.get_first_child(compiler);
            while let Some(c) = child {
                let next = c.get_next(compiler);
                if c.is_computed_prop(compiler) || c.is_computed_field_def(compiler) {
                    let key = c.get_first_child(compiler).unwrap();
                    inline_calls_in_postorder(
                        compiler,
                        key,
                        allowed_nodes,
                        call_to_fn,
                        fns,
                        anon_fns,
                        injector,
                        show_change_times,
                    );
                }
                child = next;
            }
            let mut child = n.get_first_child(compiler);
            while let Some(c) = child {
                let next = c.get_next(compiler);
                match c.get_token(compiler) {
                    Token::COMPUTED_PROP => {
                        let val = c.get_last_child(compiler).unwrap();
                        inline_calls_in_postorder(
                            compiler,
                            val,
                            allowed_nodes,
                            call_to_fn,
                            fns,
                            anon_fns,
                            injector,
                            show_change_times,
                        );
                    }
                    Token::COMPUTED_FIELD_DEF => {
                        if c.has_two_children(compiler) {
                            let val = c.get_last_child(compiler).unwrap();
                            inline_calls_in_postorder(
                                compiler,
                                val,
                                allowed_nodes,
                                call_to_fn,
                                fns,
                                anon_fns,
                                injector,
                                show_change_times,
                            );
                        }
                    }
                    _ => {
                        inline_calls_in_postorder(
                            compiler,
                            c,
                            allowed_nodes,
                            call_to_fn,
                            fns,
                            anon_fns,
                            injector,
                            show_change_times,
                        );
                    }
                }
                child = next;
            }
        }
        _ => {
            let mut child = n.get_first_child(compiler);
            while let Some(c) = child {
                let next = c.get_next(compiler);
                inline_calls_in_postorder(
                    compiler,
                    c,
                    allowed_nodes,
                    call_to_fn,
                    fns,
                    anon_fns,
                    injector,
                    show_change_times,
                );
                child = next;
            }
        }
    }
    if let Some(&fn_idx) = call_to_fn.get(&n)
        && matches!(n.get_token(compiler), Token::CALL | Token::OPTCHAIN_CALL)
    {
        let (key_name, function_state) = fns.get_index_mut(fn_idx).unwrap();
        let child = n.get_first_child(compiler).unwrap();
        let still_matches = if child.is_name(compiler) {
            child.get_string_ref(compiler) == key_name
        } else if child.is_function(compiler) {
            anon_fns.get(&child) == Some(key_name)
        } else if NodeUtil::is_function_object_call(compiler, n) {
            check_state!(NodeUtil::is_normal_or_opt_chain_get(compiler, child));
            let fn_id = child.get_first_child(compiler).unwrap();
            if fn_id.is_name(compiler) {
                fn_id.get_string_ref(compiler) == key_name
            } else if fn_id.is_function(compiler) {
                anon_fns.get(&fn_id) == Some(key_name)
            } else {
                false
            }
        } else {
            false
        };
        if still_matches {
            check_state!(function_state.has_existing_function_definition());
            if function_state.can_inline()
                && let Some(r#ref) = function_state.get_reference(n).cloned()
            {
                let fn_name = function_state.get_fn().get_name(compiler);
                let fn_node = function_state.get_safe_fn_node(compiler);
                debug_assert!(
                    r#ref.scope_root.is_none() || r#ref.base.mode == InliningMode::DIRECT,
                    "InlineFunctions: deferred scope was not materialized before block inlining"
                );
                let new_expr = injector.inline(compiler, &r#ref.base, &fn_name, fn_node);
                if show_change_times && new_expr != r#ref.base.call_node {
                    compiler.report_change_to_enclosing_scope(new_expr);
                }
                function_state.get_reference_mut(n).unwrap().inlined = true;
            }
        }
    }
}

const SUB_IIFE_SPLIT_CHARS: usize = 16_000;
const SUB_IIFE_CHUNK_CHARS: usize = 24_000;
const SUB_IIFE_CHUNK_STMTS: usize = 48;
const MAX_SPLIT_DEPTH: u8 = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
enum CacheUnitKind {
    Subtree,
    SplitFnExit {
        fn_node: NodeId,
        body_unit_count: usize,
        emit_named_decl: bool,
    },
    SplitNamedExit {
        node: NodeId,
    },
    SplitCallExit {
        call_node: NodeId,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SplitCtx {
    script: NodeId,
    in_global_hoist_scope: bool,
    enclosing_fn: Option<NodeId>,
    scope_root: NodeId,
    depth: u8,
}

#[inline]
fn has_at_least_n_children(ast: &Ast, node: NodeId, n: usize) -> bool {
    let mut count = 0usize;
    let mut c = node.get_first_child(ast);
    while let Some(cur) = c {
        count += 1;
        if count >= n {
            return true;
        }
        c = cur.get_next(ast);
    }
    false
}

/// Unwraps up to 3 unary wrappers (`!`, `void`, `+`, `-`, `~`) around a `CALL` / `OPTCHAIN_CALL`
/// expression, returning `(call_node, callee_fn)` where `callee_fn` is the immediately-called
/// `FUNCTION` (direct or via `.call(...)`).
fn unwrap_splittable_iife_expr(ast: &Ast, expr: NodeId) -> Option<(NodeId, Option<NodeId>)> {
    let mut cur = expr;
    for _ in 0..3 {
        match cur.get_token(ast) {
            Token::NOT | Token::VOID | Token::POS | Token::NEG | Token::BITNOT => {
                cur = cur.get_first_child(ast)?;
            }
            Token::CALL | Token::OPTCHAIN_CALL => break,
            _ => return None,
        }
    }
    if !cur.is_call(ast) && !cur.is_opt_chain_call(ast) {
        return None;
    }
    let callee = cur.get_first_child(ast)?;
    let callee_fn = if callee.is_function(ast) {
        Some(callee)
    } else if NodeUtil::is_function_object_call(ast, cur)
        && let Some(recv) = callee.get_first_child(ast)
        && recv.is_function(ast)
    {
        Some(recv)
    } else {
        None
    };
    Some((cur, callee_fn))
}

fn is_splittable_iife_function(ast: &Ast, f: NodeId) -> bool {
    let Some(body) = f.get_last_child(ast) else {
        return false;
    };
    if !body.is_block(ast) || body.is_synthetic_block(ast) {
        return false;
    }
    // Rust-only (performance divergence): parsed functions under 2 KB are cheap to cache whole,
    // so skip walking up to 64 body children for the ~95% small functions (`raw_len <= 0` covers
    // synthetic/inlined functions whose source length is unset).
    let raw_len = f.get_length(ast);
    let len = raw_len.max(0) as usize;
    if raw_len > 0 && len < 2048 {
        return false;
    }
    if len < SUB_IIFE_SPLIT_CHARS && !has_at_least_n_children(ast, body, 64) {
        return false;
    }
    if has_at_least_n_children(ast, body, 4) {
        return true;
    }
    // Also split outer wrapper IIFEs with 1-3 statements if a child statement itself is large
    // (e.g., `"use strict"; (function() { ... })()`).
    let mut c = body.get_first_child(ast);
    while let Some(child) = c {
        if (child.get_length(ast).max(0) as usize) >= SUB_IIFE_SPLIT_CHARS {
            return true;
        }
        c = child.get_next(ast);
    }
    false
}

fn is_splittable_block(ast: &Ast, block: NodeId) -> bool {
    if !block.is_block(ast) || block.is_synthetic_block(ast) {
        return false;
    }
    let raw_len = block.get_length(ast);
    let len = raw_len.max(0) as usize;
    if raw_len > 0 && len < 1024 {
        return false;
    }
    (len >= SUB_IIFE_SPLIT_CHARS && has_at_least_n_children(ast, block, 4))
        || has_at_least_n_children(ast, block, 32)
}

fn call_has_splittable_fn(ast: &Ast, call: NodeId, callee_fn: Option<NodeId>) -> bool {
    if callee_fn.is_some_and(|f| is_splittable_iife_function(ast, f)) {
        return true;
    }
    let Some(callee) = call.get_first_child(ast) else {
        return false;
    };
    let mut arg = callee.get_next(ast);
    while let Some(a) = arg {
        if a.is_function(ast) && is_splittable_iife_function(ast, a) {
            return true;
        }
        arg = a.get_next(ast);
    }
    false
}

#[inline]
fn flush_stmt_chunk(
    ctx: SplitCtx,
    container: NodeId,
    units: &mut Vec<InlineFnUnit>,
    chunk: &mut Vec<NodeId>,
    chunk_chars: &mut usize,
) {
    if !chunk.is_empty() {
        units.push(InlineFnUnit {
            script: Some(ctx.script),
            parent: Some(container),
            in_global_hoist_scope: ctx.in_global_hoist_scope,
            enclosing_fn: ctx.enclosing_fn,
            scope_root: ctx.scope_root,
            kind: CacheUnitKind::Subtree,
            nodes: Arc::from(std::mem::take(chunk)),
        });
        *chunk_chars = 0;
    }
}

fn push_chunked_statements_cached(
    ast: &Ast,
    scope_cache: &SyntacticScopeCache,
    container_cache: &mut LookupMap<NodeId, CachedContainerUnits>,
    ctx: SplitCtx,
    container: NodeId,
    units: &mut Vec<InlineFnUnit>,
) {
    let container_stamp = scope_cache.recorded_deep_stamp(container);
    let container_parent = container.get_parent(ast);
    if let Some(cached) = container_cache.get(&container)
        && cached.parent == container_parent
        && cached.ctx == ctx
        && cached.stamp.structural_eq(container_stamp)
    {
        units.extend(cached.units.iter().cloned());
        return;
    }
    let start_len = units.len();
    let mut chunk: Vec<NodeId> = Vec::new();
    let mut chunk_chars = 0usize;
    let mut st = container.get_first_child(ast);
    while let Some(s) = st {
        if !try_push_split_stmt(
            ast,
            scope_cache,
            container_cache,
            ctx,
            container,
            s,
            units,
            &mut chunk,
            &mut chunk_chars,
        ) {
            let len = s.get_length(ast).max(0) as usize;
            if !chunk.is_empty()
                && (chunk.len() >= SUB_IIFE_CHUNK_STMTS
                    || chunk_chars + len >= SUB_IIFE_CHUNK_CHARS)
            {
                flush_stmt_chunk(ctx, container, units, &mut chunk, &mut chunk_chars);
            }
            chunk.push(s);
            chunk_chars += len;
            if chunk_chars >= SUB_IIFE_CHUNK_CHARS {
                flush_stmt_chunk(ctx, container, units, &mut chunk, &mut chunk_chars);
            }
        }
        st = s.get_next(ast);
    }
    flush_stmt_chunk(ctx, container, units, &mut chunk, &mut chunk_chars);
    container_cache.insert(
        container,
        CachedContainerUnits {
            stamp: container_stamp,
            parent: container_parent,
            ctx,
            units: units[start_len..].to_vec(),
        },
    );
}

#[allow(clippy::too_many_arguments)]
fn push_split_function(
    ast: &Ast,
    scope_cache: &SyntacticScopeCache,
    container_cache: &mut LookupMap<NodeId, CachedContainerUnits>,
    ctx: SplitCtx,
    parent: Option<NodeId>,
    f: NodeId,
    emit_named_decl: bool,
    units: &mut Vec<InlineFnUnit>,
) {
    let fn_name = f.get_first_child(ast).unwrap();
    let args = fn_name.get_next(ast).unwrap();
    let body = args.get_next(ast).unwrap();
    let is_decl = parent.is_some() && NodeUtil::is_function_declaration(ast, f);
    let body_start_idx;
    if is_decl {
        units.push(InlineFnUnit {
            script: Some(ctx.script),
            parent: Some(f),
            in_global_hoist_scope: ctx.in_global_hoist_scope,
            enclosing_fn: ctx.enclosing_fn,
            scope_root: ctx.scope_root,
            kind: CacheUnitKind::Subtree,
            nodes: Arc::from([fn_name]),
        });
        body_start_idx = units.len();
        units.push(InlineFnUnit {
            script: Some(ctx.script),
            parent: Some(f),
            in_global_hoist_scope: false,
            enclosing_fn: Some(f),
            scope_root: f,
            kind: CacheUnitKind::Subtree,
            nodes: Arc::from([args]),
        });
    } else {
        body_start_idx = units.len();
        units.push(InlineFnUnit {
            script: Some(ctx.script),
            parent: Some(f),
            in_global_hoist_scope: false,
            enclosing_fn: Some(f),
            scope_root: f,
            kind: CacheUnitKind::Subtree,
            nodes: Arc::from([fn_name, args]),
        });
    }
    let body_ctx = SplitCtx {
        script: ctx.script,
        in_global_hoist_scope: false,
        enclosing_fn: Some(f),
        scope_root: body,
        depth: ctx.depth + 1,
    };
    push_chunked_statements_cached(ast, scope_cache, container_cache, body_ctx, body, units);
    let body_unit_count = units.len() - body_start_idx;
    units.push(InlineFnUnit {
        script: Some(ctx.script),
        parent: f.get_parent(ast),
        in_global_hoist_scope: ctx.in_global_hoist_scope,
        enclosing_fn: ctx.enclosing_fn,
        scope_root: ctx.scope_root,
        kind: CacheUnitKind::SplitFnExit {
            fn_node: f,
            body_unit_count,
            emit_named_decl,
        },
        nodes: Arc::from([]),
    });
}

#[allow(clippy::too_many_arguments)]
fn push_split_call(
    ast: &Ast,
    scope_cache: &SyntacticScopeCache,
    container_cache: &mut LookupMap<NodeId, CachedContainerUnits>,
    ctx: SplitCtx,
    call: NodeId,
    callee_fn: Option<NodeId>,
    units: &mut Vec<InlineFnUnit>,
) {
    let callee = call.get_first_child(ast).unwrap();
    let split_callee = callee_fn.is_some_and(|f| is_splittable_iife_function(ast, f));
    if let Some(f) = callee_fn.filter(|_| split_callee) {
        push_split_function(
            ast,
            scope_cache,
            container_cache,
            ctx,
            f.get_parent(ast),
            f,
            false,
            units,
        );
    } else {
        units.push(InlineFnUnit {
            script: Some(ctx.script),
            parent: Some(call),
            in_global_hoist_scope: ctx.in_global_hoist_scope,
            enclosing_fn: ctx.enclosing_fn,
            scope_root: ctx.scope_root,
            kind: CacheUnitKind::Subtree,
            nodes: Arc::from([callee]),
        });
    }
    let mut arg = callee.get_next(ast);
    while let Some(a) = arg {
        if a.is_function(ast) && is_splittable_iife_function(ast, a) {
            push_split_function(
                ast,
                scope_cache,
                container_cache,
                ctx,
                Some(call),
                a,
                false,
                units,
            );
        } else {
            units.push(InlineFnUnit {
                script: Some(ctx.script),
                parent: Some(call),
                in_global_hoist_scope: ctx.in_global_hoist_scope,
                enclosing_fn: ctx.enclosing_fn,
                scope_root: ctx.scope_root,
                kind: CacheUnitKind::Subtree,
                nodes: Arc::from([a]),
            });
        }
        arg = a.get_next(ast);
    }
    units.push(InlineFnUnit {
        script: Some(ctx.script),
        parent: call.get_parent(ast),
        in_global_hoist_scope: ctx.in_global_hoist_scope,
        enclosing_fn: ctx.enclosing_fn,
        scope_root: ctx.scope_root,
        kind: CacheUnitKind::SplitCallExit { call_node: call },
        nodes: Arc::from([]),
    });
}

/// Splits large IIFE calls (`(function(){})()`, `!function(){}()`, `(function(){}).call(...)`,
/// `var x = (function(){})()`, `x = (function(){})()`), large function declarations/assignments
/// (`var x = function(){}`, `x = function(){}`, `function f(){}`), large blocks (e.g. inlined
/// top-level IIFEs), and nested large IIFEs into fine-grained cached units while preserving exact
/// Walk 1 and Walk 2 post-order events. Flushes `chunk` only when a split actually triggers.
#[allow(clippy::too_many_arguments)]
fn try_push_split_stmt(
    ast: &Ast,
    scope_cache: &SyntacticScopeCache,
    container_cache: &mut LookupMap<NodeId, CachedContainerUnits>,
    ctx: SplitCtx,
    parent: NodeId,
    stmt: NodeId,
    units: &mut Vec<InlineFnUnit>,
    chunk: &mut Vec<NodeId>,
    chunk_chars: &mut usize,
) -> bool {
    if ctx.depth >= MAX_SPLIT_DEPTH {
        return false;
    }
    match stmt.get_token(ast) {
        Token::EXPR_RESULT => {
            let Some(expr) = stmt.get_first_child(ast) else {
                return false;
            };
            if expr.is_assign(ast)
                && let Some(lhs) = expr.get_first_child(ast)
                && let Some(rhs) = lhs.get_next(ast)
                && rhs.get_next(ast).is_none()
            {
                if let Some((call, callee_fn)) = unwrap_splittable_iife_expr(ast, rhs)
                    && call_has_splittable_fn(ast, call, callee_fn)
                {
                    flush_stmt_chunk(ctx, parent, units, chunk, chunk_chars);
                    units.push(InlineFnUnit {
                        script: Some(ctx.script),
                        parent: Some(expr),
                        in_global_hoist_scope: ctx.in_global_hoist_scope,
                        enclosing_fn: ctx.enclosing_fn,
                        scope_root: ctx.scope_root,
                        kind: CacheUnitKind::Subtree,
                        nodes: Arc::from([lhs]),
                    });
                    push_split_call(
                        ast,
                        scope_cache,
                        container_cache,
                        ctx,
                        call,
                        callee_fn,
                        units,
                    );
                    return true;
                }
                if rhs.is_function(ast) && is_splittable_iife_function(ast, rhs) {
                    flush_stmt_chunk(ctx, parent, units, chunk, chunk_chars);
                    units.push(InlineFnUnit {
                        script: Some(ctx.script),
                        parent: Some(expr),
                        in_global_hoist_scope: ctx.in_global_hoist_scope,
                        enclosing_fn: ctx.enclosing_fn,
                        scope_root: ctx.scope_root,
                        kind: CacheUnitKind::Subtree,
                        nodes: Arc::from([lhs]),
                    });
                    push_split_function(
                        ast,
                        scope_cache,
                        container_cache,
                        ctx,
                        Some(expr),
                        rhs,
                        false,
                        units,
                    );
                    return true;
                }
                return false;
            }
            if let Some((call, callee_fn)) = unwrap_splittable_iife_expr(ast, expr)
                && call_has_splittable_fn(ast, call, callee_fn)
            {
                flush_stmt_chunk(ctx, parent, units, chunk, chunk_chars);
                push_split_call(
                    ast,
                    scope_cache,
                    container_cache,
                    ctx,
                    call,
                    callee_fn,
                    units,
                );
                return true;
            }
            false
        }
        Token::VAR | Token::LET | Token::CONST => {
            if !NodeUtil::is_statement(ast, stmt) || !stmt.has_one_child(ast) {
                return false;
            }
            let Some(name_node) = stmt.get_first_child(ast) else {
                return false;
            };
            if !name_node.is_name(ast) {
                return false;
            }
            let Some(init) = name_node.get_first_child(ast) else {
                return false;
            };
            if let Some((call, callee_fn)) = unwrap_splittable_iife_expr(ast, init)
                && call_has_splittable_fn(ast, call, callee_fn)
            {
                flush_stmt_chunk(ctx, parent, units, chunk, chunk_chars);
                push_split_call(
                    ast,
                    scope_cache,
                    container_cache,
                    ctx,
                    call,
                    callee_fn,
                    units,
                );
                return true;
            }
            if init.is_function(ast) && is_splittable_iife_function(ast, init) {
                flush_stmt_chunk(ctx, parent, units, chunk, chunk_chars);
                push_split_function(
                    ast,
                    scope_cache,
                    container_cache,
                    ctx,
                    Some(name_node),
                    init,
                    false,
                    units,
                );
                units.push(InlineFnUnit {
                    script: Some(ctx.script),
                    parent: Some(parent),
                    in_global_hoist_scope: ctx.in_global_hoist_scope,
                    enclosing_fn: ctx.enclosing_fn,
                    scope_root: ctx.scope_root,
                    kind: CacheUnitKind::SplitNamedExit { node: stmt },
                    nodes: Arc::from([]),
                });
                return true;
            }
            false
        }
        Token::FUNCTION => {
            if NodeUtil::is_statement(ast, stmt)
                && NodeUtil::is_function_declaration(ast, stmt)
                && is_splittable_iife_function(ast, stmt)
            {
                flush_stmt_chunk(ctx, parent, units, chunk, chunk_chars);
                push_split_function(
                    ast,
                    scope_cache,
                    container_cache,
                    ctx,
                    Some(parent),
                    stmt,
                    true,
                    units,
                );
                return true;
            }
            false
        }
        Token::BLOCK => {
            if !is_splittable_block(ast, stmt) {
                return false;
            }
            flush_stmt_chunk(ctx, parent, units, chunk, chunk_chars);
            let child_global =
                ctx.in_global_hoist_scope && !NodeUtil::is_class_static_block(ast, stmt);
            let child_scope = if !NodeUtil::is_switch_case(ast, parent) && !parent.is_catch(ast) {
                stmt
            } else {
                ctx.scope_root
            };
            let inner_ctx = SplitCtx {
                script: ctx.script,
                in_global_hoist_scope: child_global,
                enclosing_fn: ctx.enclosing_fn,
                scope_root: child_scope,
                depth: ctx.depth + 1,
            };
            push_chunked_statements_cached(
                ast,
                scope_cache,
                container_cache,
                inner_ctx,
                stmt,
                units,
            );
            true
        }
        Token::LABEL => {
            if !stmt.has_two_children(ast) {
                return false;
            }
            let label_name = stmt.get_first_child(ast).unwrap();
            let block = label_name.get_next(ast).unwrap();
            if !label_name.is_label_name(ast) || !is_splittable_block(ast, block) {
                return false;
            }
            flush_stmt_chunk(ctx, parent, units, chunk, chunk_chars);
            units.push(InlineFnUnit {
                script: Some(ctx.script),
                parent: Some(stmt),
                in_global_hoist_scope: ctx.in_global_hoist_scope,
                enclosing_fn: ctx.enclosing_fn,
                scope_root: ctx.scope_root,
                kind: CacheUnitKind::Subtree,
                nodes: Arc::from([label_name]),
            });
            let inner_ctx = SplitCtx {
                script: ctx.script,
                in_global_hoist_scope: ctx.in_global_hoist_scope,
                enclosing_fn: ctx.enclosing_fn,
                scope_root: block,
                depth: ctx.depth + 1,
            };
            push_chunked_statements_cached(
                ast,
                scope_cache,
                container_cache,
                inner_ctx,
                block,
                units,
            );
            true
        }
        _ => false,
    }
}

/// Rust-only (performance divergence): cached per-script and per-split-container partition of
/// `root` into `InlineFnUnit`s (`FunctionFactsCache::container_units`).
fn cache_units_cached(compiler: &mut AbstractCompiler, root: NodeId) -> Vec<InlineFnUnit> {
    SyntacticScopeCache::drain_changes(compiler);
    let mut container_cache = std::mem::take(&mut compiler.inline_functions_facts.container_units);
    let ast = &compiler.ast;
    let scope_cache = &compiler.syntactic_scope_cache;
    let mut units = Vec::new();
    let mut c = root.get_first_child(ast);
    while let Some(script) = c {
        if script.is_script(ast)
            && let Some(first) = script.get_first_child(ast)
            && !first.is_module_body(ast)
        {
            let ctx = SplitCtx {
                script,
                in_global_hoist_scope: true,
                enclosing_fn: None,
                scope_root: root,
                depth: 0,
            };
            push_chunked_statements_cached(
                ast,
                scope_cache,
                &mut container_cache,
                ctx,
                script,
                &mut units,
            );
        } else {
            units.push(InlineFnUnit {
                script: script.is_script(ast).then_some(script),
                parent: Some(root),
                in_global_hoist_scope: true,
                enclosing_fn: None,
                scope_root: root,
                kind: CacheUnitKind::Subtree,
                nodes: Arc::from([script]),
            });
        }
        c = script.get_next(ast);
    }
    if container_cache.len() > units.len() + 256 {
        container_cache.clear();
    }
    compiler.inline_functions_facts.container_units = container_cache;
    units
}

fn chunk_of_script(compiler: &AbstractCompiler, script: NodeId) -> Option<JSChunk> {
    script
        .get_input_id(compiler)
        .and_then(|id| compiler.get_input(&id))
        .and_then(|input| input.get_chunk())
}

/// Rust-only (performance divergence): read-only work unit for parallel `InlineFunctions`
/// Walk 1 and Walk 2 scans.
#[derive(Clone)]
struct InlineFnUnit {
    script: Option<NodeId>,
    parent: Option<NodeId>,
    in_global_hoist_scope: bool,
    enclosing_fn: Option<NodeId>,
    scope_root: NodeId,
    kind: CacheUnitKind,
    nodes: Arc<[NodeId]>,
}

fn collect_inline_fn_units(compiler: &AbstractCompiler, root: NodeId) -> Vec<InlineFnUnit> {
    let ast = &compiler.ast;
    if !root.is_root(ast) {
        return Vec::new();
    }
    let mut scripts = Vec::new();
    let mut c = root.get_first_child(ast);
    while let Some(s) = c {
        scripts.push(s);
        c = s.get_next(ast);
    }
    // A large non-module script is split into runs of its top-level statements, so that one big
    // file among several (the chunks a bundler writes) is scanned on several threads too.
    const STMT_CHUNK: usize = 64;
    let mut units = Vec::with_capacity(scripts.len());
    let mut stmts = Vec::new();
    for script in scripts {
        if script.is_script(ast)
            && let Some(first) = script.get_first_child(ast)
            && !first.is_module_body(ast)
        {
            stmts.clear();
            let mut st = Some(first);
            while let Some(s) = st {
                stmts.push(s);
                st = s.get_next(ast);
            }
            if stmts.len() > STMT_CHUNK {
                units.extend(stmts.chunks(STMT_CHUNK).map(|chunk| InlineFnUnit {
                    script: Some(script),
                    parent: Some(script),
                    in_global_hoist_scope: true,
                    enclosing_fn: None,
                    scope_root: root,
                    kind: CacheUnitKind::Subtree,
                    nodes: Arc::from(chunk),
                }));
                continue;
            }
        }
        units.push(InlineFnUnit {
            script: script.is_script(ast).then_some(script),
            parent: Some(root),
            in_global_hoist_scope: true,
            enclosing_fn: None,
            scope_root: root,
            kind: CacheUnitKind::Subtree,
            nodes: Arc::from([script]),
        });
    }
    units
}

#[derive(Clone, PartialEq, Debug)]
enum CandidateFnEvent {
    Named {
        node: NodeId,
        parent: Option<NodeId>,
        script: Option<NodeId>,
    },
    Expr {
        call_node: NodeId,
        script: Option<NodeId>,
    },
}

fn scan_candidate_functions_unit(
    ast: &Ast,
    unit: &InlineFnUnit,
    reach_includes_globals: bool,
    events: &mut Vec<CandidateFnEvent>,
) {
    struct FnScanner<'a> {
        ast: &'a Ast,
        reach_includes_globals: bool,
        events: &'a mut Vec<CandidateFnEvent>,
    }
    impl FnScanner<'_> {
        fn walk(
            &mut self,
            n: NodeId,
            parent: Option<NodeId>,
            in_global_hoist_scope: bool,
            current_script: Option<NodeId>,
        ) {
            let ast = self.ast;
            // A candidate call contains a function. Multi-name declarations are also events.
            let tokens = n.subtree_tokens(ast);
            if !tokens.may_have_function_or_class() && !tokens.may_have_declaration() {
                return;
            }
            let token = n.get_token(ast);
            match token {
                Token::NUMBER
                | Token::STRINGLIT
                | Token::TRUE
                | Token::FALSE
                | Token::NULL
                | Token::THIS
                | Token::EMPTY
                | Token::REGEXP
                | Token::TEMPLATELIT_STRING
                | Token::BIGINT
                | Token::BREAK
                | Token::CONTINUE
                | Token::DEBUGGER => {}
                Token::NAME => {
                    if let Some(mut c) = n.get_first_child(ast) {
                        loop {
                            self.walk(c, Some(n), in_global_hoist_scope, current_script);
                            let Some(next) = c.get_next(ast) else {
                                break;
                            };
                            c = next;
                        }
                    }
                }
                Token::GETPROP | Token::OPTCHAIN_GETPROP => {
                    if let Some(c) = n.get_first_child(ast) {
                        self.walk(c, Some(n), in_global_hoist_scope, current_script);
                    }
                }
                Token::SCRIPT => {
                    let mut child = n.get_first_child(ast);
                    while let Some(c) = child {
                        self.walk(c, Some(n), in_global_hoist_scope, Some(n));
                        child = c.get_next(ast);
                    }
                }
                Token::FUNCTION => {
                    let fn_name = n.get_first_child(ast).unwrap();
                    let args = fn_name.get_next(ast).unwrap();
                    let body = args.get_next(ast).unwrap();
                    let is_decl = parent.is_some() && NodeUtil::is_function_declaration(ast, n);
                    self.walk(
                        fn_name,
                        Some(n),
                        if is_decl {
                            in_global_hoist_scope
                        } else {
                            false
                        },
                        current_script,
                    );
                    self.walk(args, Some(n), false, current_script);
                    self.walk(body, Some(n), false, current_script);
                    if (self.reach_includes_globals || !in_global_hoist_scope)
                        && NodeUtil::is_statement(ast, n)
                    {
                        self.events.push(CandidateFnEvent::Named {
                            node: n,
                            parent,
                            script: current_script,
                        });
                    }
                }
                Token::MODULE_BODY => {
                    let mut child = n.get_first_child(ast);
                    while let Some(c) = child {
                        self.walk(c, Some(n), false, current_script);
                        child = c.get_next(ast);
                    }
                }
                Token::CLASS => {
                    let class_name = n.get_first_child(ast).unwrap();
                    let extends_clause = class_name.get_next(ast).unwrap();
                    let body = extends_clause.get_next(ast).unwrap();
                    self.walk(
                        extends_clause,
                        Some(n),
                        in_global_hoist_scope,
                        current_script,
                    );
                    self.walk(class_name, Some(n), in_global_hoist_scope, current_script);
                    self.walk(body, Some(n), in_global_hoist_scope, current_script);
                }
                Token::CLASS_MEMBERS => {
                    let mut child = n.get_first_child(ast);
                    while let Some(c) = child {
                        if c.is_computed_prop(ast) || c.is_computed_field_def(ast) {
                            self.walk(
                                c.get_first_child(ast).unwrap(),
                                Some(c),
                                in_global_hoist_scope,
                                current_script,
                            );
                        }
                        child = c.get_next(ast);
                    }
                    let mut child = n.get_first_child(ast);
                    while let Some(c) = child {
                        match c.get_token(ast) {
                            Token::COMPUTED_PROP => {
                                self.walk(
                                    c.get_last_child(ast).unwrap(),
                                    Some(c),
                                    in_global_hoist_scope,
                                    current_script,
                                );
                            }
                            Token::COMPUTED_FIELD_DEF => {
                                if c.has_two_children(ast) {
                                    self.walk(
                                        c.get_last_child(ast).unwrap(),
                                        Some(c),
                                        false,
                                        current_script,
                                    );
                                }
                            }
                            Token::MEMBER_FIELD_DEF => {
                                self.walk(c, Some(n), false, current_script);
                            }
                            _ => self.walk(c, Some(n), in_global_hoist_scope, current_script),
                        }
                        child = c.get_next(ast);
                    }
                }
                Token::BLOCK => {
                    let child_global =
                        in_global_hoist_scope && !NodeUtil::is_class_static_block(ast, n);
                    let mut child = n.get_first_child(ast);
                    while let Some(c) = child {
                        self.walk(c, Some(n), child_global, current_script);
                        child = c.get_next(ast);
                    }
                }
                Token::VAR | Token::LET | Token::CONST => {
                    let mut child = n.get_first_child(ast);
                    while let Some(c) = child {
                        self.walk(c, Some(n), in_global_hoist_scope, current_script);
                        child = c.get_next(ast);
                    }
                    if (self.reach_includes_globals || !in_global_hoist_scope)
                        && NodeUtil::is_statement(ast, n)
                    {
                        if !n.has_one_child(ast) {
                            self.events.push(CandidateFnEvent::Named {
                                node: n,
                                parent,
                                script: current_script,
                            });
                        } else if let Some(name_node) = n.get_first_child(ast)
                            && name_node.is_name(ast)
                            && name_node.has_children(ast)
                            && name_node.get_first_child(ast).unwrap().is_function(ast)
                        {
                            self.events.push(CandidateFnEvent::Named {
                                node: n,
                                parent,
                                script: current_script,
                            });
                        }
                    }
                }
                Token::OPTCHAIN_CALL | Token::CALL => {
                    let mut child = n.get_first_child(ast);
                    while let Some(c) = child {
                        self.walk(c, Some(n), in_global_hoist_scope, current_script);
                        child = c.get_next(ast);
                    }
                    if self.reach_includes_globals || !in_global_hoist_scope {
                        let first = n.get_first_child(ast).unwrap();
                        let is_cand = first.is_function(ast)
                            || (first
                                .get_first_child(ast)
                                .is_some_and(|c| c.is_function(ast))
                                && NodeUtil::is_function_object_call(ast, n));
                        if is_cand {
                            self.events.push(CandidateFnEvent::Expr {
                                call_node: n,
                                script: current_script,
                            });
                        }
                    }
                }
                _ => {
                    let mut child = n.get_first_child(ast);
                    while let Some(c) = child {
                        self.walk(c, Some(n), in_global_hoist_scope, current_script);
                        child = c.get_next(ast);
                    }
                }
            }
        }
    }

    let mut scanner = FnScanner {
        ast,
        reach_includes_globals,
        events,
    };
    for &node in unit.nodes.iter() {
        scanner.walk(node, unit.parent, unit.in_global_hoist_scope, unit.script);
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
enum CandidateRefEvent {
    Call {
        call_node: NodeId,
        enclosing_fn: Option<NodeId>,
        scope_root: NodeId,
        script: Option<NodeId>,
    },
    Name {
        node: NodeId,
        parent: NodeId,
        script: Option<NodeId>,
    },
    TaggedTemplateFn {
        fn_node: NodeId,
    },
}

#[inline]
fn bloom_may_contain(bloom: &[u64; 64], name: &JsString) -> bool {
    let h = name.hash_bits_u32() as usize;
    (bloom[(h >> 6) & 63] & (1u64 << (h & 63))) != 0
}

/// Rust-only (performance divergence): exact `interned_pool_id` bitset plus Bloom fallback for
/// active inlineable candidate names in `find_candidate_references_with_unit_cache`.
struct CandNameFilter<'a> {
    bloom: &'a [u64; 64],
    pool_bits: &'a [u64],
    has_non_interned: bool,
    names: &'a LookupSet<JsString>,
}

impl CandNameFilter<'_> {
    #[inline]
    fn contains(&self, name: &JsString) -> bool {
        if let Some(pid) = name.interned_pool_id() {
            let word = (pid >> 6) as usize;
            if let Some(&w) = self.pool_bits.get(word)
                && (w & (1u64 << (pid & 63))) != 0
            {
                return true;
            }
            if !self.has_non_interned {
                return false;
            }
        }
        bloom_may_contain(self.bloom, name) && self.names.contains(name)
    }
}

#[inline]
fn ref_event_matches_candidates(
    ast: &Ast,
    event: &CandidateRefEvent,
    cand_filter: &CandNameFilter<'_>,
    anon_fns: &IndexMap<NodeId, JsString>,
) -> bool {
    match *event {
        CandidateRefEvent::Name { node, .. } => cand_filter.contains(node.get_string_ref(ast)),
        CandidateRefEvent::Call { call_node, .. } => {
            let Some(child) = call_node.get_first_child(ast) else {
                return true;
            };
            match child.get_token(ast) {
                Token::NAME => cand_filter.contains(child.get_string_ref(ast)),
                Token::FUNCTION => anon_fns
                    .get(&child)
                    .is_some_and(|name| cand_filter.contains(name)),
                Token::GETPROP | Token::OPTCHAIN_GETPROP | Token::GETELEM
                    if NodeUtil::is_function_object_call(ast, call_node) =>
                {
                    let Some(fn_id) = child.get_first_child(ast) else {
                        return true;
                    };
                    match fn_id.get_token(ast) {
                        Token::NAME => cand_filter.contains(fn_id.get_string_ref(ast)),
                        Token::FUNCTION => anon_fns
                            .get(&fn_id)
                            .is_some_and(|name| cand_filter.contains(name)),
                        _ => false,
                    }
                }
                _ => false,
            }
        }
        CandidateRefEvent::TaggedTemplateFn { .. } => true,
    }
}

fn scan_candidate_refs_unit(
    ast: &Ast,
    root: NodeId,
    unit: &InlineFnUnit,
    name_bloom: [u64; 64],
    candidate_names: &LookupSet<JsString>,
    anon_fns: &IndexMap<NodeId, JsString>,
    events: &mut Vec<CandidateRefEvent>,
) {
    let mut unremovable_names = Vec::new();
    let _ = scan_candidate_refs_unit_in(
        ast,
        root,
        unit,
        Some((name_bloom, candidate_names, anon_fns)),
        false,
        events,
        &mut unremovable_names,
    );
}

/// Rust-only (performance divergence): what `FindCandidatesReferences` visits in `unit` that its
/// visit may act on, whatever the candidates: candidate-shaped calls (`fn(...)`, IIFE, or
/// `.call(...)` on a `NAME`/`FUNCTION`), lvalue names (or all non-candidate-usage names when
/// `debug_logging` is enabled), deduplicated non-lvalue `unremovable_names`, and functions with a
/// tagged template literal, in walk order, plus the unit's 4096-bit Bloom mask.
fn scan_reference_visits(
    ast: &Ast,
    root: NodeId,
    unit: &InlineFnUnit,
    capacity_hint: usize,
    debug_logging: bool,
) -> CachedReferenceUnit {
    let mut events = Vec::with_capacity(capacity_hint);
    let mut unremovable_names = Vec::new();
    // Deduplicating non-lvalue names is only sound when the unit's parent cannot make descendants
    // l-values (e.g., statements under SCRIPT/ROOT/BLOCK, or expressions under FUNCTION/CALL).
    let dedup_non_lvalue_names = !debug_logging
        && unit.parent.is_some_and(|p| {
            matches!(
                p.get_token(ast),
                Token::SCRIPT
                    | Token::ROOT
                    | Token::BLOCK
                    | Token::FUNCTION
                    | Token::CALL
                    | Token::OPTCHAIN_CALL
            )
        });
    let summary = scan_candidate_refs_unit_in(
        ast,
        root,
        unit,
        None,
        dedup_non_lvalue_names,
        &mut events,
        &mut unremovable_names,
    );
    let total_entries = events.len() + unremovable_names.len();
    let large_bloom = (total_entries >= 8).then(|| Box::new(summary.large_bloom));
    CachedReferenceUnit {
        events: events.into_boxed_slice(),
        unremovable_names: unremovable_names.into_boxed_slice(),
        small_bloom: summary.small_bloom,
        large_bloom,
        has_anon_call: summary.has_anon_call,
        has_tagged_template: summary.has_tagged_template,
        tagged_enclosing_fn: summary.tagged_enclosing_fn,
    }
}

struct RefScanSummary {
    small_bloom: u64,
    large_bloom: [u64; 64],
    has_anon_call: bool,
    has_tagged_template: bool,
    tagged_enclosing_fn: bool,
}

type CandidateFilter<'a> = (
    [u64; 64],
    &'a LookupSet<JsString>,
    &'a IndexMap<NodeId, JsString>,
);

/// `scan_candidate_refs_unit` with the candidates' filter (`None`: `scan_reference_visits`).
fn scan_candidate_refs_unit_in(
    ast: &Ast,
    root: NodeId,
    unit: &InlineFnUnit,
    filter: Option<CandidateFilter<'_>>,
    dedup_non_lvalue_names: bool,
    events: &mut Vec<CandidateRefEvent>,
    unremovable_names: &mut Vec<JsString>,
) -> RefScanSummary {
    let empty_names = LookupSet::default();
    let empty_anon = IndexMap::default();
    let superset = filter.is_none();
    let (name_bloom, candidate_names, anon_fns) =
        filter.unwrap_or(([0; 64], &empty_names, &empty_anon));
    struct Scanner<'a> {
        ast: &'a Ast,
        name_bloom: [u64; 64],
        candidate_names: &'a LookupSet<JsString>,
        anon_fns: &'a IndexMap<NodeId, JsString>,
        tagged_fns: IndexSet<NodeId>,
        events: &'a mut Vec<CandidateRefEvent>,
        dedup_non_lvalue_names: bool,
        seen_unremovable: LookupSet<JsString>,
        unremovable_names: &'a mut Vec<JsString>,
        unit_small_bloom: u64,
        unit_large_bloom: [u64; 64],
        has_anon_call: bool,
        has_tagged_template: bool,
    }
    impl Scanner<'_> {
        #[inline]
        fn may_contain_name(&self, name: &JsString) -> bool {
            bloom_may_contain(&self.name_bloom, name)
        }

        #[inline]
        fn record_unit_name(&mut self, name: &JsString) {
            let h = name.hash_bits_u32() as usize;
            let bit = 1u64 << (h & 63);
            self.unit_small_bloom |= bit;
            self.unit_large_bloom[(h >> 6) & 63] |= bit;
        }

        fn walk<const SUPERSET: bool>(
            &mut self,
            n: NodeId,
            parent: Option<NodeId>,
            enclosing_fn: Option<NodeId>,
            scope_root: NodeId,
            current_script: Option<NodeId>,
        ) {
            let ast = self.ast;
            let token = n.get_token(ast);
            match token {
                Token::NUMBER
                | Token::STRINGLIT
                | Token::TRUE
                | Token::FALSE
                | Token::NULL
                | Token::THIS
                | Token::EMPTY
                | Token::REGEXP
                | Token::TEMPLATELIT_STRING
                | Token::BIGINT
                | Token::BREAK
                | Token::CONTINUE
                | Token::DEBUGGER => {}
                Token::NAME => {
                    if let Some(mut c) = n.get_first_child(ast) {
                        loop {
                            self.walk::<SUPERSET>(
                                c,
                                Some(n),
                                enclosing_fn,
                                scope_root,
                                current_script,
                            );
                            let Some(next) = c.get_next(ast) else {
                                break;
                            };
                            c = next;
                        }
                    }
                    let name = n.get_string_ref(ast);
                    let parent_node = parent.unwrap();
                    if (SUPERSET
                        || (self.may_contain_name(name) && self.candidate_names.contains(name)))
                        && !InlineFunctions::is_candidate_usage_with_parent(ast, n, parent_node)
                    {
                        if SUPERSET {
                            self.record_unit_name(name);
                            if self.dedup_non_lvalue_names && !NodeUtil::is_l_value(ast, n) {
                                if !self.seen_unremovable.contains(name) {
                                    let owned = name.clone();
                                    self.seen_unremovable.insert(owned.clone());
                                    self.unremovable_names.push(owned);
                                }
                                return;
                            }
                        }
                        self.events.push(CandidateRefEvent::Name {
                            node: n,
                            parent: parent_node,
                            script: current_script,
                        });
                    }
                }
                Token::GETPROP | Token::OPTCHAIN_GETPROP => {
                    if let Some(c) = n.get_first_child(ast) {
                        self.walk::<SUPERSET>(c, Some(n), enclosing_fn, scope_root, current_script);
                    }
                }
                Token::OPTCHAIN_CALL | Token::CALL => {
                    let mut child = n.get_first_child(ast);
                    while let Some(c) = child {
                        self.walk::<SUPERSET>(c, Some(n), enclosing_fn, scope_root, current_script);
                        child = c.get_next(ast);
                    }
                    let child = n.get_first_child(ast).unwrap();
                    let matched = if SUPERSET {
                        if child.is_name(ast) {
                            self.record_unit_name(child.get_string_ref(ast));
                            true
                        } else if child.is_function(ast) {
                            self.has_anon_call = true;
                            true
                        } else if NodeUtil::is_function_object_call(ast, n) {
                            let fn_id = child.get_first_child(ast).unwrap();
                            if fn_id.is_name(ast) {
                                self.record_unit_name(fn_id.get_string_ref(ast));
                                true
                            } else if fn_id.is_function(ast) {
                                self.has_anon_call = true;
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    } else if child.is_name(ast) {
                        let name = child.get_string_ref(ast);
                        self.may_contain_name(name) && self.candidate_names.contains(name)
                    } else if child.is_function(ast) {
                        self.anon_fns
                            .get(&child)
                            .is_some_and(|name| self.candidate_names.contains(name))
                    } else if NodeUtil::is_function_object_call(ast, n) {
                        let fn_id = child.get_first_child(ast).unwrap();
                        if fn_id.is_name(ast) {
                            let name = fn_id.get_string_ref(ast);
                            self.may_contain_name(name) && self.candidate_names.contains(name)
                        } else if fn_id.is_function(ast) {
                            self.anon_fns
                                .get(&fn_id)
                                .is_some_and(|name| self.candidate_names.contains(name))
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if matched {
                        self.events.push(CandidateRefEvent::Call {
                            call_node: n,
                            enclosing_fn,
                            scope_root,
                            script: current_script,
                        });
                    }
                }
                Token::SCRIPT => {
                    let mut child = n.get_first_child(ast);
                    while let Some(c) = child {
                        self.walk::<SUPERSET>(c, Some(n), enclosing_fn, scope_root, Some(n));
                        child = c.get_next(ast);
                    }
                }
                Token::FUNCTION => {
                    let fn_name = n.get_first_child(ast).unwrap();
                    let args = fn_name.get_next(ast).unwrap();
                    let body = args.get_next(ast).unwrap();
                    let is_decl = parent.is_some() && NodeUtil::is_function_declaration(ast, n);
                    if is_decl {
                        self.walk::<SUPERSET>(
                            fn_name,
                            Some(n),
                            enclosing_fn,
                            scope_root,
                            current_script,
                        );
                    } else {
                        self.walk::<SUPERSET>(fn_name, Some(n), Some(n), n, current_script);
                    }
                    self.walk::<SUPERSET>(args, Some(n), Some(n), n, current_script);
                    self.walk::<SUPERSET>(body, Some(n), Some(n), n, current_script);
                    if !self.tagged_fns.is_empty() && self.tagged_fns.shift_remove(&n) {
                        self.has_tagged_template = true;
                        self.events
                            .push(CandidateRefEvent::TaggedTemplateFn { fn_node: n });
                        if let Some(ef) = enclosing_fn {
                            self.tagged_fns.insert(ef);
                        }
                    }
                }
                Token::MODULE_BODY => {
                    let mut child = n.get_first_child(ast);
                    while let Some(c) = child {
                        self.walk::<SUPERSET>(c, Some(n), enclosing_fn, n, current_script);
                        child = c.get_next(ast);
                    }
                }
                Token::CLASS => {
                    let class_name = n.get_first_child(ast).unwrap();
                    let extends_clause = class_name.get_next(ast).unwrap();
                    let body = extends_clause.get_next(ast).unwrap();
                    let is_expr = NodeUtil::is_class_expression(ast, n);
                    self.walk::<SUPERSET>(
                        extends_clause,
                        Some(n),
                        enclosing_fn,
                        scope_root,
                        current_script,
                    );
                    self.walk::<SUPERSET>(
                        class_name,
                        Some(n),
                        enclosing_fn,
                        if is_expr { n } else { scope_root },
                        current_script,
                    );
                    self.walk::<SUPERSET>(body, Some(n), enclosing_fn, n, current_script);
                }
                Token::CLASS_MEMBERS => {
                    let mut child = n.get_first_child(ast);
                    while let Some(c) = child {
                        if c.is_computed_prop(ast) || c.is_computed_field_def(ast) {
                            self.walk::<SUPERSET>(
                                c.get_first_child(ast).unwrap(),
                                Some(c),
                                enclosing_fn,
                                scope_root,
                                current_script,
                            );
                        }
                        child = c.get_next(ast);
                    }
                    let mut child = n.get_first_child(ast);
                    while let Some(c) = child {
                        match c.get_token(ast) {
                            Token::COMPUTED_PROP => {
                                self.walk::<SUPERSET>(
                                    c.get_last_child(ast).unwrap(),
                                    Some(c),
                                    enclosing_fn,
                                    scope_root,
                                    current_script,
                                );
                            }
                            Token::COMPUTED_FIELD_DEF => {
                                if c.has_two_children(ast) {
                                    self.walk::<SUPERSET>(
                                        c.get_last_child(ast).unwrap(),
                                        Some(c),
                                        enclosing_fn,
                                        c,
                                        current_script,
                                    );
                                }
                            }
                            Token::MEMBER_FIELD_DEF => {
                                self.walk::<SUPERSET>(c, Some(n), enclosing_fn, c, current_script);
                            }
                            _ => self.walk::<SUPERSET>(
                                c,
                                Some(n),
                                enclosing_fn,
                                scope_root,
                                current_script,
                            ),
                        }
                        child = c.get_next(ast);
                    }
                }
                Token::BLOCK => {
                    let child_scope = if !n.is_synthetic_block(ast)
                        && parent
                            .is_some_and(|p| !NodeUtil::is_switch_case(ast, p) && !p.is_catch(ast))
                    {
                        n
                    } else {
                        scope_root
                    };
                    let mut child = n.get_first_child(ast);
                    while let Some(c) = child {
                        self.walk::<SUPERSET>(
                            c,
                            Some(n),
                            enclosing_fn,
                            child_scope,
                            current_script,
                        );
                        child = c.get_next(ast);
                    }
                }
                Token::FOR
                | Token::FOR_IN
                | Token::FOR_OF
                | Token::FOR_AWAIT_OF
                | Token::SWITCH_BODY => {
                    let mut child = n.get_first_child(ast);
                    while let Some(c) = child {
                        self.walk::<SUPERSET>(c, Some(n), enclosing_fn, n, current_script);
                        child = c.get_next(ast);
                    }
                }
                Token::TAGGED_TEMPLATELIT => {
                    let mut child = n.get_first_child(ast);
                    while let Some(c) = child {
                        self.walk::<SUPERSET>(c, Some(n), enclosing_fn, scope_root, current_script);
                        child = c.get_next(ast);
                    }
                    if let Some(ef) = enclosing_fn {
                        self.tagged_fns.insert(ef);
                    }
                }
                _ => {
                    let mut child = n.get_first_child(ast);
                    while let Some(c) = child {
                        self.walk::<SUPERSET>(c, Some(n), enclosing_fn, scope_root, current_script);
                        child = c.get_next(ast);
                    }
                }
            }
        }
    }

    let _ = root;
    let mut scanner = Scanner {
        ast,
        name_bloom,
        candidate_names,
        anon_fns,
        tagged_fns: IndexSet::default(),
        events,
        dedup_non_lvalue_names,
        seen_unremovable: LookupSet::default(),
        unremovable_names,
        unit_small_bloom: 0,
        unit_large_bloom: [0; 64],
        has_anon_call: false,
        has_tagged_template: false,
    };
    if superset {
        for &node in unit.nodes.iter() {
            scanner.walk::<true>(
                node,
                unit.parent,
                unit.enclosing_fn,
                unit.scope_root,
                unit.script,
            );
        }
    } else {
        for &node in unit.nodes.iter() {
            scanner.walk::<false>(
                node,
                unit.parent,
                unit.enclosing_fn,
                unit.scope_root,
                unit.script,
            );
        }
    }
    let tagged_enclosing_fn = unit
        .enclosing_fn
        .is_some_and(|ef| scanner.tagged_fns.contains(&ef));
    RefScanSummary {
        small_bloom: scanner.unit_small_bloom,
        large_bloom: scanner.unit_large_bloom,
        has_anon_call: scanner.has_anon_call,
        has_tagged_template: scanner.has_tagged_template,
        tagged_enclosing_fn,
    }
}

/// Find functions that might be inlined.
struct FindCandidateFunctions<'a> {
    outer: &'a mut InlineFunctions,
    calls_seen: i32,
    current_script: Option<NodeId>,
    current_chunk: Option<JSChunk>,
    current_node: Option<NodeId>,
    block_has_let_const: LookupMap<NodeId, bool>,
}

impl<'a> FindCandidateFunctions<'a> {
    fn new(outer: &'a mut InlineFunctions, compiler: &mut AbstractCompiler, root: NodeId) -> Self {
        SyntacticScopeCache::drain_changes(compiler);
        let current_script = NodeUtil::get_enclosing_script(compiler, root);
        let current_chunk = current_script.and_then(|s| chunk_of_script(compiler, s));
        Self {
            outer,
            calls_seen: 0,
            current_script,
            current_chunk,
            current_node: None,
            block_has_let_const: LookupMap::default(),
        }
    }

    fn replay_event(&mut self, compiler: &mut AbstractCompiler, event: CandidateFnEvent) {
        match event {
            CandidateFnEvent::Named {
                node,
                parent,
                script,
            } => {
                if self.current_script != script {
                    self.current_script = script;
                    self.current_chunk = script.and_then(|s| chunk_of_script(compiler, s));
                }
                self.current_node = Some(node);
                self.find_named_functions(compiler, node, parent);
            }
            CandidateFnEvent::Expr { call_node, script } => {
                if self.current_script != script {
                    self.current_script = script;
                    self.current_chunk = script.and_then(|s| chunk_of_script(compiler, s));
                }
                self.current_node = Some(call_node);
                self.find_function_expressions(compiler, call_node);
            }
        }
    }

    fn walk_node(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        parent: Option<NodeId>,
        in_global_hoist_scope: bool,
    ) {
        let token = n.get_token(compiler);
        match token {
            Token::SCRIPT => {
                let prev_script = self.current_script;
                let prev_chunk = self.current_chunk.take();
                self.current_script = Some(n);
                self.current_chunk = chunk_of_script(compiler, n);
                let mut child = n.get_first_child(compiler);
                while let Some(c) = child {
                    self.walk_node(compiler, c, Some(n), in_global_hoist_scope);
                    child = c.get_next(compiler);
                }
                self.current_script = prev_script;
                self.current_chunk = prev_chunk;
                return;
            }
            Token::FUNCTION => {
                let fn_name = n.get_first_child(compiler).unwrap();
                let args = fn_name.get_next(compiler).unwrap();
                let body = args.get_next(compiler).unwrap();
                let is_decl = parent.is_some() && NodeUtil::is_function_declaration(compiler, n);
                self.walk_node(
                    compiler,
                    fn_name,
                    Some(n),
                    if is_decl {
                        in_global_hoist_scope
                    } else {
                        false
                    },
                );
                self.walk_node(compiler, args, Some(n), false);
                self.walk_node(compiler, body, Some(n), false);
            }
            Token::MODULE_BODY => {
                let mut child = n.get_first_child(compiler);
                while let Some(c) = child {
                    self.walk_node(compiler, c, Some(n), false);
                    child = c.get_next(compiler);
                }
                return;
            }
            Token::CLASS => {
                let class_name = n.get_first_child(compiler).unwrap();
                let extends_clause = class_name.get_next(compiler).unwrap();
                let body = extends_clause.get_next(compiler).unwrap();
                self.walk_node(compiler, extends_clause, Some(n), in_global_hoist_scope);
                self.walk_node(compiler, class_name, Some(n), in_global_hoist_scope);
                self.walk_node(compiler, body, Some(n), in_global_hoist_scope);
                return;
            }
            Token::CLASS_MEMBERS => {
                let mut child = n.get_first_child(compiler);
                while let Some(c) = child {
                    if c.is_computed_prop(compiler) || c.is_computed_field_def(compiler) {
                        self.walk_node(
                            compiler,
                            c.get_first_child(compiler).unwrap(),
                            Some(c),
                            in_global_hoist_scope,
                        );
                    }
                    child = c.get_next(compiler);
                }
                let mut child = n.get_first_child(compiler);
                while let Some(c) = child {
                    match c.get_token(compiler) {
                        Token::COMPUTED_PROP => {
                            self.walk_node(
                                compiler,
                                c.get_last_child(compiler).unwrap(),
                                Some(c),
                                in_global_hoist_scope,
                            );
                        }
                        Token::COMPUTED_FIELD_DEF => {
                            if c.has_two_children(compiler) {
                                self.walk_node(
                                    compiler,
                                    c.get_last_child(compiler).unwrap(),
                                    Some(c),
                                    false,
                                );
                            }
                        }
                        Token::MEMBER_FIELD_DEF => {
                            self.walk_node(compiler, c, Some(n), false);
                        }
                        _ => self.walk_node(compiler, c, Some(n), in_global_hoist_scope),
                    }
                    child = c.get_next(compiler);
                }
                return;
            }
            Token::BLOCK => {
                let child_global =
                    in_global_hoist_scope && !NodeUtil::is_class_static_block(compiler, n);
                let mut child = n.get_first_child(compiler);
                while let Some(c) = child {
                    self.walk_node(compiler, c, Some(n), child_global);
                    child = c.get_next(compiler);
                }
                return;
            }
            _ => {
                let mut child = n.get_first_child(compiler);
                while let Some(c) = child {
                    self.walk_node(compiler, c, Some(n), in_global_hoist_scope);
                    child = c.get_next(compiler);
                }
            }
        }
        // port: InlineFunctions.FindCandidateFunctions#visit
        match token {
            Token::VAR | Token::LET | Token::CONST | Token::FUNCTION
                if self.outer.reach.includes_globals() || !in_global_hoist_scope =>
            {
                self.current_node = Some(n);
                self.find_named_functions(compiler, n, parent);
            }
            Token::OPTCHAIN_CALL | Token::CALL
                if self.outer.reach.includes_globals() || !in_global_hoist_scope =>
            {
                self.current_node = Some(n);
                self.find_function_expressions(compiler, n);
            }
            _ => {}
        }
    }

    // port: InlineFunctions.FindCandidateFunctions#findNamedFunctions
    fn find_named_functions(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        parent: Option<NodeId>,
    ) {
        if !NodeUtil::is_statement(compiler, n) {
            // There aren't any interesting functions here.
            return;
        }

        match n.get_token(compiler) {
            Token::VAR | Token::LET | Token::CONST => {
                // Functions expressions in the form of:
                //   var fooFn = function(x) { return ... }
                check_state!(n.has_one_child(compiler), "%s", n.to_string(compiler));
                let name_node = n.get_first_child(compiler).unwrap();
                if name_node.is_name(compiler)
                    && name_node.has_children(compiler)
                    && name_node
                        .get_first_child(compiler)
                        .unwrap()
                        .is_function(compiler)
                {
                    let chunk = self.current_chunk.clone();
                    self.outer.maybe_add_function(
                        compiler,
                        Function::Var(FunctionVar::new(n)),
                        chunk,
                        &mut self.block_has_let_const,
                    );
                }
                // Named functions
                // function Foo(x) { return ... }
            }
            Token::FUNCTION => {
                let parent = parent.unwrap();
                check_state!(
                    NodeUtil::is_statement_block(compiler, parent) || parent.is_label(compiler)
                );
                if NodeUtil::is_function_declaration(compiler, n) {
                    let r#fn = Function::Named(NamedFunction::new(n));
                    let chunk = self.current_chunk.clone();
                    self.outer.maybe_add_function(
                        compiler,
                        r#fn,
                        chunk,
                        &mut self.block_has_let_const,
                    );
                }
            }
            _ => {}
        }
    }

    /// Find function expressions that are called directly in the form of
    /// (function(a,b,...){...})(a,b,...) or (function(a,b,...){...}).call(this,a,b, ...)
    // port: InlineFunctions.FindCandidateFunctions#findFunctionExpressions
    fn find_function_expressions(&mut self, compiler: &mut AbstractCompiler, n: NodeId) {
        match n.get_token(compiler) {
            Token::OPTCHAIN_CALL | Token::CALL => {
                // Functions expressions in the form of:
                //   (function(){})();
                let mut fn_node = None;
                if n.get_first_child(compiler).unwrap().is_function(compiler) {
                    fn_node = n.get_first_child(compiler);
                } else if NodeUtil::is_function_object_call(compiler, n) {
                    let fn_identifying_node = n.get_first_first_child(compiler).unwrap();
                    if fn_identifying_node.is_function(compiler) {
                        fn_node = Some(fn_identifying_node);
                    }
                }

                // If an interesting function was discovered, add it.
                if let Some(fn_node) = fn_node {
                    let calls_seen = self.calls_seen;
                    self.calls_seen += 1;
                    let r#fn = Function::Expression(FunctionExpression::new(
                        compiler, fn_node, calls_seen,
                    ));
                    // Rust-only: `fn` moves into maybeAddFunction; its name is read first.
                    let name = r#fn.get_name(compiler);
                    let chunk = self.current_chunk.clone();
                    self.outer.maybe_add_function(
                        compiler,
                        r#fn,
                        chunk,
                        &mut self.block_has_let_const,
                    );
                    self.outer.anon_fns.insert(fn_node, name);
                }
            }
            _ => {}
        }
    }
}

/// Rust-only (performance divergence): placeholder `Scope` stored in `Reference::base.scope`
/// while `Reference::scope_root` is `Some(_)`; replaced via `ensure_ancestor_scope` in
/// `InlineFunctions::materialize_reference_scopes` for surviving BLOCK / decomposition sites.
const LAZY_SCOPE_PLACEHOLDER: Scope = crate::scope::ScopeId(std::num::NonZeroU32::MAX);

struct ReadOnlyAst<'a>(&'a Ast);

impl crate::ast_analyzer::AstAnalyzerContext for ReadOnlyAst<'_> {
    fn get_ast(&self) -> &Ast {
        self.0
    }
    fn get_type_registry_and_ast(&mut self) -> (Option<&mut closure_jstype::JSTypeRegistry>, &Ast) {
        (None, self.0)
    }
}

fn subtree_has_uncolored_jstype(ast: &Ast, n: NodeId) -> bool {
    if n.has_jstype(ast) {
        return true;
    }
    let mut c = n.get_first_child(ast);
    while let Some(child) = c {
        if subtree_has_uncolored_jstype(ast, child) {
            return true;
        }
        c = child.get_next(ast);
    }
    false
}

/// Rust-only (performance divergence): read-only equivalent of
/// `scope.get_closest_hoist_scope()`, returning `Some(None)` for the global scope (`root`),
/// `Some(Some(caller_fn))` for a function body block scope, or `None` for non-function hoist
/// scopes (which fall back to serial evaluation).
fn hoist_scope_caller_fn(ast: &Ast, root: NodeId, scope_root: NodeId) -> Option<Option<NodeId>> {
    let mut cur = scope_root;
    loop {
        if cur == root {
            return Some(None);
        }
        if NodeUtil::is_function_block(ast, cur) && !cur.is_synthetic_block(ast) {
            return Some(Some(cur.get_parent(ast)?));
        }
        if cur.is_function(ast)
            || cur.is_module_body(ast)
            || NodeUtil::is_class_static_block(ast, cur)
        {
            return None;
        }
        cur = cur.get_parent(ast)?;
    }
}

/// Rust-only (performance divergence): short-circuiting equivalent of
/// `FunctionInjector::inner_function_of`, stopping as soon as 2 inner functions/initializers are
/// found.
fn inner_function_of_fast(ast: &Ast, container_fn: NodeId) -> CachedInnerFunction {
    // A non-static class field initializer is found at its `MEMBER_FIELD_DEF` or
    // `COMPUTED_FIELD_DEF` parent; of the other nodes only the tree links are read.
    static CLOSURES: TokenSet = TokenSet::of(&[
        Token::FUNCTION,
        Token::MEMBER_FIELD_DEF,
        Token::COMPUTED_FIELD_DEF,
    ]);
    let mut found = CachedInnerFunction::NoFunctions;
    container_fn.subtree_has(ast, &CLOSURES, |n, token| {
        let inner = if token == Token::FUNCTION {
            (n != container_fn).then_some(n)
        } else {
            // An initializer that is a function is recorded when the walk is at the function.
            NodeUtil::non_static_class_field_initializer(ast, n).filter(|&f| !f.is_function(ast))
        };
        if let Some(inner) = inner {
            found = match found {
                CachedInnerFunction::NoFunctions => CachedInnerFunction::One(inner),
                _ => CachedInnerFunction::MultipleFunctions,
            };
        }
        found == CachedInnerFunction::MultipleFunctions
    });
    found
}

fn references_eval_readonly(ast: &Ast, container_fn: NodeId) -> bool {
    crate::function_injector::references_eval_fast(ast, container_fn)
}

#[derive(Clone, Copy)]
enum ArgValue {
    Node(NodeId),
    SyntheticThis,
    SyntheticUndefined,
}

fn gather_local_names_readonly(ast: &Ast, n: NodeId, names: &mut IndexSet<JsString>) {
    if n.is_function(ast) {
        if NodeUtil::is_function_declaration(ast, n) {
            names.insert(n.get_first_child(ast).unwrap().get_string(ast));
        }
        return;
    } else if n.is_name(ast) {
        match n.get_parent(ast).unwrap().get_token(ast) {
            Token::VAR | Token::LET | Token::CONST | Token::CATCH => {
                names.insert(n.get_string(ast));
            }
            _ => {}
        }
    }
    let mut c = n.get_first_child(ast);
    while let Some(child) = c {
        gather_local_names_readonly(ast, child, names);
        c = child.get_next(ast);
    }
}

/// Rust-only (performance divergence): `&Ast`-only equivalent of
/// `FunctionArgumentInjector::find_parameters_referenced_after_side_effect`.
fn find_parameters_referenced_after_side_effect_readonly(
    ast: &Ast,
    ast_analyzer: &crate::ast_analyzer::AstAnalyzer,
    parameters: &IndexSet<JsString>,
    root: NodeId,
) -> (IndexSet<JsString>, IndexSet<JsString>) {
    struct Collector<'a> {
        ast_analyzer: &'a crate::ast_analyzer::AstAnalyzer,
        parameters: &'a IndexSet<JsString>,
        locals: IndexSet<JsString>,
        side_effect_seen: bool,
        parameters_referenced: IndexSet<JsString>,
        name_node_has_been_seen: bool,
        params_with_names_before: IndexSet<JsString>,
        loops_entered: i32,
    }
    impl Collector<'_> {
        fn visit_post(&mut self, ast: &Ast, node: NodeId) {
            if NodeUtil::is_loop_structure(ast, node) {
                self.loops_entered += 1;
            }
            let traverse = !(self.side_effect_seen
                && self.parameters.len() == self.parameters_referenced.len());
            if traverse {
                let mut c = node.get_first_child(ast);
                while let Some(current) = c {
                    let next = current.get_next(ast);
                    self.visit_post(ast, current);
                    c = next;
                }
            }
            if node.is_name(ast) {
                let name = node.get_string(ast);
                if self.parameters.contains(&name) && self.name_node_has_been_seen {
                    self.params_with_names_before.insert(name);
                }
                self.name_node_has_been_seen = true;
            }
            if NodeUtil::is_loop_structure(ast, node) {
                self.loops_entered -= 1;
                if self.loops_entered == 0 && !self.side_effect_seen {
                    self.parameters_referenced.clear();
                }
            }
            if !self.side_effect_seen {
                let tok = node.get_token(ast);
                let se = if NodeUtil::is_assignment_op(ast, node)
                    || tok == Token::INC
                    || tok == Token::DEC
                {
                    let lhs = node.get_first_child(ast).unwrap();
                    !(lhs.is_name(ast) && self.locals.contains(lhs.get_string_ref(ast)))
                } else if tok == Token::CALL {
                    let mut cx = ReadOnlyAst(ast);
                    self.ast_analyzer
                        .function_call_has_side_effects(&mut cx, node)
                } else if tok == Token::NEW {
                    self.ast_analyzer
                        .constructor_call_has_side_effects(ast, node)
                } else {
                    tok == Token::DELPROP
                };
                if se {
                    self.side_effect_seen = true;
                }
            }
            if self.loops_entered != 0 || self.side_effect_seen {
                if node.is_name(ast) {
                    let name = node.get_string(ast);
                    if self.parameters.contains(&name) {
                        self.parameters_referenced.insert(name);
                    }
                } else if node.is_this(ast) {
                    self.parameters_referenced.insert(JsString::from(
                        crate::function_argument_injector::THIS_MARKER,
                    ));
                }
            }
        }
    }
    let mut locals = parameters.clone();
    gather_local_names_readonly(ast, root, &mut locals);
    let mut collector = Collector {
        ast_analyzer,
        parameters,
        locals,
        side_effect_seen: false,
        parameters_referenced: IndexSet::default(),
        name_node_has_been_seen: false,
        params_with_names_before: IndexSet::default(),
        loops_entered: 0,
    };
    collector.visit_post(ast, root);
    (
        collector.parameters_referenced,
        collector.params_with_names_before,
    )
}

/// Rust-only (performance divergence): read-only equivalent of checking whether
/// `get_function_call_parameter_map` + `gather_call_arguments_needing_temps` returns an empty set
/// (with `names_to_alias` passed as `has_names_to_alias`). Returns `None` when serial evaluation
/// is needed (rest params, duplicate params, extra args that may touch `safe_name_id_supplier` or
/// anon param names, or uncolored `JSType` nodes under `use_types_for_local_optimization`).
fn call_arguments_need_no_temps_readonly(
    env: &PrescreenEnv<'_>,
    fn_node: NodeId,
    call_node: NodeId,
    has_names_to_alias: bool,
    is_block_mode: bool,
) -> Option<bool> {
    let ast = env.ast;
    let block = fn_node.get_last_child(ast)?;
    let mut args: Vec<(Option<JsString>, ArgValue)> = Vec::with_capacity(4);
    let mut c_arg = call_node.get_second_child(ast);
    let this_arg = if c_arg.is_some() && NodeUtil::is_function_object_call(ast, call_node) {
        let first_arg = c_arg.unwrap();
        c_arg = first_arg.get_next(ast);
        if !fn_node.is_arrow_function(ast) {
            ArgValue::Node(first_arg)
        } else {
            ArgValue::SyntheticThis
        }
    } else {
        if NodeUtil::is_function_object_apply(ast, call_node) {
            return None;
        }
        ArgValue::SyntheticUndefined
    };
    args.push((
        Some(JsString::from(
            crate::function_argument_injector::THIS_MARKER,
        )),
        this_arg,
    ));

    let mut fn_param = NodeUtil::get_function_parameters(ast, fn_node).get_first_child(ast);
    while let Some(param) = fn_param {
        if param.is_rest(ast) || !param.is_name(ast) {
            return None;
        }
        let pname = param.get_string(ast);
        if args.iter().any(|(k, _)| k.as_ref() == Some(&pname)) {
            return None;
        }
        if let Some(arg) = c_arg {
            args.push((Some(pname), ArgValue::Node(arg)));
            c_arg = arg.get_next(ast);
        } else {
            args.push((Some(pname), ArgValue::SyntheticUndefined));
        }
        fn_param = param.get_next(ast);
    }

    if c_arg.is_some() {
        // In BLOCK mode `get_function_call_parameter_map` invokes `safe_name_id_supplier` for
        // extra arguments; in DIRECT mode an empty body cannot reference synthetic anon params.
        if is_block_mode || block.has_children(ast) {
            return None;
        }
        while let Some(arg) = c_arg {
            args.push((None, ArgValue::Node(arg)));
            c_arg = arg.get_next(ast);
        }
    }

    if has_names_to_alias {
        return Some(false);
    }

    let arg_count = args.len() as i32;
    let this_is_implicit = match this_arg {
        ArgValue::SyntheticUndefined => true,
        ArgValue::SyntheticThis => fn_node.is_arrow_function(ast),
        ArgValue::Node(n) => {
            NodeUtil::is_undefined(ast, n) || (fn_node.is_arrow_function(ast) && n.is_this(ast))
        }
    };
    let has_minimal_parameters = this_is_implicit && arg_count <= 2;
    let is_trivial_body = has_minimal_parameters
        && (!block.has_children(ast)
            || (block.has_one_child(ast)
                && !env
                    .fai
                    .body_may_have_conditional_code(ast, block.get_last_child(ast).unwrap())));

    let use_types = env.ast_analyzer.uses_types_for_local_optimization();
    let mut side_effect_sets: Option<(IndexSet<JsString>, IndexSet<JsString>)> = None;

    for (param_name_opt, arg_val) in &args {
        let ArgValue::Node(c_arg) = *arg_val else {
            continue;
        };
        if use_types && subtree_has_uncolored_jstype(ast, c_arg) {
            return None;
        }
        let references = match param_name_opt {
            Some(p) => NodeUtil::get_name_reference_count(ast, block, p.clone()),
            None => 0,
        };
        let mut cx = ReadOnlyAst(ast);
        let arg_side_effects = env.ast_analyzer.may_have_side_effects(&mut cx, c_arg);

        let requires_temporary = if !arg_side_effects && references == 0 {
            false
        } else {
            let mut trivial_ok = false;
            if is_trivial_body && has_minimal_parameters && references == 1 {
                let c_arg_side_effected = NodeUtil::can_be_side_effected(ast, c_arg);
                if !c_arg_side_effected && !arg_side_effects {
                    trivial_ok = true;
                } else {
                    if side_effect_sets.is_none() {
                        if use_types && subtree_has_uncolored_jstype(ast, block) {
                            return None;
                        }
                        let params: IndexSet<JsString> =
                            args.iter().filter_map(|(k, _)| k.clone()).collect();
                        side_effect_sets =
                            Some(find_parameters_referenced_after_side_effect_readonly(
                                ast,
                                env.ast_analyzer,
                                &params,
                                block,
                            ));
                    }
                    let (after_se, names_before) = side_effect_sets.as_ref().unwrap();
                    let blocked_by_se = c_arg_side_effected
                        && param_name_opt
                            .as_ref()
                            .is_some_and(|p| after_se.contains(p));
                    let blocked_by_before = arg_side_effects
                        && param_name_opt
                            .as_ref()
                            .is_some_and(|p| names_before.contains(p));
                    trivial_ok = !blocked_by_se && !blocked_by_before;
                }
            }
            if trivial_ok {
                false
            } else if arg_side_effects
                || (references > 0 && env.ast_analyzer.may_effect_mutable_state(&mut cx, c_arg))
            {
                true
            } else {
                let side_effected_after = if NodeUtil::can_be_side_effected(ast, c_arg) {
                    if side_effect_sets.is_none() {
                        if use_types && subtree_has_uncolored_jstype(ast, block) {
                            return None;
                        }
                        let params: IndexSet<JsString> =
                            args.iter().filter_map(|(k, _)| k.clone()).collect();
                        side_effect_sets =
                            Some(find_parameters_referenced_after_side_effect_readonly(
                                ast,
                                env.ast_analyzer,
                                &params,
                                block,
                            ));
                    }
                    let (after_se, _) = side_effect_sets.as_ref().unwrap();
                    param_name_opt
                        .as_ref()
                        .is_some_and(|p| after_se.contains(p))
                } else {
                    false
                };
                if side_effected_after {
                    true
                } else if references > 1 {
                    match c_arg.get_token(ast) {
                        Token::NAME => {
                            let name = c_arg.get_string(ast);
                            env.coding_convention.is_exported(&name, true)
                                || env.coding_convention.is_exported(&name, false)
                        }
                        Token::THIS => false,
                        Token::STRINGLIT => c_arg.get_string_ref(ast).length() >= 2,
                        _ => !NodeUtil::is_immutable_value(ast, c_arg),
                    }
                } else {
                    false
                }
            }
        };

        if requires_temporary {
            let is_skipped_only_this = this_is_implicit
                && args.len() == 1
                && param_name_opt
                    .as_ref()
                    .is_some_and(|p| *p == crate::function_argument_injector::THIS_MARKER);
            if !is_skipped_only_this {
                return Some(false);
            }
        }
    }
    Some(true)
}

struct PrescreenFnInfo {
    references_this: bool,
    has_inner_closures: bool,
    has_names_to_alias: bool,
    is_always_inlinable: bool,
    body_has_declarations: Option<bool>,
    body_size_up_to_limit: Option<i32>,
}

struct PrescreenCallItem {
    call_node: NodeId,
    fn_node: NodeId,
    enclosing_fn: Option<NodeId>,
    scope_root: NodeId,
    try_direct: bool,
    try_block: bool,
}

struct PrescreenEnv<'a> {
    ast: &'a Ast,
    scope_cache: &'a SyntacticScopeCache,
    root: NodeId,
    assume_strict_this: bool,
    allow_decomposition: bool,
    enforce_max_size: bool,
    max_size: i32,
    ast_analyzer: &'a crate::ast_analyzer::AstAnalyzer,
    fai: &'a FunctionArgumentInjector,
    coding_convention: &'a dyn crate::coding_convention::CodingConvention,
    fn_infos: &'a LookupMap<NodeId, PrescreenFnInfo>,
    shared_caller_facts: Option<&'a LookupMap<NodeId, CallerFnFacts>>,
    shared_ast_sizes: Option<&'a LookupMap<NodeId, (DeepFunctionStamp, i32)>>,
}

#[derive(Default)]
struct PrescreenWorkerState {
    local_caller_facts: IndexMap<NodeId, (CachedInnerFunction, Option<bool>)>,
    local_ast_sizes: IndexMap<NodeId, i32>,
    local_body_decls: IndexMap<NodeId, bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PrescreenResult {
    Answer(CanInlineResult),
    /// Rust-only (performance divergence): `BLOCK` mode pre-checks and
    /// `call_meets_block_inlining_requirements` already passed in parallel; only
    /// `ExpressionDecomposer` classification (`classify_call_site` + `allow_decomposition`)
    /// remains on the main thread.
    NeedsDecomposerOnly,
}

struct PrescreenWorkerOut {
    answers: Vec<((NodeId, NodeId, bool), PrescreenResult)>,
    new_caller_facts: IndexMap<NodeId, (CachedInnerFunction, Option<bool>)>,
    new_ast_sizes: IndexMap<NodeId, i32>,
    new_body_decls: IndexMap<NodeId, bool>,
}

fn prescreen_ast_size(
    env: &PrescreenEnv<'_>,
    state: &mut PrescreenWorkerState,
    node: NodeId,
) -> i32 {
    if let Some(shared) = env.shared_ast_sizes
        && let Some(&(stamp, sz)) = shared.get(&node)
        && stamp == env.scope_cache.recorded_deep_stamp(node)
    {
        return sz;
    }
    if let Some(&sz) = state.local_ast_sizes.get(&node) {
        return sz;
    }
    let sz = count_ast_size_up_to_limit_readonly(env.ast, node, env.max_size);
    state.local_ast_sizes.insert(node, sz);
    sz
}

/// Rust-only (performance divergence): read-only pre-screen of one `(call_node, fn_node, is_direct)`
/// site matching `FindCandidatesReferences::add_reference_using_mode` for every site that does not
/// need `ExpressionDecomposer` or `safe_name_id_supplier`. Returns `None` to defer to serial.
fn prescreen_call_site(
    env: &PrescreenEnv<'_>,
    state: &mut PrescreenWorkerState,
    item: &PrescreenCallItem,
    is_direct: bool,
) -> Option<PrescreenResult> {
    let ast = env.ast;
    let call_node = item.call_node;
    let fn_node = item.fn_node;
    let info = env.fn_infos.get(&fn_node)?;

    // 1. target_size_after_inline_exceeds_limit
    if env.enforce_max_size
        && let Some(containing_fn) = item.enclosing_fn
        && !info.is_always_inlinable
    {
        let inlined_fun_size = match info.body_size_up_to_limit {
            Some(sz) => sz,
            None => prescreen_ast_size(env, state, NodeUtil::get_function_body(ast, fn_node)),
        };
        let target_fun_size = prescreen_ast_size(env, state, containing_fn);
        if inlined_fun_size + target_fun_size > env.max_size {
            return Some(PrescreenResult::Answer(CanInlineResult::NO));
        }
    }

    // 2. is_supported_call_type
    let first = call_node.get_first_child(ast)?;
    if !first.is_name(ast) {
        if NodeUtil::is_function_object_call(ast, call_node) {
            if !env.assume_strict_this && !fn_node.is_arrow_function(ast) {
                let this_value = call_node.get_second_child(ast);
                if this_value.is_none_or(|v| !v.is_this(ast)) {
                    return Some(PrescreenResult::Answer(CanInlineResult::NO));
                }
            }
        } else if NodeUtil::is_function_object_apply(ast, call_node) {
            return Some(PrescreenResult::Answer(CanInlineResult::NO));
        }
    }

    // 3. has_spread_call_argument
    let mut arg = call_node.get_second_child(ast);
    while let Some(cur) = arg {
        if cur.is_spread(ast) {
            return Some(PrescreenResult::Answer(CanInlineResult::NO));
        }
        arg = cur.get_next(ast);
    }

    // 4. contains_closures (scope.is_global() <=> scope_root == root)
    if info.has_inner_closures
        && (item.scope_root != env.root || NodeUtil::is_within_loop(ast, call_node))
    {
        return Some(PrescreenResult::Answer(CanInlineResult::NO));
    }

    // 5. references_this
    if info.references_this && !NodeUtil::is_function_object_call(ast, call_node) {
        return Some(PrescreenResult::Answer(CanInlineResult::NO));
    }

    if is_direct {
        // can_inline_reference_directly
        if !FunctionInjector::is_direct_call_node_replacement_possible(ast, fn_node) {
            return Some(PrescreenResult::Answer(CanInlineResult::NO));
        }
        if !first.is_name(ast) {
            if NodeUtil::is_function_object_call(ast, call_node) {
                let c_arg = call_node.get_second_child(ast);
                if !fn_node.is_arrow_function(ast) && c_arg.is_none_or(|a| !a.is_this(ast)) {
                    return Some(PrescreenResult::Answer(CanInlineResult::NO));
                }
            } else if NodeUtil::is_function_object_apply(ast, call_node) {
                return None;
            }
        }
        let no_temps = call_arguments_need_no_temps_readonly(
            env,
            fn_node,
            call_node,
            info.has_names_to_alias,
            false,
        )?;
        return Some(PrescreenResult::Answer(if no_temps {
            CanInlineResult::YES
        } else {
            CanInlineResult::NO
        }));
    }

    // BLOCK mode: evaluate `call_meets_block_inlining_requirements` FIRST (pure `&Ast`, zero
    // `Scope`, zero `ExpressionDecomposer`, zero `safe_name_id_supplier`). Whenever it proves
    // `false`, `can_inline_reference_as_statement_block` is guaranteed to return `NO` regardless
    // of whether `classify_call_site` would have invoked `ExpressionDecomposer`, avoiding both
    // decomposer construction on Run 1 and `decomposer_reads_hold` on subsequent runs.
    let parent = call_node.get_parent(ast)?;
    let grand_parent = parent.get_parent(ast);
    let is_expr_call = NodeUtil::is_expr_call(ast, parent);
    if !is_expr_call && grand_parent.is_none() {
        return None;
    }

    let callee_contains_vars = match info.body_has_declarations {
        Some(v) => v,
        None => *state
            .local_body_decls
            .entry(fn_node)
            .or_insert_with(|| InlineFunctions::body_has_declarations(ast, fn_node)),
    };

    let caller_fn_opt = hoist_scope_caller_fn(ast, env.root, item.scope_root)?;
    let forbid_temps = if let Some(caller_fn) = caller_fn_opt {
        let (inner_fn, eval_opt) = if let Some(shared) = env.shared_caller_facts
            && let Some(cf) = shared.get(&caller_fn)
            && cf.stamp == env.scope_cache.recorded_deep_stamp(caller_fn)
        {
            (cf.inner_fn, cf.references_eval)
        } else if let Some(&cached) = state.local_caller_facts.get(&caller_fn) {
            cached
        } else {
            let inner = inner_function_of_fast(ast, caller_fn);
            state.local_caller_facts.insert(caller_fn, (inner, None));
            (inner, None)
        };
        let callee_is_only_inner_fn = inner_fn == CachedInnerFunction::NoFunctions
            || inner_fn == CachedInnerFunction::One(fn_node);
        if !callee_is_only_inner_fn {
            true
        } else {
            match eval_opt {
                Some(v) => v,
                None => {
                    let v = references_eval_readonly(ast, caller_fn);
                    state
                        .local_caller_facts
                        .insert(caller_fn, (inner_fn, Some(v)));
                    v
                }
            }
        }
    } else {
        false
    };

    if callee_contains_vars && forbid_temps {
        return Some(PrescreenResult::Answer(CanInlineResult::NO));
    }

    if forbid_temps {
        let no_temps = call_arguments_need_no_temps_readonly(
            env,
            fn_node,
            call_node,
            info.has_names_to_alias,
            true,
        )?;
        if !no_temps {
            return Some(PrescreenResult::Answer(CanInlineResult::NO));
        }
    }

    // `call_meets_block_inlining_requirements` passed; check the 3 non-decomposer classifications.
    let is_simple_non_decomposer = is_expr_call
        || (grand_parent.is_some_and(|gp| NodeUtil::is_expr_assign(ast, gp))
            && !NodeUtil::is_name_decl_or_simple_assign_lhs(ast, call_node, parent)
            && parent
                .get_first_child(ast)
                .is_some_and(|c| c.is_name(ast) && !NodeUtil::is_constant_name(ast, c)))
        || (parent.is_name(ast)
            && !NodeUtil::is_constant_name(ast, parent)
            && grand_parent.is_some_and(|gp| gp.is_var(ast) && gp.has_one_child(ast)));
    if !is_simple_non_decomposer {
        if !env.allow_decomposition {
            return Some(PrescreenResult::Answer(CanInlineResult::NO));
        }
        return match crate::expression_decomposer::ExpressionDecomposer::can_expose_expression_for_inlining_readonly(
            ast, call_node,
        ) {
            Some(true) => Some(PrescreenResult::Answer(CanInlineResult::AFTER_PREPARATION)),
            Some(false) => Some(PrescreenResult::Answer(CanInlineResult::NO)),
            None => Some(PrescreenResult::NeedsDecomposerOnly),
        };
    }

    Some(PrescreenResult::Answer(CanInlineResult::YES))
}

/// Find references to functions that are inlinable.
///
/// Rust-only (performance divergence): walks the AST directly instead of through `NodeTraversal`,
/// materializing scopes lazily via `ensure_ancestor_scope` only when a call site matches a
/// candidate function.
struct FindCandidatesReferences<'a> {
    root: NodeId,
    function_map: &'a mut IndexMap<JsString, FunctionState>,
    anon_function_map: &'a IndexMap<NodeId, JsString>,
    name_bloom: [u64; 64],
    injector: &'a mut FunctionInjector,
    enforce_max_size_after_inlining: bool,
    max_size_after_inlining: i32,
    functions_with_tagged_template_lit: IndexSet<NodeId>,
    scope_creator: &'a mut SyntacticScopeCreator<'static>,
    scope_memo: &'a mut IndexMap<NodeId, Scope>,
    prescreened: LookupMap<(NodeId, NodeId, bool), PrescreenResult>,
    current_script: Option<NodeId>,
    current_chunk: Option<JSChunk>,
    current_node: Option<NodeId>,
    /// Rust-only: `InlineFunctions::supplier_calls`.
    supplier_calls: Arc<std::sync::atomic::AtomicU64>,
    /// Rust-only (performance divergence): the decomposer that asks kept decomposer reads again
    /// (`KeptSite::decomposer_reads`), made at the first such hit of the run.
    read_checker: Option<crate::expression_decomposer::ExpressionDecomposer>,
}

impl<'a> FindCandidatesReferences<'a> {
    /// Rust-only (performance divergence): whether every kept decomposer read gives the same
    /// answer again in the call's scope (made as the computation would make it).
    fn decomposer_reads_hold(
        &mut self,
        compiler: &mut AbstractCompiler,
        reads: Option<&[(NodeId, bool)]>,
        scope_root: NodeId,
    ) -> bool {
        let Some(reads) = reads else {
            return true;
        };
        if reads.is_empty() {
            return true;
        }
        let scope = ensure_ancestor_scope(
            compiler,
            self.scope_creator,
            self.scope_memo,
            self.root,
            scope_root,
        );
        let checker = match &mut self.read_checker {
            Some(checker) => checker,
            None => self
                .read_checker
                .insert(self.injector.decomposer_for_reads(compiler, scope)),
        };
        checker.set_scope(scope);
        reads
            .iter()
            .all(|&(tree, answer)| checker.is_side_effected_tree_unsafe(compiler, tree) == answer)
    }

    /// Rust-only (performance divergence): the root whose `DeepFunctionStamp` covers what
    /// `maybeAddReferenceUsingMode` reads around `call_node`: the function around it, else the
    /// statement of the script it is in (`None` elsewhere).
    fn site_root(ast: &Ast, call_node: NodeId, enclosing_fn: Option<NodeId>) -> Option<NodeId> {
        if enclosing_fn.is_some() {
            return enclosing_fn;
        }
        let mut node = call_node;
        loop {
            let parent = node.get_parent(ast)?;
            if parent.is_script(ast) {
                return Some(node);
            }
            node = parent;
        }
    }

    /// The stamp of `root` taken in this run (changes drained in `FindCandidatesReferences::new`;
    /// Walk 2 never mutates attached AST nodes).
    #[inline]
    fn stamp_now(&self, compiler: &AbstractCompiler, root: NodeId) -> DeepFunctionStamp {
        compiler.syntactic_scope_cache.recorded_deep_stamp(root)
    }

    /// Whether the kept `stamp` of `root` is current.
    #[inline]
    fn is_current(
        &self,
        compiler: &AbstractCompiler,
        root: NodeId,
        stamp: DeepFunctionStamp,
    ) -> bool {
        compiler.syntactic_scope_cache.recorded_deep_stamp(root) == stamp
    }

    // port: InlineFunctions.FindCandidatesReferences#FindCandidatesReferences
    #[allow(clippy::too_many_arguments)]
    fn new(
        compiler: &mut AbstractCompiler,
        root: NodeId,
        fns: &'a mut IndexMap<JsString, FunctionState>,
        anon_fns: &'a IndexMap<NodeId, JsString>,
        injector: &'a mut FunctionInjector,
        enforce_max_size_after_inlining: bool,
        max_size_after_inlining: i32,
        supplier_calls: Arc<std::sync::atomic::AtomicU64>,
        scope_creator: &'a mut SyntacticScopeCreator<'static>,
        scope_memo: &'a mut IndexMap<NodeId, Scope>,
        prescreened: LookupMap<(NodeId, NodeId, bool), PrescreenResult>,
    ) -> Self {
        SyntacticScopeCache::drain_changes(compiler);
        let debug_logging = compiler.is_debug_logging_enabled();
        let mut name_bloom = [0u64; 64];
        for (name, fs) in fns.iter() {
            if debug_logging || fs.can_inline() {
                let h = name.hash_bits_u32() as usize;
                name_bloom[(h >> 6) & 63] |= 1u64 << (h & 63);
            }
        }
        let current_script = NodeUtil::get_enclosing_script(compiler, root);
        let current_chunk = current_script.and_then(|s| chunk_of_script(compiler, s));
        Self {
            root,
            function_map: fns,
            anon_function_map: anon_fns,
            name_bloom,
            injector,
            enforce_max_size_after_inlining,
            max_size_after_inlining,
            functions_with_tagged_template_lit: IndexSet::<_>::default(),
            scope_creator,
            scope_memo,
            prescreened,
            supplier_calls,
            read_checker: None,
            current_script,
            current_chunk,
            current_node: None,
        }
    }

    #[inline]
    fn may_contain_name(&self, name: &JsString) -> bool {
        let h = name.hash_bits_u32() as usize;
        (self.name_bloom[(h >> 6) & 63] & (1u64 << (h & 63))) != 0
    }

    fn replay_event(&mut self, compiler: &mut AbstractCompiler, event: CandidateRefEvent) {
        match event {
            CandidateRefEvent::Call {
                call_node,
                enclosing_fn,
                scope_root,
                script,
            } => {
                if self.current_script != script {
                    self.current_script = script;
                    self.current_chunk = script.and_then(|s| chunk_of_script(compiler, s));
                }
                self.visit_calls(compiler, call_node, enclosing_fn, scope_root);
            }
            CandidateRefEvent::Name {
                node,
                parent,
                script,
            } => {
                if self.current_script != script {
                    self.current_script = script;
                    self.current_chunk = script.and_then(|s| chunk_of_script(compiler, s));
                }
                self.check_name_usage(compiler, node, parent);
            }
            CandidateRefEvent::TaggedTemplateFn { fn_node } => {
                if let Some(function_state) =
                    self.get_function_state_for_function_node(compiler, fn_node)
                {
                    function_state.set_has_tagged_template_lit(true);
                }
            }
        }
    }

    fn walk_node(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        parent: Option<NodeId>,
        enclosing_fn: Option<NodeId>,
        scope_root: NodeId,
    ) {
        let token = n.get_token(compiler);
        match token {
            Token::SCRIPT => {
                let prev_script = self.current_script;
                let prev_chunk = self.current_chunk.take();
                self.current_script = Some(n);
                self.current_chunk = chunk_of_script(compiler, n);
                let mut child = n.get_first_child(compiler);
                while let Some(c) = child {
                    self.walk_node(compiler, c, Some(n), enclosing_fn, scope_root);
                    child = c.get_next(compiler);
                }
                self.current_script = prev_script;
                self.current_chunk = prev_chunk;
                return;
            }
            Token::FUNCTION => {
                let fn_name = n.get_first_child(compiler).unwrap();
                let args = fn_name.get_next(compiler).unwrap();
                let body = args.get_next(compiler).unwrap();
                let is_decl = parent.is_some() && NodeUtil::is_function_declaration(compiler, n);
                if is_decl {
                    self.walk_node(compiler, fn_name, Some(n), enclosing_fn, scope_root);
                } else {
                    self.walk_node(compiler, fn_name, Some(n), Some(n), n);
                }
                self.walk_node(compiler, args, Some(n), Some(n), n);
                self.walk_node(compiler, body, Some(n), Some(n), n);
            }
            Token::MODULE_BODY => {
                let mut child = n.get_first_child(compiler);
                while let Some(c) = child {
                    self.walk_node(compiler, c, Some(n), enclosing_fn, n);
                    child = c.get_next(compiler);
                }
                return;
            }
            Token::CLASS => {
                let class_name = n.get_first_child(compiler).unwrap();
                let extends_clause = class_name.get_next(compiler).unwrap();
                let body = extends_clause.get_next(compiler).unwrap();
                let is_expr = NodeUtil::is_class_expression(compiler, n);
                self.walk_node(compiler, extends_clause, Some(n), enclosing_fn, scope_root);
                self.walk_node(
                    compiler,
                    class_name,
                    Some(n),
                    enclosing_fn,
                    if is_expr { n } else { scope_root },
                );
                self.walk_node(compiler, body, Some(n), enclosing_fn, n);
                return;
            }
            Token::CLASS_MEMBERS => {
                let mut child = n.get_first_child(compiler);
                while let Some(c) = child {
                    if c.is_computed_prop(compiler) || c.is_computed_field_def(compiler) {
                        self.walk_node(
                            compiler,
                            c.get_first_child(compiler).unwrap(),
                            Some(c),
                            enclosing_fn,
                            scope_root,
                        );
                    }
                    child = c.get_next(compiler);
                }
                let mut child = n.get_first_child(compiler);
                while let Some(c) = child {
                    match c.get_token(compiler) {
                        Token::COMPUTED_PROP => {
                            self.walk_node(
                                compiler,
                                c.get_last_child(compiler).unwrap(),
                                Some(c),
                                enclosing_fn,
                                scope_root,
                            );
                        }
                        Token::COMPUTED_FIELD_DEF => {
                            if c.has_two_children(compiler) {
                                self.walk_node(
                                    compiler,
                                    c.get_last_child(compiler).unwrap(),
                                    Some(c),
                                    enclosing_fn,
                                    c,
                                );
                            }
                        }
                        Token::MEMBER_FIELD_DEF => {
                            self.walk_node(compiler, c, Some(n), enclosing_fn, c);
                        }
                        _ => self.walk_node(compiler, c, Some(n), enclosing_fn, scope_root),
                    }
                    child = c.get_next(compiler);
                }
                return;
            }
            Token::BLOCK => {
                let child_scope = if !n.is_synthetic_block(compiler)
                    && parent.is_some_and(|p| {
                        !NodeUtil::is_switch_case(compiler, p) && !p.is_catch(compiler)
                    }) {
                    n
                } else {
                    scope_root
                };
                let mut child = n.get_first_child(compiler);
                while let Some(c) = child {
                    self.walk_node(compiler, c, Some(n), enclosing_fn, child_scope);
                    child = c.get_next(compiler);
                }
                return;
            }
            Token::FOR
            | Token::FOR_IN
            | Token::FOR_OF
            | Token::FOR_AWAIT_OF
            | Token::SWITCH_BODY => {
                let mut child = n.get_first_child(compiler);
                while let Some(c) = child {
                    self.walk_node(compiler, c, Some(n), enclosing_fn, n);
                    child = c.get_next(compiler);
                }
                return;
            }
            _ => {
                let mut child = n.get_first_child(compiler);
                while let Some(c) = child {
                    self.walk_node(compiler, c, Some(n), enclosing_fn, scope_root);
                    child = c.get_next(compiler);
                }
            }
        }
        // port: InlineFunctions.FindCandidatesReferences#visit
        match token {
            Token::OPTCHAIN_CALL | Token::CALL => {
                self.visit_calls(compiler, n, enclosing_fn, scope_root);
            }
            Token::NAME => {
                self.check_name_usage(compiler, n, parent.unwrap());
            }
            Token::TAGGED_TEMPLATELIT => {
                if let Some(enclosing_fn) = enclosing_fn {
                    self.functions_with_tagged_template_lit.insert(enclosing_fn);
                }
            }
            Token::FUNCTION
                if !self.functions_with_tagged_template_lit.is_empty()
                    && self.functions_with_tagged_template_lit.shift_remove(&n) =>
            {
                let function_state = self.get_function_state_for_function_node(compiler, n);
                if let Some(function_state) = function_state {
                    function_state.set_has_tagged_template_lit(true);
                }
                if let Some(enclosing_fn) = enclosing_fn {
                    self.functions_with_tagged_template_lit.insert(enclosing_fn);
                }
            }
            _ => {}
        }
    }

    // port: InlineFunctions.FindCandidatesReferences#getFunctionStateForFunctionNode
    fn get_function_state_for_function_node(
        &mut self,
        ast: &Ast,
        fn_node: NodeId,
    ) -> Option<&mut FunctionState> {
        let mut name = self.anon_function_map.get(&fn_node).cloned();
        if name.is_none() {
            if NodeUtil::is_function_declaration(ast, fn_node) {
                name = Some(fn_node.get_first_child(ast).unwrap().get_string(ast));
            } else if fn_node.get_parent(ast).unwrap().is_name(ast)
                && fn_node.get_grandparent(ast).is_some()
                && NodeUtil::is_name_declaration(ast, fn_node.get_grandparent(ast))
            {
                name = Some(fn_node.get_parent(ast).unwrap().get_string(ast));
            }
        }
        let name = name?;
        let function_state = self.function_map.get_mut(&name);
        if let Some(function_state) = function_state
            && function_state.has_existing_function_definition()
            && function_state.get_fn().get_function_node(ast) == fn_node
        {
            return Some(function_state);
        }
        None
    }

    /// Find functions that can be inlined.
    // port: InlineFunctions.FindCandidatesReferences#checkNameUsage
    #[inline]
    fn check_name_usage(&mut self, compiler: &mut AbstractCompiler, n: NodeId, parent: NodeId) {
        // Rust-only (performance divergence): test Bloom filter before is_candidate_usage or
        // hash-map probing; the vast majority of NAME nodes are not candidate functions.
        let name = n.get_string_ref(compiler);
        if !self.may_contain_name(name) {
            return;
        }
        if !self
            .function_map
            .get(name)
            .is_some_and(|fs| fs.can_inline() || compiler.is_debug_logging_enabled())
        {
            return;
        }

        if InlineFunctions::is_candidate_usage(compiler, n) {
            return;
        }

        self.current_node = Some(n);
        // Other refs to a function name remove its candidacy for inlining
        // Rust-only: the name is read in place (performance divergence).
        let function_state = self
            .function_map
            .get_mut(n.get_string_ref(compiler))
            .unwrap();

        // If the name is being assigned to or modified as an L-value (e.g. `bar = something;`,
        // destructuring `[bar] = ...`, or `for (bar of ...)`), it cannot be inlined.
        if NodeUtil::is_l_value(compiler, n) {
            // Mark the function as uninlinable.
            function_state.disallow_inlining(compiler, DisallowInliningReason::REASSIGNED);
        } else if (parent.is_assign(compiler)
            && parent.get_jsdoc_info_ref(compiler).is_some()
            && parent.get_jsdoc_info(compiler).unwrap().is_constant()
            && parent.get_second_child(compiler) == Some(n))
            || (parent.get_parent(compiler).is_some()
                && parent.get_parent(compiler).unwrap().is_const(compiler)
                && parent.get_first_child(compiler) == Some(n))
        {
            // e.g. const bar = foo; exports.bar = foo;
            // We can't see through this reference right now, but we will be able
            // to once `bar` is inlined; so we shouldn't remove `foo` right now but
            // this is probably okay with @requireInlining.
            function_state.set_remove(
                false,
                compiler,
                CannotRemoveReason::UNREMOVABLE_REFERENCE,
                ShouldWarnWhenRequireInliningCannotInline::NO,
            );
        } else {
            // e.g. var fn = bar; <== we can't inline "bar"
            // As this reference can't be inlined mark the function as
            // unremovable.
            function_state.set_remove_with_context(
                false,
                compiler,
                CannotRemoveReason::UNREMOVABLE_REFERENCE,
                ShouldWarnWhenRequireInliningCannotInline::YES,
                /* contextNode= */ Some(parent),
            );
        }
    }

    // port: InlineFunctions.FindCandidatesReferences#visitCallSite
    fn visit_calls(
        &mut self,
        compiler: &mut AbstractCompiler,
        call_node: NodeId,
        enclosing_fn: Option<NodeId>,
        scope_root: NodeId,
    ) {
        let child = call_node.get_first_child(compiler).unwrap();
        let fn_key: Option<JsString> = if child.is_name(compiler) {
            let name = child.get_string_ref(compiler);
            if self.may_contain_name(name)
                && self
                    .function_map
                    .get(name)
                    .is_some_and(FunctionState::can_inline)
            {
                Some(name.clone())
            } else {
                None
            }
        } else if child.is_function(compiler) {
            self.anon_function_map
                .get(&child)
                .filter(|name| {
                    self.function_map
                        .get(*name)
                        .is_some_and(FunctionState::can_inline)
                })
                .cloned()
        } else if NodeUtil::is_function_object_call(compiler, call_node) {
            check_state!(NodeUtil::is_normal_or_opt_chain_get(compiler, child));
            let fn_identifying_node = child.get_first_child(compiler).unwrap();
            if fn_identifying_node.is_name(compiler) {
                let name = fn_identifying_node.get_string_ref(compiler);
                if self.may_contain_name(name)
                    && self
                        .function_map
                        .get(name)
                        .is_some_and(FunctionState::can_inline)
                {
                    Some(name.clone())
                } else {
                    None
                }
            } else if fn_identifying_node.is_function(compiler) {
                self.anon_function_map
                    .get(&fn_identifying_node)
                    .filter(|name| {
                        self.function_map
                            .get(*name)
                            .is_some_and(FunctionState::can_inline)
                    })
                    .cloned()
            } else {
                None
            }
        } else {
            None
        };

        let Some(fn_key) = fn_key else {
            return;
        };
        self.current_node = Some(call_node);
        let chunk = self.current_chunk.clone();
        self.maybe_add_reference(
            compiler,
            &fn_key,
            call_node,
            chunk,
            enclosing_fn,
            scope_root,
        );
    }

    // port: InlineFunctions.FindCandidatesReferences#maybeAddReference
    fn maybe_add_reference(
        &mut self,
        compiler: &mut AbstractCompiler,
        fn_key: &JsString,
        call_node: NodeId,
        chunk: Option<JSChunk>,
        enclosing_fn: Option<NodeId>,
        scope_root: NodeId,
    ) {
        if !self.function_map[fn_key].can_inline() {
            return;
        }

        let mut mode = if self.function_map[fn_key].can_inline_directly() {
            InliningMode::DIRECT
        } else {
            InliningMode::BLOCK
        };
        let mut reference_added = self.maybe_add_reference_using_mode(
            compiler,
            fn_key,
            call_node,
            chunk.clone(),
            mode,
            enclosing_fn,
            scope_root,
        );
        if !reference_added && mode == InliningMode::DIRECT {
            // This reference can not be directly inlined, see if
            // block replacement inlining is possible.
            mode = InliningMode::BLOCK;
            reference_added = self.maybe_add_reference_using_mode(
                compiler,
                fn_key,
                call_node,
                chunk,
                mode,
                enclosing_fn,
                scope_root,
            );
        }

        if !reference_added {
            // Don't try to remove a function if we can't inline all
            // the references.
            self.function_map
                .get_mut(fn_key)
                .unwrap()
                .set_remove_with_context(
                    false,
                    compiler,
                    CannotRemoveReason::UNINLINABLE_REFERENCE,
                    ShouldWarnWhenRequireInliningCannotInline::NO,
                    /* contextNode= */ Some(call_node),
                );
        }
    }

    // port: InlineFunctions.FindCandidatesReferences#maybeAddReferenceUsingMode
    #[allow(clippy::too_many_arguments)]
    fn maybe_add_reference_using_mode(
        &mut self,
        compiler: &mut AbstractCompiler,
        fn_key: &JsString,
        call_node: NodeId,
        chunk: Option<JSChunk>,
        mode: InliningMode,
        enclosing_fn: Option<NodeId>,
        scope_root: NodeId,
    ) -> bool {
        // Rust-only (performance divergence): see `KeptSite`.
        let fn_node = self.function_map[fn_key]
            .get_fn()
            .get_function_node(compiler);
        let key = (call_node, fn_node, mode == InliningMode::DIRECT);
        let site = (*FUNCTION_FACTS_MODE).and_then(|verify| {
            let root = Self::site_root(compiler, call_node, enclosing_fn)?;
            Some((root, fn_node, key, verify))
        });
        if let Some((root, fn_node, key, verify)) = site
            && let Some(kept) = compiler
                .inline_functions_facts
                .kept_sites
                .get(&key)
                .filter(|kept| kept.root == root)
                .map(|kept| {
                    (
                        kept.site,
                        kept.target,
                        kept.result,
                        kept.decomposer_reads.clone(),
                    )
                })
            && self.is_current(compiler, root, kept.0)
            && self.is_current(compiler, fn_node, kept.1)
            && self.decomposer_reads_hold(compiler, kept.3.as_deref(), scope_root)
        {
            if kept.3.is_some() && *DECOMPOSER_READS_MODE == Some(true) {
                let result = self.add_reference_using_mode(
                    compiler,
                    fn_key,
                    call_node,
                    chunk,
                    mode,
                    enclosing_fn,
                    scope_root,
                );
                assert!(
                    result == kept.2,
                    "InlineFunctions: the answer {:?} kept under decomposer reads {:?} for the call \
                     site {} differs from a new computation {:?}",
                    kept.2,
                    kept.3,
                    call_node.to_string(compiler),
                    result
                );
                return result != CanInlineResult::NO;
            }
            if verify {
                let result = self.add_reference_using_mode(
                    compiler,
                    fn_key,
                    call_node,
                    chunk,
                    mode,
                    enclosing_fn,
                    scope_root,
                );
                assert!(
                    result == kept.2,
                    "InlineFunctions: the kept answer {:?} for a call site differs from a new \
                     computation {:?}",
                    kept.2,
                    result
                );
                return result != CanInlineResult::NO;
            }
            if kept.2 == CanInlineResult::NO {
                return false;
            }
            self.add_kept_reference(fn_key, call_node, chunk, mode, scope_root, kept.2);
            return true;
        }
        // Rust-only (performance divergence): consume parallel read-only pre-screen answer for
        // non-decomposer call sites without creating scopes or mutating the AST.
        let prescreened_item = self.prescreened.get(&key).copied();
        let verify_prescreen = *CALLSITE_PRESCREEN_MODE == CallsitePrescreenMode::Verify
            || *FUNCTION_FACTS_MODE == Some(true);
        if let Some(PrescreenResult::Answer(answer)) = prescreened_item
            && !verify_prescreen
        {
            if let Some((root, fn_node, key, _)) = site {
                let kept = KeptSite {
                    root,
                    site: self.stamp_now(compiler, root),
                    target: self.stamp_now(compiler, fn_node),
                    result: answer,
                    decomposer_reads: None,
                };
                compiler.inline_functions_facts.kept_sites.insert(key, kept);
            }
            if answer == CanInlineResult::NO {
                return false;
            }
            self.add_kept_reference(fn_key, call_node, chunk, mode, scope_root, answer);
            return true;
        }
        let calls_before = self
            .supplier_calls
            .load(std::sync::atomic::Ordering::Relaxed);
        let decomposers_before = self.injector.decomposer_uses();
        let logged_before = self.injector.logged_decomposer_uses();
        let log_reads = site.is_some() && DECOMPOSER_READS_MODE.is_some();
        if log_reads {
            self.injector.start_logging_decomposer_reads();
        }
        let prechecked_block_reqs = !verify_prescreen
            && matches!(prescreened_item, Some(PrescreenResult::NeedsDecomposerOnly));
        let result = if prechecked_block_reqs {
            let scope = ensure_ancestor_scope(
                compiler,
                self.scope_creator,
                self.scope_memo,
                self.root,
                scope_root,
            );
            let mut candidate = Reference::new(call_node, scope, chunk, mode);
            let result = self
                .injector
                .can_inline_block_with_prechecked_reqs(compiler, &candidate.base);
            if result != CanInlineResult::NO {
                candidate.set_requires_decomposition(result == CanInlineResult::AFTER_PREPARATION);
                self.function_map
                    .get_mut(fn_key)
                    .unwrap()
                    .add_reference(candidate);
            }
            result
        } else {
            self.add_reference_using_mode(
                compiler,
                fn_key,
                call_node,
                chunk,
                mode,
                enclosing_fn,
                scope_root,
            )
        };
        if let Some(PrescreenResult::Answer(expected)) = prescreened_item {
            assert!(
                result == expected,
                "CLOSURE_RS_INLINE_CALLSITE_PRESCREEN=verify: pre-screened answer {:?} for call \
                 site {} (mode={:?}, fn={}) differs from serial computation {:?}",
                expected,
                call_node.to_string(&compiler.ast),
                mode,
                fn_key.to_string_lossy(),
                result
            );
        } else if let Some(PrescreenResult::NeedsDecomposerOnly) = prescreened_item
            && verify_prescreen
        {
            let scope = ensure_ancestor_scope(
                compiler,
                self.scope_creator,
                self.scope_memo,
                self.root,
                scope_root,
            );
            let candidate = Reference::new(call_node, scope, None, mode);
            let fast = self
                .injector
                .can_inline_block_with_prechecked_reqs(compiler, &candidate.base);
            assert!(
                result == fast,
                "CLOSURE_RS_INLINE_CALLSITE_PRESCREEN=verify: pre-checked block answer {:?} for \
                 call site {} (fn={}) differs from serial computation {:?}",
                fast,
                call_node.to_string(&compiler.ast),
                fn_key.to_string_lossy(),
                result
            );
        }
        let asked_for_names = self
            .supplier_calls
            .load(std::sync::atomic::Ordering::Relaxed)
            != calls_before;
        // An expression decomposer reads the candidate names of the whole program and the
        // declarations of the names around the call: an answer is kept with what the decomposers
        // read there when all of them logged it.
        let decomposer_reads = if log_reads {
            self.injector.take_decomposer_reads()
        } else {
            Vec::new()
        };
        let read_the_program = self.injector.decomposer_uses() - decomposers_before
            != self.injector.logged_decomposer_uses() - logged_before;
        if !asked_for_names
            && !read_the_program
            && let Some((root, fn_node, key, _)) = site
        {
            let kept = KeptSite {
                root,
                site: self.stamp_now(compiler, root),
                target: self.stamp_now(compiler, fn_node),
                result,
                decomposer_reads: if decomposer_reads.is_empty() {
                    None
                } else {
                    Some(Arc::from(decomposer_reads))
                },
            };
            compiler.inline_functions_facts.kept_sites.insert(key, kept);
        }
        result != CanInlineResult::NO
    }

    /// Rust-only (performance divergence): what `add_reference_using_mode` does when the kept or
    /// pre-screened answer `result` says the reference can be inlined (`KeptSite`): defers scope
    /// materialization until `InlineFunctions::materialize_reference_scopes`.
    #[allow(clippy::too_many_arguments)]
    fn add_kept_reference(
        &mut self,
        fn_key: &JsString,
        call_node: NodeId,
        chunk: Option<JSChunk>,
        mode: InliningMode,
        scope_root: NodeId,
        result: CanInlineResult,
    ) {
        let mut candidate = Reference::new_lazy(call_node, scope_root, chunk, mode);
        candidate.set_requires_decomposition(result == CanInlineResult::AFTER_PREPARATION);
        self.function_map
            .get_mut(fn_key)
            .unwrap()
            .add_reference(candidate);
    }

    /// The Java method's body (see `maybe_add_reference_using_mode`); `NO` where Java returns
    /// false, the `canInlineReferenceToFunction` answer of the reference it adds otherwise.
    #[allow(clippy::too_many_arguments)]
    fn add_reference_using_mode(
        &mut self,
        compiler: &mut AbstractCompiler,
        fn_key: &JsString,
        call_node: NodeId,
        chunk: Option<JSChunk>,
        mode: InliningMode,
        enclosing_fn: Option<NodeId>,
        scope_root: NodeId,
    ) -> CanInlineResult {
        let function_state = &self.function_map[fn_key];
        if self.enforce_max_size_after_inlining
            && InlineFunctions::target_size_after_inline_exceeds_limit(
                self.max_size_after_inlining,
                compiler,
                enclosing_fn,
                function_state,
            )
        {
            return CanInlineResult::NO;
        }

        let function_state = &self.function_map[fn_key];
        let fn_node = function_state.get_fn().get_function_node(compiler);
        let references_this = function_state.get_references_this();
        let has_inner_closures = function_state.has_inner_closures();
        let names_to_alias = function_state.names_to_alias.clone();
        let empty_names = IndexSet::default();
        let names_ref: &IndexSet<JsString> = names_to_alias.as_deref().unwrap_or(&empty_names);
        let is_global_scope = scope_root == self.root;

        // Rust-only (performance divergence): evaluate `DIRECT` mode and fast pre-mode rejections
        // without materializing `Scope` via `ensure_ancestor_scope`.
        if mode == InliningMode::DIRECT {
            let result = self.injector.can_inline_reference_directly_without_scope(
                compiler,
                call_node,
                fn_node,
                names_ref,
                is_global_scope,
                references_this,
                has_inner_closures,
            );
            if result != CanInlineResult::NO {
                self.add_kept_reference(fn_key, call_node, chunk, mode, scope_root, result);
            }
            return result;
        }
        if self.injector.quick_reject_call_without_scope(
            compiler,
            call_node,
            fn_node,
            is_global_scope,
            references_this,
            has_inner_closures,
        ) {
            return CanInlineResult::NO;
        }
        if let Some(Some(caller_fn)) = hoist_scope_caller_fn(compiler, self.root, scope_root)
            && let Some(cf) = compiler.inline_functions_facts.caller_facts.get(&caller_fn)
            && cf.stamp
                == compiler
                    .syntactic_scope_cache
                    .recorded_deep_stamp(caller_fn)
        {
            let inner = match cf.inner_fn {
                CachedInnerFunction::NoFunctions => Some(None),
                CachedInnerFunction::One(n) => Some(Some(n)),
                CachedInnerFunction::MultipleFunctions => None,
            };
            self.injector
                .seed_caller_facts(caller_fn, inner, cf.references_eval);
        }

        let scope = ensure_ancestor_scope(
            compiler,
            self.scope_creator,
            self.scope_memo,
            self.root,
            scope_root,
        );
        let mut candidate = Reference::new(call_node, scope, chunk, mode);
        let result = self.injector.can_inline_reference_to_function(
            compiler,
            &candidate.base,
            fn_node,
            names_ref,
            references_this,
            has_inner_closures,
        );
        if result != CanInlineResult::NO {
            // Yeah!
            candidate.set_requires_decomposition(result == CanInlineResult::AFTER_PREPARATION);
            self.function_map
                .get_mut(fn_key)
                .unwrap()
                .add_reference(candidate);
        }
        result
    }
}

/// Use to track the decisions that have been made about a function.
struct FunctionState {
    r#fn: Option<Function>,
    safe_fn_node: Option<NodeId>,
    inline: bool,
    remove: bool,
    inline_directly: bool,
    references_this: bool,
    has_inner_closures: bool,
    has_tagged_template_lit: bool,
    references: Option<IndexMap<NodeId, Reference>>,
    chunk: Option<JSChunk>,
    names_to_alias: Option<Arc<IndexSet<JsString>>>,

    has_require_inlining_annotation: bool,
    has_require_inlining_annotation_initialized: bool,

    has_encourage_inlining_annotation: bool,
    has_encourage_inlining_annotation_initialized: bool,
}

impl FunctionState {
    // Rust-only: Java's field initializers.
    fn new() -> Self {
        Self {
            r#fn: None,
            safe_fn_node: None,
            inline: true,
            remove: true,
            inline_directly: false,
            references_this: false,
            has_inner_closures: false,
            has_tagged_template_lit: false,
            references: None,
            chunk: None,
            names_to_alias: None,
            has_require_inlining_annotation: false,
            has_require_inlining_annotation_initialized: false,
            has_encourage_inlining_annotation: false,
            has_encourage_inlining_annotation_initialized: false,
        }
    }

    // port: InlineFunctions.FunctionState#hasExistingFunctionDefinition
    fn has_existing_function_definition(&self) -> bool {
        self.r#fn.is_some()
    }

    // port: InlineFunctions.FunctionState#setReferencesThis
    fn set_references_this(&mut self, references_this: bool) {
        self.references_this = references_this;
    }

    // port: InlineFunctions.FunctionState#getReferencesThis
    fn get_references_this(&self) -> bool {
        self.references_this
    }

    /// Whether the function contains inner functions or non-static class field initializers.
    // port: InlineFunctions.FunctionState#setHasInnerClosures
    fn set_has_inner_closures(&mut self, has_inner_closures: bool) {
        self.has_inner_closures = has_inner_closures;
    }

    // port: InlineFunctions.FunctionState#hasInnerClosures
    fn has_inner_closures(&self) -> bool {
        self.has_inner_closures
    }

    // port: InlineFunctions.FunctionState#setHasTaggedTemplateLit
    fn set_has_tagged_template_lit(&mut self, has_tagged_template_lit: bool) {
        self.has_tagged_template_lit = has_tagged_template_lit;
    }

    // port: InlineFunctions.FunctionState#hasTaggedTemplateLit
    fn has_tagged_template_lit(&self) -> bool {
        self.has_tagged_template_lit
    }

    // port: InlineFunctions.FunctionState#removeBlockInliningReferences
    fn remove_block_inlining_references(&mut self) {
        // getReferencesInternal() is an empty immutable map when references is null.
        if let Some(references) = &mut self.references {
            references.retain(|_, r#ref| r#ref.base.mode != InliningMode::BLOCK);
        }
    }

    // port: InlineFunctions.FunctionState#hasBlockInliningReferences
    fn has_block_inlining_references(&self) -> bool {
        for r in self.get_references() {
            if r.base.mode == InliningMode::BLOCK {
                return true;
            }
        }
        false
    }

    // port: InlineFunctions.FunctionState#getFn
    fn get_fn(&self) -> &Function {
        self.r#fn.as_ref().unwrap()
    }

    // port: InlineFunctions.FunctionState#setFn
    fn set_fn(&mut self, r#fn: Function) {
        check_state!(self.r#fn.is_none());
        self.r#fn = Some(r#fn);
    }

    // port: InlineFunctions.FunctionState#getSafeFnNode
    fn get_safe_fn_node(&self, ast: &Ast) -> NodeId {
        match self.safe_fn_node {
            Some(safe_fn_node) => safe_fn_node,
            None => self.get_fn().get_function_node(ast),
        }
    }

    // port: InlineFunctions.FunctionState#setSafeFnNode
    fn set_safe_fn_node(&mut self, safe_fn_node: NodeId) {
        self.safe_fn_node = Some(safe_fn_node);
    }

    // port: InlineFunctions.FunctionState#canInline
    fn can_inline(&self) -> bool {
        self.inline
    }

    // port: InlineFunctions.FunctionState#encourageInlining
    fn encourage_inlining(&mut self, ast: &Ast) -> bool {
        let Some(r#fn) = &self.r#fn else {
            return false;
        };
        if !self.has_encourage_inlining_annotation_initialized {
            self.has_encourage_inlining_annotation_initialized = true;
            self.has_encourage_inlining_annotation =
                InlineFunctions::has_encourage_inlining_annotation(
                    ast,
                    r#fn.get_function_node(ast),
                );
        }
        self.has_encourage_inlining_annotation
    }

    // port: InlineFunctions.FunctionState#requireInlining
    fn require_inlining(&mut self, ast: &Ast) -> bool {
        let Some(r#fn) = &self.r#fn else {
            return false;
        };
        if !self.has_require_inlining_annotation_initialized {
            self.has_require_inlining_annotation_initialized = true;
            self.has_require_inlining_annotation =
                InlineFunctions::has_require_inlining_annotation(ast, r#fn.get_function_node(ast));
        }
        self.has_require_inlining_annotation
    }

    // port: InlineFunctions.FunctionState#disallowInlining(AbstractCompiler,DisallowInliningReason)
    fn disallow_inlining(
        &mut self,
        compiler: &mut AbstractCompiler,
        reason: DisallowInliningReason,
    ) {
        self.disallow_inlining_with_warning(
            compiler,
            reason,
            ShouldWarnWhenRequireInliningCannotInline::YES,
        );
    }

    // port: InlineFunctions.FunctionState#disallowInlining(AbstractCompiler,DisallowInliningReason,ShouldWarnWhenRequireInliningCannotInline)
    fn disallow_inlining_with_warning(
        &mut self,
        compiler: &mut AbstractCompiler,
        reason: DisallowInliningReason,
        should_warn_when_require_inlining_cannot_inline: ShouldWarnWhenRequireInliningCannotInline,
    ) {
        if self.require_inlining(compiler)
            && compiler.is_debug_logging_enabled()
            && should_warn_when_require_inlining_cannot_inline
                == ShouldWarnWhenRequireInliningCannotInline::YES
        {
            let fn_node = self.r#fn.as_ref().unwrap().get_function_node(compiler);
            let error = JSError::make(
                compiler,
                fn_node,
                &MISSED_REQUIRED_INLINING,
                &[reason.name()],
            );
            compiler.report(error);
        }
        self.inline = false;

        // No need to keep references to function that can't be inlined.
        self.references = None;
        // Don't remove functions that we aren't inlining.
        self.remove = false;
    }

    // port: InlineFunctions.FunctionState#canRemove
    fn can_remove(&self) -> bool {
        self.remove
    }

    // port: InlineFunctions.FunctionState#setRemove(boolean,AbstractCompiler,CannotRemoveReason,ShouldWarnWhenRequireInliningCannotInline)
    fn set_remove(
        &mut self,
        remove: bool,
        compiler: &mut AbstractCompiler,
        reason: CannotRemoveReason,
        should_warn_if_require_inlining: ShouldWarnWhenRequireInliningCannotInline,
    ) {
        self.set_remove_with_context(
            remove,
            compiler,
            reason,
            should_warn_if_require_inlining,
            /* contextNode= */ None,
        );
    }

    // port: InlineFunctions.FunctionState#setRemove(boolean,AbstractCompiler,CannotRemoveReason,ShouldWarnWhenRequireInliningCannotInline,Node)
    fn set_remove_with_context(
        &mut self,
        remove: bool,
        compiler: &mut AbstractCompiler,
        reason: CannotRemoveReason,
        should_warn_if_require_inlining: ShouldWarnWhenRequireInliningCannotInline,
        context_node: Option<NodeId>,
    ) {
        if !remove
            && (should_warn_if_require_inlining != ShouldWarnWhenRequireInliningCannotInline::NO)
            && self.require_inlining(compiler)
            && compiler.is_debug_logging_enabled()
        {
            let fn_node = self.r#fn.as_ref().unwrap().get_function_node(compiler);
            let context = match context_node {
                None => "unknown".to_string(),
                Some(context_node) => context_node.to_string(compiler),
            };
            let error = JSError::make(
                compiler,
                fn_node,
                &MISSED_REQUIRED_INLINING,
                &[reason.name(), &context],
            );
            compiler.report(error);
        }
        self.remove = remove;
    }

    // port: InlineFunctions.FunctionState#canInlineDirectly
    fn can_inline_directly(&self) -> bool {
        self.inline_directly
    }

    // port: InlineFunctions.FunctionState#inlineDirectly
    fn inline_directly(&mut self, direct_replacement: bool) {
        self.inline_directly = direct_replacement;
    }

    // port: InlineFunctions.FunctionState#hasReferences
    fn has_references(&self) -> bool {
        self.references
            .as_ref()
            .is_some_and(|references| !references.is_empty())
    }

    /// Java returns an empty immutable map when `references` is null; `None` stands for it.
    // port: InlineFunctions.FunctionState#getReferencesInternal
    fn get_references_internal(&self) -> Option<&IndexMap<NodeId, Reference>> {
        self.references.as_ref()
    }

    // port: InlineFunctions.FunctionState#addReference
    fn add_reference(&mut self, r#ref: Reference) {
        let references = self
            .references
            .get_or_insert_with(IndexMap::<_, _>::default);
        references.insert(r#ref.base.call_node, r#ref);
    }

    // port: InlineFunctions.FunctionState#getReferences
    fn get_references(&self) -> impl Iterator<Item = &Reference> {
        self.get_references_internal()
            .into_iter()
            .flat_map(|references| references.values())
    }

    // port: InlineFunctions.FunctionState#getReference
    fn get_reference(&self, n: NodeId) -> Option<&Reference> {
        self.get_references_internal()
            .and_then(|references| references.get(&n))
    }

    // Rust-only: Java mutates the Reference that getReference returns.
    fn get_reference_mut(&mut self, n: NodeId) -> Option<&mut Reference> {
        self.references
            .as_mut()
            .and_then(|references| references.get_mut(&n))
    }

    // port: InlineFunctions.FunctionState#getNamesToAlias
    fn get_names_to_alias(&self) -> IndexSet<JsString> {
        match &self.names_to_alias {
            None => IndexSet::<_>::default(),
            Some(names_to_alias) => (**names_to_alias).clone(),
        }
    }

    // port: InlineFunctions.FunctionState#setNamesToAlias
    fn set_names_to_alias(&mut self, names: Arc<IndexSet<JsString>>) {
        self.names_to_alias = Some(names);
    }

    // port: InlineFunctions.FunctionState#setChunk
    fn set_chunk(&mut self, chunk: Option<JSChunk>) {
        self.chunk = chunk;
    }

    // port: InlineFunctions.FunctionState#getChunk
    fn get_chunk(&self) -> Option<&JSChunk> {
        self.chunk.as_ref()
    }
}

/// Interface for dealing with function declarations and function expressions equally
enum Function {
    Named(NamedFunction),
    Var(FunctionVar),
    Expression(FunctionExpression),
}

impl Function {
    /// Gets the name of the function
    // port: InlineFunctions.Function#getName
    fn get_name(&self, ast: &Ast) -> JsString {
        match self {
            Function::Named(f) => f.get_name(ast),
            Function::Var(f) => f.get_name(ast),
            Function::Expression(f) => f.get_name(),
        }
    }

    /// Gets the name node of the function
    // port: InlineFunctions.Function#getNameNode
    fn get_name_node(&self, ast: &Ast) -> NodeId {
        match self {
            Function::Named(f) => f.get_name_node(ast),
            Function::Var(f) => f.get_name_node(ast),
            Function::Expression(f) => f.get_name_node(),
        }
    }

    /// Gets the function node
    // port: InlineFunctions.Function#getFunctionNode
    fn get_function_node(&self, ast: &Ast) -> NodeId {
        match self {
            Function::Named(f) => f.get_function_node(),
            Function::Var(f) => f.get_function_node(ast),
            Function::Expression(f) => f.get_function_node(),
        }
    }

    /// Removes itself from the JavaScript
    // port: InlineFunctions.Function#remove
    fn remove(&self, compiler: &mut AbstractCompiler) {
        match self {
            Function::Named(f) => f.remove(compiler),
            Function::Var(f) => f.remove(compiler),
            Function::Expression(f) => f.remove(),
        }
    }

    // port: InlineFunctions.Function#getDeclaringBlock
    fn get_declaring_block(&self, ast: &Ast) -> Option<NodeId> {
        match self {
            Function::Named(f) => f.get_declaring_block(ast),
            Function::Var(f) => f.get_declaring_block(ast),
            Function::Expression(f) => f.get_declaring_block(),
        }
    }
}

/// NamedFunction implementation of the Function interface
struct NamedFunction {
    r#fn: NodeId,
}

impl NamedFunction {
    // port: InlineFunctions.NamedFunction#NamedFunction
    fn new(r#fn: NodeId) -> Self {
        Self { r#fn }
    }

    // port: InlineFunctions.NamedFunction#getName
    fn get_name(&self, ast: &Ast) -> JsString {
        self.r#fn.get_first_child(ast).unwrap().get_string(ast)
    }

    // port: InlineFunctions.NamedFunction#getNameNode
    fn get_name_node(&self, ast: &Ast) -> NodeId {
        self.r#fn.get_first_child(ast).unwrap()
    }

    // port: InlineFunctions.NamedFunction#getFunctionNode
    fn get_function_node(&self) -> NodeId {
        self.r#fn
    }

    // port: InlineFunctions.NamedFunction#remove
    fn remove(&self, compiler: &mut AbstractCompiler) {
        compiler.report_change_to_enclosing_scope(self.r#fn);
        let parent = self.r#fn.get_parent(compiler).unwrap();
        NodeUtil::remove_child(compiler, parent, self.r#fn);
        NodeUtil::mark_functions_deleted(compiler, self.r#fn);
    }

    // port: InlineFunctions.NamedFunction#getDeclaringBlock
    fn get_declaring_block(&self, ast: &Ast) -> Option<NodeId> {
        self.r#fn.get_parent(ast)
    }
}

/// FunctionVar implementation of the Function interface
struct FunctionVar {
    var: NodeId,
}

impl FunctionVar {
    // port: InlineFunctions.FunctionVar#FunctionVar
    fn new(var: NodeId) -> Self {
        Self { var }
    }

    // port: InlineFunctions.FunctionVar#getName
    fn get_name(&self, ast: &Ast) -> JsString {
        self.var.get_first_child(ast).unwrap().get_string(ast)
    }

    // port: InlineFunctions.FunctionVar#getNameNode
    fn get_name_node(&self, ast: &Ast) -> NodeId {
        self.var.get_first_child(ast).unwrap()
    }

    // port: InlineFunctions.FunctionVar#getFunctionNode
    fn get_function_node(&self, ast: &Ast) -> NodeId {
        self.var.get_first_first_child(ast).unwrap()
    }

    // port: InlineFunctions.FunctionVar#remove
    fn remove(&self, compiler: &mut AbstractCompiler) {
        compiler.report_change_to_enclosing_scope(self.var);
        let parent = self.var.get_parent(compiler).unwrap();
        NodeUtil::remove_child(compiler, parent, self.var);
        NodeUtil::mark_functions_deleted(compiler, self.var);
    }

    // port: InlineFunctions.FunctionVar#getDeclaringBlock
    fn get_declaring_block(&self, ast: &Ast) -> Option<NodeId> {
        self.var.get_parent(ast)
    }
}

/// FunctionExpression implementation of the Function interface
struct FunctionExpression {
    r#fn: NodeId,
    fake_name: JsString,
    fake_name_node: NodeId,
}

impl FunctionExpression {
    // port: InlineFunctions.FunctionExpression#FunctionExpression
    fn new(ast: &mut Ast, r#fn: NodeId, index: i32) -> Self {
        // A number is not a valid function JavaScript identifier
        // so we don't need to worry about collisions.
        let fake_name = JsString::from(index.to_string());
        let fake_name_node = IR::name(ast, fake_name.clone());
        Self {
            r#fn,
            fake_name,
            fake_name_node,
        }
    }

    // port: InlineFunctions.FunctionExpression#getName
    fn get_name(&self) -> JsString {
        self.fake_name.clone()
    }

    // port: InlineFunctions.FunctionExpression#getNameNode
    fn get_name_node(&self) -> NodeId {
        self.fake_name_node
    }

    // port: InlineFunctions.FunctionExpression#getFunctionNode
    fn get_function_node(&self) -> NodeId {
        self.r#fn
    }

    // port: InlineFunctions.FunctionExpression#remove
    fn remove(&self) {
        // Nothing to do. The function is removed with the call.
    }

    // port: InlineFunctions.FunctionExpression#getDeclaringBlock
    fn get_declaring_block(&self) -> Option<NodeId> {
        None
    }
}

/// Java's `InlineFunctions.Reference extends FunctionInjector.Reference`; `base` holds the
/// superclass part.
#[derive(Clone)]
pub struct Reference {
    pub base: function_injector::Reference,
    /// Rust-only (performance divergence): scope root for lazily materializing `base.scope` right
    /// before `decompose_expressions` / Walk 3 for surviving references.
    scope_root: Option<NodeId>,
    requires_decomposition: bool,
    inlined: bool,
}

impl Reference {
    // port: InlineFunctions.Reference#Reference
    fn new(call_node: NodeId, scope: Scope, chunk: Option<JSChunk>, mode: InliningMode) -> Self {
        Self {
            base: function_injector::Reference::new(call_node, scope, chunk, mode),
            scope_root: None,
            requires_decomposition: false,
            inlined: false,
        }
    }

    fn new_lazy(
        call_node: NodeId,
        scope_root: NodeId,
        chunk: Option<JSChunk>,
        mode: InliningMode,
    ) -> Self {
        Self {
            base: function_injector::Reference::new(call_node, LAZY_SCOPE_PLACEHOLDER, chunk, mode),
            scope_root: Some(scope_root),
            requires_decomposition: false,
            inlined: false,
        }
    }

    // port: InlineFunctions.Reference#setRequiresDecomposition
    fn set_requires_decomposition(&mut self, new_val: bool) {
        self.requires_decomposition = new_val;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShouldWarnWhenRequireInliningCannotInline {
    YES,
    NO,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CannotRemoveReason {
    BLOCK_INLINING_REFERENCE,
    CALLED_BY_INLINED_FUNCTION,
    UNINLINABLE_REFERENCE,
    UNREMOVABLE_REFERENCE,
}

impl CannotRemoveReason {
    /// Java's `Enum#name()`.
    pub fn name(self) -> &'static str {
        match self {
            CannotRemoveReason::BLOCK_INLINING_REFERENCE => "BLOCK_INLINING_REFERENCE",
            CannotRemoveReason::CALLED_BY_INLINED_FUNCTION => "CALLED_BY_INLINED_FUNCTION",
            CannotRemoveReason::UNINLINABLE_REFERENCE => "UNINLINABLE_REFERENCE",
            CannotRemoveReason::UNREMOVABLE_REFERENCE => "UNREMOVABLE_REFERENCE",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisallowInliningReason {
    ASYNC_FUNCTION,
    CAPTURED_VARIABLE_NOT_IN_SCOPE,
    COST,
    GENERATOR_FUNCTION,
    HAS_LOCAL_NAMES,
    MULTIPLE_FUNCTION_DEFINITIONS,
    NON_INLINABLE_PARAM,
    NOT_CANDIDATE_FUNCTION,
    NO_INLINE_ANNOTATION,
    REASSIGNED,
    TAGGED_TEMPLATE_LITERAL,
    TARGET_SIZE_EXCEEDS_LIMIT,
}

impl DisallowInliningReason {
    /// Java's `Enum#name()`.
    pub fn name(self) -> &'static str {
        match self {
            DisallowInliningReason::ASYNC_FUNCTION => "ASYNC_FUNCTION",
            DisallowInliningReason::CAPTURED_VARIABLE_NOT_IN_SCOPE => {
                "CAPTURED_VARIABLE_NOT_IN_SCOPE"
            }
            DisallowInliningReason::COST => "COST",
            DisallowInliningReason::GENERATOR_FUNCTION => "GENERATOR_FUNCTION",
            DisallowInliningReason::HAS_LOCAL_NAMES => "HAS_LOCAL_NAMES",
            DisallowInliningReason::MULTIPLE_FUNCTION_DEFINITIONS => {
                "MULTIPLE_FUNCTION_DEFINITIONS"
            }
            DisallowInliningReason::NON_INLINABLE_PARAM => "NON_INLINABLE_PARAM",
            DisallowInliningReason::NOT_CANDIDATE_FUNCTION => "NOT_CANDIDATE_FUNCTION",
            DisallowInliningReason::NO_INLINE_ANNOTATION => "NO_INLINE_ANNOTATION",
            DisallowInliningReason::REASSIGNED => "REASSIGNED",
            DisallowInliningReason::TAGGED_TEMPLATE_LITERAL => "TAGGED_TEMPLATE_LITERAL",
            DisallowInliningReason::TARGET_SIZE_EXCEEDS_LIMIT => "TARGET_SIZE_EXCEEDS_LIMIT",
        }
    }
}

/// Java: `record ShouldRequireInlining(boolean shouldValidate, String optMessage)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShouldRequireInlining {
    should_validate: bool,
    opt_message: String,
}

impl ShouldRequireInlining {
    // port: InlineFunctions.ShouldRequireInlining#ShouldRequireInlining
    pub fn new(should_validate: bool, opt_message: String) -> Self {
        Self {
            should_validate,
            opt_message,
        }
    }

    // port: InlineFunctions.ShouldRequireInlining#shouldValidate
    pub fn should_validate(&self) -> bool {
        self.should_validate
    }

    // port: InlineFunctions.ShouldRequireInlining#optMessage
    pub fn opt_message(&self) -> &str {
        &self.opt_message
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Compiler, compiler_options::CompilerOptions};

    fn inner_functions(ast: &Ast, n: NodeId, function: NodeId, out: &mut Vec<NodeId>) {
        if n != function && NodeUtil::is_function_or_non_static_class_field_initializer(ast, n) {
            out.push(n);
        }
        for child in n.children(ast) {
            inner_functions(ast, child, function, out);
        }
    }

    /// The walks over the tree links find what Java's recursions over all nodes find.
    #[test]
    fn walks_of_a_function_match_plain_recursions() {
        for source in [
            "function f(a) { return a.b; }",
            "function f(a = () => 1) { return a; }",
            "function f() { return function() {}; }",
            "function f() { return () => () => eval; }",
            "function f() { class C { x = 1; } }",
            "function f() { class C { x = () => 1; } }",
            "function f() { class C { x; static y = 1; ['z']; } }",
            "function f() { class C { static x = () => 1; } }",
            "function f() { class C { ['x'] = 1; } }",
            "function f() { class C { [() => 1] = 1; } }",
            "function f() { class C { static ['x'] = 1; m() {} } }",
            "function f() { var eval = 1; }",
            "function f(a) { if (a) { a[eval('1')] = 1; } }",
            "function eval() {}",
        ] {
            let mut compiler = Compiler::new();
            compiler.init_options(CompilerOptions::new());
            let script = compiler.parse_test_code(source);
            let ast = &compiler.ast;
            let function = script.get_first_child(ast).unwrap();
            let mut inner = Vec::new();
            inner_functions(ast, function, function, &mut inner);
            assert_eq!(
                inner_function_of_fast(ast, function),
                match inner[..] {
                    [] => CachedInnerFunction::NoFunctions,
                    [inner] => CachedInnerFunction::One(inner),
                    _ => CachedInnerFunction::MultipleFunctions,
                },
                "{source}"
            );
            let body = function.get_last_child(ast).unwrap();
            inner.clear();
            inner_functions(ast, body, function, &mut inner);
            assert_eq!(
                InlineFunctions::has_inner_closures_fast(ast, function),
                !inner.is_empty(),
                "{source}"
            );
            assert_eq!(
                references_eval_readonly(ast, function),
                NodeUtil::has(
                    ast,
                    function,
                    &|ast, n| n.is_name(ast) && n.get_string_ref(ast) == "eval",
                    &|ast, n| n == function || !n.is_function(ast),
                ),
                "{source}"
            );
        }
    }

    #[test]
    fn minimum_requirements_look_into_inner_functions() {
        for (source, expected) in [
            ("function f(a) { return a.b; }", true),
            ("function f() { return arguments; }", false),
            ("function f() { return () => arguments; }", false),
            (
                "function f() { return function() { return arguments; }; }",
                true,
            ),
            (
                "function f() { return function() { return () => arguments; }; }",
                true,
            ),
            ("function f() { return function() { eval('1'); }; }", false),
            ("function f() { return function() { return f; }; }", false),
            ("function f() { return () => f(); }", false),
            ("function f() { return new.target; }", false),
            (
                "function f() { return { g() { return super.h; } }; }",
                false,
            ),
            (
                "function f() { (function() {})(); return arguments; }",
                false,
            ),
        ] {
            let mut compiler = Compiler::new();
            compiler.init_options(CompilerOptions::new());
            let script = compiler.parse_test_code(source);
            let ast = &compiler.ast;
            let function = script.get_first_child(ast).unwrap();
            let name = function.get_first_child(ast).unwrap().get_string(ast);
            assert_eq!(
                FunctionInjector::function_meets_minimum_requirements(ast, &name, function),
                expected,
                "{source}"
            );
        }
    }

    /// Builds a padded JS program > 16KB for each broadened splitting shape and asserts that
    /// `cache_units` actually splits them and emits the exact same Walk 1 & Walk 2 event sequences
    /// as an unsplit scan (for both `Reach::ALL` and `Reach::LOCAL_ONLY`).
    #[test]
    fn broadened_iife_splitting_matches_unsplit_events() {
        let pad: String = (0..180)
            .map(|i| format!("var p{i} = {i} + 1; /* padding_comment_{i:04}_abcdefghijklmnop */\n"))
            .collect();
        let inner_pad: String = (0..180)
            .map(|i| {
                format!("var q{i} = {i} + 2; /* inner_padding_comment_{i:04}_abcdefghijkl */\n")
            })
            .collect();
        let src = format!(
            concat!(
                "function helper() {{ return 1; }}\n",
                "var assignTarget = 0;\n",
                // 1. var x = (function() { ... nested IIFE with tagged template ... })();
                "var a = (function() {{\n",
                "  function localA() {{ return helper(); }}\n",
                "  localA();\n",
                "  {pad}",
                "  var nested = (function() {{\n",
                "    function localN() {{ return tag`hello`; }}\n",
                "    localN();\n",
                "    {inner_pad}",
                "    return 1;\n",
                "  }})();\n",
                "  return nested;\n",
                "}})();\n",
                // 2. x = (function() { ... })();
                "assignTarget = (function() {{\n",
                "  function localB() {{ return helper(); }}\n",
                "  localB();\n",
                "  {pad}",
                "  return 2;\n",
                "}})();\n",
                // 3. !function() { ... }();
                "!function() {{\n",
                "  function localC() {{ return helper(); }}\n",
                "  localC();\n",
                "  {pad}",
                "}}();\n",
                // 4. (function() { ... }).call(this);
                "(function() {{\n",
                "  function localD() {{ return helper(); }}\n",
                "  localD();\n",
                "  {pad}",
                "}}).call(this);\n",
                // 5. var bigFn = function() { ... };
                "var bigFn = function() {{\n",
                "  function localE() {{ return helper(); }}\n",
                "  localE();\n",
                "  {pad}",
                "}};\n",
                // 6. function bigDecl() { ... }
                "function bigDecl() {{\n",
                "  function localF() {{ return helper(); }}\n",
                "  localF();\n",
                "  {pad}",
                "}}\n",
                // 7. Large top-level BLOCK and LABEL->BLOCK (like an inlined top-level IIFE)
                "{{\n",
                "  function localG() {{ return helper(); }}\n",
                "  localG();\n",
                "  {pad}",
                "}}\n",
                "lbl: {{\n",
                "  function localH() {{ return helper(); }}\n",
                "  localH();\n",
                "  {pad}",
                "}}\n",
            ),
            pad = pad,
            inner_pad = inner_pad,
        );

        let mut compiler = Compiler::new();
        compiler.init_options(CompilerOptions::new());
        let script = compiler.parse_test_code(src.as_str());
        let root = IR::root(&mut compiler, &[script]);
        let units = cache_units_cached(&mut compiler, root);
        let ast = &compiler.ast;
        let split_fn_exits = units
            .iter()
            .filter(|u| matches!(u.kind, CacheUnitKind::SplitFnExit { .. }))
            .count();
        let split_call_exits = units
            .iter()
            .filter(|u| matches!(u.kind, CacheUnitKind::SplitCallExit { .. }))
            .count();
        let split_named_exits = units
            .iter()
            .filter(|u| matches!(u.kind, CacheUnitKind::SplitNamedExit { .. }))
            .count();
        assert!(
            split_fn_exits >= 7,
            "expected >= 7 split functions (outer+nested IIFEs, var fn, fn decl), got {split_fn_exits}"
        );
        assert!(
            split_call_exits >= 5,
            "expected >= 5 split IIFE calls (var, assign, !, .call, nested), got {split_call_exits}"
        );
        assert!(
            split_named_exits >= 1,
            "expected >= 1 split var-function exit, got {split_named_exits}"
        );

        let unsplit_unit = InlineFnUnit {
            script: Some(script),
            parent: Some(root),
            in_global_hoist_scope: true,
            enclosing_fn: None,
            scope_root: root,
            kind: CacheUnitKind::Subtree,
            nodes: Arc::from([script]),
        };

        // Compare Walk 1 events for both Reach::ALL and Reach::LOCAL_ONLY.
        for reach_includes_globals in [true, false] {
            let mut expected = Vec::new();
            scan_candidate_functions_unit(
                ast,
                &unsplit_unit,
                reach_includes_globals,
                &mut expected,
            );

            let mut actual = Vec::new();
            for unit in &units {
                match unit.kind {
                    CacheUnitKind::SplitFnExit {
                        fn_node,
                        emit_named_decl,
                        ..
                    } => {
                        if emit_named_decl
                            && (reach_includes_globals || !unit.in_global_hoist_scope)
                        {
                            actual.push(CandidateFnEvent::Named {
                                node: fn_node,
                                parent: unit.parent,
                                script: unit.script,
                            });
                        }
                    }
                    CacheUnitKind::SplitNamedExit { node } => {
                        if reach_includes_globals || !unit.in_global_hoist_scope {
                            actual.push(CandidateFnEvent::Named {
                                node,
                                parent: unit.parent,
                                script: unit.script,
                            });
                        }
                    }
                    CacheUnitKind::SplitCallExit { call_node } => {
                        if reach_includes_globals || !unit.in_global_hoist_scope {
                            actual.push(CandidateFnEvent::Expr {
                                call_node,
                                script: unit.script,
                            });
                        }
                    }
                    CacheUnitKind::Subtree => {
                        scan_candidate_functions_unit(
                            ast,
                            unit,
                            reach_includes_globals,
                            &mut actual,
                        );
                    }
                }
            }
            assert_eq!(
                actual, expected,
                "Walk 1 events differ for reach_includes_globals={reach_includes_globals}"
            );
        }

        // Compare Walk 2 events (including TaggedTemplateFn propagation through nested split IIFEs
        // and L-value Name events on `assignTarget = (function(){})()`).
        let expected_ref = scan_reference_visits(ast, root, &unsplit_unit, 0, true);

        let scanned_units: Vec<Option<CachedReferenceUnit>> = units
            .iter()
            .map(|unit| {
                if unit.kind != CacheUnitKind::Subtree {
                    return None;
                }
                Some(scan_reference_visits(ast, root, unit, 0, true))
            })
            .collect();
        let mut actual_ref = Vec::new();
        for (i, unit) in units.iter().enumerate() {
            match unit.kind {
                CacheUnitKind::SplitFnExit {
                    fn_node,
                    body_unit_count,
                    ..
                } => {
                    let body_start_idx = i - body_unit_count;
                    let has_tagged = scanned_units[body_start_idx..i]
                        .iter()
                        .any(|c| c.as_ref().is_some_and(|u| u.tagged_enclosing_fn));
                    if has_tagged {
                        actual_ref.push(CandidateRefEvent::TaggedTemplateFn { fn_node });
                    }
                }
                CacheUnitKind::SplitNamedExit { .. } => {}
                CacheUnitKind::SplitCallExit { call_node } => {
                    actual_ref.push(CandidateRefEvent::Call {
                        call_node,
                        enclosing_fn: unit.enclosing_fn,
                        scope_root: unit.scope_root,
                        script: unit.script,
                    });
                }
                CacheUnitKind::Subtree => {
                    actual_ref.extend(scanned_units[i].as_ref().unwrap().events.iter().cloned());
                }
            }
        }
        assert_eq!(actual_ref, expected_ref.events.as_ref());
        // Verify both nested and outer split IIFEs emitted TaggedTemplateFn.
        let tagged_count = actual_ref
            .iter()
            .filter(|e| matches!(e, CandidateRefEvent::TaggedTemplateFn { .. }))
            .count();
        assert!(
            tagged_count >= 3,
            "expected localN + nested IIFE + outer IIFE TaggedTemplateFn events, got {tagged_count}"
        );
    }

    #[test]
    fn count_ast_size_up_to_limit_readonly_and_cache_match_node_util() {
        let mut compiler = Compiler::new();
        compiler.init_options(CompilerOptions::new());
        let script = compiler.parse_test_code(
            "function container(a, b) { var x = a + b; if (x > 0) { return x * 2; } return x - 1; }",
        );
        let fn_node = script.get_first_child(&compiler).unwrap();
        for limit in [0, 1, 2, 3, 5, 8, 12, 20, 100] {
            let expected = NodeUtil::count_ast_size_up_to_limit(&mut compiler, fn_node, limit);
            let readonly = count_ast_size_up_to_limit_readonly(&compiler.ast, fn_node, limit);
            assert_eq!(readonly, expected, "readonly mismatch at limit={limit}");
            let cached1 =
                InlineFunctions::cached_ast_size_up_to_limit(&mut compiler, fn_node, limit);
            let cached2 =
                InlineFunctions::cached_ast_size_up_to_limit(&mut compiler, fn_node, limit);
            assert_eq!(cached1, expected, "cached1 mismatch at limit={limit}");
            assert_eq!(cached2, expected, "cached2 mismatch at limit={limit}");
        }
        // Mutating the subtree must invalidate the cached size.
        let body = NodeUtil::get_function_body(&compiler, fn_node);
        let num = IR::number(&mut compiler, 42.0);
        let extra = IR::expr_result(&mut compiler, num);
        body.add_child_to_back(&mut compiler, extra);
        let after_expected = NodeUtil::count_ast_size_up_to_limit(&mut compiler, fn_node, 100);
        let after_cached =
            InlineFunctions::cached_ast_size_up_to_limit(&mut compiler, fn_node, 100);
        assert_eq!(after_cached, after_expected);
    }
}
