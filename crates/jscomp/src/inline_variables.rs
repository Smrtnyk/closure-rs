/*
 * Copyright 2008 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/InlineVariables.java.

//! Port of `InlineVariables.java`.
//!
//! Using the infrastructure provided by [`ReferenceCollector`], identify variables that are used
//! in a way that is safe to move, and then inline them.
//!
//! This pass has two "modes." One mode only inlines variables declared as constants, for legacy
//! compiler clients. The second mode inlines any variable that we can provably inline. Note that
//! the second mode is a superset of the first mode. We only support the first mode for
//! backwards-compatibility with compiler clients that don't want --inline_variables.
//!
//! Rust shape (DESIGN §6/§7): Java's `VarExpert` and `InlineVarAnalysis` class hierarchies become
//! the enums [`VarExpert`] and [`InlineVarAnalysis`]. A `StandardVarExpert` lives in the
//! behavior's expert arena (`InliningBehavior::experts`, Rust-only), so an analysis that Java
//! links to its expert object (the anonymous negative analysis, the `PositiveInlineVarAnalysis`
//! lambdas) keeps the expert's index. Java object identity of `Reference`s (`ref != declaration`)
//! is identity of the elements of the expert's reference list (`std::ptr::eq`). The expert keeps
//! a shared snapshot of the variable's references at scope exit, including while it waits for
//! an alias in an enclosing scope.

use crate::abstract_compiler::AbstractCompiler;
use crate::abstract_var::AbstractVar;
use crate::accessor_summary::AccessorSummary;
use crate::ast_analyzer::{AstAnalyzer, AstAnalyzerContext, TypedAstAnalyzerContext};
use crate::basic_block::BasicBlock;
use crate::compiler_pass::CompilerPass;
use crate::node_iterators::LocalVarMotion;
use crate::node_traversal::NodeTraversal;
use crate::node_util::NodeUtil;
use crate::reference::Reference;
use crate::reference_collection::ReferenceCollection;
use crate::reference_collector::{
    Behavior, CacheOf, FunctionReferenceCache, KeptCleanSubtrees, LeafScreen, ReferenceCollector,
    ScopeExitReport, Site,
};
use crate::reference_map::ReferenceMap;
use crate::scope::ScopeId;
use crate::syntactic_scope_cache::{DeepFunctionStamp, SyntacticScopeCache};
use crate::syntactic_scope_creator::SyntacticScopeCreator;
use crate::var::VarId;
use closure_rhino::fast_hash::{IndexMap, IndexSet, LookupMap, LookupSet};
use closure_rhino::js_string::JsString;
use closure_rhino::node::{Ast, NodeId, WatchedName};
use closure_rhino::{check_argument, check_not_null, check_state};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, LazyLock};

/// `CLOSURE_RS_HOISTED_HITS`: `off` looks for the names of hoisted functions in an unchanged clean
/// function on every run (`HoistedHits`); `verify` looks again on every use of a kept answer and
/// compares.
static HOISTED_HITS_MODE: LazyLock<Option<bool>> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_HOISTED_HITS").as_deref() {
            Ok("off") => None,
            Ok("verify") => Some(true),
            _ => Some(false),
        },
    );

static INLINE_VARS_CACHE_ENABLED: LazyLock<bool> =
    LazyLock::new(|| std::env::var("CLOSURE_RS_INLINE_VARS_CACHE").as_deref() != Ok("off"));

/// `CLOSURE_RS_IV_MOTION_MEMO`: `off` disables `MotionMemo`; `verify` walks again on every hit and
/// checks that the walk still fails.
static MOTION_MEMO_MODE: LazyLock<Option<bool>> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_IV_MOTION_MEMO").as_deref() {
            Ok("off") => None,
            Ok("verify") => Some(true),
            _ => Some(false),
        },
    );

#[derive(Clone, Copy, PartialEq, Eq)]
enum SkipExternMode {
    Off,
    On,
    Verify,
}

/// `CLOSURE_RS_INLINE_VARS_SKIP_EXTERN`: `off` collects references for extern and exported
/// variables in `InlineVariables` as Java does; `verify` collects them and asserts every variable
/// that would be skipped produces `VarExpert::NoInlineSelfOrAliases` and is never `arguments`.
static SKIP_EXTERN_MODE: LazyLock<SkipExternMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_INLINE_VARS_SKIP_EXTERN").as_deref() {
            Ok("off") => SkipExternMode::Off,
            Ok("verify") => SkipExternMode::Verify,
            _ => SkipExternMode::On,
        },
    );

/// Rust-only (performance divergence): a `canMoveModerately` walk (`LocalVarMotion`) from an
/// initialization directly in a script that did not reach its reference. The walk visits the
/// nodes after the initialization in post-order, through the following scripts, without entering
/// functions, and stops at the reference, at a node it may not pass (a blocker), when it runs out
/// of nodes or after `MAX_MODERATE_MOTION_STEPS` steps. What it reads lies in the statements it
/// passes, apart from the settings of `AstAnalyzer` (part of `InlineVarsEnvKey`), and a statement's
/// `subtree_stamp_with_flags` covers its nodes and the side-effect flags of its calls (functions
/// are change scopes of their own, which the walk does not enter).
/// A walk that stopped at a blocker fails again while the initialization's statement and the
/// blocker's statement are unchanged (so the blocker blocks a walk with the same variable and
/// value), the blocker's statement still follows the initialization's and the reference is not in
/// a statement between them: a walk then stops at the blocker or earlier, whatever changed between
/// them. Other walks fail again while the same statements follow each other unchanged (and the walk
/// still runs out of nodes after them, when it did).
pub(crate) struct MotionMemo {
    statement: NodeId,
    stamp: (u32, u32),
    kind: MotionMemoKind,
}

enum MotionMemoKind {
    Blocked {
        unit: NodeId,
        stamp: (u32, u32),
    },
    /// The units after `statement` up to where the walk stopped, a script whose end it passed
    /// with a zero stamp (only its links are read).
    Exact {
        units: Box<[(NodeId, (u32, u32))]>,
        exhausted: bool,
    },
}

/// How a failed `canMoveModerately` walk ended.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MotionStop {
    Blocked,
    Exhausted,
    StepLimit,
}

impl MotionMemo {
    /// The unit after `unit`: the next statement of the script, the script itself after its last
    /// statement, and after a script the first statement of the next script (or that script when
    /// it is empty), as `FunctionlessLocalScope` moves through them.
    fn next_unit(ast: &Ast, unit: NodeId) -> Option<NodeId> {
        if unit.is_script(ast) {
            let next = unit.get_next(ast)?;
            Some(next.get_first_child(ast).unwrap_or(next))
        } else {
            unit.get_next(ast).or_else(|| unit.get_parent(ast))
        }
    }

    /// The unit containing `node`, or `None` when `node` is not in a script.
    fn unit_of(ast: &Ast, mut node: NodeId) -> Option<NodeId> {
        loop {
            if node.is_script(ast) {
                return Some(node);
            }
            let parent = node.get_parent(ast)?;
            if parent.is_script(ast) {
                return Some(node);
            }
            node = parent;
        }
    }

    fn stamp_of(compiler: &AbstractCompiler, unit: NodeId) -> (u32, u32) {
        if unit.is_script(compiler) {
            (0, 0)
        } else {
            SyntacticScopeCache::cached_subtree_stamp_with_flags(compiler, unit)
        }
    }

    fn record(
        compiler: &mut AbstractCompiler,
        statement: NodeId,
        furthest: NodeId,
        stop: MotionStop,
    ) -> Option<Self> {
        let last = Self::unit_of(compiler, furthest)?;
        let stamp = SyntacticScopeCache::subtree_stamp_with_flags(compiler, statement);
        let kind = if stop == MotionStop::Blocked && !last.is_script(compiler) {
            MotionMemoKind::Blocked {
                unit: last,
                stamp: Self::stamp_of(compiler, last),
            }
        } else {
            let mut units = Vec::new();
            let mut unit = statement;
            while unit != last {
                unit = Self::next_unit(compiler, unit)?;
                units.push((unit, Self::stamp_of(compiler, unit)));
                if units.len() > MAX_MOTION_MEMO_UNITS {
                    return None;
                }
            }
            MotionMemoKind::Exact {
                units: units.into_boxed_slice(),
                exhausted: stop == MotionStop::Exhausted,
            }
        };
        Some(Self {
            statement,
            stamp,
            kind,
        })
    }

    fn is_current(&self, compiler: &mut AbstractCompiler, reference: NodeId) -> bool {
        if SyntacticScopeCache::subtree_stamp_with_flags(compiler, self.statement) != self.stamp {
            return false;
        }
        match &self.kind {
            MotionMemoKind::Blocked { unit, stamp } => {
                if Self::stamp_of(compiler, *unit) != *stamp {
                    return false;
                }
                let reference_unit = Self::unit_of(compiler, reference);
                let mut current = self.statement;
                for _ in 0..MAX_MOTION_MEMO_UNITS {
                    if current == *unit {
                        return true;
                    }
                    if current != self.statement && Some(current) == reference_unit {
                        return false;
                    }
                    let Some(next) = Self::next_unit(compiler, current) else {
                        return false;
                    };
                    current = next;
                }
                false
            }
            MotionMemoKind::Exact { units, exhausted } => {
                let mut current = self.statement;
                for &(expected, stamp) in units.iter() {
                    if Self::next_unit(compiler, current) != Some(expected)
                        || Self::stamp_of(compiler, expected) != stamp
                    {
                        return false;
                    }
                    current = expected;
                }
                !*exhausted || Self::next_unit(compiler, current).is_none()
            }
        }
    }
}

/// The most statement-level units a `MotionMemo` keeps or looks through (a walk takes at most
/// `MAX_MODERATE_MOTION_STEPS` steps, each unit at least one).
const MAX_MOTION_MEMO_UNITS: usize = 6000;

/// Rust-only (performance divergence): environment signature invalidating `InlineVarsCleanCache`
/// whenever mode, purity, accessor summary (when getters are not assumed pure), or normalization
/// state changes. Per-function edits to
/// `JSDOC_INFO`, `SIDE_EFFECT_FLAGS`, `IS_CONSTANT_NAME`, or `CONSTANT_VAR_FLAGS` are tracked per
/// subtree via `SyntacticScopeCache::subtree_stamp_with_flags`.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct InlineVarsEnvKey {
    mode_tag: u8,
    assume_getters_are_pure: bool,
    assume_private_reads_are_pure: bool,
    has_reg_exp_global_references: bool,
    accessor_summary: Option<Arc<AccessorSummary>>,
    has_goog_weak_usage: bool,
    is_normalized: bool,
}

impl InlineVarsEnvKey {
    /// Rust-only (performance divergence): whether mode (`CONSTANTS_ONLY` vs `ALL|LOCALS_ONLY`),
    /// `goog.weakUsage` presence, and normalization state still match. Changing these requires a
    /// full cache clear; changing only side-effect analyzer settings (`assume_getters_are_pure`,
    /// `has_reg_exp_global_references`, `accessor_summary`) only invalidates `screened_kind == 0`
    /// entries that actually consulted `canMoveModerately`.
    fn structural_matches(&self, other: &Self) -> bool {
        self.mode_tag == other.mode_tag
            && self.has_goog_weak_usage == other.has_goog_weak_usage
            && self.is_normalized == other.is_normalized
    }

    fn side_effect_matches(&self, other: &Self) -> bool {
        let accessor_same = match (&self.accessor_summary, &other.accessor_summary) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b) || a == b,
            (None, None) => true,
            _ => false,
        };
        // Rust-only (performance divergence): `AstAnalyzer` that assumes getters are pure never
        // reads the accessor summary (`AstAnalyzer::get_property_kind`), which changes between
        // the runs of the pass (`GatherGetterAndSetterProperties`).
        self.assume_getters_are_pure == other.assume_getters_are_pure
            && self.assume_private_reads_are_pure == other.assume_private_reads_are_pure
            && self.has_reg_exp_global_references == other.has_reg_exp_global_references
            && (self.assume_getters_are_pure || accessor_same)
    }
}

/// Rust-only (performance divergence): free-variable spellings and pruned replay sites for a
/// cached clean leaf function in `InlineVariables`.
pub(crate) struct CleanLeafFreeSites {
    pub(crate) first_names: Box<[NodeId]>,
    pub(crate) sites: Box<[Site]>,
}

/// Rust-only (performance divergence): cached unchanged leaf function known to perform no local
/// variable inlining and have no outer-scope alias dependency in `InlineVariables`.
pub(crate) struct CleanLeafInlineEntry {
    pub(crate) fn_stamp: (u32, u32),
    pub(crate) free: Option<Arc<CleanLeafFreeSites>>,
}

/// Rust-only (performance divergence): an unchanged top-level function known to perform no
/// inlining in `Mode::LOCALS_ONLY`.
pub(crate) struct CleanGlobalFn {
    stamp: DeepFunctionStamp,
    /// When false, this entry did not consult side-effect flags (`canMoveModerately`) or exceed
    /// tracked declarations, so it survives `accessor_summary` / `markPureFunctions` updates as
    /// long as `structural_eq` and `checked_decls` still match.
    flag_sensitive: bool,
    checked_decls: Box<[(NodeId, bool)]>,
    /// The first NAME of each spelling in its parameters and body that is one of
    /// `InlineVarsCleanCache::hoisted_names`, once a run has looked for them: the names whose
    /// hoisted functions the traversal of the function would jump to if they are pending
    /// (`ReferenceCollector`). They are the same while the function is unchanged.
    /// With the `InlineVarsCleanCache::hoisted_names_round` they were looked for in.
    hoisted_hits: Option<(u32, Box<[NodeId]>)>,
}

/// Rust-only (performance divergence): an unchanged script known to perform no inlining and have
/// no global-alias waits in `Mode::LOCALS_ONLY`.
pub(crate) struct CleanLocalScript {
    stamp: DeepFunctionStamp,
    flag_sensitive: bool,
    checked_decls: Box<[(NodeId, bool)]>,
}

/// Rust-only (performance divergence): cross-round cache of clean leaf functions for
/// `InlineVariables`, stored on `AbstractCompiler` and cleared on AST arena reset.
#[derive(Default)]
pub(crate) struct InlineVarsCleanCache {
    env: Option<InlineVarsEnvKey>,
    pub(crate) clean_leaves: LookupMap<NodeId, CleanLeafInlineEntry>,
    /// Rust-only (performance divergence): unchanged top-level functions (leaf or non-leaf,
    /// including `let`/`const` blocks and `try`/`catch`) known to perform no inlining in
    /// `Mode::LOCALS_ONLY`.
    pub(crate) clean_locals_only_global_fns: LookupMap<NodeId, CleanGlobalFn>,
    /// Rust-only (performance divergence): unchanged scripts known to perform no inlining and
    /// have no global-alias waits in `Mode::LOCALS_ONLY`, skipped in O(1) in
    /// `should_traverse_script` when `order_free_global_functions()` is active.
    pub(crate) clean_locals_only_scripts: LookupMap<NodeId, CleanLocalScript>,
    /// Rust-only (performance divergence): the names of hoisted global functions that
    /// `CleanGlobalFn::hoisted_hits` were looked for with.
    hoisted_names: IndexSet<JsString>,
    /// Rust-only (performance divergence): how often `hoisted_names` was replaced.
    hoisted_names_round: u32,
    /// Rust-only (performance divergence): failed `canMoveModerately` walks by initialization
    /// and reference NAME nodes (`MotionMemo`).
    pub(crate) motion_memos: LookupMap<(NodeId, NodeId), MotionMemo>,
    /// Rust-only (performance divergence): functions in which no scope exit inlined a variable or
    /// looked up a variable declared outside them (`InliningBehavior::clean_subtree_cache`).
    pub(crate) clean_subtrees: KeptCleanSubtrees,
    /// Rust-only (performance divergence): whether `clean_subtrees` has already completed its
    /// initial full-tree leaf-screen precompute pass for the current `InlineVarsEnvKey`.
    pub(crate) clean_subtrees_seeded: bool,
    /// Rust-only (performance divergence): per mode, how many var experts the last run made,
    /// which the next run of that mode reserves (only capacity depends on it; kept when the
    /// cache is cleared).
    expert_counts: [Option<usize>; 3],
}

impl InlineVarsCleanCache {
    fn sync_environment(&mut self, key: InlineVarsEnvKey) {
        match &self.env {
            Some(prev) if prev.structural_matches(&key) => {
                if !prev.side_effect_matches(&key) {
                    self.clean_leaves.clear();
                    self.clean_locals_only_global_fns
                        .retain(|_, e| !e.flag_sensitive);
                    self.clean_locals_only_scripts
                        .retain(|_, e| !e.flag_sensitive);
                    self.motion_memos.clear();
                    self.clean_subtrees.evict_flag_sensitive();
                }
            }
            _ => self.clear(),
        }
        self.env = Some(key);
    }

    fn keep_clean_global_fn(
        compiler: &mut AbstractCompiler,
        fn_node: NodeId,
        flag_sensitive: bool,
        checked_decls: Box<[(NodeId, bool)]>,
    ) {
        let stamp = SyntacticScopeCache::deep_function_stamp(compiler, fn_node);
        compiler
            .inline_vars_clean_cache
            .clean_locals_only_global_fns
            .insert(
                fn_node,
                CleanGlobalFn {
                    stamp,
                    flag_sensitive,
                    checked_decls: if flag_sensitive {
                        Box::new([])
                    } else {
                        checked_decls
                    },
                    hoisted_hits: None,
                },
            );
    }

    fn clear(&mut self) {
        self.clean_leaves.clear();
        self.clean_locals_only_global_fns.clear();
        self.clean_locals_only_scripts.clear();
        self.motion_memos.clear();
        self.clean_subtrees.clear();
        self.clean_subtrees_seeded = false;
    }
}

pub struct InlineVariables {
    mode: Mode,
}

#[allow(non_camel_case_types)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    // Only inline things explicitly marked as constant.
    CONSTANTS_ONLY,
    // Locals only
    LOCALS_ONLY,
    ALL,
}

impl Mode {
    /// Java's `Mode#varPredicate` (`Var::isDeclaredOrInferredConst`, `Var::isLocal`,
    /// `Predicates.alwaysTrue()`).
    // port: InlineVariables.Mode#Mode
    fn var_predicate(self, compiler: &AbstractCompiler, var: VarId) -> bool {
        match self {
            Mode::CONSTANTS_ONLY => var.is_declared_or_inferred_const(compiler),
            Mode::LOCALS_ONLY => var.is_local(compiler),
            Mode::ALL => true,
        }
    }
}

impl InlineVariables {
    /// Java's constructor also takes the compiler, which a pass does not store (DESIGN §6).
    // port: InlineVariables#InlineVariables
    pub fn new(mode: Mode) -> Self {
        Self { mode }
    }
}

impl CompilerPass for InlineVariables {
    // port: InlineVariables#process
    fn process(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, root: NodeId) {
        check_state!(compiler.get_life_cycle_stage().is_normalized());
        let mode = self.mode;
        let expert_mode_idx = match mode {
            Mode::CONSTANTS_ONLY => 0usize,
            Mode::LOCALS_ONLY => 1usize,
            Mode::ALL => 2usize,
        };
        // `LOCALS_ONLY` and `ALL` behave identically inside every function (every binding declared
        // inside a function is local), so they share clean-subtree cache entries.
        let subtree_mode_tag = u8::from(mode != Mode::CONSTANTS_ONLY);
        let use_cache = *INLINE_VARS_CACHE_ENABLED;
        if use_cache {
            let env = InlineVarsEnvKey {
                mode_tag: subtree_mode_tag,
                assume_getters_are_pure: compiler
                    .get_options_opt()
                    .is_some_and(|o| o.get_assume_getters_are_pure()),
                assume_private_reads_are_pure: compiler
                    .get_options_opt()
                    .is_some_and(|o| o.get_assume_private_reads_are_pure()),
                has_reg_exp_global_references: compiler.has_reg_exp_global_references(),
                accessor_summary: compiler.get_accessor_summary().cloned(),
                has_goog_weak_usage: compiler.has_seen_name(WatchedName::Goog),
                is_normalized: compiler.get_life_cycle_stage().is_normalized(),
            };
            compiler.inline_vars_clean_cache.sync_environment(env);
        } else {
            compiler.inline_vars_clean_cache.clear();
        }
        let export_tests_are_pure = compiler.get_coding_convention().export_tests_are_pure();
        let mut scope_creator = SyntacticScopeCreator::new();
        let mut callback = ReferenceCollector::new_with_filter(
            compiler,
            InliningBehavior::new(
                mode,
                use_cache,
                export_tests_are_pure,
                // The first run of a mode: a little more than the first run on the benchmark
                // bundles needed per node outside the externs.
                // Otherwise an eighth more than the last run (a run that needs a few more would
                // copy the full arena once).
                compiler.inline_vars_clean_cache.expert_counts[expert_mode_idx]
                    .map_or_else(|| compiler.estimated_program_nodes() / 24, |n| n + n / 8),
            ),
            &mut scope_creator,
            Box::new(move |compiler: &AbstractCompiler, var: VarId| {
                mode.var_predicate(compiler, var)
            }),
        );
        // Rust-only (performance divergence): vars declared in the externs are never inlined.
        callback.reuse_reference_sites();
        callback.skip_externs_when_unread();
        // Rust-only (performance divergence): in `Mode::LOCALS_ONLY`, global variables are never
        // collected or inlined, so traversing hoisted global functions in AST order instead of
        // jumping across scripts preserves identical local-variable inlining and diagnostics when
        // per-scope change timestamps are not being displayed.
        if mode == Mode::LOCALS_ONLY && !compiler.get_change_tracker_ref().change_times_are_shown()
        {
            callback.order_free_global_functions();
        }
        CompilerPass::process(&mut callback, compiler, externs, root);
        let beh = callback.into_behavior();
        compiler.inline_vars_clean_cache.expert_counts[expert_mode_idx] = Some(beh.experts.len());
    }
}

/// Responsible for analyzing a variable to determine if it can be inlined.
///
/// Java's `StandardVarExpert` (here an index into the behavior's expert arena); negative cases
/// (`NO_INLINE_SELF_OR_ALIASES_EXPERT`, `NO_INLINE_SELF_ALIASES_OK_EXPERT`) are returned directly
/// as `InlineVarAnalysis` by `try_fast_negative_analysis`.
#[derive(Debug, Clone, Copy)]
struct VarExpert(usize);

/// The result of analyzing a variable to see if it can be inlined.
#[derive(Debug, Clone, Copy)]
enum InlineVarAnalysis {
    /// `NO_INLINE_SELF_OR_ALIASES_ANALYSIS`
    NoInlineSelfOrAliases,
    /// `NO_INLINE_SELF_ALIASES_OK_ANALYSIS`
    NoInlineSelfAliasesOk,
    /// The anonymous negative analysis of `StandardVarExpert#getNegativeInlineVarAnalysis` that
    /// delays calculating safety until it is asked.
    DelayedNegative { expert: usize },
    /// `PositiveInlineVarAnalysis`: indicates that the analyzed variable may be inlined.
    Positive { expert: usize, inliner: Inliner },
    /// `VarIsAliasAnalysis`: indicates that the analyzed variable is an alias and the decision
    /// about whether to inline it must wait until inlining has been done (or not) for the
    /// original value it aliases.
    VarIsAlias { aliased_var: VarId },
}

/// The `Runnable`s a `PositiveInlineVarAnalysis` is created with.
#[derive(Debug, Clone, Copy)]
enum Inliner {
    /// Inline a new `undefined` node for a variable that is never initialized.
    Undefined,
    /// `inlineWellDefinedVariable(v, initValue, referenceInfo.references)`
    WellDefinedVariable { init_value: Option<NodeId> },
    /// `inline(declaration, initialization, singleReadReference)` (reference list indices)
    Inline {
        declaration: usize,
        initialization: usize,
        single_read_reference: usize,
    },
}

impl InlineVarAnalysis {
    /// Should we inline this variable?
    ///
    /// Mutually exclusive with `should_wait_for_aliased_var()`.
    // port: InlineVariables.InlineVarAnalysis#shouldInline
    // port: InlineVariables.InliningBehavior.PositiveInlineVarAnalysis#shouldInline
    fn should_inline(&self) -> bool {
        matches!(self, InlineVarAnalysis::Positive { .. })
    }

    /// True if this variable is an alias.
    ///
    /// The caller should wait for the aliased variable to be handled, then call the expert's
    /// `reanalyze_after_aliased_var()` method.
    ///
    /// Mutually exclusive with `should_inline()`
    // port: InlineVariables.InlineVarAnalysis#shouldWaitForAliasedVar
    // port: InlineVariables.InliningBehavior.VarIsAliasAnalysis#shouldWaitForAliasedVar
    fn should_wait_for_aliased_var(&self) -> bool {
        matches!(self, InlineVarAnalysis::VarIsAlias { .. })
    }

    /// Gets the aliased variable, if this is an alias.
    // port: InlineVariables.InlineVarAnalysis#getAliasedVar
    // port: InlineVariables.InliningBehavior.VarIsAliasAnalysis#getAliasedVar
    fn get_aliased_var(&self) -> VarId {
        match self {
            InlineVarAnalysis::VarIsAlias { aliased_var } => *aliased_var,
            _ => panic!("no aliased Var"),
        }
    }

    /// True if it is safe for aliases of this variable to inline this variable's name.
    // port: InlineVariables.InlineVarAnalysis#isSafeToInlineAliases
    // port: InlineVariables.NO_INLINE_SELF_ALIASES_OK_ANALYSIS#isSafeToInlineAliases
    // port: InlineVariables.InliningBehavior.StandardVarExpert#getNegativeInlineVarAnalysis.isSafeToInlineAliases
    // port: InlineVariables.InliningBehavior.PositiveInlineVarAnalysis#isSafeToInlineAliases
    // port: InlineVariables.InliningBehavior.VarIsAliasAnalysis#isSafeToInlineAliases
    fn is_safe_to_inline_aliases(
        &self,
        compiler: &mut AbstractCompiler,
        experts: &[RefCell<StandardVarExpert>],
    ) -> bool {
        match self {
            InlineVarAnalysis::NoInlineSelfOrAliases => false,
            InlineVarAnalysis::NoInlineSelfAliasesOk => true,
            InlineVarAnalysis::DelayedNegative { expert } => experts[*expert]
                .borrow_mut()
                .is_well_defined_assigned_once(compiler),
            // If we've inlined this variable, then any aliases of it should definitely try to
            // inline themselves with the new value that replaced this variable.
            // If for some reason the logic that requested this analysis decided not to actually
            // do the inlining, it's still safe to inline the name of this variable.
            // If it weren't, we wouldn't have said it was OK to inline its value.
            InlineVarAnalysis::Positive { .. } => true,
            InlineVarAnalysis::VarIsAlias { .. } => panic!("analysis is incomplete"),
        }
    }

    /// Performs the inline operation.
    // port: InlineVariables.InlineVarAnalysis#performInline
    // port: InlineVariables.InliningBehavior.PositiveInlineVarAnalysis#performInline
    fn perform_inline(
        &self,
        compiler: &mut AbstractCompiler,
        experts: &[RefCell<StandardVarExpert>],
    ) {
        match self {
            InlineVarAnalysis::Positive { expert, inliner } => {
                experts[*expert].borrow().run_inliner(compiler, *inliner);
            }
            _ => panic!("cannot inline"),
        }
    }
}

/// Rust-only (performance divergence): open top-level function or script frame tracked for
/// `Mode::LOCALS_ONLY` cross-round clean caching.
struct LocalsOnlyFrame {
    node: NodeId,
    dirty: bool,
    flag_sensitive: bool,
    decls: Vec<(NodeId, bool)>,
}

impl LocalsOnlyFrame {
    #[inline]
    fn new(node: NodeId) -> Self {
        Self {
            node,
            dirty: false,
            flag_sensitive: false,
            decls: Vec::new(),
        }
    }

    #[inline]
    fn merge_meta(&mut self, flag_sensitive: bool, decls: &[(NodeId, bool)]) {
        if self.dirty {
            return;
        }
        if flag_sensitive {
            self.flag_sensitive = true;
            self.decls.clear();
        } else if !self.flag_sensitive {
            if self.decls.len() + decls.len() > 64 {
                self.flag_sensitive = true;
                self.decls.clear();
            } else {
                self.decls.extend_from_slice(decls);
            }
        }
    }
}

struct PendingLeafRecord {
    fn_node: NodeId,
    body: NodeId,
    body_scope: ScopeId,
    clean: bool,
}

/// Builds up information about nodes in each scope. When exiting the scope, inspects all
/// variables in that scope, and inlines any that we can.
pub(crate) struct InliningBehavior {
    mode: Mode,
    use_cache: bool,
    export_tests_are_pure: bool,
    current_scope_did_inline: bool,
    pending_leaf: Option<PendingLeafRecord>,
    /// Rust-only (performance divergence): the functions in which a nested block scope inlined a
    /// variable or has a variable that depends on one outside the function, until the scope of
    /// the function's body is left. Such a function is not recorded as a clean leaf.
    nested_dirty_fns: IndexSet<NodeId>,
    /// Rust-only (performance divergence): stack of active top-level functions in
    /// `Mode::LOCALS_ONLY`.
    global_fn_stack: Vec<LocalsOnlyFrame>,
    /// Rust-only (performance divergence): currently traversed non-extern script in
    /// `Mode::LOCALS_ONLY`, recorded in `clean_locals_only_scripts` if zero scopes inside it
    /// inline or wait on a global alias.
    current_locals_only_script: Option<LocalsOnlyFrame>,
    /// Rust-only (performance divergence): what the scope exits since the collector last asked
    /// did (`Behavior::take_scope_exit_report`).
    exit_report: ScopeExitReport,

    /// Records the analyses of variables that have already been handled in the current scope.
    ///
    /// This is necessary in order for aliases of those variables to determine whether they may
    /// be inlined.
    current_scope_handled_var_analyses_map: HandledVarAnalyses,

    /// Records alias variables that are waiting for the original variables to be handled.
    ///
    /// The value is an object that knows what to do when the original variable is handled.
    var_to_alias_retry_handlers_map: IndexMap<VarKey, Vec<AliasInlineRetryHandler>>,

    /// Declarations in scope order. The snapshot allows inlining to mutate the compiler.
    scope_vars: Vec<VarId>,

    /// Rust-only: the `StandardVarExpert` objects created so far (see the module comment).
    experts: Vec<RefCell<StandardVarExpert>>,

    /// Rust-only (performance divergence): reusable scratch buffers for building pruned
    /// `CleanLeafFreeSites` entries without per-function temporary allocations.
    free_slots_scratch: Vec<u32>,
    free_names_scratch: Vec<NodeId>,
    prune_remap_scratch: Vec<u32>,
    prune_frames_scratch: Vec<usize>,
    prune_out_scratch: Vec<Site>,
    /// Rust-only (verify mode): outer variables classified as read-saturated in skipped clean
    /// subtrees when `CLOSURE_RS_INLINE_VARS_SKIP_EXTERN=verify`.
    verify_read_saturated: LookupSet<VarId>,
    /// Rust-only (performance divergence): per-spelling memo of
    /// `(is_property_rename_function, is_exported_local, is_exported_global)` for `Token::NAME`
    /// variables during one pass, avoiding repeated virtual `CodingConvention` calls and
    /// `JsString` cloning in `create_var_expert` (only used when `export_tests_are_pure` or
    /// for `is_property_rename_function`).
    name_convention_cache: LookupMap<JsString, u8>,
    /// Rust-only (performance divergence): local `(decl_node, is_constant)` pairs observed during
    /// the current `do_inlines_for_scope`, read by `ReferenceCollector::after_scope_exit_report`.
    checked_decls_scratch: Vec<(NodeId, bool)>,
}

impl Behavior for InliningBehavior {
    fn allows_pass_over(&self) -> bool {
        true
    }

    fn needs_variable(&mut self, compiler: &AbstractCompiler, var: VarId) -> bool {
        match *SKIP_EXTERN_MODE {
            SkipExternMode::On => !self.should_skip_extern_or_exported(compiler, var),
            SkipExternMode::Off | SkipExternMode::Verify => true,
        }
    }

    fn inline_vars_read_skip(&self) -> bool {
        *SKIP_EXTERN_MODE == SkipExternMode::On
    }

    fn verify_inline_vars_read_skip(&self) -> bool {
        *SKIP_EXTERN_MODE == SkipExternMode::Verify
    }

    fn note_verify_read_saturated(&mut self, var: VarId) {
        self.verify_read_saturated.insert(var);
    }

    fn can_reuse_function_reference_sites(&self) -> bool {
        true
    }

    // Inlining a variable at the exit of its scope replaces its references and removes its
    // declaration, all in the scope's subtree; so do the retried aliases, which reference it.
    fn scope_exits_change_only_their_scopes(&self) -> bool {
        true
    }

    fn use_inline_vars_clean_cache(&self) -> bool {
        self.use_cache && !crate::reference_collector::clean_subtrees_enabled()
    }

    // Rust-only (performance divergence): in `Mode::ALL` the filter accepts every variable. At a
    // scope exit, the decisions read the references of the scope's variables, what lies in the
    // scope's subtree, the settings in `InlineVarsEnvKey` and, through name lookups, only the
    // variable an initial value aliases (`InitialValueAnalysis::get_aliased_var`), which an
    // alias also waits for; those lookups and the inlining are reported. Of a reference to a
    // variable declared outside a function, the decisions read the scope only to resolve its name
    // (`Reference::get_symbol`), to compare its closest hoist scope with that of the declaring
    // scope or of other references (`ReferenceCollection::is_assigned_once_in_lifetime`,
    // `is_this_rebound`) and, after its basic block was found to be the declaration's, to ask
    // whether the initialization's scope contains it (`can_inline`), which a reference in the
    // function never reaches.
    fn clean_subtree_cache(&self) -> Option<CacheOf> {
        // Rust-only (performance divergence): enable clean subtree caching and leaf screening
        // across all modes (`ALL`, `LOCALS_ONLY`, and `CONSTANTS_ONLY`). Every variable declared
        // inside a function is local (so `LOCALS_ONLY` behaves identically to `ALL` inside a
        // function, while `try_skip_clean_subtree` filters free outer references via `var_filter`),
        // and `InlineVarsEnvKey::mode_tag` isolates cached entries per mode.
        self.use_cache
            .then_some(|compiler| &mut compiler.inline_vars_clean_cache.clean_subtrees)
    }

    fn take_scope_exit_report(&mut self) -> ScopeExitReport {
        std::mem::take(&mut self.exit_report)
    }

    fn scope_exit_checked_decls(&self) -> &[(NodeId, bool)] {
        &self.checked_decls_scratch
    }

    fn var_acceptance_is_invariant(&self) -> bool {
        true
    }

    // Rust-only (performance divergence): `leaf_screen` decides as `do_inlines_for_scope` does in
    // `Mode::ALL` / `Mode::LOCALS_ONLY`, and uses the stricter constants-only screen in
    // `Mode::CONSTANTS_ONLY`.
    fn leaf_screen(&self) -> LeafScreen {
        if self.clean_subtree_cache().is_some() {
            if self.mode == Mode::CONSTANTS_ONLY {
                LeafScreen::InlineVariablesConstantsOnly
            } else {
                LeafScreen::InlineVariables
            }
        } else {
            LeafScreen::None
        }
    }

    fn take_leaf_screen_seed_all(&self, compiler: &mut AbstractCompiler) -> bool {
        let first = !compiler.inline_vars_clean_cache.clean_subtrees_seeded;
        compiler.inline_vars_clean_cache.clean_subtrees_seeded = true;
        first
    }

    fn skips_prescreened_global_functions(&self) -> bool {
        self.use_cache
            && self.mode == Mode::LOCALS_ONLY
            && *SKIP_EXTERN_MODE != SkipExternMode::Verify
    }

    fn record_clean_global_function(
        &mut self,
        compiler: &mut AbstractCompiler,
        fn_node: NodeId,
        flag_sensitive: bool,
        decls: &[(NodeId, bool)],
    ) {
        if self.use_cache && self.mode == Mode::LOCALS_ONLY {
            if let Some(script_frame) = &mut self.current_locals_only_script {
                script_frame.merge_meta(flag_sensitive, decls);
            }
            let boxed: Box<[(NodeId, bool)]> = if flag_sensitive || decls.is_empty() {
                Box::new([])
            } else {
                decls.into()
            };
            InlineVarsCleanCache::keep_clean_global_fn(compiler, fn_node, flag_sensitive, boxed);
        }
    }

    fn can_skip_script(&self, compiler: &mut AbstractCompiler, script: NodeId) -> bool {
        if !self.use_cache
            || self.mode != Mode::LOCALS_ONLY
            || *SKIP_EXTERN_MODE == SkipExternMode::Verify
            || crate::reference_collector::clean_subtrees_verifying()
        {
            return false;
        }
        if !compiler
            .inline_vars_clean_cache
            .clean_locals_only_scripts
            .contains_key(&script)
        {
            return false;
        }
        let now = SyntacticScopeCache::deep_function_stamp(compiler, script);
        let (exact_ok, check_decls) = {
            let Some(entry) = compiler
                .inline_vars_clean_cache
                .clean_locals_only_scripts
                .get(&script)
            else {
                return false;
            };
            if entry.stamp == now
                || (!entry.flag_sensitive
                    && entry.checked_decls.is_empty()
                    && now.structural_eq(entry.stamp))
            {
                (true, false)
            } else {
                (
                    false,
                    !entry.flag_sensitive && now.structural_eq(entry.stamp),
                )
            }
        };
        if exact_ok {
            return true;
        }
        if check_decls {
            let ok = compiler
                .inline_vars_clean_cache
                .clean_locals_only_scripts
                .get(&script)
                .is_some_and(|entry| {
                    entry
                        .checked_decls
                        .iter()
                        .all(|&(d, was)| Self::is_decl_const_flag(&compiler.ast, d) == was)
                });
            if ok {
                if let Some(entry) = compiler
                    .inline_vars_clean_cache
                    .clean_locals_only_scripts
                    .get_mut(&script)
                {
                    entry.stamp = now;
                }
                return true;
            }
        }
        compiler
            .inline_vars_clean_cache
            .clean_locals_only_scripts
            .remove(&script);
        false
    }

    fn can_skip_top_level_statement(&self, ast: &Ast, n: NodeId) -> bool {
        if self.mode != Mode::LOCALS_ONLY || *SKIP_EXTERN_MODE == SkipExternMode::Verify {
            return false;
        }
        let toks = n.subtree_tokens(ast);
        !toks.may_have_function_or_class() && (!toks.may_have_declaration() || n.is_var(ast))
    }

    fn on_global_function_skipped(&mut self, compiler: &AbstractCompiler, fn_node: NodeId) {
        if self.use_cache
            && self.mode == Mode::LOCALS_ONLY
            && let Some(script_frame) = &mut self.current_locals_only_script
        {
            if let Some(entry) = compiler
                .inline_vars_clean_cache
                .clean_locals_only_global_fns
                .get(&fn_node)
            {
                script_frame.merge_meta(entry.flag_sensitive, &entry.checked_decls);
            } else {
                script_frame.merge_meta(true, &[]);
            }
        }
    }

    fn can_skip_global_function_if_no_pending_hoist(
        &self,
        compiler: &mut AbstractCompiler,
        fn_node: NodeId,
    ) -> bool {
        if !self.use_cache
            || self.mode != Mode::LOCALS_ONLY
            || *SKIP_EXTERN_MODE == SkipExternMode::Verify
            || crate::reference_collector::clean_subtrees_verifying()
        {
            return false;
        }
        if compiler
            .inline_vars_clean_cache
            .clean_locals_only_global_fns
            .contains_key(&fn_node)
        {
            let now = SyntacticScopeCache::deep_function_stamp(compiler, fn_node);
            let (exact_ok, check_decls) = {
                let entry = compiler
                    .inline_vars_clean_cache
                    .clean_locals_only_global_fns
                    .get(&fn_node)
                    .unwrap();
                if entry.stamp == now
                    || (!entry.flag_sensitive
                        && entry.checked_decls.is_empty()
                        && now.structural_eq(entry.stamp))
                {
                    (true, false)
                } else {
                    (
                        false,
                        !entry.flag_sensitive && now.structural_eq(entry.stamp),
                    )
                }
            };
            let current = if exact_ok {
                true
            } else if check_decls {
                let ok = compiler
                    .inline_vars_clean_cache
                    .clean_locals_only_global_fns
                    .get(&fn_node)
                    .is_some_and(|entry| {
                        entry
                            .checked_decls
                            .iter()
                            .all(|&(d, was)| Self::is_decl_const_flag(&compiler.ast, d) == was)
                    });
                if ok
                    && let Some(entry) = compiler
                        .inline_vars_clean_cache
                        .clean_locals_only_global_fns
                        .get_mut(&fn_node)
                {
                    entry.stamp = now;
                }
                ok
            } else {
                false
            };
            if current {
                return true;
            }
            compiler
                .inline_vars_clean_cache
                .clean_locals_only_global_fns
                .remove(&fn_node);
        }
        SyntacticScopeCache::drain_changes(compiler);
        if compiler
            .inline_vars_clean_cache
            .clean_subtrees
            .is_clean_peek(&compiler.ast, &compiler.syntactic_scope_cache, fn_node)
        {
            InlineVarsCleanCache::keep_clean_global_fn(compiler, fn_node, true, Box::new([]));
            return true;
        }
        false
    }

    fn hoisted_names_collected(&self, compiler: &mut AbstractCompiler, names: &IndexSet<JsString>) {
        if !self.use_cache || self.mode != Mode::LOCALS_ONLY || HOISTED_HITS_MODE.is_none() {
            return;
        }
        // The kept answers hold for fewer names too: a kept NAME that names no hoisted function
        // any more resolves to none.
        let cache = &mut compiler.inline_vars_clean_cache;
        if !names.iter().all(|name| cache.hoisted_names.contains(name)) {
            cache.hoisted_names = names.clone();
            cache.hoisted_names_round += 1;
        }
    }

    fn kept_hoisted_hits(
        &self,
        compiler: &AbstractCompiler,
        fn_node: NodeId,
    ) -> Option<Box<[NodeId]>> {
        if self.mode != Mode::LOCALS_ONLY {
            return None;
        }
        let cache = &compiler.inline_vars_clean_cache;
        let kept = cache.clean_locals_only_global_fns.get(&fn_node)?;
        let (round, hits) = kept.hoisted_hits.as_ref()?;
        (*round == cache.hoisted_names_round).then(|| hits.clone())
    }

    fn keep_hoisted_hits(&self, compiler: &mut AbstractCompiler, fn_node: NodeId, hits: &[NodeId]) {
        let Some(verify) = *HOISTED_HITS_MODE else {
            return;
        };
        if self.mode != Mode::LOCALS_ONLY {
            return;
        }
        let AbstractCompiler {
            ast,
            inline_vars_clean_cache: cache,
            ..
        } = compiler;
        let mut seen: IndexSet<&JsString> = IndexSet::default();
        let first_names: Box<[NodeId]> = hits
            .iter()
            .copied()
            .filter(|name| seen.insert(name.get_string_ref(ast)))
            .collect();
        let round = cache.hoisted_names_round;
        let Some(kept) = cache.clean_locals_only_global_fns.get_mut(&fn_node) else {
            return;
        };
        if verify
            && let Some((old_round, old)) = &kept.hoisted_hits
            && *old_round == round
        {
            let old_names: IndexSet<&JsString> =
                old.iter().map(|name| name.get_string_ref(ast)).collect();
            assert!(
                seen.iter().all(|name| old_names.contains(*name))
                    && old.iter().all(|name| is_in_function(ast, *name, fn_node)),
                "CLOSURE_RS_HOISTED_HITS=verify: a name of a hoisted function in {} is not kept",
                fn_node.get_location(ast)
            );
            return;
        }
        kept.hoisted_hits = Some((round, first_names));
    }

    fn verify_hoisted_hits(&self) -> bool {
        *HOISTED_HITS_MODE == Some(true)
    }

    fn before_traverse_node(
        &mut self,
        t: &mut NodeTraversal<'_>,
        n: NodeId,
        _parent: Option<NodeId>,
    ) {
        if self.use_cache && self.mode == Mode::LOCALS_ONLY {
            if n.is_function(t) && t.in_global_scope() {
                self.global_fn_stack.push(LocalsOnlyFrame::new(n));
            } else if n.is_script(t) && !n.is_from_externs(t) {
                self.current_locals_only_script = Some(LocalsOnlyFrame::new(n));
            }
        }
    }

    fn after_visit_node(
        &mut self,
        t: &mut NodeTraversal<'_>,
        n: NodeId,
        _parent: Option<NodeId>,
        _added_reference: Option<&Reference>,
    ) {
        // Rust-only (performance divergence): if `try_skip_clean_subtree` skipped a top-level
        // function in `Mode::LOCALS_ONLY`, `after_exit_scope` did not run; pop and record it here
        // using its actual flag sensitivity and checked declarations from `clean_subtrees`.
        if let Some(frame) = self.global_fn_stack.pop_if(|f| f.node == n) {
            if self.use_cache && self.mode == Mode::LOCALS_ONLY && !frame.dirty {
                let (flag_sensitive, decls) = t
                    .get_compiler()
                    .inline_vars_clean_cache
                    .clean_subtrees
                    .peek_flag_meta(frame.node)
                    .unwrap_or_else(|| (true, Box::new([])));
                if let Some(script_frame) = &mut self.current_locals_only_script {
                    script_frame.merge_meta(flag_sensitive, &decls);
                }
                InlineVarsCleanCache::keep_clean_global_fn(
                    t.get_compiler(),
                    frame.node,
                    flag_sensitive,
                    decls,
                );
            }
        } else if self
            .current_locals_only_script
            .as_ref()
            .is_some_and(|f| f.node == n)
        {
            let frame = self.current_locals_only_script.take().unwrap();
            if self.use_cache && self.mode == Mode::LOCALS_ONLY && !frame.dirty {
                let compiler = t.get_compiler();
                let stamp = SyntacticScopeCache::deep_function_stamp(compiler, frame.node);
                compiler
                    .inline_vars_clean_cache
                    .clean_locals_only_scripts
                    .insert(
                        frame.node,
                        CleanLocalScript {
                            stamp,
                            flag_sensitive: frame.flag_sensitive,
                            checked_decls: if frame.flag_sensitive {
                                Box::new([])
                            } else {
                                frame.decls.into_boxed_slice()
                            },
                        },
                    );
            }
        }
    }

    // port: InlineVariables.InliningBehavior#afterExitScope
    fn after_exit_scope(&mut self, t: &mut NodeTraversal<'_>, reference_map: &dyn ReferenceMap) {
        self.do_inlines_for_scope(t, reference_map);
    }
}

/// Retries inlining an alias variable after the original variable has been dealt with.
#[derive(Debug, Clone, Copy)]
struct AliasInlineRetryHandler {
    v: VarId,
    expert: VarExpert,
}

impl AliasInlineRetryHandler {
    // port: InlineVariables.InliningBehavior.AliasInlineRetryHandler#AliasInlineRetryHandler
    fn new(v: VarId, expert: VarExpert) -> Self {
        Self { v, expert }
    }
}

impl InliningBehavior {
    #[inline]
    fn is_decl_const_flag(ast: &Ast, decl: NodeId) -> bool {
        decl.is_declared_constant_var(ast)
            || decl.is_inferred_constant_var(ast)
            || decl.get_boolean_prop(ast, NodeId::IS_CONSTANT_NAME)
    }

    fn new(mode: Mode, use_cache: bool, export_tests_are_pure: bool, experts: usize) -> Self {
        Self {
            mode,
            use_cache,
            export_tests_are_pure,
            current_scope_did_inline: false,
            pending_leaf: None,
            nested_dirty_fns: IndexSet::default(),
            global_fn_stack: Vec::new(),
            current_locals_only_script: None,
            exit_report: ScopeExitReport::default(),
            current_scope_handled_var_analyses_map: HandledVarAnalyses::default(),
            var_to_alias_retry_handlers_map: IndexMap::<_, _>::default(),
            scope_vars: Vec::new(),
            experts: Vec::with_capacity(experts),
            free_slots_scratch: Vec::new(),
            free_names_scratch: Vec::new(),
            prune_remap_scratch: Vec::new(),
            prune_frames_scratch: Vec::new(),
            prune_out_scratch: Vec::new(),
            verify_read_saturated: LookupSet::default(),
            name_convention_cache: LookupMap::default(),
            checked_decls_scratch: Vec::new(),
        }
    }

    /// Rust-only (performance divergence): extern variables and (when `export_tests_are_pure`)
    /// exported variables always receive `VarExpert::NoInlineSelfOrAliases` in
    /// `create_var_expert` — identical to `reference_info == None` — so their references need not
    /// be collected. Implicit `arguments` has `input: None` (so `is_extern` is true) and is
    /// exempted because `vars_in_this_scope_may_be_modified_using_arguments` reads its references.
    #[inline]
    fn should_skip_extern_or_exported(&self, compiler: &AbstractCompiler, var: VarId) -> bool {
        let data = var.var_data(compiler);
        match &data.input {
            None => {
                // Only implicit `arguments` inside a function scope has `input: None` and must
                // still be collected so `vars_in_this_scope_may_be_modified_using_arguments` sees it.
                return !(data.name == "arguments"
                    && data.scope.is_some_and(|s| s.is_function_scope(compiler)));
            }
            Some(input) if input.is_extern() => return true,
            Some(_) => {}
        }
        self.export_tests_are_pure
            && compiler
                .get_coding_convention()
                .is_exported(&data.name, var.is_local(compiler))
    }

    fn has_simple_params(ast: &Ast, fn_node: NodeId) -> bool {
        let Some(params) = fn_node.get_second_child(ast) else {
            return false;
        };
        let mut c = params.get_first_child(ast);
        while let Some(param) = c {
            if !param.is_name(ast) || param.has_children(ast) {
                return false;
            }
            c = param.get_next(ast);
        }
        true
    }

    fn has_outer_name_assignment(
        compiler: &mut AbstractCompiler,
        body_scope: ScopeId,
        fn_scope: ScopeId,
        refs: &ReferenceCollection,
    ) -> bool {
        for r in &refs.references {
            if let Some(val) = r.get_assigned_value(compiler)
                && val.is_name(compiler)
            {
                let target = body_scope.get_var_of_node(compiler, val);
                let is_local = target.is_some_and(|tv| {
                    let s = tv.get_scope(compiler);
                    s == body_scope || s == fn_scope
                });
                if !is_local {
                    return true;
                }
            }
        }
        false
    }

    /// The scope of the function that `scope` lies in, if any.
    fn function_scope_around(compiler: &AbstractCompiler, scope: ScopeId) -> Option<ScopeId> {
        let mut s = scope;
        loop {
            if s.is_function_scope(compiler) {
                return Some(s);
            }
            s = s.get_parent(compiler)?;
        }
    }

    /// Whether `scope` is `fn_scope` or a scope of the same function nested in it.
    fn scope_is_in_function(
        compiler: &AbstractCompiler,
        scope: ScopeId,
        fn_scope: ScopeId,
    ) -> bool {
        let mut s = scope;
        loop {
            if s == fn_scope {
                return true;
            }
            if s.is_function_scope(compiler) {
                return false;
            }
            match s.get_parent(compiler) {
                Some(parent) => s = parent,
                None => return false,
            }
        }
    }

    /// `has_outer_name_assignment` for a variable of a block scope nested in the body of the
    /// function with scope `fn_scope`: whether it is assigned a name that is not a variable of
    /// that function.
    fn has_name_assignment_from_outside(
        compiler: &mut AbstractCompiler,
        scope: ScopeId,
        fn_scope: ScopeId,
        refs: &ReferenceCollection,
    ) -> bool {
        for r in &refs.references {
            if let Some(val) = r.get_assigned_value(compiler)
                && val.is_name(compiler)
            {
                let target = scope.get_var_of_node(compiler, val);
                let is_local = target.is_some_and(|tv| {
                    Self::scope_is_in_function(compiler, tv.get_scope(compiler), fn_scope)
                });
                if !is_local {
                    return true;
                }
            }
        }
        false
    }

    /// For all variables in this scope, see if they are only used once. If it looks safe to do
    /// so, inline them.
    // port: InlineVariables.InliningBehavior#doInlinesForScope
    fn do_inlines_for_scope(
        &mut self,
        t: &mut NodeTraversal<'_>,
        reference_map: &dyn ReferenceMap,
    ) {
        // Any variables we completed in an earlier scope are now out of scope,
        // so we can clear this map.
        self.current_scope_handled_var_analyses_map.clear();
        self.current_scope_did_inline = false;
        self.checked_decls_scratch.clear();
        let scope = t.get_scope();
        let compiler = t.get_compiler();
        let scope_root = scope.get_root_node(compiler);
        self.current_scope_handled_var_analyses_map
            .set_scope_root(scope_root);
        let track_checked_decls = self.use_cache && !scope.is_global(compiler);
        let track_clean_leaves =
            self.use_cache && !crate::reference_collector::clean_subtrees_enabled();
        let is_body_scope = track_clean_leaves && scope.is_function_block_scope(compiler);
        let is_fn_scope = track_clean_leaves && scope.is_function_scope(compiler);
        let track_body = if is_body_scope {
            let body = scope.get_root_node(compiler);
            body.get_parent(compiler).and_then(|fn_node| {
                (fn_node.is_function(compiler)
                    && !fn_node.is_from_externs(compiler)
                    && Self::has_simple_params(compiler, fn_node)
                    && (!body.has_children(compiler)
                        || compiler
                            .function_reference_sites
                            .has_single_scope_sites(body)
                        || (compiler.get_life_cycle_stage().is_normalized()
                            && compiler
                                .function_reference_sites
                                .has_cached_sites_naming_one_variable_each(body))))
                .then_some((fn_node, body, scope.get_parent(compiler).unwrap()))
            })
        } else {
            None
        };
        // A block scope nested in a function: what happens in it decides, with the scopes of the
        // body and of the function, whether the function is a clean leaf.
        let nested_fn_scope = if track_clean_leaves && !is_body_scope && !is_fn_scope {
            Self::function_scope_around(compiler, scope)
        } else {
            None
        };
        let mut nested_outer_dep = false;
        let nested_dirty = is_body_scope
            && scope
                .get_root_node(compiler)
                .get_parent(compiler)
                .is_some_and(|fn_node| self.nested_dirty_fns.swap_remove(&fn_node));
        let pending_for_fn = if is_fn_scope {
            self.pending_leaf
                .take()
                .filter(|p| p.clean && p.fn_node == scope.get_root_node(compiler))
        } else {
            if is_body_scope {
                self.pending_leaf = None;
            }
            None
        };
        let mut had_outer_dep = false;

        let may_be_a_parameter_modified_via_arguments =
            self.vars_in_this_scope_may_be_modified_using_arguments(compiler, scope, reference_map);
        let mut vars = std::mem::take(&mut self.scope_vars);
        scope.collect_declared_vars(compiler, &mut vars);
        let experts_start = self.experts.len();
        let retry_handlers_before = self.var_to_alias_retry_handlers_map.len();
        let mut pushed_retry_handler = false;
        // Rust-only (performance divergence): room for an analysis per var of the scope, so that
        // the tables are not copied each time they double in a large (global) scope; only
        // capacity changes.
        self.current_scope_handled_var_analyses_map
            .reserve(vars.len());
        for &v in &vars {
            if track_checked_decls
                && !self.current_scope_did_inline
                && !self.exit_report.flag_sensitive
                && let Some(name_node) = v.get_node(compiler)
                && !name_node
                    .get_parent(compiler)
                    .is_some_and(|p| p.is_param_list(compiler))
            {
                if self.checked_decls_scratch.len() < 64 {
                    self.checked_decls_scratch
                        .push((name_node, v.is_declared_or_inferred_const(compiler)));
                } else {
                    self.exit_report.flag_sensitive = true;
                    self.checked_decls_scratch.clear();
                }
            }
            let refs_opt = reference_map.get_references(v);
            if !nested_outer_dep
                && let Some(fn_scope) = nested_fn_scope
                && let Some(refs) = refs_opt
                && Self::has_name_assignment_from_outside(compiler, scope, fn_scope, refs)
            {
                nested_outer_dep = true;
            }
            if !had_outer_dep {
                if let Some((_, _, fn_scope)) = track_body
                    && let Some(refs) = refs_opt
                    && Self::has_outer_name_assignment(compiler, scope, fn_scope, refs)
                {
                    had_outer_dep = true;
                } else if let Some(pending) = &pending_for_fn
                    && let Some(refs) = refs_opt
                    && Self::has_outer_name_assignment(compiler, pending.body_scope, scope, refs)
                {
                    had_outer_dep = true;
                }
            }
            let (expert_opt, analysis) = if let Some(fast_analysis) = self
                .try_fast_negative_analysis(
                    compiler,
                    v,
                    refs_opt,
                    may_be_a_parameter_modified_via_arguments,
                ) {
                if *SKIP_EXTERN_MODE == SkipExternMode::Verify
                    && self.should_skip_extern_or_exported(compiler, v)
                {
                    assert!(
                        matches!(fast_analysis, InlineVarAnalysis::NoInlineSelfOrAliases),
                        "CLOSURE_RS_INLINE_VARS_SKIP_EXTERN=verify: skipped var {} produced {:?} instead of NoInlineSelfOrAliases",
                        v.to_string(compiler),
                        fast_analysis
                    );
                }
                (None, fast_analysis)
            } else {
                if *SKIP_EXTERN_MODE == SkipExternMode::Verify
                    && self.should_skip_extern_or_exported(compiler, v)
                {
                    panic!(
                        "CLOSURE_RS_INLINE_VARS_SKIP_EXTERN=verify: skipped var {} reached StandardVarExpert",
                        v.to_string(compiler),
                    );
                }
                let reference_info = reference_map.shared_references(v);
                let expert = self.create_var_expert_checked(
                    compiler,
                    v,
                    reference_info.expect("refs_opt was Some"),
                    may_be_a_parameter_modified_via_arguments,
                );
                let analysis = self.analyze(compiler, expert);
                (Some(expert), analysis)
            };
            if *SKIP_EXTERN_MODE == SkipExternMode::Verify
                && self.verify_read_saturated.contains(&v)
            {
                assert!(
                    !analysis.should_inline() && !analysis.should_wait_for_aliased_var(),
                    "CLOSURE_RS_INLINE_VARS_SKIP_EXTERN=verify: read-saturated var {} produced {:?} instead of negative analysis",
                    v.to_string(compiler),
                    analysis
                );
            }
            if analysis.should_wait_for_aliased_var() {
                // We need to wait for the aliased variable to be handled.
                let retry_handler =
                    AliasInlineRetryHandler::new(v, expert_opt.expect("VarIsAlias has expert"));
                let aliased_var = analysis.get_aliased_var();
                if aliased_var.is_global(compiler) {
                    if let Some(frame) = self.global_fn_stack.last_mut() {
                        frame.dirty = true;
                    }
                    if let Some(frame) = &mut self.current_locals_only_script {
                        frame.dirty = true;
                    }
                }
                if let Some(fn_scope) = nested_fn_scope
                    && !Self::scope_is_in_function(
                        compiler,
                        aliased_var.get_scope(compiler),
                        fn_scope,
                    )
                {
                    nested_outer_dep = true;
                }
                if let Some((_, _, fn_scope)) = track_body {
                    let aliased_scope = aliased_var.get_scope(compiler);
                    if aliased_scope != scope && aliased_scope != fn_scope {
                        had_outer_dep = true;
                    }
                } else if let Some(pending) = &pending_for_fn {
                    let aliased_scope = aliased_var.get_scope(compiler);
                    if aliased_scope != pending.body_scope && aliased_scope != scope {
                        had_outer_dep = true;
                    }
                }
                let aliased_var_analysis = self
                    .current_scope_handled_var_analyses_map
                    .get(compiler, aliased_var);
                if let Some(aliased_var_analysis) = aliased_var_analysis {
                    // We've actually already completed the aliased Var
                    self.handle_aliased_var_completion(
                        compiler,
                        retry_handler,
                        aliased_var,
                        aliased_var_analysis,
                    );
                } else {
                    // wait for completion of the aliased Var
                    pushed_retry_handler = true;
                    self.var_to_alias_retry_handlers_map
                        .entry(VarKey::of(compiler, aliased_var))
                        .or_default()
                        .push(retry_handler);
                }
            } else {
                if analysis.should_inline() {
                    self.current_scope_did_inline = true;
                    analysis.perform_inline(compiler, &self.experts);
                }
                // Record the results for aliases we may find later
                self.current_scope_handled_var_analyses_map
                    .insert(v, analysis);
                // Retry any aliases we saw before handling this Var
                self.retry_aliases(compiler, v, analysis);
            }
        }
        self.scope_vars = vars;
        // Rust-only (performance divergence): if this scope neither registered a new waiting alias
        // nor retained any outer-scope alias handlers referencing newly created experts, release
        // this scope's temporary `StandardVarExpert`s immediately so `self.experts` stays L1-warm
        // and does not retain `Rc<ReferenceCollection>`s for tens of thousands of completed scopes.
        if !pushed_retry_handler
            && self.var_to_alias_retry_handlers_map.len() <= retry_handlers_before
        {
            self.experts.truncate(experts_start);
        }

        if let Some(fn_scope) = nested_fn_scope
            && (self.current_scope_did_inline || nested_outer_dep)
        {
            self.nested_dirty_fns
                .insert(fn_scope.get_root_node(compiler));
        }
        if let Some((fn_node, body, _)) = track_body {
            self.pending_leaf = Some(PendingLeafRecord {
                fn_node,
                body,
                body_scope: scope,
                clean: !self.current_scope_did_inline && !had_outer_dep && !nested_dirty,
            });
        } else if let Some(pending) = pending_for_fn
            && !self.current_scope_did_inline
            && !had_outer_dep
            && let Some(body_sites) = FunctionReferenceCache::sites(compiler, pending.body)
        {
            self.free_slots_scratch.clear();
            self.free_names_scratch.clear();
            for (idx, &first_name) in body_sites.first_names.iter().enumerate() {
                let resolved = pending.body_scope.get_var_of_node(compiler, first_name);
                // A name no scope from the body outwards declares may be a `let` or `const` of a
                // block in the body (unique in a normalized tree), which is no free name.
                let is_local_to_fn = match resolved {
                    Some(v) => {
                        let s = v.get_scope(compiler);
                        s == pending.body_scope || s == scope
                    }
                    None => {
                        body_sites.declares_in_nested_scopes
                            && body_sites.declares_slot(compiler, idx)
                    }
                };
                if !is_local_to_fn {
                    self.free_slots_scratch.push(idx as u32);
                    self.free_names_scratch.push(first_name);
                }
            }
            let free = if self.free_slots_scratch.is_empty() {
                None
            } else {
                Some(Arc::new(CleanLeafFreeSites {
                    first_names: self.free_names_scratch.as_slice().into(),
                    sites: body_sites.prune_to_slots(
                        &self.free_slots_scratch,
                        &mut self.prune_remap_scratch,
                        &mut self.prune_frames_scratch,
                        &mut self.prune_out_scratch,
                    ),
                }))
            };
            let fn_stamp = SyntacticScopeCache::subtree_stamp_with_flags(compiler, pending.fn_node);
            compiler
                .inline_vars_clean_cache
                .clean_leaves
                .insert(pending.fn_node, CleanLeafInlineEntry { fn_stamp, free });
        }
        if self.current_scope_did_inline {
            if let Some(frame) = self.global_fn_stack.last_mut() {
                frame.dirty = true;
            }
            if let Some(frame) = &mut self.current_locals_only_script {
                frame.dirty = true;
            }
            self.exit_report.changed = true;
        } else if self.use_cache && self.mode == Mode::LOCALS_ONLY {
            let fs = self.exit_report.flag_sensitive;
            if let Some(frame) = self.global_fn_stack.last_mut() {
                frame.merge_meta(fs, &self.checked_decls_scratch);
            } else if let Some(script_frame) = &mut self.current_locals_only_script {
                script_frame.merge_meta(fs, &self.checked_decls_scratch);
            }
        }
        let scope_root = scope.get_root_node(compiler);
        if let Some(frame) = self.global_fn_stack.pop_if(|f| f.node == scope_root)
            && self.use_cache
            && self.mode == Mode::LOCALS_ONLY
            && !frame.dirty
        {
            if let Some(script_frame) = &mut self.current_locals_only_script {
                script_frame.merge_meta(frame.flag_sensitive, &frame.decls);
            }
            InlineVarsCleanCache::keep_clean_global_fn(
                compiler,
                frame.node,
                frame.flag_sensitive,
                frame.decls.into_boxed_slice(),
            );
        }
    }

    /// Returns true for function scopes (the whole function, not the body), if the function uses
    /// `arguments` in some way other than a few that are known not to change the values of
    /// parameter variables.
    ///
    /// TODO(bradfordcsmith): In strict mode `arguments` is a copy of the parameters, so modifying
    /// it cannot change the parameters. Sloppy mode is now so rare, that we should probably just
    /// ignore the possibility of `arguments` being used to modify a parameter value. We ignore
    /// loose mode issues or simply don't support them ("with" for instance).
    // port: InlineVariables.InliningBehavior#varsInThisScopeMayBeModifiedUsingArguments
    fn vars_in_this_scope_may_be_modified_using_arguments(
        &self,
        compiler: &mut AbstractCompiler,
        scope: ScopeId,
        reference_map: &dyn ReferenceMap,
    ) -> bool {
        if scope.is_function_scope(compiler)
            && !scope.get_root_node(compiler).is_arrow_function(compiler)
        {
            let arguments = scope.get_arguments_var(compiler);
            if *SKIP_EXTERN_MODE == SkipExternMode::Verify
                && let Some(arg_var) = arguments
            {
                assert!(
                    !self.should_skip_extern_or_exported(compiler, arg_var),
                    "CLOSURE_RS_INLINE_VARS_SKIP_EXTERN=verify: implicit arguments var would be skipped"
                );
            }
            let refs = arguments.and_then(|arguments| reference_map.get_references(arguments));
            if let Some(refs) = refs
                && !refs.references.is_empty()
            {
                for r in &refs.references {
                    if !self.is_safe_use_of_arguments(compiler, r.get_node()) {
                        return true;
                    }
                }
            }
        }
        false
    }

    // port: InlineVariables.InliningBehavior#retryAliases
    fn retry_aliases(
        &mut self,
        compiler: &mut AbstractCompiler,
        aliased_var: VarId,
        aliased_var_analysis: InlineVarAnalysis,
    ) {
        if self.var_to_alias_retry_handlers_map.is_empty() {
            return;
        }
        let handlers = self
            .var_to_alias_retry_handlers_map
            .swap_remove(&VarKey::of(compiler, aliased_var))
            .unwrap_or_default();
        for alias_inline_retry_handler in handlers {
            self.handle_aliased_var_completion(
                compiler,
                alias_inline_retry_handler,
                aliased_var,
                aliased_var_analysis,
            );
        }
    }

    // port: InlineVariables.InliningBehavior.AliasInlineRetryHandler#handleAliasedVarCompletion
    fn handle_aliased_var_completion(
        &mut self,
        compiler: &mut AbstractCompiler,
        handler: AliasInlineRetryHandler,
        aliased_var: VarId,
        aliased_var_analyis: InlineVarAnalysis,
    ) {
        let new_analysis = self.reanalyze_after_aliased_var(
            compiler,
            handler.expert,
            aliased_var,
            aliased_var_analyis,
        );
        check_state!(
            !new_analysis.should_wait_for_aliased_var(),
            "expert for %s asked to wait a second time",
            handler.v.to_string(compiler)
        );
        if new_analysis.should_inline() {
            self.current_scope_did_inline = true;
            new_analysis.perform_inline(compiler, &self.experts);
        }
        self.current_scope_handled_var_analyses_map
            .insert_from_retry(compiler, handler.v, new_analysis);
        self.retry_aliases(compiler, handler.v, new_analysis);
    }

    /// Called to conduct the initial analysis.
    // port: InlineVariables.VarExpert#analyze
    fn analyze(&mut self, compiler: &mut AbstractCompiler, expert: VarExpert) -> InlineVarAnalysis {
        let mut expert = self.experts[expert.0].borrow_mut();
        let analysis = expert.analyze(compiler);
        expert.report_alias_lookup(&mut self.exit_report);
        analysis
    }

    /// Called for a Var that is an alias after the original variable is handled.
    // port: InlineVariables.VarExpert#reanalyzeAfterAliasedVar
    fn reanalyze_after_aliased_var(
        &mut self,
        compiler: &mut AbstractCompiler,
        expert: VarExpert,
        aliased_var: VarId,
        aliased_var_analysis: InlineVarAnalysis,
    ) -> InlineVarAnalysis {
        let analysis = self.experts[expert.0]
            .borrow_mut()
            .reanalyze_after_aliased_var(
                compiler,
                aliased_var,
                aliased_var_analysis,
                &self.experts,
            );
        self.experts[expert.0]
            .borrow_mut()
            .report_alias_lookup(&mut self.exit_report);
        analysis
    }

    /// Rust-only (performance divergence): memoized `(is_exported, is_property_rename_function)`
    /// lookup shared by `try_fast_negative_analysis` and `create_var_expert`.
    #[inline]
    fn check_convention_export_and_prop_rename(
        &mut self,
        compiler: &AbstractCompiler,
        v: VarId,
    ) -> (bool, bool) {
        let is_local = v.is_local(compiler);
        let name_node = check_not_null!(v.get_name_node(compiler));
        if name_node.is_name(compiler) {
            let spelling = &v.var_data(compiler).name;
            if let Some(&bits) = self.name_convention_cache.get(spelling) {
                let exported = if self.export_tests_are_pure {
                    (bits & if is_local { 2 } else { 4 }) != 0
                } else {
                    compiler
                        .get_coding_convention()
                        .is_exported(spelling, is_local)
                };
                (exported, (bits & 1) != 0)
            } else {
                let cc = compiler.get_coding_convention();
                let prop_rename = cc.is_property_rename_function(compiler, name_node);
                let (exported, bits) = if self.export_tests_are_pure {
                    let exp_local = cc.is_exported(spelling, true);
                    let exp_global = cc.is_exported(spelling, false);
                    let b = u8::from(prop_rename)
                        | (u8::from(exp_local) << 1)
                        | (u8::from(exp_global) << 2);
                    (if is_local { exp_local } else { exp_global }, b)
                } else {
                    (cc.is_exported(spelling, is_local), u8::from(prop_rename))
                };
                self.name_convention_cache.insert(spelling.clone(), bits);
                (exported, prop_rename)
            }
        } else {
            let cc = compiler.get_coding_convention();
            (
                cc.is_exported(&v.var_data(compiler).name, is_local),
                cc.is_property_rename_function(compiler, name_node),
            )
        }
    }

    /// Rust-only (performance divergence): fast negative analysis on a borrowed
    /// `&ReferenceCollection` before cloning `Rc<ReferenceCollection>` or allocating a
    /// `StandardVarExpert`. Returns `Some(analysis)` only when `create_var_expert` + `analyze`
    /// produce an identical (or observationally equivalent) negative analysis with identical
    /// `exit_report` flags.
    fn try_fast_negative_analysis(
        &mut self,
        compiler: &AbstractCompiler,
        v: VarId,
        refs_opt: Option<&ReferenceCollection>,
        may_be_a_parameter_modified_via_arguments: bool,
    ) -> Option<InlineVarAnalysis> {
        let Some(refs) = refs_opt else {
            return Some(InlineVarAnalysis::NoInlineSelfOrAliases);
        };
        let is_const = v.is_declared_or_inferred_const(compiler);
        if !is_const && self.mode == Mode::CONSTANTS_ONLY {
            return Some(InlineVarAnalysis::NoInlineSelfOrAliases);
        }
        if v.is_extern(compiler) {
            return Some(InlineVarAnalysis::NoInlineSelfOrAliases);
        }
        let (is_exported, is_prop_rename) =
            self.check_convention_export_and_prop_rename(compiler, v);
        if is_exported {
            return Some(InlineVarAnalysis::NoInlineSelfOrAliases);
        }
        if is_prop_rename {
            return Some(InlineVarAnalysis::NoInlineSelfAliasesOk);
        }

        // Plain parameter or catch binding (mirrors `StandardVarExpert::analyze`).
        let first = refs.references[0].get_node();
        if first.is_name(compiler)
            && let Some(parent) = first.get_parent(compiler)
        {
            if parent.is_param_list(compiler) {
                if may_be_a_parameter_modified_via_arguments
                    || self.mode == Mode::CONSTANTS_ONLY
                    || refs.references[1..]
                        .iter()
                        .any(|r| r.is_lvalue(compiler) || r.is_initializing_declaration(compiler))
                {
                    return Some(InlineVarAnalysis::NoInlineSelfOrAliases);
                }
                return Some(InlineVarAnalysis::NoInlineSelfAliasesOk);
            }
            if parent.is_catch(compiler) {
                if may_be_a_parameter_modified_via_arguments
                    || self.mode == Mode::CONSTANTS_ONLY
                    || refs.references[1..]
                        .iter()
                        .any(|r| r.is_lvalue(compiler) || r.is_initializing_declaration(compiler))
                {
                    return Some(InlineVarAnalysis::NoInlineSelfOrAliases);
                }
                return None;
            }
        }

        if has_no_inline_annotation(compiler, v) {
            self.exit_report.flag_sensitive = true;
            if may_be_a_parameter_modified_via_arguments || self.mode == Mode::CONSTANTS_ONLY {
                return Some(InlineVarAnalysis::NoInlineSelfOrAliases);
            }
            return None;
        }

        if self.mode == Mode::CONSTANTS_ONLY {
            let init_val = refs
                .initializing_constant_index(compiler)
                .and_then(|i| refs.references[i].get_assigned_value(compiler));
            if !init_val.is_some_and(|val| NodeUtil::is_immutable_value(compiler, val)) {
                return Some(InlineVarAnalysis::NoInlineSelfOrAliases);
            }
            return None;
        }

        // `Mode::ALL`: >= 2 assignments can neither be inlined nor safely inline aliases.
        let has_multiple_assigns = refs
            .references
            .iter()
            .filter(|r| r.is_lvalue(compiler) || r.is_initializing_declaration(compiler))
            .nth(1)
            .is_some();
        if has_multiple_assigns {
            return Some(InlineVarAnalysis::NoInlineSelfOrAliases);
        }

        // `Mode::ALL`: single-reference var (zero reads, so nothing can alias it; not inlinable
        // unless it is an immutable constant or a `NAME` alias).
        if refs.references.len() == 1 {
            let init_val = refs.references[0].get_assigned_value(compiler);
            let could_be_alias = init_val.is_some_and(|val| val.is_name(compiler));
            let could_be_const_imm =
                is_const && init_val.is_some_and(|val| NodeUtil::is_immutable_value(compiler, val));
            if !could_be_alias && !could_be_const_imm {
                return Some(InlineVarAnalysis::NoInlineSelfOrAliases);
            }
            return None;
        }

        // `Mode::ALL`: single initializing declaration of a non-immutable, non-`this`, non-`NAME`
        // value with >= 2 reads (or 1 read in a different basic block) can never be inlined. When
        // its declaration block dominates `v`'s entire hoist scope (global root or top-level of a
        // function/IIFE), `is_well_defined_assigned_once` is guaranteed true (so aliases are safe
        // unless `may_be_a_parameter_modified_via_arguments`).
        let r0 = &refs.references[0];
        if r0.is_initializing_declaration(compiler)
            && let Some(val) = r0.get_assigned_value(compiler)
            && !val.is_name(compiler)
            && !val.is_this(compiler)
            && !NodeUtil::is_immutable_value(compiler, val)
        {
            let num_reads = refs.references.len() - 1;
            let cannot_single_inline = num_reads >= 2
                || !same_basic_block(r0.get_basic_block(), refs.references[1].get_basic_block());
            if cannot_single_inline {
                if may_be_a_parameter_modified_via_arguments {
                    return Some(InlineVarAnalysis::NoInlineSelfOrAliases);
                }
                if let Some(b0) = r0.get_basic_block() {
                    let well_defined_assigned_once = b0.get_parent().is_none()
                        || (b0.is_function()
                            && v.get_scope(compiler)
                                .get_closest_hoist_scope(compiler)
                                .is_some_and(|hs| b0.get_root() == hs.get_root_node(compiler)));
                    if well_defined_assigned_once {
                        return Some(InlineVarAnalysis::NoInlineSelfAliasesOk);
                    }
                }
            }
        }

        None
    }

    /// Creates a `StandardVarExpert` after `try_fast_negative_analysis` has already verified
    /// non-extern, non-exported, non-property-rename, and mode compatibility.
    // port: InlineVariables.InliningBehavior#createVarExpert
    fn create_var_expert_checked(
        &mut self,
        compiler: &mut AbstractCompiler,
        v: VarId,
        reference_info: Rc<ReferenceCollection>,
        may_be_a_parameter_modified_via_arguments: bool,
    ) -> VarExpert {
        let init_data = VarExpertInitData {
            v,
            reference_info,
            is_declared_or_inferred_constant: v.is_declared_or_inferred_const(compiler),
            may_be_a_parameter_modified_via_arguments,
        };

        let index = self.experts.len();
        self.experts.push(RefCell::new(StandardVarExpert::new(
            init_data, self.mode, index,
        )));
        VarExpert(index)
    }

    /// True if `arguments_node` is a use of `arguments` we know won't modify any parameter
    /// values.
    ///
    /// In sloppy mode it is possible to change the value of a function parameter by assigning to
    /// the corresponding entry in `arguments`.
    ///
    /// This method checks for just a few common uses that are known to be safe. However, we may
    /// soon remove this check entirely because unsafe uses aren't worth worrying about. See the
    /// comment on `vars_in_this_scope_may_be_modified_using_arguments`.
    // port: InlineVariables.InliningBehavior#isSafeUseOfArguments
    fn is_safe_use_of_arguments(&self, ast: &Ast, arguments_node: NodeId) -> bool {
        check_argument!(arguments_node.matches_name(ast, "arguments"));
        // `arguments[i]` that is only read, not assigned
        // or `fn.apply(thisArg, arguments)`
        self.is_target_of_property_read(ast, arguments_node)
            || self.is_second_argument_to_dot_apply_method(ast, arguments_node)
    }

    /// True if `n` is the object in a property access expression (`obj[prop]` or `obj.prop` or
    /// an optional chain version of one of those) and the property is only being read, not
    /// modified.
    // port: InlineVariables.InliningBehavior#isTargetOfPropertyRead
    fn is_target_of_property_read(&self, ast: &Ast, n: NodeId) -> bool {
        let get_node = n.get_parent(ast);
        n.is_first_child_of(ast, get_node)
            && NodeUtil::is_normal_or_opt_chain_get(ast, get_node.unwrap())
            && !NodeUtil::is_l_value(ast, get_node.unwrap())
    }

    /// True if `n` is being used in a call like this: `fn.apply(thisArg, n)`.
    // port: InlineVariables.InliningBehavior#isSecondArgumentToDotApplyMethod
    fn is_second_argument_to_dot_apply_method(&self, ast: &Ast, n: NodeId) -> bool {
        let call_node = n.get_parent(ast).unwrap();
        if NodeUtil::is_normal_or_opt_chain_call(ast, call_node) {
            let callee_node = call_node.get_first_child(ast).unwrap();
            if NodeUtil::is_normal_or_opt_chain_get_prop(ast, callee_node)
                && callee_node.get_string_ref(ast) == "apply"
            {
                let this_arg_node = callee_node.get_next(ast);
                if let Some(this_arg_node) = this_arg_node {
                    return this_arg_node.get_next(ast) == Some(n);
                }
            }
        }
        false
    }

    /// Do the actual work of inlining a single declaration into a single reference.
    // port: InlineVariables.InliningBehavior#inline
    fn inline(compiler: &mut AbstractCompiler, decl: &Reference, init: &Reference, r: &Reference) {
        let value = init.get_assigned_value(compiler);
        check_state!(value.is_some());
        let value = value.unwrap();
        // Check for function declarations before the value is moved in the AST.
        let is_function_declaration = NodeUtil::is_function_declaration(compiler, value);
        if is_function_declaration {
            // We're inlining this function declaration because there was only one reference to
            // it, probably the rhs of an assignment statement. Since we're eliminating the only
            // reference, we can get rid of it. See b/277538101.
            let func_name = value.get_first_child(compiler);
            let func_name = check_not_null!(func_name);
            check_state!(func_name.is_name(compiler));
            func_name.set_string(compiler, "");

            // In addition to changing the containing scope, inlining function declarations also
            // changes the function name scope from the containing scope to the inner scope.
            compiler.report_change_to_change_scope(value);
            compiler.report_change_to_enclosing_scope(value.get_parent(compiler).unwrap());
        }
        let detached = value.detach(compiler);
        Self::inline_value(compiler, r.get_node(), detached);
        if !std::ptr::eq(decl, init) {
            let express_root = init.get_grandparent(compiler).unwrap();
            check_state!(express_root.is_expr_result(compiler));
            let express_root_parent = express_root.get_parent(compiler).unwrap();
            NodeUtil::remove_child(compiler, express_root_parent, express_root);
        }
        // Function declarations have already been removed.
        if !is_function_declaration {
            Self::remove_declaration(compiler, decl);
        }
    }

    /// Inline an immutable variable into all of its references.
    // port: InlineVariables.InliningBehavior#inlineWellDefinedVariable
    fn inline_well_defined_variable(
        compiler: &mut AbstractCompiler,
        v: VarId,
        value: Option<NodeId>,
        ref_set: &[Reference],
    ) {
        for r in ref_set {
            if Some(r.get_node()) == v.get_name_node(compiler) {
                Self::remove_declaration(compiler, r);
            } else if r.is_simple_assignment_to_name(compiler) {
                // This is the initialization.
                //
                // Replace the entire assignment with just the value, and use the original value
                // node in case it contains references to variables that still require inlining.
                let parent = r.get_parent(compiler);
                let detached = check_not_null!(value).detach(compiler);
                Self::inline_value(compiler, parent, detached);
            } else {
                let cloned_value = check_not_null!(value).clone_tree(compiler);
                NodeUtil::mark_new_scopes_changed(compiler, cloned_value);
                Self::inline_value(compiler, r.get_node(), cloned_value);
            }
        }
    }

    /// Remove the given VAR declaration.
    // port: InlineVariables.InliningBehavior#removeDeclaration
    fn remove_declaration(compiler: &mut AbstractCompiler, decl: &Reference) {
        let var_node = decl.get_parent(compiler);
        check_state!(
            NodeUtil::is_name_declaration(compiler, Some(var_node)),
            "%s",
            var_node.to_string(compiler)
        );
        let grandparent = decl.get_grandparent(compiler);

        compiler.report_change_to_enclosing_scope(decl.get_node());
        decl.get_node().detach(compiler);
        // Remove var node if empty
        if !var_node.has_children(compiler) {
            NodeUtil::remove_child(compiler, grandparent.unwrap(), var_node);
        }
    }

    // port: InlineVariables.InliningBehavior#inlineValue
    fn inline_value(compiler: &mut AbstractCompiler, to_remove: NodeId, to_insert: NodeId) {
        compiler.report_change_to_enclosing_scope(to_remove);

        // Help type-based optimizations by propagating more specific types from type assertions
        if to_remove.has_color(compiler) && to_remove.is_color_from_type_cast(compiler) {
            let color = to_remove.get_color(compiler);
            to_insert.set_color(compiler, color);
            to_insert.set_color_from_type_cast(compiler);
        }
        to_remove.replace_with(compiler, to_insert);
        NodeUtil::mark_functions_deleted(compiler, to_remove);
    }

    /// Returns true if the provided reference and declaration can be safely inlined according to
    /// our criteria
    // port: InlineVariables.InliningBehavior#canInline
    fn can_inline(
        compiler: &mut AbstractCompiler,
        declaration: &Reference,
        initialization: &Reference,
        reference: &Reference,
        init_value: Option<NodeId>,
        flag_sensitive: &mut bool,
    ) -> bool {
        // If the value is read more than once, skip it.
        // VAR declarations and EXPR_RESULT don't need the value, but other
        // ASSIGN expressions parents do.
        if !std::ptr::eq(declaration, initialization)
            && !initialization
                .get_grandparent(compiler)
                .unwrap()
                .is_expr_result(compiler)
        {
            return false;
        }

        // Be very conservative and do not cross control structures or scope boundaries
        if !same_basic_block(
            declaration.get_basic_block(),
            initialization.get_basic_block(),
        ) || !same_basic_block(declaration.get_basic_block(), reference.get_basic_block())
        {
            return false;
        }

        // Do not inline into a call node. This would change
        // the context in which it was being called. For example,
        //   var a = b.c;
        //   a();
        // should not be inlined, because it calls a in the context of b
        // rather than the context of the window.
        //   var a = b.c;
        //   f(a)
        // is OK.
        check_state!(init_value.is_some());
        let init_value = init_value.unwrap();
        if init_value.is_get_prop(compiler)
            && reference.get_parent(compiler).is_call(compiler)
            && reference.get_parent(compiler).get_first_child(compiler)
                == Some(reference.get_node())
        {
            return false;
        }

        if init_value.is_function(compiler) {
            let call_node = reference.get_parent(compiler);
            if reference.get_parent(compiler).is_call(compiler) {
                let convention = compiler.get_coding_convention();
                // Bug 2388531: Don't inline subclass definitions into class defining
                // calls as this confused class removing logic.
                let relationship = convention.get_classes_defined_by_call(compiler, call_node);
                if relationship.is_some() {
                    return false;
                }

                // issue 668: Don't inline singleton getter methods
                // calls as this confused class removing logic.
                if convention
                    .get_singleton_getter_class_name(compiler, call_node)
                    .is_some()
                {
                    return false;
                }
            }
        }

        if initialization.get_scope() != declaration.get_scope()
            || !initialization
                .get_scope()
                .unwrap()
                .contains(compiler, reference.get_scope().unwrap())
        {
            return false;
        }

        if Self::can_move_aggressively(compiler, init_value) {
            return true;
        }
        *flag_sensitive = true;
        Self::can_move_moderately(compiler, initialization, reference)
    }

    /// If the value is a literal, we can cross more boundaries to inline it.
    // port: InlineVariables.InliningBehavior#canMoveAggressively
    fn can_move_aggressively(ast: &Ast, value: NodeId) -> bool {
        // Function expressions and other mutable objects can move within
        // the same basic block.
        NodeUtil::is_literal_value(ast, value, true) || value.is_function(ast)
    }

    /// Maximum number of AST steps LocalVarMotion will traverse before giving up. Prevents
    /// quadratic traversal in large monolithic scopes with many definitions.
    ///
    /// 5000 steps is large enough to span massive side-effect-free AST structures like protobuf
    /// descriptor arrays without regressing code size, while bounding worst-case traversal time in
    /// huge monolithic scopes to fractions of a second.
    // port: InlineVariables.InliningBehavior#MAX_MODERATE_MOTION_STEPS
    const MAX_MODERATE_MOTION_STEPS: i32 = 5000;

    /// If the value of a variable is not constant, then it may read or modify state. Therefore it
    /// cannot be moved past anything else that may modify the value being read or read values
    /// that are modified.
    // port: InlineVariables.InliningBehavior#canMoveModerately
    fn can_move_moderately(
        compiler: &mut AbstractCompiler,
        initialization: &Reference,
        reference: &Reference,
    ) -> bool {
        // Check if declaration can be inlined without passing
        // any side-effect causing nodes.
        // Rust-only (performance divergence): see `MotionMemo`.
        let memo = (*MOTION_MEMO_MODE).and_then(|verify| {
            if !*INLINE_VARS_CACHE_ENABLED {
                return None;
            }
            let parent = initialization.get_parent(compiler);
            let statement = if parent.is_assign(compiler) {
                initialization.get_grandparent(compiler)?
            } else {
                parent
            };
            statement
                .get_parent(compiler)?
                .is_script(compiler)
                .then_some((statement, verify))
        });
        let key = (initialization.get_node(), reference.get_node());
        let mut current = false;
        if let Some((_, verify)) = memo
            && let Some(kept) = compiler.inline_vars_clean_cache.motion_memos.remove(&key)
        {
            current = kept.is_current(compiler, reference.get_node());
            if current {
                compiler
                    .inline_vars_clean_cache
                    .motion_memos
                    .insert(key, kept);
                if !verify {
                    return false;
                }
            }
        }
        let (moved, furthest, stop) = Self::walk_moderately(compiler, initialization, reference);
        assert!(
            !(current && moved),
            "InlineVariables: a kept failed motion walk succeeds"
        );
        if !moved
            && !current
            && let Some((statement, _)) = memo
            && let Some(kept) = MotionMemo::record(compiler, statement, furthest, stop)
        {
            compiler
                .inline_vars_clean_cache
                .motion_memos
                .insert(key, kept);
        }
        moved
    }

    /// The walk of `can_move_moderately`: whether it reached the reference, the furthest node it
    /// read and how it ended.
    fn walk_moderately(
        compiler: &mut AbstractCompiler,
        initialization: &Reference,
        reference: &Reference,
    ) -> (bool, NodeId, MotionStop) {
        let ast_analyzer = compiler.get_ast_analyzer();
        Self::walk_moderately_in(
            compiler,
            ast_analyzer,
            initialization.get_node(),
            reference.get_node(),
        )
    }

    /// `walk_moderately` for the NAMEs of the two references, with the compiler's `AstAnalyzer`,
    /// on whatever holds the AST.
    fn walk_moderately_in<C: AstAnalyzerContext + ?Sized>(
        cx: &mut C,
        ast_analyzer: AstAnalyzer,
        name: NodeId,
        target_name: NodeId,
    ) -> (bool, NodeId, MotionStop) {
        let ast = cx.get_ast();
        let parent = name.get_parent(ast).unwrap();
        let mut it = if NodeUtil::is_name_declaration(ast, Some(parent)) {
            let var = parent; // VAR/LET/CONST
            let block = var.get_parent(ast).unwrap(); // VAR/LET/CONST container
            LocalVarMotion::for_var_in(cx, ast_analyzer, name, var, block)
        } else if parent.is_assign(ast) {
            let assign = parent; // ASSIGN
            let expr = assign.get_parent(ast).unwrap(); // EXPR_RESULT
            check_state!(expr.is_expr_result(ast));
            let block = expr.get_parent(ast).unwrap(); // EXPR container
            LocalVarMotion::for_assign_in(cx, ast_analyzer, name, assign, expr, block)
        } else {
            panic!(
                "Unexpected initialization parent\n{}",
                parent.to_string_tree(ast)
            );
        };
        let mut steps = 0;
        while it.has_next() {
            let cur_node = it.next(cx);
            if cur_node == Some(target_name) {
                return (true, target_name, MotionStop::Blocked);
            }
            steps += 1;
            if steps > Self::MAX_MODERATE_MOTION_STEPS {
                return (false, it.furthest_node(), MotionStop::StepLimit);
            }
        }
        let stop = if it.traversal_exhausted(cx.get_ast()) {
            MotionStop::Exhausted
        } else {
            MotionStop::Blocked
        };
        (false, it.furthest_node(), stop)
    }

    /// Rust-only (performance divergence): what `can_inline` answers after its cheap refusals, for
    /// a screen that has the `Ast` alone (`reference_collector::leaf_screen`): whether `value`,
    /// which the declaration or assignment of `name` gives a variable, may move to its single read
    /// `read`. The scopes `can_inline` compares can only refuse more. `ast_analyzer` is one that
    /// asks for no `JSType` (`ast_analyzer_without_types`).
    pub(crate) fn may_move_to_read(
        ast: &Ast,
        ast_analyzer: &AstAnalyzer,
        value: NodeId,
        name: NodeId,
        read: NodeId,
    ) -> bool {
        Self::can_move_aggressively(ast, value)
            || Self::walk_moderately_in(
                &mut TypedAstAnalyzerContext {
                    ast,
                    type_registry: None,
                },
                ast_analyzer.clone(),
                name,
                read,
            )
            .0
    }

    /// The compiler's `AstAnalyzer` when it asks for no `JSType`: when it does not use types, or
    /// the tree has none (they are colors after the checks, or were never made).
    pub(crate) fn ast_analyzer_without_types(compiler: &AbstractCompiler) -> Option<AstAnalyzer> {
        let ast_analyzer = compiler.get_ast_analyzer();
        (!ast_analyzer.uses_types_for_local_optimization()
            || compiler.has_optimization_colors()
            || !compiler.has_type_checking_run())
        .then_some(ast_analyzer)
    }

    /// Returns true if the reference is a normal VAR or FUNCTION declaration.
    // port: InlineVariables.InliningBehavior#isValidDeclaration
    fn is_valid_declaration(ast: &Ast, declaration: &Reference) -> bool {
        (NodeUtil::is_name_declaration(ast, Some(declaration.get_parent(ast)))
            && !NodeUtil::is_loop_structure(ast, declaration.get_grandparent(ast).unwrap()))
            || NodeUtil::is_function_declaration(ast, declaration.get_parent(ast))
    }

    /// Returns whether there is a initial value.
    // port: InlineVariables.InliningBehavior#isValidInitialization
    fn is_valid_initialization(ast: &Ast, initialization: Option<&Reference>) -> bool {
        let Some(initialization) = initialization else {
            return false;
        };
        if initialization.is_declaration(ast) {
            // The reference is a FUNCTION declaration or normal VAR declaration
            // with a value.
            if !NodeUtil::is_function_declaration(ast, initialization.get_parent(ast))
                && !initialization.get_node().has_children(ast)
            {
                return false;
            }
        } else {
            let parent = initialization.get_parent(ast);
            check_state!(
                parent.is_assign(ast)
                    && parent.get_first_child(ast) == Some(initialization.get_node())
            );
        }

        true
    }

    /// Returns true if the reference is a candidate for inlining
    // port: InlineVariables.InliningBehavior#isValidReference
    fn is_valid_reference(ast: &Ast, reference: &Reference) -> bool {
        !reference.is_declaration(ast) && !reference.is_lvalue(ast)
    }
}

/// Most scopes complete every variable without looking up a previous analysis. Keep their
/// completions in order and index them only when an alias asks. A fresh Var for the same name
/// and scope root must find the same result, including a completion from a nested scope.
#[derive(Default)]
struct HandledVarAnalyses {
    scope_root: Option<NodeId>,
    has_other_scope_entries: bool,
    pending: Vec<(VarId, InlineVarAnalysis)>,
    indexed: LookupMap<VarKey, InlineVarAnalysis>,
}

impl HandledVarAnalyses {
    fn clear(&mut self) {
        self.scope_root = None;
        self.has_other_scope_entries = false;
        self.pending.clear();
        if !self.indexed.is_empty() {
            self.indexed.clear();
        }
    }

    #[inline]
    fn set_scope_root(&mut self, scope_root: NodeId) {
        self.scope_root = Some(scope_root);
    }

    /// Room for `vars` more analyses. Only reserves `pending` eagerly; `indexed` is reserved
    /// lazily in `get()` when a scope actually resolves an alias, avoiding allocating and clearing
    /// large hash tables on scopes with zero alias lookups.
    fn reserve(&mut self, vars: usize) {
        if self.pending.is_empty() && self.pending.capacity() < vars {
            self.pending = Vec::with_capacity(vars);
        } else {
            self.pending.reserve(vars);
        }
    }

    fn insert(&mut self, var: VarId, analysis: InlineVarAnalysis) {
        self.pending.push((var, analysis));
    }

    fn insert_from_retry(
        &mut self,
        compiler: &AbstractCompiler,
        var: VarId,
        analysis: InlineVarAnalysis,
    ) {
        if self.scope_root != Some(var.get_scope_root(compiler)) {
            self.has_other_scope_entries = true;
        }
        self.pending.push((var, analysis));
    }

    fn get(&mut self, compiler: &AbstractCompiler, var: VarId) -> Option<InlineVarAnalysis> {
        if !self.has_other_scope_entries
            && self
                .scope_root
                .is_some_and(|root| var.get_scope_root(compiler) != root)
        {
            return None;
        }
        if !self.pending.is_empty() {
            let need = self.pending.len();
            if self.indexed.is_empty() && self.indexed.capacity() < need {
                self.indexed = LookupMap::with_capacity(need);
            } else {
                self.indexed.reserve(need);
            }
            for (completed, analysis) in self.pending.drain(..) {
                self.indexed
                    .insert(VarKey::of(compiler, completed), analysis);
            }
        }
        self.indexed.get(&VarKey::of(compiler, var)).copied()
    }
}

/// A `Var` as a key of Java's `LinkedHashMap<Var, ..>` / `LinkedHashMultimap<Var, ..>`: `Var`
/// inherits `ScopedName#equals`/`hashCode` (the name and the scope root node).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct VarKey(JsString, NodeId);

impl VarKey {
    fn of(compiler: &AbstractCompiler, var: VarId) -> Self {
        VarKey(var.get_name(compiler), var.get_scope_root(compiler))
    }
}

/// Whether `n` is in the function `fn_node` (`CLOSURE_RS_HOISTED_HITS=verify`).
fn is_in_function(ast: &Ast, mut n: NodeId, fn_node: NodeId) -> bool {
    while n != fn_node {
        let Some(parent) = n.get_parent(ast) else {
            return false;
        };
        n = parent;
    }
    true
}

/// Java's `BasicBlock` identity comparison (`declaration.getBasicBlock() !=
/// initialization.getBasicBlock()`).
fn same_basic_block(a: Option<&Rc<BasicBlock>>, b: Option<&Rc<BasicBlock>>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => Rc::ptr_eq(a, b),
        (None, None) => true,
        _ => false,
    }
}

/// Used to initialize fields in a `StandardVarExpert` object.
struct VarExpertInitData {
    v: VarId,
    reference_info: Rc<ReferenceCollection>,
    is_declared_or_inferred_constant: bool,
    may_be_a_parameter_modified_via_arguments: bool,
}

/// Knows how to analyze a variable to determine whether it should be inlined, how to do the
/// inlining, and whether it's OK to inline aliases of the variable.
struct StandardVarExpert {
    v: VarId,
    reference_info: Rc<ReferenceCollection>,
    /// `referenceInfo.references.get(0)`, as an index into `reference_info.references`.
    declaration: usize,
    is_declared_or_inferred_constant: bool,
    may_be_a_parameter_modified_via_arguments: bool,

    is_never_assigned: InitiallyUnknown<bool>,
    is_well_defined: InitiallyUnknown<bool>,
    is_assigned_once_in_lifetime: InitiallyUnknown<bool>,
    is_referenced_weakly: InitiallyUnknown<bool>,
    is_well_defined_assigned_once: InitiallyUnknown<bool>,
    /// The initializing `Reference`, as an index into `reference_info.references`.
    initialization_reference: InitiallyUnknown<usize>,
    all_references_are_valid: InitiallyUnknown<bool>,

    /// Rust-only: the outer `InlineVariables#mode` and this expert's arena index.
    mode: Mode,
    index: usize,
    /// Rust-only (performance divergence): the depth of the scope declaring the variable the
    /// initial value names (0: none), when an analysis since the last report looked it up.
    alias_read_depth: Option<i32>,
    /// Rust-only (performance divergence): whether this expert consulted `canMoveModerately`
    /// (`SIDE_EFFECT_FLAGS`, `accessor_summary`) or observed `@noinline` (`JSDOC_INFO`).
    flag_sensitive: bool,
}

impl StandardVarExpert {
    // port: InlineVariables.InliningBehavior.StandardVarExpert#StandardVarExpert
    fn new(init_data: VarExpertInitData, mode: Mode, index: usize) -> Self {
        // `references.get(0)`: the first reference is the declaration.
        let _ = &init_data.reference_info.references[0];
        Self {
            v: init_data.v,
            reference_info: init_data.reference_info,
            declaration: 0,
            is_declared_or_inferred_constant: init_data.is_declared_or_inferred_constant,
            may_be_a_parameter_modified_via_arguments: init_data
                .may_be_a_parameter_modified_via_arguments,
            is_never_assigned: InitiallyUnknown::new(),
            is_well_defined: InitiallyUnknown::new(),
            is_assigned_once_in_lifetime: InitiallyUnknown::new(),
            is_referenced_weakly: InitiallyUnknown::new(),
            is_well_defined_assigned_once: InitiallyUnknown::new(),
            initialization_reference: InitiallyUnknown::new(),
            all_references_are_valid: InitiallyUnknown::new(),
            mode,
            index,
            alias_read_depth: None,
            flag_sensitive: false,
        }
    }

    /// Rust-only (performance divergence): adds the variable lookup and flag sensitivity of the
    /// last analyses to `report` (`Behavior::take_scope_exit_report`).
    fn report_alias_lookup(&mut self, report: &mut ScopeExitReport) {
        if let Some(depth) = self.alias_read_depth.take() {
            report.read_depth = Some(report.read_depth.map_or(depth, |d| d.min(depth)));
        }
        if self.flag_sensitive {
            report.flag_sensitive = true;
        }
    }

    fn note_alias_lookup(&mut self, initial_value_analysis: &InitialValueAnalysis) {
        if let Some(depth) = initial_value_analysis.read_depth {
            self.alias_read_depth = Some(self.alias_read_depth.map_or(depth, |d| d.min(depth)));
        }
    }

    fn references(&self) -> &[Reference] {
        &self.reference_info.references
    }

    /// The reference at `index` of the reference list (Java holds the `Reference` itself).
    fn reference(&self, index: usize) -> &Reference {
        &self.reference_info.references[index]
    }

    // port: InlineVariables.InliningBehavior.StandardVarExpert#isNeverAssigned
    fn is_never_assigned(&mut self, ast: &Ast) -> bool {
        if self.is_never_assigned.is_known() {
            self.is_never_assigned.get_known_value().unwrap()
        } else if self.initialization_reference.is_known_not_null()
            || self.is_assigned_once_in_lifetime.is_known_to_be(Some(true))
        {
            self.is_never_assigned
                .set_known_value_once(Some(false))
                .unwrap()
        } else {
            let value = self.reference_info.is_never_assigned(ast);
            self.is_never_assigned
                .set_known_value_once(Some(value))
                .unwrap()
        }
    }

    // port: InlineVariables.InliningBehavior.StandardVarExpert#isWellDefined
    fn is_well_defined(&mut self, ast: &Ast) -> bool {
        if self.is_well_defined.is_known() {
            self.is_well_defined.get_known_value().unwrap()
        } else {
            let value = self.reference_info.is_well_defined(ast);
            self.is_well_defined
                .set_known_value_once(Some(value))
                .unwrap()
        }
    }

    // port: InlineVariables.InliningBehavior.StandardVarExpert#isAssignedOnceInLifetime
    fn is_assigned_once_in_lifetime(&mut self, compiler: &mut AbstractCompiler) -> bool {
        if self.is_assigned_once_in_lifetime.is_known() {
            self.is_assigned_once_in_lifetime.get_known_value().unwrap()
        } else {
            let value = self.reference_info.is_assigned_once_in_lifetime(compiler);
            self.is_assigned_once_in_lifetime
                .set_known_value_once(Some(value))
                .unwrap()
        }
    }

    // port: InlineVariables.InliningBehavior.StandardVarExpert#isReferencedWeakly
    fn is_referenced_weakly(&mut self, ast: &Ast) -> bool {
        if self.is_referenced_weakly.is_known() {
            self.is_referenced_weakly.get_known_value().unwrap()
        } else {
            // A collected reference can be weak only at goog.weakUsage or goog$weakUsage.
            let value = (ast.has_seen_name(WatchedName::Goog)
                || ast.has_seen_name(WatchedName::GoogDollarPrefix))
                && self.reference_info.is_referenced_weakly(ast);
            self.is_referenced_weakly
                .set_known_value_once(Some(value))
                .unwrap()
        }
    }

    /// A more efficient way to ask if the variable is both well defined and assigned exactly
    /// once in its lifetime.
    // port: InlineVariables.InliningBehavior.StandardVarExpert#isWellDefinedAssignedOnce
    fn is_well_defined_assigned_once(&mut self, compiler: &mut AbstractCompiler) -> bool {
        if self.is_well_defined_assigned_once.is_known() {
            self.is_well_defined_assigned_once
                .get_known_value()
                .unwrap()
        } else {
            // Check first to see if either is already known to be false before calculating
            // anything.
            let value = !self.is_well_defined.is_known_to_be(Some(false))
                && !self.is_assigned_once_in_lifetime.is_known_to_be(Some(false))
                // isWellDefined is generally less expensive to calculate
                && self.is_well_defined(compiler)
                && self.is_assigned_once_in_lifetime(compiler);
            self.is_well_defined_assigned_once
                .set_known_value_once(Some(value))
                .unwrap()
        }
    }

    // port: InlineVariables.InliningBehavior.StandardVarExpert#getInitialization
    fn get_initialization(&mut self, ast: &Ast) -> Option<usize> {
        if self.initialization_reference.is_known() {
            self.initialization_reference.get_known_value()
        } else {
            let init_ref = if self.is_declared_or_inferred_constant {
                self.reference_info.initializing_constant_index(ast)
            } else {
                self.reference_info.initializing_reference_index(ast)
            };
            self.initialization_reference.set_known_value_once(init_ref)
        }
    }

    // port: InlineVariables.InliningBehavior.StandardVarExpert#hasValidDeclaration
    fn has_valid_declaration(&self, ast: &Ast) -> bool {
        InliningBehavior::is_valid_declaration(ast, self.reference(self.declaration))
    }

    // port: InlineVariables.InliningBehavior.StandardVarExpert#hasValidInitialization
    fn has_valid_initialization(&mut self, ast: &Ast) -> bool {
        let initialization = self.get_initialization(ast);
        InliningBehavior::is_valid_initialization(ast, initialization.map(|i| self.reference(i)))
    }

    // port: InlineVariables.InliningBehavior.StandardVarExpert#allReferencesAreValid
    fn all_references_are_valid(&mut self, ast: &Ast) -> bool {
        if self.all_references_are_valid.is_known() {
            self.all_references_are_valid.get_known_value().unwrap()
        } else {
            let has_valid_declaration = self.has_valid_declaration(ast);
            let has_valid_initialization = self.has_valid_initialization(ast);
            let never_assigned = self.is_never_assigned(ast);
            if has_valid_declaration && (has_valid_initialization || never_assigned) {
                let initialization = self.get_initialization(ast);
                let declaration = self.declaration;
                let has_invalid_reference = self.references().iter().enumerate().any(|(i, r)| {
                    i != declaration
                        && Some(i) != initialization
                        && !InliningBehavior::is_valid_reference(ast, r)
                });
                return self
                    .all_references_are_valid
                    .set_known_value_once(Some(!has_invalid_reference))
                    .unwrap();
            }
            self.all_references_are_valid
                .set_known_value_once(Some(false))
                .unwrap()
        }
    }

    // port: InlineVariables.InliningBehavior.StandardVarExpert#analyze
    fn analyze(&mut self, compiler: &mut AbstractCompiler) -> InlineVarAnalysis {
        let first = self.reference(self.declaration).get_node();
        if first.is_name(compiler)
            && first
                .get_parent(compiler)
                .is_some_and(|parent| parent.is_param_list(compiler) || parent.is_catch(compiler))
        {
            // A plain parameter or catch binding initializes the name without a value expression.
            // An alias still checks assignment and use of arguments on demand.
            return self.get_negative_inline_var_analysis();
        }
        if has_no_inline_annotation(compiler, self.v) {
            self.flag_sensitive = true;
            return self.get_negative_inline_var_analysis();
        }
        if self.is_referenced_weakly(compiler) {
            return self.get_negative_inline_var_analysis();
        }
        let initialization = self.get_initialization(compiler);
        let init_value =
            initialization.and_then(|i| self.reference(i).get_assigned_value(compiler));
        let mut initial_value_analysis = InitialValueAnalysis::new(init_value);

        if self.is_declared_or_inferred_constant
            && initial_value_analysis.is_immutable_value(compiler)
            // isAssignedOnceInLifetime() is much more expensive than the other checks
            && self.is_assigned_once_in_lifetime(compiler)
        {
            return self.create_inline_well_defined_var_analysis(init_value);
        }

        if self.mode == Mode::CONSTANTS_ONLY {
            // If we're in constants-only mode, don't run more aggressive
            // inlining heuristics. See InlineConstantsTest.
            return self.get_negative_inline_var_analysis();
        }

        // Rust-only (performance divergence): a variable with >= 2 assignments (or a non-constant
        // not-well-defined variable that cannot single-read inline) can never be inlined and is
        // never safe to inline aliases of, regardless of what happens to any aliased outer var.
        // Returning `NoInlineSelfOrAliases` directly avoids an outer-scope alias lookup that would
        // otherwise dirty enclosing `CleanSubtreeCache` frames and retain retry handlers until the
        // outer scope exits.
        if init_value.is_some_and(|val| val.is_name(compiler)) {
            let has_multiple_assigns = self
                .references()
                .iter()
                .filter(|r| r.is_lvalue(compiler) || r.is_initializing_declaration(compiler))
                .nth(1)
                .is_some();
            if has_multiple_assigns {
                return InlineVarAnalysis::NoInlineSelfOrAliases;
            }
            if !self.is_declared_or_inferred_constant
                && !self.is_well_defined(compiler)
                && let Some(init_idx) = initialization
            {
                let first_read = if init_idx == self.declaration { 1 } else { 2 };
                let num_reads = self.references().len().saturating_sub(first_read);
                if num_reads >= 2
                    || (num_reads == 1
                        && !same_basic_block(
                            self.reference(self.declaration).get_basic_block(),
                            self.reference(init_idx).get_basic_block(),
                        ))
                {
                    return InlineVarAnalysis::NoInlineSelfOrAliases;
                }
            }
        }

        let is_alias = initial_value_analysis.is_alias(compiler, self.v);
        self.note_alias_lookup(&initial_value_analysis);
        if is_alias {
            return InlineVarAnalysis::VarIsAlias {
                aliased_var: initial_value_analysis
                    .get_aliased_var(compiler, self.v)
                    .unwrap(),
            };
        }
        self.analyze_with_initial_value(
            compiler,
            initialization,
            init_value,
            &mut initial_value_analysis,
        )
    }

    // port: InlineVariables.InliningBehavior.StandardVarExpert#analyzeWithInitialValue
    fn analyze_with_initial_value(
        &mut self,
        compiler: &mut AbstractCompiler,
        initialization: Option<usize>,
        init_value: Option<NodeId>,
        initial_value_analysis: &mut InitialValueAnalysis,
    ) -> InlineVarAnalysis {
        let ref_count = self.references().len();

        // TODO(bradfordcsmith): We could remove the `refCount > 1` here, but:
        //  1. That will require some additional logic to handle stuff like named function
        //     expressions and avoiding the removal of side-effects.
        //  2. RemoveUnusedCode will remove those cases anyway.
        //  3. The unit tests will have to be more verbose to make sure stuff we don't want to be
        //  removed is used.
        if ref_count > 1 && self.all_references_are_valid(compiler) {
            if self.reference_info.is_never_assigned(compiler) {
                return InlineVarAnalysis::Positive {
                    expert: self.index,
                    inliner: Inliner::Undefined,
                };
            }
            // Rust-only (performance divergence): check the O(1) immutable/`this` value
            // predicate before walking all references in `is_well_defined` (which is pure and
            // only needed when the value is immutable or `this`).
            let is_immutable = initial_value_analysis.is_immutable_value(compiler);
            let is_this = !is_immutable && init_value.is_some_and(|v| v.is_this(compiler));
            if (is_immutable || is_this)
                && self.is_well_defined(compiler)
                && (is_immutable || !self.reference_info.is_this_rebound(compiler))
            {
                // if the variable is referenced more than once, we can only
                // inline it if it's immutable and never defined before referenced.
                return self.create_inline_well_defined_var_analysis(init_value);
            }

            let first_read_ref_index = if Some(self.declaration) == initialization {
                1
            } else {
                2
            };
            let num_read_refs = ref_count - first_read_ref_index;
            if num_read_refs == 0 {
                // The only reference is the initialization.
                // Remove the assignment and the variable declaration.
                return self.create_inline_well_defined_var_analysis(init_value);
            }

            if num_read_refs == 1 {
                // The variable is likely only read once, so we can try some more complex inlining
                // heuristics.
                let single_read_reference = first_read_ref_index;
                let initialization = check_not_null!(initialization);
                let mut flag_sensitive = self.flag_sensitive;
                let can_inline = InliningBehavior::can_inline(
                    compiler,
                    self.reference(self.declaration),
                    self.reference(initialization),
                    self.reference(single_read_reference),
                    init_value,
                    &mut flag_sensitive,
                );
                self.flag_sensitive = flag_sensitive;
                if can_inline {
                    // A custom inline method is needed for this case.
                    return InlineVarAnalysis::Positive {
                        expert: self.index,
                        inliner: Inliner::Inline {
                            declaration: self.declaration,
                            initialization,
                            single_read_reference,
                        },
                    };
                }
            }
        }

        self.get_negative_inline_var_analysis()
    }

    // port: InlineVariables.InliningBehavior.StandardVarExpert#getNegativeInlineVarAnalysis
    fn get_negative_inline_var_analysis(&self) -> InlineVarAnalysis {
        // If we already know whether it is safe to inline aliases of this variable,
        // use canonical analysis values to save on memory space.
        if self.may_be_a_parameter_modified_via_arguments
            || self.mode == Mode::CONSTANTS_ONLY
            || self
                .is_well_defined_assigned_once
                .is_known_to_be(Some(false))
        {
            return InlineVarAnalysis::NoInlineSelfOrAliases;
        }
        if self
            .is_well_defined_assigned_once
            .is_known_to_be(Some(true))
        {
            return InlineVarAnalysis::NoInlineSelfAliasesOk;
        }

        // Delay calculating safety until we're actually asked.
        InlineVarAnalysis::DelayedNegative { expert: self.index }
    }

    // port: InlineVariables.InliningBehavior.StandardVarExpert#createInlineWellDefinedVarAnalysis
    fn create_inline_well_defined_var_analysis(
        &self,
        init_value: Option<NodeId>,
    ) -> InlineVarAnalysis {
        InlineVarAnalysis::Positive {
            expert: self.index,
            inliner: Inliner::WellDefinedVariable { init_value },
        }
    }

    // port: InlineVariables.InliningBehavior.StandardVarExpert#reanalyzeAfterAliasedVar
    fn reanalyze_after_aliased_var(
        &mut self,
        compiler: &mut AbstractCompiler,
        aliased_var: VarId,
        aliased_var_analysis: InlineVarAnalysis,
        experts: &[RefCell<StandardVarExpert>],
    ) -> InlineVarAnalysis {
        let initialization = self.get_initialization(compiler);
        let init_value =
            initialization.and_then(|i| self.reference(i).get_assigned_value(compiler));
        let mut initial_value_analysis = InitialValueAnalysis::new(init_value);

        if self.is_declared_or_inferred_constant
            && initial_value_analysis.is_immutable_value(compiler)
            // isAssignedOnceInLifetime() is much more expensive than the other checks
            && self.is_assigned_once_in_lifetime(compiler)
        {
            return self.create_inline_well_defined_var_analysis(init_value);
        }

        let is_alias = initial_value_analysis.is_alias(compiler, self.v);
        self.note_alias_lookup(&initial_value_analysis);
        if is_alias
            && initial_value_analysis
                .get_aliased_var(compiler, self.v)
                .is_some_and(|other| aliased_var.equals(compiler, other))
            && aliased_var_analysis.is_safe_to_inline_aliases(compiler, experts)
            && self.is_well_defined_assigned_once(compiler)
        {
            // The variable we aliased couldn't be inlined itself, or it was an alias for another
            // variable that got inlined in its place.
            // However, it is safe to inline the name assigned to this variable now.
            return self.create_inline_well_defined_var_analysis(init_value);
        }
        self.analyze_with_initial_value(
            compiler,
            initialization,
            init_value,
            &mut initial_value_analysis,
        )
    }

    /// Runs the `Runnable` of a `PositiveInlineVarAnalysis` created by this expert.
    // port: InlineVariables.InliningBehavior.StandardVarExpert#analyzeWithInitialValue (lambda)
    // port: InlineVariables.InliningBehavior.StandardVarExpert#createInlineWellDefinedVarAnalysis (lambda)
    fn run_inliner(&self, compiler: &mut AbstractCompiler, inliner: Inliner) {
        match inliner {
            Inliner::Undefined => {
                // Create a new `undefined` node to inline for a variable that is never
                // initialized.
                let src_location = self.reference(self.declaration).get_node();
                let undefined_node = NodeUtil::new_undefined_node(compiler, Some(src_location));
                InliningBehavior::inline_well_defined_variable(
                    compiler,
                    self.v,
                    Some(undefined_node),
                    self.references(),
                );
            }
            Inliner::WellDefinedVariable { init_value } => {
                InliningBehavior::inline_well_defined_variable(
                    compiler,
                    self.v,
                    init_value,
                    self.references(),
                );
            }
            Inliner::Inline {
                declaration,
                initialization,
                single_read_reference,
            } => InliningBehavior::inline(
                compiler,
                self.reference(declaration),
                self.reference(initialization),
                self.reference(single_read_reference),
            ),
        }
    }
}

/// Information about a value used to initialize a variable.
struct InitialValueAnalysis {
    value: Option<NodeId>,
    is_immutable_value: InitiallyUnknown<bool>,
    aliased_var: InitiallyUnknown<VarId>,
    /// Rust-only (performance divergence): the depth of the scope declaring the variable the
    /// value names, 0 when no scope does, once it was looked up (`Behavior::
    /// take_scope_exit_report`).
    read_depth: Option<i32>,
}

impl InitialValueAnalysis {
    // port: InlineVariables.InliningBehavior.StandardVarExpert.InitialValueAnalysis#InitialValueAnalysis
    fn new(value: Option<NodeId>) -> Self {
        Self {
            value,
            is_immutable_value: InitiallyUnknown::new(),
            aliased_var: InitiallyUnknown::new(),
            read_depth: None,
        }
    }

    // port: InlineVariables.InliningBehavior.StandardVarExpert.InitialValueAnalysis#isImmutableValue
    fn is_immutable_value(&mut self, ast: &Ast) -> bool {
        if self.is_immutable_value.is_known() {
            self.is_immutable_value.get_known_value().unwrap()
        } else {
            let value = self
                .value
                .is_some_and(|value| NodeUtil::is_immutable_value(ast, value));
            self.is_immutable_value
                .set_known_value_once(Some(value))
                .unwrap()
        }
    }

    /// `v` is the analyzed variable of the enclosing `StandardVarExpert`.
    // port: InlineVariables.InliningBehavior.StandardVarExpert.InitialValueAnalysis#isAlias
    fn is_alias(&mut self, compiler: &mut AbstractCompiler, v: VarId) -> bool {
        self.get_aliased_var(compiler, v).is_some()
    }

    // port: InlineVariables.InliningBehavior.StandardVarExpert.InitialValueAnalysis#getAliasedVar
    fn get_aliased_var(&mut self, compiler: &mut AbstractCompiler, v: VarId) -> Option<VarId> {
        if self.aliased_var.is_known() {
            self.aliased_var.get_known_value()
        } else {
            if let Some(value) = self.value
                && value.is_name(compiler)
            {
                let aliased_name = value.get_string(compiler);
                // Never consider this variable to be an alias of itself.
                let aliased = if aliased_name == v.get_name(compiler) {
                    None
                } else {
                    let aliased = v.get_scope(compiler).get_var(compiler, aliased_name);
                    self.read_depth =
                        Some(aliased.map_or(0, |a| a.get_scope(compiler).get_depth(compiler)));
                    aliased
                };
                return self.aliased_var.set_known_value_once(aliased);
            }
            self.aliased_var.set_known_value_once(None)
        }
    }
}

// port: InlineVariables#hasNoInlineAnnotation
fn has_no_inline_annotation(compiler: &AbstractCompiler, var: VarId) -> bool {
    let js_doc_info = var.get_jsdoc_info(compiler);
    js_doc_info.is_some_and(|info| info.is_no_inline())
}

/// Java's `InitiallyUnknown<T>`; the value is `@Nullable T`, so `None` is Java's `null`.
struct InitiallyUnknown<T> {
    is_known: bool,
    value: Option<T>,
}

impl<T: Clone + PartialEq> InitiallyUnknown<T> {
    fn new() -> Self {
        Self {
            is_known: false,
            value: None,
        }
    }

    // port: InlineVariables.InitiallyUnknown#isKnown
    fn is_known(&self) -> bool {
        self.is_known
    }

    // port: InlineVariables.InitiallyUnknown#isKnownNotNull
    fn is_known_not_null(&self) -> bool {
        self.is_known_not_to_be(None)
    }

    // port: InlineVariables.InitiallyUnknown#isKnownToBe
    fn is_known_to_be(&self, other: Option<T>) -> bool {
        self.is_known && self.value == other
    }

    // port: InlineVariables.InitiallyUnknown#isKnownNotToBe
    fn is_known_not_to_be(&self, other: Option<T>) -> bool {
        self.is_known && self.value != other
    }

    // port: InlineVariables.InitiallyUnknown#setKnownValueOnce
    fn set_known_value_once(&mut self, value: Option<T>) -> Option<T> {
        check_state!(!self.is_known, "already known");
        self.value = value.clone();
        self.is_known = true;
        value
    }

    // port: InlineVariables.InitiallyUnknown#getKnownValue
    fn get_known_value(&self) -> Option<T> {
        check_state!(self.is_known, "not yet known");
        self.value.clone()
    }
}
