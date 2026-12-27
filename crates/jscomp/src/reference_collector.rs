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
//   src/com/google/javascript/jscomp/ReferenceCollector.java.

//! Port of `ReferenceCollector.java`.

mod clean_subtree;
mod function_body;
mod leaf_screen;
mod tree_screen;

pub use leaf_screen::LeafScreen;

pub(crate) use clean_subtree::{CacheOf, CleanSubtreeCache as KeptCleanSubtrees};
use clean_subtree::{CleanSubtreeCache, Frame, FreeSites, FunctionFrame};
pub use function_body::VrcLeafDiag;
use function_body::{
    FREE_REF_LVALUE_BIT, PrecomputePlan, PrecomputedInferConstLeaf, PrecomputedVrcLeaf, SiteKind,
};
pub(crate) use function_body::{FunctionReferenceCache, Site, VRC_PARALLEL_LEAF_MODE};

use crate::abstract_compiler::AbstractCompiler;
use crate::basic_block::BasicBlock;
use crate::compiler_pass::CompilerPass;
use crate::node_traversal::{Callback, NodeTraversal, ScopedCallback};
use crate::node_util::NodeUtil;
use crate::parallel_parse::ParallelAnalysisMode;
use crate::reference::Reference;
use crate::reference_collection::ReferenceCollection;
use crate::reference_map::ReferenceMap;
use crate::scope::ScopeId;
use crate::scope_creator::ScopeCreator;
use crate::syntactic_scope_cache::SyntacticScopeCache;
use crate::var::VarId;
use closure_rhino::check_state;
use closure_rhino::fast_hash::{IndexMap, IndexSet, LookupMap, LookupSet};
use closure_rhino::js_string::JsString;
use closure_rhino::node::{Ast, NodeId};
use closure_rhino::token::Token;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::LazyLock;

/// Rust-only (performance divergence): whether `CleanSubtreeCache` is enabled (not `off`),
/// allowing `InlineVariables` to skip redundant legacy `clean_leaves` tracking.
pub(crate) fn clean_subtrees_enabled() -> bool {
    *clean_subtree::MODE != clean_subtree::Mode::Off
}

/// Rust-only: whether `CLOSURE_RS_CLEAN_SUBTREES=verify` is active.
pub(crate) fn clean_subtrees_verifying() -> bool {
    *clean_subtree::MODE == clean_subtree::Mode::Verify
}

// Diagnostic comparison with the full ReferenceCollector walk, like CLOSURE_RS_SCOPE_CACHE.
static REUSE_REFERENCE_SITES: LazyLock<bool> =
    LazyLock::new(|| std::env::var("CLOSURE_RS_REFERENCE_SITES").as_deref() != Ok("off"));

/// `CLOSURE_RS_DELEGATING_SITES=off`: a block holding functions, classes, catch clauses or
/// destructuring is collected by the ordinary visitor (`FunctionBodySites::collect_delegating`).
pub(super) static DELEGATING_SITES: LazyLock<bool> =
    LazyLock::new(|| std::env::var("CLOSURE_RS_DELEGATING_SITES").as_deref() != Ok("off"));

/// `CLOSURE_RS_REPLAY_JUMPS=off`: a function body whose names include a pending hoisted function is
/// collected by the ordinary visitor instead of `replay_body_sites_with_jumps`.
static REPLAY_JUMPS: LazyLock<bool> =
    LazyLock::new(|| std::env::var("CLOSURE_RS_REPLAY_JUMPS").as_deref() != Ok("off"));

/// `CLOSURE_RS_EXTERN_STUBS`: whether the scan that makes the summary of the externs without a
/// traversal (`try_verify_bundled_externs_refer_only_to_externs`) takes function stubs; `verify`
/// traverses the externs whenever it did and checks that the traversal makes the same summary.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ExternStubs {
    Off,
    On,
    Verify,
}

static EXTERN_STUBS: LazyLock<ExternStubs> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_EXTERN_STUBS").as_deref() {
            Ok("off") => ExternStubs::Off,
            Ok("verify") => ExternStubs::Verify,
            _ => ExternStubs::On,
        },
    );

/// A helper class for passes that want to access all information about where a variable is
/// referenced and declared at once and then make a decision as to how it should be handled,
/// possibly inlining, reordering, or generating warnings. Callers do this by providing
/// [`Behavior`] and then calling `process(Node, Node)`.
///
/// Java's inner `CollectorCallback` reads the outer instance's fields; here the traversal state
/// lives in [`CollectorCallback`] and the scope creator beside it, so a traversal can borrow
/// both (DESIGN §6: the compiler is not stored).
///
/// Rust-only (performance divergence): the collector is generic over its behavior `B` (Java: a
/// `Behavior` field), so that the per-node hooks a behavior does not override cost nothing.
pub struct ReferenceCollector<'a, B: Behavior> {
    callback: CollectorCallback<'a, B>,
    scope_creator: &'a mut dyn ScopeCreator,
}

/// Java's `Predicate<Var>`.
pub type VarFilter<'a> = Box<dyn Fn(&AbstractCompiler, VarId) -> bool + 'a>;

/// Rust-only (performance divergence): per-local-variable tracking state for `InferConsts`'s
/// zero-allocation leaf-function fast path.
struct InferConstLocal {
    decl_node: NodeId,
    decl_token: Token,
    assign_count: u8,
    assign_in_loop: bool,
    seen_first_ref: bool,
    first_is_init_decl: bool,
    init_block_depth: u32,
    init_block_id: u32,
    well_defined: bool,
}

const SLOT_UNASSIGNED: u32 = u32::MAX;

/// The fields of `ReferenceCollector` that its inner `CollectorCallback` reads and writes.
pub struct CollectorCallback<'a, B: Behavior> {
    /// Maps a given variable to a collection of references to that name. Note that Var objects
    /// are not stable across multiple traversals (unlike scope root or name). A scope-exit
    /// snapshot shares its collection until a later visit adds another reference.
    reference_map: IndexMap<VarId, Rc<ReferenceCollection>>,

    /// The stack of basic blocks and scopes the current traversal is in.
    block_stack: VecDeque<Rc<BasicBlock>>,

    /// Source of behavior at various points in the traversal.
    behavior: B,

    /// Only collect references for filtered variables.
    var_filter: VarFilter<'a>,

    /// If true, hoisted function declarations are traversed when the function is first
    /// referenced. If false, hoisted functions are traversed in statement order.
    collect_hoisted_functions_in_reference_order: bool,

    collected_hoisted_functions: IndexSet<NodeId>,

    narrow_scope: Option<ScopeId>,

    /// Internal users with a pure filter and no per-node hooks can replay plain blocks.
    reuse_sites: bool,

    /// Scratch for one single-scope body's current bindings and reference-map indices.
    body_bindings: Vec<BodyBinding>,
    /// Per spelling of a body replayed by `replay_scoped_body_sites`: whether its first site has
    /// been reached.
    body_names_seen: Vec<bool>,
    /// Scratch stack of nested empty block scopes lazily materialized during cached site replay.
    replay_scope_stack: Vec<(NodeId, Option<ScopeId>)>,
    /// Rust-only (performance divergence): active scope stack inside `replay_scoped_body_sites`.
    /// `EnterEmptyScope` frames stay deferred (materialized via `ScopeId::create_child_scope` on
    /// demand) until a `SiteKind::Delegate` or `SiteKind::EnterScope` requires pushing them onto
    /// `NodeTraversal`'s scope stack, avoiding `SyntacticScopeCreator` / `ScopeContext::of` calls.
    scoped_replay_scopes: Vec<ScopedReplayFrame>,
    /// Scratch stack of nested basic blocks lazily materialized during cached site replay.
    replay_block_stack: Vec<(NodeId, Option<Rc<BasicBlock>>)>,
    /// Scratch list of resolved `(slot, var, accepted, may_jump)` entries for leaf-function fast
    /// paths.
    free_vars_scratch: Vec<(u32, VarId, bool, bool)>,
    /// Rust-only (performance divergence): separate per-slot binding buffer for
    /// `emit_precomputed_vrc_or_infer_free_refs` so delegated VRC/InferConsts fast-skips inside
    /// `replay_scoped_body_sites` never clobber `self.body_bindings`.
    vrc_free_bindings: Vec<BodyBinding>,
    /// Scratch buffers for `InferConsts`'s zero-allocation leaf-function fast path.
    infer_locals: Vec<InferConstLocal>,
    infer_slot_to_local: Vec<u32>,
    infer_block_stack: Vec<(u32, bool)>,
    /// Rust-only (performance divergence): lazily computed set of hoisted function declaration
    /// names in the global scope so skipped top-level functions can check for pending hoisted
    /// jumps in O(1) per name (or zero cost when empty).
    hoisted_global_fn_names: Option<IndexSet<JsString>>,
    /// Rust-only (performance divergence): top-level statements (and global functions) already
    /// pre-verified to reference no non-deferrable global hoisted function, skipping per-node
    /// AST walks in `try_skip_top_level_statement` and `try_skip_global_function_if_no_pending_hoist`.
    prechecked_clean_stmts: Option<LookupSet<NodeId>>,

    /// Rust-only (performance divergence): pending hoisted functions found deferrable
    /// (`pending_hoisted_deferrable`) in this traversal.
    deferrable_hoisted: IndexSet<NodeId>,

    /// Rust-only (performance divergence): the pending hoisted functions that the last
    /// `try_skip_top_level_statement` / `try_skip_global_function_if_no_pending_hoist` deferred
    /// (named in the node it let skip), for `Behavior::verify_skip`.
    last_skip_deferred: Vec<NodeId>,

    /// Rust-only: the nodes a behavior chose to have traversed instead of skipped
    /// (`Behavior::verify_skip`), innermost last, until their visit.
    verify_regions: Vec<NodeId>,

    /// Rust-only (performance divergence): `process(externs, root)` may skip the externs (see
    /// `skip_externs_when_unread`).
    may_skip_externs: bool,
    /// Rust-only: the externs the current traversal skips.
    skipped_externs: Option<NodeId>,
    /// Rust-only (performance divergence): extern root and per-script skip sets when
    /// `skip_externs_when_unread()` cannot skip the whole externs root.
    externs_skip_root: Option<NodeId>,
    skippable_extern_scripts: Option<std::sync::Arc<IndexSet<NodeId>>>,
    conditional_extern_scripts: Option<std::sync::Arc<IndexMap<NodeId, Box<[JsString]>>>>,
    /// Rust-only: while non-pre-verified extern scripts are traversed to build an
    /// `ExternsReferenceSummary`, tracks per-script extern-only status.
    extern_scan: Option<ExternTraversalScan>,
    /// Rust-only (performance divergence): see `skip_bundled_extern_prefixes`.
    bundled_prefixes: BundledPrefixes,
    /// Rust-only (performance divergence): see `order_free_global_functions`.
    order_free_global_functions: bool,
    /// Rust-only (performance divergence): where the behavior keeps clean function subtrees
    /// (`clean_subtree`), unless `CLOSURE_RS_CLEAN_SUBTREES=off`.
    subtree_cache: Option<CacheOf>,
    /// Rust-only: the frames of the functions being traversed (`clean_subtree`).
    frames: Vec<Frame>,
    /// Rust-only (performance divergence): number of visible non-dirty `FunctionFrame`s at the
    /// top of `frames` (`CLOSURE_RS_RC_DIRTY_FRAME_SKIP`).
    visible_clean_frames: u32,
    /// Rust-only: with `CLOSURE_RS_CLEAN_SUBTREES=verify`, a kept function about to be traversed
    /// anyway and its kept free references.
    verify_next: Option<(NodeId, std::sync::Arc<FreeSites>)>,
    /// Rust-only (performance divergence): reusable scratch buffers for `try_skip_clean_subtree`
    /// (moved via `std::mem::take` around re-entrant hoisted jumps).
    kept_blocks_scratch: Vec<Option<Rc<BasicBlock>>>,
    kept_bindings_scratch: Vec<KeptBinding>,
    screened_vars_scratch: Vec<VarId>,
    /// Rust-only (performance divergence): lazy 512-slot L1-resident direct-mapped cache of
    /// per-`VarId` metadata (acceptance, hoisted-function identity, scope depth) for
    /// `try_skip_clean_subtree`, avoiding repeated `var_data`/`is_exported`/`get_parent_node`
    /// lookups with zero hashing and zero string cloning.
    kept_var_meta: Vec<KeptVarMeta>,
    /// Rust-only (performance divergence): delegated function already checked by
    /// `try_skip_clean_subtree` in `replay_scoped_body_sites` that returned `false`, so
    /// `should_traverse` does not probe `CleanSubtreeCache` and `leaf_screen` a second time.
    skip_clean_subtree_once: Option<NodeId>,
    /// Rust-only (performance divergence): worker-precomputed `leaf_screen` outcomes for this run.
    prescreened: LookupMap<NodeId, Option<tree_screen::Screened>>,
    /// Rust-only (performance divergence): true when `PrecomputePlan::LeafScreen` validated and
    /// evicted all changed entries in `CleanSubtreeCache` since `last_screen_mark`, allowing
    /// O(1) `lookup_validated` when `scope_exits_change_only_their_scopes()` holds.
    clean_cache_validated: bool,
    /// Rust-only (performance divergence): dense per-`VarId` saturation cache for
    /// `InlineVariables` (`0 = unknown`, `1 = read-saturated unconditionally`, `2 = fully
    /// saturated: skip both reads and lvalues`), avoiding repeated `ReferenceCollection` walks.
    var_sat: Vec<u8>,
    /// Rust-only (performance divergence): worker-precomputed `InferConsts` leaf outcomes.
    precomputed_infer_leaves: LookupMap<NodeId, PrecomputedInferConstLeaf>,
    /// Rust-only (performance divergence): true when `PrecomputePlan::InferConstsLeaf` already
    /// analyzed all height 0..=2 functions under the root so misses need not fall back to serial
    /// `FunctionReferenceCache::sites`.
    infer_leaves_precomputed: bool,
    /// Rust-only (performance divergence): worker-precomputed `VariableReferenceCheck` leaf
    /// outcomes.
    precomputed_vrc_leaves: LookupMap<NodeId, PrecomputedVrcLeaf>,
    /// Rust-only (verify mode): active VRC leaves being verified on `visit(fn_node)`.
    verify_vrc_stack: Vec<VerifyVrcLeafEntry>,
}

type VerifyVrcLeafEntry = (
    NodeId,
    PrecomputedVrcLeaf,
    Vec<crate::js_error::JSError>,
    Vec<crate::js_error::JSError>,
    usize,
);

/// Rust-only (performance divergence): how `try_skip_clean_subtree` emits references for one free
/// spelling of a kept clean function.
#[derive(Clone, Copy, PartialEq, Eq)]
enum KeptEmit {
    Skip,
    AllExactBlock,
    AllFlatBlock,
    LvaluesOnlyFlatBlock,
    FirstReadAndLvaluesFlatBlock,
}

/// Rust-only (performance divergence): one scope frame inside `replay_scoped_body_sites`.
#[derive(Clone, Copy)]
enum ScopedReplayFrame {
    /// Already pushed on `NodeTraversal`'s scope stack, with its lazily cached `ScopeId`.
    Pushed(Option<ScopeId>),
    /// An `EnterEmptyScope(root)` not yet pushed onto `NodeTraversal`'s scope stack.
    DeferredEmpty(NodeId, Option<ScopeId>),
}

/// Rust-only (performance divergence): binding state for one deduplicated spelling during
/// cached `FunctionBodySites` replay (`collect_body_from_sites`).
#[derive(Clone, Copy, Default)]
struct BodyBinding {
    var: Option<VarId>,
    index: Option<usize>,
    /// When true, non-lvalue reads of this read-saturated outer variable are skipped.
    lvalues_only: bool,
    /// When true, references to this variable must be noted in visible clean subtree frames.
    needs_note: bool,
    /// When true, this variable resolved to a hoisted function not yet collected at first sight.
    may_jump: bool,
}

const KEPT_VAR_META_SLOTS: usize = 4096;

const VAR_SAT_READ_ALWAYS: u8 = 1;
const VAR_SAT_FULL: u8 = 2;

/// Rust-only (performance divergence): tokens that `CollectorCallback::passes_over` may skip when
/// their parent is in `PASS_OVER_PARENT_OK`, the behavior opts into `allows_pass_over`, and no
/// verify region or extern scan is active. Every `true` entry has `traversal_token_class == 0`, is
/// neither `NAME`/`IMPORT_STAR` nor `CASE`, and is never pushed onto `block_stack`.
const PASS_OVER_TOKEN: [bool; 256] = {
    let mut t = [false; 256];
    let tokens = [
        Token::EXPR_RESULT,
        Token::VAR,
        Token::LET,
        Token::CONST,
        Token::RETURN,
        Token::THROW,
        Token::BREAK,
        Token::CONTINUE,
        Token::EMPTY,
        Token::DEBUGGER,
        Token::PARAM_LIST,
        Token::CALL,
        Token::NEW,
        Token::GETPROP,
        Token::GETELEM,
        Token::OBJECTLIT,
        Token::ARRAYLIT,
        Token::STRING_KEY,
        Token::COMPUTED_PROP,
        Token::MEMBER_FUNCTION_DEF,
        Token::GETTER_DEF,
        Token::SETTER_DEF,
        Token::OBJECT_SPREAD,
        Token::ITER_SPREAD,
        Token::ITER_REST,
        Token::OBJECT_REST,
        Token::ARRAY_PATTERN,
        Token::OBJECT_PATTERN,
        Token::STRINGLIT,
        Token::NUMBER,
        Token::BIGINT,
        Token::TRUE,
        Token::FALSE,
        Token::NULL,
        Token::THIS,
        Token::SUPER,
        Token::REGEXP,
        Token::TEMPLATELIT,
        Token::TEMPLATELIT_STRING,
        Token::TEMPLATELIT_SUB,
        Token::TAGGED_TEMPLATELIT,
        Token::COMMA,
        Token::ADD,
        Token::SUB,
        Token::MUL,
        Token::DIV,
        Token::MOD,
        Token::EXPONENT,
        Token::BITOR,
        Token::BITXOR,
        Token::BITAND,
        Token::LSH,
        Token::RSH,
        Token::URSH,
        Token::EQ,
        Token::NE,
        Token::SHEQ,
        Token::SHNE,
        Token::LT,
        Token::LE,
        Token::GT,
        Token::GE,
        Token::INSTANCEOF,
        Token::IN,
        Token::TYPEOF,
        Token::VOID,
        Token::DELPROP,
        Token::POS,
        Token::NEG,
        Token::NOT,
        Token::BITNOT,
        Token::INC,
        Token::DEC,
        Token::AWAIT,
        Token::YIELD,
        Token::ASSIGN_BITOR,
        Token::ASSIGN_BITXOR,
        Token::ASSIGN_BITAND,
        Token::ASSIGN_LSH,
        Token::ASSIGN_RSH,
        Token::ASSIGN_URSH,
        Token::ASSIGN_ADD,
        Token::ASSIGN_SUB,
        Token::ASSIGN_MUL,
        Token::ASSIGN_DIV,
        Token::ASSIGN_MOD,
        Token::ASSIGN_EXPONENT,
        Token::SWITCH,
        Token::DEFAULT_CASE,
        Token::EXPORT,
        Token::IMPORT,
        Token::IMPORT_SPECS,
        Token::IMPORT_SPEC,
        Token::EXPORT_SPECS,
        Token::EXPORT_SPEC,
    ];
    let mut i = 0;
    while i < tokens.len() {
        t[tokens[i] as usize] = true;
        i += 1;
    }
    t
};

/// Rust-only (performance divergence): parent tokens whose direct children are never block
/// boundaries (`BasicBlock::parent_boundary_mode == 0`) and never top-level script/root children.
const PASS_OVER_PARENT_OK: [bool; 256] = {
    let mut t = [true; 256];
    let blocked = [
        Token::ROOT,
        Token::SCRIPT,
        Token::DO,
        Token::WHILE,
        Token::FOR,
        Token::FOR_IN,
        Token::FOR_OF,
        Token::FOR_AWAIT_OF,
        Token::TRY,
        Token::WITH,
        Token::CLASS,
        Token::IF,
        Token::LABEL,
        Token::CASE,
        Token::AND,
        Token::OR,
        Token::COALESCE,
        Token::ASSIGN_AND,
        Token::ASSIGN_OR,
        Token::ASSIGN_COALESCE,
        Token::HOOK,
        Token::OPTCHAIN_GETPROP,
        Token::OPTCHAIN_GETELEM,
        Token::OPTCHAIN_CALL,
        Token::DEFAULT_VALUE,
    ];
    let mut i = 0;
    while i < blocked.len() {
        t[blocked[i] as usize] = false;
        i += 1;
    }
    t
};

/// Rust-only (performance divergence): compact 16-byte direct-mapped per-`VarId` metadata cache
/// entry for `try_skip_clean_subtree`.
#[derive(Clone, Copy, Default)]
struct KeptVarMeta {
    var: Option<VarId>,
    hoisted_fn: Option<NodeId>,
    var_depth: i32,
    lookup_gen: u16,
    accepted: bool,
}

/// Rust-only (performance divergence): a free spelling of a kept clean function where it is skipped:
/// its variable, how its sites should be emitted, its entry in the reference map once made,
/// whether it may be a hoisted function the traversal jumps to, and whether any visible clean
/// frame needs `note_reference` for it (`try_skip_clean_subtree`).
type KeptBinding = (VarId, KeptEmit, Option<usize>, bool, bool);

/// Rust-only (performance divergence): what a behavior's scope exit did, for the collector's
/// clean function subtrees (`Behavior::take_scope_exit_report`).
#[derive(Debug, Clone, Copy, Default)]
pub struct ScopeExitReport {
    /// Whether the scope exit changed the tree.
    pub changed: bool,
    /// The depth of the least deep scope declaring a variable that the scope exit looked up by
    /// name, 0 when a name resolved to no variable.
    pub read_depth: Option<i32>,
    /// Rust-only (performance divergence): whether the scope exit consulted side-effect flags
    /// (`canMoveModerately`), saw `@noinline`, or could not summarize its checked declarations.
    pub flag_sensitive: bool,
}

/// Rust-only: whether the traversal leaves out the original statements of the bundled externs
/// (`ReferenceCollector::skip_bundled_extern_prefixes`).
enum BundledPrefixes {
    Traverse,
    Undecided,
    Skip(IndexSet<NodeId>),
}

/// Rust-only (performance divergence): tracks per-script extern-only status while traversing
/// non-pre-verified extern scripts to construct an `ExternsReferenceSummary`.
struct ExternTraversalScan {
    externs_root: NodeId,
    /// Current extern SCRIPT being traversed, whether all NAMEs so far resolved to extern vars or
    /// `None` (without cross-script hoisted jumps), and deduplicated absent spellings.
    current_script: Option<(NodeId, bool, IndexSet<JsString>)>,
    /// Traversed scripts whose NAMEs all resolved to extern vars (zero absent names).
    pure_scripts: IndexSet<NodeId>,
    /// Traversed scripts whose NAMEs all resolved to extern vars or `None` (non-empty absent).
    conditional_scripts: IndexMap<NodeId, Box<[JsString]>>,
    /// Whether any traversed script referenced a non-extern variable or cross-script jump.
    any_non_extern: bool,
}

impl ExternTraversalScan {
    fn new(externs_root: NodeId) -> Self {
        Self {
            externs_root,
            current_script: None,
            pure_scripts: IndexSet::default(),
            conditional_scripts: IndexMap::default(),
            any_non_extern: false,
        }
    }
}

/// Rust-only (crates/DESIGN.md, "Performance divergences"): whether the NAMEs of the externs
/// resolve only to vars declared in the externs, for the externs as they were when it was made. The
/// externs are the same while no change is recorded inside them
/// (`ChangeTracker::get_externs_change_count`) and they keep their scripts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternsReferenceSummary {
    externs_version: (NodeId, u64, i32),
    refers_only_to_externs: bool,
    /// Rust-only (performance divergence): extern scripts whose NAMEs all resolved to extern vars;
    /// unconditionally skippable while `externs_version` is unchanged.
    skippable_scripts: std::sync::Arc<IndexSet<NodeId>>,
    /// Rust-only (performance divergence): extern scripts whose NAMEs all resolved to extern vars
    /// or `None`, paired with their absent spellings; skippable when all absent spellings remain
    /// undeclared in global scope.
    conditional_scripts: std::sync::Arc<IndexMap<NodeId, Box<[JsString]>>>,
}

impl ExternsReferenceSummary {
    pub(crate) fn can_skip(compiler: &AbstractCompiler, externs: NodeId) -> bool {
        compiler.get_externs_root() == Some(externs)
            && compiler
                .externs_reference_summary
                .as_ref()
                .is_some_and(|summary| {
                    summary.refers_only_to_externs
                        && summary.externs_version == Self::externs_version(compiler, externs)
                })
    }

    fn externs_version(compiler: &AbstractCompiler, externs: NodeId) -> (NodeId, u64, i32) {
        (
            externs,
            compiler.get_change_tracker_ref().get_externs_change_count(),
            externs.get_child_count(compiler),
        )
    }
}

impl ReferenceCollector<'_, DoNothingBehavior> {
    pub const DO_NOTHING_BEHAVIOR: DoNothingBehavior = DoNothingBehavior;
}

impl<'a, B: Behavior> ReferenceCollector<'a, B> {
    /// Constructor initializes block stack.
    // port: ReferenceCollector#ReferenceCollector(AbstractCompiler,Behavior,ScopeCreator)
    pub fn new(
        compiler: &mut AbstractCompiler,
        behavior: B,
        creator: &'a mut dyn ScopeCreator,
    ) -> Self {
        Self::new_with_filter(compiler, behavior, creator, Box::new(|_, _| true))
    }

    /// Constructor only collects references that match the given variable.
    ///
    /// The test for Var equality uses reference equality, so it's necessary to inject a scope
    /// when you traverse.
    // port: ReferenceCollector#ReferenceCollector(AbstractCompiler,Behavior,ScopeCreator,Predicate)
    pub fn new_with_filter(
        compiler: &mut AbstractCompiler,
        behavior: B,
        creator: &'a mut dyn ScopeCreator,
        var_filter: VarFilter<'a>,
    ) -> Self {
        Self::new_with_hoisted_function_order(
            compiler, behavior, creator, var_filter,
            /* collectHoistedFunctionsInReferenceOrder= */ true,
        )
    }

    /// Like [`Self::new_with_filter`], but if `collect_hoisted_functions_in_reference_order` is
    /// false, hoisted function declarations are traversed in statement order instead of when the
    /// function is first referenced.
    // port: ReferenceCollector#ReferenceCollector(AbstractCompiler,Behavior,ScopeCreator,Predicate,boolean)
    pub fn new_with_hoisted_function_order(
        _compiler: &mut AbstractCompiler,
        behavior: B,
        creator: &'a mut dyn ScopeCreator,
        var_filter: VarFilter<'a>,
        collect_hoisted_functions_in_reference_order: bool,
    ) -> Self {
        let subtree_cache = if *clean_subtree::MODE == clean_subtree::Mode::Off {
            None
        } else {
            behavior.clean_subtree_cache()
        };
        Self {
            callback: CollectorCallback {
                reference_map: IndexMap::<_, _>::default(),
                block_stack: VecDeque::new(),
                behavior,
                var_filter,
                collect_hoisted_functions_in_reference_order,
                collected_hoisted_functions: IndexSet::<_>::default(),
                narrow_scope: None,
                body_bindings: Vec::new(),
                body_names_seen: Vec::new(),
                replay_scope_stack: Vec::new(),
                scoped_replay_scopes: Vec::new(),
                replay_block_stack: Vec::new(),
                free_vars_scratch: Vec::new(),
                vrc_free_bindings: Vec::new(),
                infer_locals: Vec::new(),
                infer_slot_to_local: Vec::new(),
                infer_block_stack: Vec::new(),
                hoisted_global_fn_names: None,
                prechecked_clean_stmts: None,
                deferrable_hoisted: IndexSet::default(),
                last_skip_deferred: Vec::new(),
                verify_regions: Vec::new(),
                reuse_sites: false,
                may_skip_externs: false,
                skipped_externs: None,
                externs_skip_root: None,
                skippable_extern_scripts: None,
                conditional_extern_scripts: None,
                extern_scan: None,
                bundled_prefixes: BundledPrefixes::Traverse,
                order_free_global_functions: false,
                subtree_cache,
                frames: Vec::new(),
                visible_clean_frames: 0,
                verify_next: None,
                kept_blocks_scratch: Vec::new(),
                kept_bindings_scratch: Vec::new(),
                screened_vars_scratch: Vec::new(),
                kept_var_meta: Vec::new(),
                skip_clean_subtree_once: None,
                prescreened: LookupMap::default(),
                clean_cache_validated: false,
                var_sat: Vec::new(),
                precomputed_infer_leaves: LookupMap::default(),
                infer_leaves_precomputed: false,
                precomputed_vrc_leaves: LookupMap::default(),
                verify_vrc_stack: Vec::new(),
            },
            scope_creator: creator,
        }
    }

    /// Rust-only (performance divergence): runs the appropriate parallel `&Ast` precomputation
    /// before traversal begins (`FunctionBodySites`, `leaf_screen`, `InferConsts` leaf, or
    /// `VariableReferenceCheck` leaf).
    fn precompute_for_root(&mut self, compiler: &mut AbstractCompiler, root: NodeId) {
        let cb = &mut self.callback;
        let should_precompute = *REUSE_REFERENCE_SITES
            && cb.behavior.should_precompute_sites()
            && (cb.reuse_sites
                || cb.behavior.can_reuse_function_reference_sites()
                || cb.behavior.use_inline_vars_clean_cache()
                || cb.behavior.infer_consts_leaf_fast_path()
                || cb.behavior.vrc_leaf_fast_path().is_some());
        if !should_precompute {
            return;
        }
        let plan = if let Some(want_handoff) = cb.behavior.vrc_leaf_fast_path() {
            PrecomputePlan::VrcLeaf { want_handoff }
        } else if cb.behavior.infer_consts_leaf_fast_path() {
            PrecomputePlan::InferConstsLeaf {
                verify_force_small: cb.behavior.infer_consts_force_precompute_small(),
            }
        } else if let Some(cache) = cb.subtree_cache
            && cb.behavior.leaf_screen() != LeafScreen::None
        {
            let seed_all = cb.behavior.take_leaf_screen_seed_all(compiler);
            PrecomputePlan::LeafScreen {
                kind: cb.behavior.leaf_screen(),
                cache,
                seed_all,
                jumps: cb.collect_hoisted_functions_in_reference_order,
            }
        } else {
            PrecomputePlan::SitesOnly
        };
        let out = function_body::FunctionReferenceCache::precompute_parallel(compiler, root, plan);
        cb.prescreened = out.screened;
        cb.clean_cache_validated =
            out.clean_cache_validated && cb.behavior.scope_exits_change_only_their_scopes();
        cb.precomputed_infer_leaves = out.infer_leaves;
        cb.infer_leaves_precomputed = out.infer_leaves_precomputed;
        cb.precomputed_vrc_leaves = out.vrc_leaves;
    }

    // port: ReferenceCollector#process(Node)
    pub fn process(&mut self, compiler: &mut AbstractCompiler, root: NodeId) {
        self.precompute_for_root(compiler, root);
        let Self {
            callback,
            scope_creator,
        } = self;
        create_traversal_builder(compiler, callback, &mut **scope_creator).traverse(root);
    }

    /// Targets reference collection to a particular scope.
    // port: ReferenceCollector#processScope
    pub fn process_scope(&mut self, compiler: &mut AbstractCompiler, scope: ScopeId) {
        let should_add_to_block_stack = !scope.is_hoist_scope(compiler);
        self.callback.narrow_scope = Some(scope);
        if should_add_to_block_stack {
            self.callback
                .push_new_block(compiler, scope.get_root_node(compiler));
        }
        {
            let Self {
                callback,
                scope_creator,
            } = self;
            create_traversal_builder(compiler, callback, &mut **scope_creator)
                .traverse_at_scope(scope);
        }
        if should_add_to_block_stack {
            self.callback
                .pop_last_block(compiler, scope.get_root_node(compiler));
        }
        self.callback.narrow_scope = None;
    }

    /// Rust-only (crates/DESIGN.md, "Performance divergences"): lets `process(externs, root)` leave
    /// out the externs when that cannot change what the behavior sees, for a behavior that reads
    /// neither the references nor the scopes of vars declared in the externs (Java traverses them
    /// on every run). That holds while every NAME in the externs resolves to a var declared in the
    /// externs: no reference collection of another var then has a reference in the externs, and
    /// the externs jump to no hoisted function outside them, so the root is traversed in the
    /// same order. This is found out on a traversal of the externs and kept in the compiler
    /// until the externs change.
    pub fn skip_externs_when_unread(&mut self) {
        self.callback.may_skip_externs = true;
    }

    /// Rust-only (crates/DESIGN.md, "Performance divergences"): lets `process(externs, root)` leave
    /// out the original statements of the unchanged bundled extern scripts (Java traverses them),
    /// for a behavior that observes only scope exits and treats a var those statements declare
    /// as declared before every other reference (`Behavior::skip_bundled_extern_prefixes`). This
    /// is decided when the first extern script is reached. It needs every bundled script
    /// recorded, unchanged in syntax and names, ahead of every other script; every global name
    /// they use (`extern_referenced_names`) declared by one of them; and no other script
    /// declaring such a name. Their other names are parameters and function expression names
    /// bound in their own extern scopes, and their functions have no names in their bodies, so
    /// no other var has a reference in them. A behavior opting in must show, for the bundled
    /// externs alone, that their references report nothing.
    pub(crate) fn skip_bundled_extern_prefixes(&mut self) {
        self.callback.bundled_prefixes = BundledPrefixes::Undecided;
    }

    /// Rust-only (performance divergence): for a traversal whose behavior ignores global variables
    /// and whose scope exits change nothing (a dry run, see `InlineObjectLiterals`), so that only
    /// the references of local variables count and the order in which global functions are
    /// traversed does not matter. A reference to a hoisted global function does not jump to it
    /// (it is traversed at its declaration, as without `collectHoistedFunctionsInReferenceOrder`),
    /// and a global function the behavior can skip is skipped whatever it references
    /// (`Behavior::can_skip_global_function_if_no_pending_hoist`). The references of a variable
    /// declared in a function come from that function's subtree in the same order: jumps to the
    /// hoisted functions declared inside it are kept.
    pub(crate) fn order_free_global_functions(&mut self) {
        self.callback.order_free_global_functions = true;
    }

    /// Rust-only (performance divergence): restricts global hoisted-function jump checks in
    /// `try_skip_top_level_statement`, `try_skip_global_function_if_no_pending_hoist`, and
    /// `pending_hoisted_deferrable` to `names` (the global hoisted functions that can transitively
    /// reach a non-skippable global hoisted function) and optionally provides the set of
    /// top-level statements/functions already proven not to reference any name in `names`.
    pub(crate) fn set_non_deferrable_global_hoisted(
        &mut self,
        names: IndexSet<JsString>,
        prechecked_clean_stmts: Option<LookupSet<NodeId>>,
    ) {
        self.callback.hoisted_global_fn_names = Some(names);
        self.callback.prechecked_clean_stmts = prechecked_clean_stmts;
    }

    /// Rust-only: the behavior, for a caller that wants it back after `process`.
    pub(crate) fn into_behavior(self) -> B {
        self.callback.behavior
    }

    /// Opt in for an internal traversal whose behavior only observes scope exits and whose
    /// filter is pure. Public collectors can pass a predicate that observes every occurrence.
    pub(crate) fn reuse_reference_sites(&mut self) {
        self.callback.reuse_sites = true;
    }

    /// Gets the variables that were referenced in this callback.
    // port: ReferenceCollector#getAllSymbols
    pub fn get_all_symbols(&self) -> Vec<VarId> {
        self.callback.reference_map.keys().copied().collect()
    }

    // port: ReferenceCollector#getScope
    pub fn get_scope(&self, compiler: &AbstractCompiler, var: VarId) -> ScopeId {
        var.get_scope(compiler)
    }

    /// Gets the reference collection for the given variable.
    // port: ReferenceCollector#getReferences
    pub fn get_references(&self, v: VarId) -> Option<&ReferenceCollection> {
        self.callback.reference_map.get(&v).map(Rc::as_ref)
    }

    /// Rust-only: the collected references, for a caller that lends this collector its behavior and
    /// scope creator only while it runs and keeps the references afterwards
    /// (`CrossChunkReferenceCollector`).
    pub fn into_reference_map(self) -> IndexMap<VarId, ReferenceCollection> {
        self.callback
            .reference_map
            .into_iter()
            .map(|(v, refs)| (v, Rc::unwrap_or_clone(refs)))
            .collect()
    }
}

impl<B: Behavior> CompilerPass for ReferenceCollector<'_, B> {
    /// Convenience method for running this pass over a tree with this class as a callback.
    // port: ReferenceCollector#process(Node,Node)
    fn process(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, root: NodeId) {
        self.precompute_for_root(compiler, root);
        let Self {
            callback,
            scope_creator,
        } = self;

        if callback.may_skip_externs && compiler.get_externs_root() == Some(externs) {
            // Rust-only (performance divergence): when `order_free_global_functions` is active,
            // global variables and extern variables are ignored and hoisted global jumps are
            // disabled, so externs can never affect local reference collection and can be skipped
            // unconditionally even if a custom extern script fails `refers_only_to_externs`.
            if callback.order_free_global_functions && *EXTERN_STUBS != ExternStubs::Verify {
                callback.skipped_externs = Some(externs);
                create_traversal_builder(compiler, callback, &mut **scope_creator)
                    .traverse_roots_skipping_externs(externs, root);
                callback.skipped_externs = None;
                return;
            }
            // Rust-only (performance divergence): see `skip_externs_when_unread`.
            let version = ExternsReferenceSummary::externs_version(compiler, externs);
            let cached = compiler
                .externs_reference_summary
                .as_ref()
                .filter(|summary| summary.externs_version == version)
                .cloned();
            if let Some(summary) = cached {
                if summary.refers_only_to_externs {
                    callback.skipped_externs = Some(externs);
                    create_traversal_builder(compiler, callback, &mut **scope_creator)
                        .traverse_roots_skipping_externs(externs, root);
                    callback.skipped_externs = None;
                    return;
                }
                if !summary.skippable_scripts.is_empty() || !summary.conditional_scripts.is_empty()
                {
                    callback.externs_skip_root = Some(externs);
                    callback.skippable_extern_scripts = Some(summary.skippable_scripts);
                    callback.conditional_extern_scripts = Some(summary.conditional_scripts);
                    create_traversal_builder(compiler, callback, &mut **scope_creator)
                        .traverse_roots(externs, root);
                    callback.externs_skip_root = None;
                    callback.skippable_extern_scripts = None;
                    callback.conditional_extern_scripts = None;
                    return;
                }
            } else {
                let scan = scan_extern_scripts_refer_only_to_externs(
                    compiler,
                    &mut **scope_creator,
                    externs,
                );
                let verify_stubs = *EXTERN_STUBS == ExternStubs::Verify;
                if scan.all_skippable && !verify_stubs {
                    compiler.externs_reference_summary = Some(ExternsReferenceSummary {
                        externs_version: version,
                        refers_only_to_externs: true,
                        skippable_scripts: std::sync::Arc::new(scan.skippable_scripts),
                        conditional_scripts: std::sync::Arc::new(IndexMap::default()),
                    });
                    callback.skipped_externs = Some(externs);
                    create_traversal_builder(compiler, callback, &mut **scope_creator)
                        .traverse_roots_skipping_externs(externs, root);
                    callback.skipped_externs = None;
                    return;
                }
                let pre_skippable = std::sync::Arc::new(scan.skippable_scripts);
                if !verify_stubs && !pre_skippable.is_empty() {
                    callback.externs_skip_root = Some(externs);
                    callback.skippable_extern_scripts = Some(std::sync::Arc::clone(&pre_skippable));
                }
                callback.extern_scan = Some(ExternTraversalScan::new(externs));
                create_traversal_builder(compiler, callback, &mut **scope_creator)
                    .traverse_roots(externs, root);
                callback.externs_skip_root = None;
                callback.skippable_extern_scripts = None;
                let mut trav = callback.extern_scan.take().unwrap();
                if verify_stubs {
                    for &script in pre_skippable.iter() {
                        assert!(
                            trav.pure_scripts.contains(&script),
                            "CLOSURE_RS_EXTERN_STUBS=verify: pre-scanned extern script {} \
                             was not found to refer only to externs by traversal",
                            script.get_location(compiler)
                        );
                    }
                    assert!(
                        !scan.all_skippable
                            || (!trav.any_non_extern && trav.conditional_scripts.is_empty()),
                        "CLOSURE_RS_EXTERN_STUBS=verify: the scan of the externs found that they \
                         refer only to themselves, their traversal found that they do not"
                    );
                } else {
                    for &script in pre_skippable.iter() {
                        trav.pure_scripts.insert(script);
                    }
                }
                let refers_only_to_externs =
                    !trav.any_non_extern && trav.conditional_scripts.is_empty();
                compiler.externs_reference_summary = Some(ExternsReferenceSummary {
                    externs_version: version,
                    refers_only_to_externs,
                    skippable_scripts: std::sync::Arc::new(trav.pure_scripts),
                    conditional_scripts: std::sync::Arc::new(trav.conditional_scripts),
                });
                return;
            }
        }
        create_traversal_builder(compiler, callback, &mut **scope_creator)
            .traverse_roots(externs, root);
    }
}

impl<B: Behavior> ReferenceMap for ReferenceCollector<'_, B> {
    fn get_references(&self, var: VarId) -> Option<&ReferenceCollection> {
        ReferenceCollector::get_references(self, var)
    }

    fn shared_references(&self, var: VarId) -> Option<Rc<ReferenceCollection>> {
        self.callback.reference_map.get(&var).cloned()
    }
}

struct ExternScriptScan {
    all_skippable: bool,
    skippable_scripts: IndexSet<NodeId>,
}

/// Rust-only (performance divergence): verifies per-script which extern scripts refer only to
/// extern-declared variables using precomputed `BundledScript::extern_referenced_names` plus a
/// shallow scan of appended or custom global-only extern statements, avoiding a full 250K-node
/// extern AST traversal even when another custom extern script has complex or unresolved names.
fn scan_extern_scripts_refer_only_to_externs(
    compiler: &mut AbstractCompiler,
    scope_creator: &mut dyn ScopeCreator,
    externs: NodeId,
) -> ExternScriptScan {
    use crate::source_file::bundled_script::BundledScript;
    use closure_rhino::node::SnapshotUse;

    let empty = ExternScriptScan {
        all_skippable: false,
        skippable_scripts: IndexSet::default(),
    };

    fn collect_global_only_names(ast: &Ast, n: NodeId, out: &mut Vec<NodeId>) -> bool {
        let token = n.get_token(ast);
        match token {
            // Rust-only (performance divergence): a function with plain parameters and an empty
            // body (the usual extern stub, `function F(a, b) {}` or `F.m = function(a) {};`)
            // is scanned too (Java traverses all externs). Its parameters are vars of its own
            // scope, declared in the externs; its body references nothing; the name of a
            // declaration (which sits in a script, as blocks end the scan) is a global name
            // checked like the others, the name of an expression a var of its own scope.
            // `CLOSURE_RS_EXTERN_STUBS=off` leaves such externs to the traversal, `=verify`
            // traverses them too and checks the summary it makes.
            Token::FUNCTION if *EXTERN_STUBS != ExternStubs::Off => {
                let name = n.get_first_child(ast).unwrap();
                let params = name.get_next(ast).unwrap();
                let body = params.get_next(ast).unwrap();
                let fn_name = name.get_string_ref(ast);
                if !body.is_block(ast)
                    || body.has_children(ast)
                    || params.children(ast).any(|p| {
                        !p.is_name(ast)
                            || p.has_children(ast)
                            || p.get_string_ref(ast) == fn_name
                            || p.get_string_ref(ast) == "arguments"
                    })
                {
                    return false;
                }
                if !fn_name.is_empty() && NodeUtil::is_function_declaration(ast, n) {
                    out.push(name);
                }
                return true;
            }
            Token::FUNCTION
            | Token::CLASS
            | Token::BLOCK
            | Token::MODULE_BODY
            | Token::CATCH
            | Token::FOR
            | Token::FOR_IN
            | Token::FOR_OF
            | Token::FOR_AWAIT_OF
            | Token::SWITCH_BODY
            | Token::DESTRUCTURING_LHS
            | Token::IMPORT_STAR
            | Token::IMPORT_SPEC
            | Token::EXPORT_SPEC => return false,
            Token::NAME if !n.get_string_ref(ast).is_empty() => {
                out.push(n);
            }
            _ => {}
        }
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            if !collect_global_only_names(ast, c, out) {
                return false;
            }
            child = c.get_next(ast);
        }
        true
    }

    let Some(global_root) = externs.get_parent(compiler) else {
        return empty;
    };
    struct CandidateScript {
        script: NodeId,
        bundled_names: Vec<JsString>,
        extra_nodes: Vec<NodeId>,
    }
    let mut candidates: Vec<CandidateScript> = Vec::new();
    let mut saw_bundled = false;
    let mut all_candidates = true;

    let mut script = externs.get_first_child(compiler);
    while let Some(s) = script {
        if !s.is_script(compiler) {
            all_candidates = false;
            script = s.get_next(compiler);
            continue;
        }
        let mut extra_nodes = Vec::new();
        if let Some(record) = compiler.parsed_script_record_with_generated::<BundledScript>(
            s,
            SnapshotUse::SyntaxAndNonParamNames,
        ) && let Some(names) = record.data.referenced_names()
        {
            saw_bundled = true;
            // The generated statements name `window` and names that the script itself uses.
            let window = record.generated.map(|_| JsString::from("window"));
            let mut ok = true;
            let mut stmt = record.rest;
            while let Some(st) = stmt {
                if !collect_global_only_names(compiler, st, &mut extra_nodes) {
                    ok = false;
                    break;
                }
                stmt = st.get_next(compiler);
            }
            if ok {
                candidates.push(CandidateScript {
                    script: s,
                    bundled_names: names.chain(window).collect(),
                    extra_nodes,
                });
            } else {
                all_candidates = false;
            }
        } else {
            let mut ok = true;
            let mut stmt = s.get_first_child(compiler);
            while let Some(st) = stmt {
                if !collect_global_only_names(compiler, st, &mut extra_nodes) {
                    ok = false;
                    break;
                }
                stmt = st.get_next(compiler);
            }
            if ok {
                candidates.push(CandidateScript {
                    script: s,
                    bundled_names: Vec::new(),
                    extra_nodes,
                });
            } else {
                all_candidates = false;
            }
        }
        script = s.get_next(compiler);
    }

    if !saw_bundled || candidates.is_empty() {
        return empty;
    }

    let global_scope = scope_creator.create_scope(compiler, global_root, None);
    let mut checked: LookupMap<JsString, bool> = LookupMap::default();
    let mut skippable_scripts = IndexSet::default();
    let mut all_skippable = all_candidates;
    for cand in candidates {
        let mut ok = true;
        for name in cand.bundled_names {
            let is_ext = match checked.get(&name) {
                Some(&cached) => cached,
                None => {
                    let v = global_scope.get_var(compiler, name.clone());
                    let res =
                        v.is_some_and(|v| v.input_ref(compiler).is_some_and(|i| i.is_extern()));
                    checked.insert(name, res);
                    res
                }
            };
            if !is_ext {
                ok = false;
                break;
            }
        }
        if ok {
            for name_node in cand.extra_nodes {
                let v = global_scope.get_var_of_node(compiler, name_node);
                if !v.is_some_and(|v| v.get_input(compiler).is_some_and(|i| i.is_extern())) {
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            skippable_scripts.insert(cand.script);
        } else {
            all_skippable = false;
        }
    }
    ExternScriptScan {
        all_skippable,
        skippable_scripts,
    }
}

/// Same as process but only runs on a part of AST associated to one script.
// port: ReferenceCollector#createTraversalBuilder
fn create_traversal_builder<'b>(
    compiler: &'b mut AbstractCompiler,
    callback: &'b mut dyn Callback,
    scope_creator: &'b mut dyn ScopeCreator,
) -> crate::node_traversal::Builder<'b> {
    let mut builder = NodeTraversal::builder();
    builder
        .set_compiler(compiler)
        .set_callback(callback)
        .set_scope_creator(scope_creator)
        .set_obey_destructuring_and_default_value_execution_order(true);
    builder
}

impl<B: Behavior> CollectorCallback<'_, B> {
    fn needs_name(&self, ast: &Ast, node: NodeId) -> bool {
        // Building the extern summary needs every binding even if this behavior ignores it.
        self.extern_scan
            .as_ref()
            .is_some_and(|s| s.current_script.is_some())
            || self.behavior.needs_name(ast, node)
    }

    /// If this reference would recursively collect a hoisted function, return that function
    /// and the scope containing its declaration. Even a filtered-out reference can cause a jump.
    #[inline]
    fn pending_hoisted_function(
        &self,
        compiler: &AbstractCompiler,
        var: VarId,
    ) -> Option<(NodeId, ScopeId)> {
        let function = var.get_parent_node(compiler)?;
        if !function.is_function(compiler)
            || self.collected_hoisted_functions.contains(&function)
            || !NodeUtil::is_hoisted_function_declaration(compiler, function)
        {
            return None;
        }
        let scope = var.get_scope(compiler);
        if (self.order_free_global_functions && scope.is_global(compiler))
            || self
                .narrow_scope
                .is_some_and(|narrow| narrow.get_depth(compiler) > scope.get_depth(compiler))
            || self
                .skipped_externs
                .is_some_and(|externs| is_inside(compiler, function, externs))
        {
            return None;
        }
        // A skipped bundled script precedes every reference this traversal visits, so the full
        // traversal has collected its hoisted functions by then.
        if let BundledPrefixes::Skip(scripts) = &self.bundled_prefixes
            && NodeUtil::get_enclosing_script(compiler, function)
                .is_some_and(|script| scripts.contains(&script))
        {
            return None;
        }
        Some((function, scope))
    }

    // port: ReferenceCollector#maybeJumpToHoistedFunction
    fn maybe_jump_to_hoisted_function(
        &mut self,
        var: VarId,
        t: &mut NodeTraversal<'_>,
        reference_scope: ScopeId,
    ) {
        let Some((fn_node, var_scope)) = self.pending_hoisted_function(t.get_compiler(), var)
        else {
            return;
        };

        // Replace the block stack with a new one matching the hoist position.
        //
        // This algorithm only works because we know hoisted functions cannot be inside loops. It
        // will have to change if we ever do general function continuations.
        //
        // This is tricky to compute because of the weird traverseAtScope call for
        // AggressiveInlineAliases.
        let old_block_stack = std::mem::take(&mut self.block_stack);
        if var_scope.is_global(t.get_compiler()) {
            self.block_stack
                .push_back(old_block_stack.front().expect("getFirst").clone());
        } else {
            let var_scope_root = var_scope.get_root_node(t.get_compiler());
            for b in &old_block_stack {
                self.block_stack.push_back(b.clone());
                if b.get_root() == var_scope_root {
                    break;
                }
            }
        }

        // Rust-only (performance divergence): while the jumped-to function is traversed, only the
        // frames of the functions around its declaration see what happens (`clean_subtree`).
        let jump_frame = !self.frames.is_empty();
        if jump_frame {
            let depth = var_scope.get_depth(t.get_compiler());
            clean_subtree::note_jump(&mut self.frames, depth);
            self.frames.push(Frame::Jump(depth));
            self.visible_clean_frames = clean_subtree::count_visible_clean_frames(&self.frames);
        }

        // Record the function declaration reference explicitly because it is a bleeding name.
        // The reference must be recorded with the containing scope, and traverseAtScope skips
        // bleeding function NAME nodes
        let fn_name = fn_node.get_first_child(t.get_compiler()).unwrap();
        self.add_reference(var, fn_name, t, reference_scope);

        let (compiler, scope_creator) = t.get_compiler_and_scope_creator();
        let fn_scope = scope_creator.create_scope(compiler, fn_node, Some(var_scope));
        create_traversal_builder(compiler, self, scope_creator).traverse_at_scope(fn_scope);
        self.block_stack = old_block_stack;
        if jump_frame {
            let frame = self.frames.pop();
            check_state!(matches!(frame, Some(Frame::Jump(_))));
            self.visible_clean_frames = clean_subtree::count_visible_clean_frames(&self.frames);
        }
    }

    /// Rebind every spelling against this traversal's actual scope. A name of a pending hoisted
    /// function makes the replay jump to it at its first site, as the traversal does
    /// (`replay_body_sites_with_jumps`), for a behavior whose scope exits change only their own
    /// scopes. Otherwise a pending jump can invoke a mutating scope-exit callback in the middle of
    /// this body, and the whole body is collected normally, before adding any reference or
    /// changing the block stack (also with `CLOSURE_RS_REPLAY_JUMPS=off`).
    fn collect_body_from_sites(&mut self, t: &mut NodeTraversal<'_>, body: NodeId) -> bool {
        let Some(body) = (if *DELEGATING_SITES {
            FunctionReferenceCache::sites_or_delegating(t.get_compiler(), body)
        } else {
            FunctionReferenceCache::sites(t.get_compiler(), body)
        }) else {
            return false;
        };
        if body.first_names.is_empty() && !body.has_delegates {
            return true;
        }
        // A name declared in a nested scope is found by its spelling alone, which holds only
        // while every declared name is unique and no other name is spelled like it.
        if body.declares_in_nested_scopes
            && (body.nested_names_escape
                || !t.get_compiler().get_life_cycle_stage().is_normalized())
        {
            return false;
        }
        let mut scope = None;
        let mut pending_jump = false;
        let max_note_depth = clean_subtree::max_visible_note_frame_depth(&self.frames);
        self.body_bindings.clear();
        for &name in &body.first_names {
            t.position_at_node(name);
            if !self.needs_name(t, name) {
                self.body_bindings.push(BodyBinding::default());
                continue;
            }
            let scope = *scope.get_or_insert_with(|| t.get_scope());
            let var = scope.get_var_of_node(t.get_compiler(), name);
            // A name declared in a nested scope is resolved at its first site.
            if var.is_none() && !body.declares_in_nested_scopes && !body.has_delegates {
                self.note_unresolved(name);
            }
            let may_jump = self.collect_hoisted_functions_in_reference_order
                && var
                    .is_some_and(|v| self.pending_hoisted_function(t.get_compiler(), v).is_some());
            if may_jump {
                if !*REPLAY_JUMPS || !self.behavior.scope_exits_change_only_their_scopes() {
                    return false;
                }
                pending_jump = true;
            }
            let needs_note = max_note_depth.is_some_and(|max_d| {
                var.is_some_and(|v| {
                    let c = t.get_compiler();
                    v.get_scope(c).get_depth(c) < max_d
                })
            });
            self.body_bindings.push(BodyBinding {
                var,
                index: None,
                lvalues_only: false,
                needs_note,
                may_jump,
            });
        }
        if body.declares_in_nested_scopes || body.has_delegates {
            self.replay_scoped_body_sites(t, &body, scope, pending_jump, max_note_depth);
            return true;
        }
        if pending_jump {
            let root_scope = scope.expect("a pending hoisted function was resolved");
            self.replay_body_sites_with_jumps(t, &body.sites, root_scope);
            return true;
        }

        // Each spelling now has one stable binding until the end of this body. Insertion at its
        // first occurrence preserves the reference map's insertion order in all inlining modes.
        let observe = self.behavior.observes_replayed_references();
        let can_read_skip = !observe
            && scope.is_some_and(|s| s.is_function_block_scope(t.get_compiler()))
            && (self.behavior.inline_vars_read_skip()
                || self.behavior.verify_inline_vars_read_skip());
        let fast_inline = can_read_skip && self.behavior.inline_vars_read_skip();
        let body_scope_depth = scope.map_or(0, |s| s.get_depth(t.get_compiler()));
        let mut has_references = false;
        let mut any_needs_note = false;
        for (binding, &name) in self.body_bindings.iter_mut().zip(&body.first_names) {
            if binding.needs_note {
                any_needs_note = true;
            }
            t.position_at_node(name);
            if let Some(v) = binding.var.filter(|&v| {
                (self.var_filter)(t.get_compiler(), v)
                    && self.behavior.needs_variable(t.get_compiler(), v)
            }) {
                if can_read_skip
                    && v.get_scope(t.get_compiler()).get_depth(t.get_compiler()) < body_scope_depth
                {
                    let cached_sat = self.var_sat.get(v.index()).copied().unwrap_or(0);
                    if fast_inline && cached_sat == VAR_SAT_FULL {
                        continue;
                    }
                    if fast_inline
                        && cached_sat == VAR_SAT_READ_ALWAYS
                        && let Some((idx, _, _)) = self.reference_map.get_full(&v)
                    {
                        binding.index = Some(idx);
                        binding.lvalues_only = true;
                        has_references = true;
                        continue;
                    }
                    let base = self.block_stack.back().expect("getLast");
                    if let Some((idx, _, refs)) = self.reference_map.get_full(&v) {
                        let sat =
                            Self::classify_inline_vars_saturation(t.get_compiler(), v, refs, base);
                        if sat != 0 {
                            if fast_inline {
                                if sat == VAR_SAT_FULL {
                                    Self::set_var_sat(&mut self.var_sat, v, VAR_SAT_FULL);
                                    continue;
                                }
                                if sat == VAR_SAT_READ_ALWAYS {
                                    Self::set_var_sat(&mut self.var_sat, v, VAR_SAT_READ_ALWAYS);
                                }
                                binding.index = Some(idx);
                                binding.lvalues_only = true;
                            } else {
                                binding.index = Some(idx);
                                self.behavior.note_verify_read_saturated(v);
                            }
                            has_references = true;
                            continue;
                        }
                    }
                }
                let entry = self.reference_map.entry(v);
                binding.index = Some(entry.index());
                entry.or_default();
                has_references = true;
            }
        }
        // The frames note the free references the filter rejects too (`clean_subtree`).
        if has_references || any_needs_note {
            let root_scope = scope.expect("collected references have a scope");
            self.replay_body_sites(t, &body.sites, root_scope);
        }
        true
    }

    #[inline]
    fn resolve_scoped_replay_scope(
        t: &mut NodeTraversal<'_>,
        frames: &mut [ScopedReplayFrame],
    ) -> ScopeId {
        match *frames.last().expect("non-empty scoped replay stack") {
            ScopedReplayFrame::Pushed(Some(s)) | ScopedReplayFrame::DeferredEmpty(_, Some(s)) => s,
            _ => Self::resolve_scoped_replay_scope_slow(t, frames),
        }
    }

    #[inline(never)]
    /// Rust-only (performance divergence): pure `EnterEmptyScope` frames (containing no nested
    /// declaring `EnterScope` or `Delegate`) are never pushed onto `NodeTraversal`'s scope stack,
    /// so every reference inside one shares the exact same lazily created child `ScopeId`.
    fn resolve_scoped_replay_scope_slow(
        t: &mut NodeTraversal<'_>,
        frames: &mut [ScopedReplayFrame],
    ) -> ScopeId {
        let last_pushed = frames
            .iter()
            .rposition(|f| matches!(f, ScopedReplayFrame::Pushed(_)))
            .expect("base frame is always Pushed");
        let mut parent = match frames[last_pushed] {
            ScopedReplayFrame::Pushed(Some(s)) => s,
            ScopedReplayFrame::Pushed(None) => {
                let s = t.get_scope();
                frames[last_pushed] = ScopedReplayFrame::Pushed(Some(s));
                s
            }
            ScopedReplayFrame::DeferredEmpty(_, _) => unreachable!(),
        };
        for frame in &mut frames[last_pushed + 1..] {
            if let ScopedReplayFrame::DeferredEmpty(root_node, cached) = frame {
                parent = match *cached {
                    Some(s) => s,
                    None => {
                        let s = ScopeId::create_child_scope(t.get_compiler(), parent, *root_node);
                        *cached = Some(s);
                        s
                    }
                };
            }
        }
        parent
    }

    /// Rust-only (performance divergence): `replay_body_sites` for a body in which nested scopes
    /// declare `let`/`const` bindings (`FunctionBodySites::declares_in_nested_scopes`), in a
    /// normalized tree. The traversal is made to enter and leave every nested scope, so each
    /// scope is created with the parent the traversal would give it, when a reference in it or
    /// the behavior asks for it; a scope that declares bindings has its exit reported to the
    /// behavior where the traversal would report it. `self.body_bindings` holds the binding of
    /// every spelling visible from the body's own scope; a spelling without one is declared in
    /// a nested scope (or nowhere) and is resolved at its first site, from the scope there.
    /// Entries of the reference map are made at the first site of a spelling, as the traversal
    /// makes them.
    /// With `jumps`, a site that names a pending hoisted function jumps to it after adding the
    /// reference, as in `replay_body_sites_with_jumps`.
    fn replay_scoped_body_sites(
        &mut self,
        t: &mut NodeTraversal<'_>,
        body: &function_body::FunctionBodySites,
        root_scope: Option<ScopeId>,
        jumps: bool,
        max_note_depth: Option<i32>,
    ) {
        self.replay_block_stack.clear();
        self.body_names_seen.clear();
        self.body_names_seen.resize(body.first_names.len(), false);
        self.scoped_replay_scopes.clear();
        self.scoped_replay_scopes
            .push(ScopedReplayFrame::Pushed(root_scope));
        let defer_empty = !SyntacticScopeCache::is_verifying();
        let observe = self.behavior.observes_replayed_references();
        let can_read_skip = !observe
            && root_scope.is_some_and(|s| s.is_function_block_scope(t.get_compiler()))
            && (self.behavior.inline_vars_read_skip()
                || self.behavior.verify_inline_vars_read_skip());
        let fast_inline = can_read_skip && self.behavior.inline_vars_read_skip();
        let body_scope_depth = root_scope.map_or(0, |s| s.get_depth(t.get_compiler()));
        for site in &body.sites {
            match site.decode() {
                SiteKind::Reference(name, slot) => {
                    let slot = slot as usize;
                    if !self.body_names_seen[slot] {
                        t.position_at_node(name);
                        self.body_names_seen[slot] = true;
                        let mut b = self.body_bindings[slot];
                        if b.var.is_none() && self.needs_name(t, name) {
                            let scope = Self::resolve_scoped_replay_scope(
                                t,
                                &mut self.scoped_replay_scopes,
                            );
                            b.var = scope.get_var_of_node(t.get_compiler(), name);
                            match b.var {
                                None => self.note_unresolved(name),
                                Some(v) => {
                                    if let Some(max_d) = max_note_depth {
                                        let c = t.get_compiler();
                                        b.needs_note = v.get_scope(c).get_depth(c) < max_d;
                                    }
                                }
                            }
                        }
                        if let Some(v) = b.var.filter(|&v| {
                            (self.var_filter)(t.get_compiler(), v)
                                && self.behavior.needs_variable(t.get_compiler(), v)
                        }) {
                            let mut sat_handled = false;
                            if can_read_skip
                                && !b.may_jump
                                && v.get_scope(t.get_compiler()).get_depth(t.get_compiler())
                                    < body_scope_depth
                            {
                                let cached_sat = self.var_sat.get(v.index()).copied().unwrap_or(0);
                                if fast_inline && cached_sat == VAR_SAT_FULL {
                                    sat_handled = true;
                                } else if fast_inline && cached_sat == VAR_SAT_READ_ALWAYS {
                                    if let Some((idx, _, _)) = self.reference_map.get_full(&v) {
                                        b.index = Some(idx);
                                        b.lvalues_only = true;
                                        sat_handled = true;
                                    }
                                } else {
                                    let base = self.block_stack.back().expect("getLast");
                                    if let Some((idx, _, refs)) = self.reference_map.get_full(&v) {
                                        let sat = Self::classify_inline_vars_saturation(
                                            t.get_compiler(),
                                            v,
                                            refs,
                                            base,
                                        );
                                        if sat != 0 {
                                            if fast_inline {
                                                if sat == VAR_SAT_FULL {
                                                    Self::set_var_sat(
                                                        &mut self.var_sat,
                                                        v,
                                                        VAR_SAT_FULL,
                                                    );
                                                } else {
                                                    if sat == VAR_SAT_READ_ALWAYS {
                                                        Self::set_var_sat(
                                                            &mut self.var_sat,
                                                            v,
                                                            VAR_SAT_READ_ALWAYS,
                                                        );
                                                    }
                                                    b.index = Some(idx);
                                                    b.lvalues_only = true;
                                                }
                                            } else {
                                                b.index = Some(idx);
                                                self.behavior.note_verify_read_saturated(v);
                                            }
                                            sat_handled = true;
                                        }
                                    }
                                }
                            }
                            if !sat_handled {
                                let entry = self.reference_map.entry(v);
                                b.index = Some(entry.index());
                                entry.or_default();
                            }
                        }
                        self.body_bindings[slot] = b;
                    }
                    let b = self.body_bindings[slot];
                    let emit_ref = b.index.is_some()
                        && (!b.lvalues_only || Reference::is_lvalue_node(t, name));
                    if emit_ref {
                        t.position_at_node(name);
                        let block = Self::materialize_replay_block(
                            t,
                            &self.block_stack,
                            &mut self.replay_block_stack,
                        );
                        let ref_scope =
                            Self::resolve_scoped_replay_scope(t, &mut self.scoped_replay_scopes);
                        if b.needs_note
                            && let Some(var) = b.var
                        {
                            self.note_reference(t.get_compiler(), var, name, &block);
                        }
                        let references = Rc::make_mut(&mut self.reference_map[b.index.unwrap()]);
                        references.add(Reference::in_scope(name, t, block, ref_scope));
                        if observe {
                            let reference = references.references.last().expect("just added");
                            self.behavior.after_replayed_reference(t, reference);
                        }
                    } else if b.needs_note
                        && let Some(var) = b.var
                    {
                        t.position_at_node(name);
                        let block = Self::materialize_replay_block(
                            t,
                            &self.block_stack,
                            &mut self.replay_block_stack,
                        );
                        self.note_reference(t.get_compiler(), var, name, &block);
                    }
                    if jumps
                        && b.may_jump
                        && let Some(var) = b.var
                    {
                        if self
                            .pending_hoisted_function(t.get_compiler(), var)
                            .is_some()
                        {
                            t.position_at_node(name);
                            let ref_scope = Self::resolve_scoped_replay_scope(
                                t,
                                &mut self.scoped_replay_scopes,
                            );
                            let bindings = std::mem::take(&mut self.body_bindings);
                            let seen = std::mem::take(&mut self.body_names_seen);
                            let blocks = std::mem::take(&mut self.replay_block_stack);
                            let scopes = std::mem::take(&mut self.scoped_replay_scopes);
                            self.maybe_jump_to_hoisted_function(var, t, ref_scope);
                            self.body_bindings = bindings;
                            self.body_names_seen = seen;
                            self.replay_block_stack = blocks;
                            self.scoped_replay_scopes = scopes;
                        }
                        self.body_bindings[slot].may_jump = false;
                    }
                }
                SiteKind::EnterBlock(n) => self.replay_block_stack.push((n, None)),
                SiteKind::ExitBlock(n) => {
                    let (root, _) = self.replay_block_stack.pop().expect("removeLast");
                    check_state!(root == n, &n.to_string(t));
                }
                SiteKind::EnterEmptyScope(n, needs_push) => {
                    if defer_empty && !needs_push {
                        self.scoped_replay_scopes
                            .push(ScopedReplayFrame::DeferredEmpty(n, None));
                    } else {
                        t.push_scope_root_quietly(n);
                        self.scoped_replay_scopes
                            .push(ScopedReplayFrame::Pushed(None));
                    }
                }
                SiteKind::EnterScope(n) => {
                    debug_assert!(matches!(
                        self.scoped_replay_scopes.last(),
                        Some(ScopedReplayFrame::Pushed(_))
                    ));
                    t.push_scope_root_quietly(n);
                    self.scoped_replay_scopes
                        .push(ScopedReplayFrame::Pushed(None));
                    if self.behavior.needs_enter_scope() {
                        self.behavior.after_enter_scope(t);
                    }
                }
                SiteKind::ExitEmptyScope => {
                    if matches!(
                        self.scoped_replay_scopes.pop(),
                        Some(ScopedReplayFrame::Pushed(_))
                    ) {
                        t.pop_scope_root_quietly();
                    }
                }
                SiteKind::ExitScope => {
                    // What `exit_scope` does for a scope that is not a hoist scope.
                    let Self {
                        behavior,
                        reference_map,
                        ..
                    } = self;
                    behavior.after_exit_scope(t, &CollectedReferenceMap { reference_map });
                    if let Some(cache) = self.subtree_cache {
                        self.after_scope_exit_report(t, cache);
                    }
                    t.pop_scope_root_quietly();
                    self.scoped_replay_scopes.pop();
                }
                SiteKind::Delegate(n) => {
                    // The traversal of the delegated node finds the scopes and basic blocks the
                    // traversal of the body would have entered around it, and may replay other
                    // bodies, so this replay's state is put aside.
                    debug_assert!(matches!(
                        self.scoped_replay_scopes.last(),
                        Some(ScopedReplayFrame::Pushed(_))
                    ));
                    // Rust-only (performance divergence): fast-skip a delegated `FUNCTION` that
                    // `can_skip_entire_function_subtree`, `try_skip_clean_subtree`, or
                    // `try_skip_function_with_no_needed_names` accepts without saving/restoring
                    // replay buffers or invoking `NodeTraversal::handle_function`.
                    let mut materialized_for_delegate = None;
                    if n.is_function(t) && self.narrow_scope.is_none() {
                        let parent_node = n.get_parent(t);
                        let is_hoisted_decl = self.collect_hoisted_functions_in_reference_order
                            && parent_node.is_none_or(|p| {
                                matches!(
                                    p.get_token(t),
                                    Token::BLOCK
                                        | Token::SCRIPT
                                        | Token::MODULE_BODY
                                        | Token::EXPORT
                                )
                            })
                            && NodeUtil::is_hoisted_function_declaration(t, n);
                        if is_hoisted_decl && self.collected_hoisted_functions.contains(&n) {
                            continue;
                        }
                        if self.subtree_cache.is_none()
                            && !self.behavior.use_inline_vars_clean_cache()
                            && !self.behavior.infer_consts_leaf_fast_path()
                            && self.behavior.vrc_leaf_fast_path().is_none()
                            && !self.behavior.is_verifying_skip()
                        {
                            if self
                                .behavior
                                .can_skip_entire_function_subtree_with_compiler(t.get_compiler(), n)
                            {
                                if is_hoisted_decl && self.collected_hoisted_functions.insert(n) {
                                    self.behavior.on_hoisted_function_collected(n);
                                }
                                self.note_unrecorded_skip();
                                continue;
                            }
                            if !is_hoisted_decl
                                && self.behavior.can_skip_function_with_no_needed_names(t, n)
                                && self.try_skip_function_with_no_needed_names(t, n, parent_node)
                            {
                                self.note_unrecorded_skip();
                                continue;
                            }
                        } else if self.subtree_cache.is_none()
                            && !self.behavior.use_inline_vars_clean_cache()
                            && (*VRC_PARALLEL_LEAF_MODE == ParallelAnalysisMode::On
                                || self.behavior.infer_consts_force_precompute_small())
                            && (self.behavior.vrc_leaf_fast_path().is_some()
                                || self.behavior.infer_consts_leaf_fast_path())
                        {
                            let is_vrc = self.behavior.vrc_leaf_fast_path().is_some();
                            let has_leaf = if is_vrc {
                                self.precomputed_vrc_leaves.contains_key(&n)
                            } else {
                                self.precomputed_infer_leaves.contains_key(&n)
                            };
                            if has_leaf {
                                let depth = self.block_stack.len();
                                if !self.replay_block_stack.is_empty() {
                                    Self::materialize_replay_block(
                                        t,
                                        &self.block_stack,
                                        &mut self.replay_block_stack,
                                    );
                                    for (_, block) in &self.replay_block_stack {
                                        self.block_stack
                                            .push_back(block.clone().expect("materialized block"));
                                    }
                                }
                                let inserted_hoisted =
                                    is_hoisted_decl && self.collected_hoisted_functions.insert(n);
                                let skipped = if is_vrc {
                                    self.try_vrc_leaf_function(t, n, parent_node)
                                } else {
                                    self.try_infer_consts_leaf_function(t, n, parent_node)
                                };
                                if skipped {
                                    if inserted_hoisted {
                                        self.behavior.on_hoisted_function_collected(n);
                                    }
                                    self.block_stack.truncate(depth);
                                    self.note_unrecorded_skip();
                                    continue;
                                }
                                if inserted_hoisted {
                                    self.collected_hoisted_functions.swap_remove(&n);
                                }
                                materialized_for_delegate = Some(depth);
                            }
                        } else if !is_hoisted_decl
                            && let Some(cache) = self.subtree_cache
                            && *clean_subtree::MODE != clean_subtree::Mode::Verify
                            && !self.behavior.use_inline_vars_clean_cache()
                            && !self.behavior.infer_consts_leaf_fast_path()
                            && self.behavior.vrc_leaf_fast_path().is_none()
                        {
                            let depth = self.block_stack.len();
                            if !self.replay_block_stack.is_empty() {
                                Self::materialize_replay_block(
                                    t,
                                    &self.block_stack,
                                    &mut self.replay_block_stack,
                                );
                                for (_, block) in &self.replay_block_stack {
                                    self.block_stack
                                        .push_back(block.clone().expect("materialized block"));
                                }
                            }
                            if self.try_skip_clean_subtree(t, n, parent_node, cache) {
                                self.block_stack.truncate(depth);
                                continue;
                            }
                            materialized_for_delegate = Some(depth);
                            self.skip_clean_subtree_once = Some(n);
                        }
                    }
                    let parent = n.get_parent(t).expect("a delegated node has a parent");
                    let depth = match materialized_for_delegate {
                        Some(d) => d,
                        None => {
                            let d = self.block_stack.len();
                            if !self.replay_block_stack.is_empty() {
                                Self::materialize_replay_block(
                                    t,
                                    &self.block_stack,
                                    &mut self.replay_block_stack,
                                );
                                for (_, block) in &self.replay_block_stack {
                                    self.block_stack
                                        .push_back(block.clone().expect("materialized block"));
                                }
                            }
                            d
                        }
                    };
                    let bindings = std::mem::take(&mut self.body_bindings);
                    let seen = std::mem::take(&mut self.body_names_seen);
                    let blocks = std::mem::take(&mut self.replay_block_stack);
                    let scopes = std::mem::take(&mut self.scoped_replay_scopes);
                    t.traverse_replayed_child(n, parent, self);
                    self.body_bindings = bindings;
                    self.body_names_seen = seen;
                    self.replay_block_stack = blocks;
                    self.scoped_replay_scopes = scopes;
                    self.block_stack.truncate(depth);
                }
            }
        }
    }

    /// Rust-only (performance divergence): replays `sites` using `self.body_bindings`,
    /// lazily materializing both nested `BasicBlock`s and nested empty `ScopeId`s only when an
    /// active reference actually fires inside them.
    fn replay_body_sites(
        &mut self,
        t: &mut NodeTraversal<'_>,
        sites: &[Site],
        root_scope: ScopeId,
    ) {
        self.replay_scope_stack.clear();
        self.replay_block_stack.clear();
        let observe = self.behavior.observes_replayed_references();
        for site in sites {
            match site.decode() {
                SiteKind::Reference(name, binding) => {
                    let b = self.body_bindings[binding as usize];
                    let emit_ref = b.index.is_some()
                        && (!b.lvalues_only || Reference::is_lvalue_node(t, name));
                    if !emit_ref && !b.needs_note {
                        continue;
                    }
                    t.position_at_node(name);
                    let block = Self::materialize_replay_block(
                        t,
                        &self.block_stack,
                        &mut self.replay_block_stack,
                    );
                    if b.needs_note
                        && let Some(var) = b.var
                    {
                        self.note_reference(t.get_compiler(), var, name, &block);
                    }
                    if emit_ref {
                        let ref_scope = if self.replay_scope_stack.is_empty() {
                            root_scope
                        } else {
                            Self::materialize_replay_scope(
                                t,
                                root_scope,
                                &mut self.replay_scope_stack,
                            )
                        };
                        let references = Rc::make_mut(&mut self.reference_map[b.index.unwrap()]);
                        references.add(Reference::in_scope(name, t, block, ref_scope));
                        if observe {
                            let reference = references.references.last().expect("just added");
                            self.behavior.after_replayed_reference(t, reference);
                        }
                    }
                }
                SiteKind::EnterBlock(n) => self.replay_block_stack.push((n, None)),
                SiteKind::ExitBlock(n) => {
                    let (root, _) = self.replay_block_stack.pop().expect("removeLast");
                    check_state!(root == n, &n.to_string(t));
                }
                SiteKind::EnterEmptyScope(n, _) | SiteKind::EnterScope(n) => {
                    self.replay_scope_stack.push((n, None));
                }
                SiteKind::ExitEmptyScope | SiteKind::ExitScope => {
                    self.replay_scope_stack.pop();
                }
                SiteKind::Delegate(_) => unreachable!("sites of a leaf body delegate nothing"),
            }
        }
    }

    /// Rust-only (performance divergence): `replay_body_sites` for a body (with one scope) in which
    /// a name resolves to a hoisted function the traversal has not collected yet. At each site
    /// that names a still pending one, after adding the reference, it jumps to the function as
    /// `visit` does (`maybe_jump_to_hoisted_function`), with its own state put aside, since the
    /// jump may replay other bodies. The jumped-to function is not in this body, which declares
    /// no function, and what its scope exits change lies inside it (for a behavior that opts in,
    /// `Behavior::scope_exits_change_only_their_scopes`), so the sites of this body stay
    /// valid. Entries of the reference map are made at the first site of a spelling, as the
    /// traversal makes them, so that the entries the jump makes keep their place among them.
    fn replay_body_sites_with_jumps(
        &mut self,
        t: &mut NodeTraversal<'_>,
        sites: &[Site],
        root_scope: ScopeId,
    ) {
        self.replay_scope_stack.clear();
        self.replay_block_stack.clear();
        self.body_names_seen.clear();
        self.body_names_seen.resize(self.body_bindings.len(), false);
        let observe = self.behavior.observes_replayed_references();
        for site in sites {
            match site.decode() {
                SiteKind::Reference(name, slot) => {
                    let slot = slot as usize;
                    let Some(var) = self.body_bindings[slot].var else {
                        continue;
                    };
                    t.position_at_node(name);
                    if !self.body_names_seen[slot] {
                        self.body_names_seen[slot] = true;
                        if (self.var_filter)(t.get_compiler(), var)
                            && self.behavior.needs_variable(t.get_compiler(), var)
                        {
                            let entry = self.reference_map.entry(var);
                            self.body_bindings[slot].index = Some(entry.index());
                            entry.or_default();
                        }
                    }
                    let b = self.body_bindings[slot];
                    let mut ref_scope = None;
                    if let Some(index) = b.index {
                        let scope = if self.replay_scope_stack.is_empty() {
                            root_scope
                        } else {
                            Self::materialize_replay_scope(
                                t,
                                root_scope,
                                &mut self.replay_scope_stack,
                            )
                        };
                        ref_scope = Some(scope);
                        let block = Self::materialize_replay_block(
                            t,
                            &self.block_stack,
                            &mut self.replay_block_stack,
                        );
                        if b.needs_note {
                            self.note_reference(t.get_compiler(), var, name, &block);
                        }
                        let references = Rc::make_mut(&mut self.reference_map[index]);
                        references.add(Reference::in_scope(name, t, block, scope));
                        if observe {
                            let reference = references.references.last().expect("just added");
                            self.behavior.after_replayed_reference(t, reference);
                        }
                    } else if b.needs_note {
                        let block = Self::materialize_replay_block(
                            t,
                            &self.block_stack,
                            &mut self.replay_block_stack,
                        );
                        self.note_reference(t.get_compiler(), var, name, &block);
                    }
                    if b.may_jump {
                        if self
                            .pending_hoisted_function(t.get_compiler(), var)
                            .is_some()
                        {
                            let scope = ref_scope.unwrap_or_else(|| {
                                if self.replay_scope_stack.is_empty() {
                                    root_scope
                                } else {
                                    Self::materialize_replay_scope(
                                        t,
                                        root_scope,
                                        &mut self.replay_scope_stack,
                                    )
                                }
                            });
                            let bindings = std::mem::take(&mut self.body_bindings);
                            let seen = std::mem::take(&mut self.body_names_seen);
                            let scopes = std::mem::take(&mut self.replay_scope_stack);
                            let blocks = std::mem::take(&mut self.replay_block_stack);
                            self.maybe_jump_to_hoisted_function(var, t, scope);
                            self.body_bindings = bindings;
                            self.body_names_seen = seen;
                            self.replay_scope_stack = scopes;
                            self.replay_block_stack = blocks;
                        }
                        self.body_bindings[slot].may_jump = false;
                    }
                }
                SiteKind::EnterBlock(n) => self.replay_block_stack.push((n, None)),
                SiteKind::ExitBlock(n) => {
                    let (root, _) = self.replay_block_stack.pop().expect("removeLast");
                    check_state!(root == n, &n.to_string(t));
                }
                SiteKind::EnterEmptyScope(n, _) | SiteKind::EnterScope(n) => {
                    self.replay_scope_stack.push((n, None));
                }
                SiteKind::ExitEmptyScope | SiteKind::ExitScope => {
                    self.replay_scope_stack.pop();
                }
                SiteKind::Delegate(_) => unreachable!("sites of a leaf body delegate nothing"),
            }
        }
    }

    fn materialize_replay_block(
        ast: &Ast,
        base_stack: &VecDeque<Rc<BasicBlock>>,
        replay_stack: &mut [(NodeId, Option<Rc<BasicBlock>>)],
    ) -> Rc<BasicBlock> {
        let Some(last) = replay_stack.last() else {
            return base_stack.back().expect("getLast").clone();
        };
        if let Some(b) = &last.1 {
            return b.clone();
        }
        let mut parent = base_stack.back().cloned();
        for (root_node, cached) in replay_stack.iter_mut() {
            let block = match cached {
                Some(b) => b.clone(),
                None => {
                    let b = BasicBlock::new(ast, parent, *root_node);
                    *cached = Some(b.clone());
                    b
                }
            };
            parent = Some(block);
        }
        parent.expect("non-empty replay block stack")
    }

    /// Rust-only (performance divergence): fast-path skip for unchanged leaf functions recorded
    /// in `InlineVarsCleanCache`. Records any outer-scope function-declaration name and any
    /// references to free variables resolving outside `fn_node` while skipping `fn_node`'s own
    /// local variables and `InliningBehavior::do_inlines_for_scope`.
    fn try_skip_clean_leaf_function(
        &mut self,
        t: &mut NodeTraversal<'_>,
        fn_node: NodeId,
        parent: Option<NodeId>,
    ) -> bool {
        let Some((cached_stamp, free)) = t
            .get_compiler()
            .inline_vars_clean_cache
            .clean_leaves
            .get(&fn_node)
            .map(|entry| (entry.fn_stamp, entry.free.clone()))
        else {
            return false;
        };
        let stamp = SyntacticScopeCache::subtree_stamp_with_flags(t.get_compiler(), fn_node);
        if cached_stamp != stamp {
            t.get_compiler()
                .inline_vars_clean_cache
                .clean_leaves
                .remove(&fn_node);
            return false;
        }
        let enclosing_scope = t.get_scope();
        let max_note_depth = clean_subtree::max_visible_note_frame_depth(&self.frames);
        self.free_vars_scratch.clear();
        // Rust-only (performance divergence): with a free name of a pending hoisted function, the
        // free sites are replayed with jumps (`replay_body_sites_with_jumps`); `jump_bindings`
        // holds the binding of every needed free name.
        let mut pending_jump = false;
        let mut any_needs_note = false;
        let mut jump_bindings = std::mem::take(&mut self.body_bindings);
        jump_bindings.clear();
        if let Some(free) = &free {
            for (slot, &name) in free.first_names.iter().enumerate() {
                t.position_at_node(name);
                if !self.needs_name(t, name) {
                    jump_bindings.push(BodyBinding::default());
                    continue;
                }
                let var = enclosing_scope.get_var_of_node(t.get_compiler(), name);
                if var.is_none() {
                    self.note_unresolved(name);
                }
                let needs_note = max_note_depth.is_some_and(|max_d| {
                    var.is_some_and(|v| {
                        let c = t.get_compiler();
                        v.get_scope(c).get_depth(c) < max_d
                    })
                });
                any_needs_note |= needs_note;
                let may_jump = self.collect_hoisted_functions_in_reference_order
                    && var.is_some_and(|v| {
                        self.pending_hoisted_function(t.get_compiler(), v).is_some()
                    });
                if may_jump {
                    if !*REPLAY_JUMPS || !self.behavior.scope_exits_change_only_their_scopes() {
                        self.body_bindings = jump_bindings;
                        return false;
                    }
                    pending_jump = true;
                }
                jump_bindings.push(BodyBinding {
                    var,
                    index: None,
                    lvalues_only: false,
                    needs_note,
                    may_jump,
                });
                if let Some(v) = var
                    && (self.var_filter)(t.get_compiler(), v)
                    && self.behavior.needs_variable(t.get_compiler(), v)
                {
                    self.free_vars_scratch.push((slot as u32, v, true, false));
                }
            }
        }
        self.body_bindings = jump_bindings;

        let is_fn_decl = parent.is_some() && NodeUtil::is_function_declaration(t, fn_node);
        let boundary = BasicBlock::is_block_boundary(t, fn_node, parent);
        // The frames note free references the filter rejects too (`clean_subtree`).
        let has_free_refs = !self.free_vars_scratch.is_empty() || pending_jump || any_needs_note;
        if boundary && (is_fn_decl || has_free_refs) {
            self.push_new_block(t, fn_node);
        }
        if is_fn_decl {
            let fn_name = fn_node.get_first_child(t).unwrap();
            t.position_at_node(fn_name);
            if self.needs_name(t, fn_name) {
                match enclosing_scope.get_var_of_node(t.get_compiler(), fn_name) {
                    Some(v) => {
                        self.add_reference(v, fn_name, t, enclosing_scope);
                    }
                    None => self.note_unresolved(fn_name),
                }
            }
        }
        if pending_jump {
            let free = free.as_ref().expect("a pending jump implies free sites");
            let body = fn_node.get_last_child(t).expect("function body");
            let (compiler, scope_creator) = t.get_compiler_and_scope_creator();
            let fn_scope = scope_creator.create_scope(compiler, fn_node, Some(enclosing_scope));
            let body_scope = scope_creator.create_scope(compiler, body, Some(fn_scope));
            // The blocks of the function's scope and of its body's, both hoist scopes.
            self.push_new_block(t, fn_node);
            self.push_new_block(t, body);
            self.replay_body_sites_with_jumps(t, &free.sites, body_scope);
            self.pop_last_block(t, body);
            self.pop_last_block(t, fn_node);
        } else if has_free_refs {
            let free = free.as_ref().expect("free refs imply free sites");
            let body = fn_node.get_last_child(t).expect("function body");
            for i in 0..self.free_vars_scratch.len() {
                let (slot, v, _, _) = self.free_vars_scratch[i];
                let entry = self.reference_map.entry(v);
                self.body_bindings[slot as usize].index = Some(entry.index());
                entry.or_default();
            }
            let (compiler, scope_creator) = t.get_compiler_and_scope_creator();
            let fn_scope = scope_creator.create_scope(compiler, fn_node, Some(enclosing_scope));
            let body_scope = scope_creator.create_scope(compiler, body, Some(fn_scope));
            self.push_new_block(t, fn_node);
            self.push_new_block(t, body);
            self.replay_body_sites(t, &free.sites, body_scope);
            self.pop_last_block(t, body);
            self.pop_last_block(t, fn_node);
        }
        if boundary && (is_fn_decl || has_free_refs) {
            self.pop_last_block(t, fn_node);
        }
        true
    }

    /// Rust-only (performance divergence): evaluates `InferConsts` directly for simple-param leaf
    /// functions using cached `FunctionBodySites`, avoiding allocating `ScopeId`, `VarId`,
    /// `BasicBlock`, and `Reference` objects for all local variables and parameters while still
    /// recording any active outer-scope references identically to normal traversal.
    /// Rust-only (performance divergence): replays a worker-precomputed `VariableReferenceCheck`
    /// leaf function (`PrecomputedVrcLeaf`) without allocating local scopes or `Reference`s,
    /// emitting diagnostics and `InferConstsHandoff` decisions in exact post-order and recording
    /// only free outer references.
    fn try_vrc_leaf_function(
        &mut self,
        t: &mut NodeTraversal<'_>,
        fn_node: NodeId,
        parent: Option<NodeId>,
    ) -> bool {
        let enclosing_scope = t.get_scope();
        self.try_vrc_leaf_function_in_scope(t, fn_node, parent, enclosing_scope)
    }

    fn try_vrc_leaf_function_in_scope(
        &mut self,
        t: &mut NodeTraversal<'_>,
        fn_node: NodeId,
        parent: Option<NodeId>,
        enclosing_scope: ScopeId,
    ) -> bool {
        let Some(leaf) = self.precomputed_vrc_leaves.remove(&fn_node) else {
            return false;
        };
        let Some(body) = fn_node.get_last_child(t) else {
            return false;
        };
        let fn_name = fn_node.get_first_child(t).unwrap();
        let is_fn_decl = parent.is_some() && NodeUtil::is_function_declaration(t, fn_node);
        if is_fn_decl {
            t.position_at_node(fn_name);
            if self.collect_hoisted_functions_in_reference_order
                && self.needs_name(t, fn_name)
                && let Some(v) = enclosing_scope.get_var_of_node(t.get_compiler(), fn_name)
                && self.pending_hoisted_function(t.get_compiler(), v).is_some()
            {
                return false;
            }
        }
        self.free_vars_scratch.clear();
        let mut any_pending_jump = false;
        for (free_idx, &first_name) in leaf.free_first_names.iter().enumerate() {
            t.position_at_node(first_name);
            if !self.needs_name(t, first_name) {
                continue;
            }
            let var = enclosing_scope.get_var_of_node(t.get_compiler(), first_name);
            let may_jump = self.collect_hoisted_functions_in_reference_order
                && var
                    .is_some_and(|v| self.pending_hoisted_function(t.get_compiler(), v).is_some());
            if may_jump {
                if !leaf.diags.is_empty() || !*REPLAY_JUMPS {
                    return false;
                }
                any_pending_jump = true;
            }
            if let Some(v) = var {
                let accepted = (self.var_filter)(t.get_compiler(), v)
                    && self.behavior.needs_variable(t.get_compiler(), v);
                if accepted || may_jump {
                    self.free_vars_scratch
                        .push((free_idx as u32, v, accepted, may_jump));
                }
            }
        }

        if *VRC_PARALLEL_LEAF_MODE == ParallelAnalysisMode::Verify {
            if any_pending_jump {
                return false;
            }
            let errs_before = t.get_compiler().get_errors();
            let warns_before = t.get_compiler().get_warnings();
            let handoff_before = self.behavior.vrc_verify_handoff_count();
            self.verify_vrc_stack
                .push((fn_node, leaf, errs_before, warns_before, handoff_before));
            return false;
        }

        let boundary = BasicBlock::is_block_boundary(t, fn_node, parent);
        let mut pushed_block = false;
        if is_fn_decl {
            if boundary {
                self.push_new_block(t, fn_node);
                pushed_block = true;
            }
            t.position_at_node(fn_name);
            if self.needs_name(t, fn_name)
                && let Some(v) = enclosing_scope.get_var_of_node(t.get_compiler(), fn_name)
            {
                self.add_reference(v, fn_name, t, enclosing_scope);
            }
        }
        if !self.free_vars_scratch.is_empty() {
            self.emit_precomputed_vrc_or_infer_free_refs(
                t,
                fn_node,
                enclosing_scope,
                leaf.free_first_names.len(),
                &leaf.free_refs,
                leaf.has_free_lvalues,
                any_pending_jump,
                boundary,
                &mut pushed_block,
            );
        }
        self.behavior.replay_vrc_leaf(
            t.get_compiler(),
            body,
            &leaf.diags,
            &leaf.infer_consts_decisions,
        );
        if pushed_block {
            self.pop_last_block(t, fn_node);
        }
        true
    }

    /// Rust-only (performance divergence): whether an outer variable `v` whose references so far
    /// are `refs` is unaffected by adding any non-lvalue read inside a skipped function at `base`
    /// during `VariableReferenceCheck` (with `check_unused_locals = false`) or `InferConsts`.
    #[inline]
    fn is_read_saturated_for_vrc_or_infer(
        ast: &Ast,
        refs: &ReferenceCollection,
        base: &BasicBlock,
    ) -> bool {
        let Some(r0) = refs.references.first() else {
            return false;
        };
        if !r0.is_declaration(ast) {
            return false;
        }
        !r0.is_initializing_declaration(ast)
            || r0
                .get_basic_block()
                .is_some_and(|b0| b0.provably_executes_before(base))
    }

    /// Rust-only (performance divergence): whether `v` cannot be inlined or act as a constant
    /// alias when its first reference (`refs[0]`) is NOT a declaration (e.g., forward-referenced
    /// variable or jumped-to hoisted function).
    #[inline]
    fn can_saturate_on_non_decl_first_ref(compiler: &AbstractCompiler, v: VarId) -> bool {
        let Some(name_node) = v.get_name_node(compiler) else {
            return false;
        };
        if !v.is_declared_or_inferred_const(compiler) {
            return true;
        }
        let ast = &compiler.ast;
        let Some(parent) = name_node.get_parent(ast) else {
            return false;
        };
        if parent.is_function(ast) {
            return true;
        }
        if NodeUtil::is_name_declaration(ast, Some(parent))
            && let Some(val) = name_node.get_first_child(ast)
        {
            return Self::val_cannot_become_immutable_or_alias(ast, val);
        }
        false
    }

    /// Rust-only (performance divergence): whether `val`'s top-level token can never become an
    /// immutable value (`NodeUtil::is_immutable_value`), `this`, or a `NAME` alias even if earlier
    /// variables in the same scope are inlined into its children during `do_inlines_for_scope`
    /// (unlike e.g. `TEMPLATELIT`, `NEG`, `NOT`, `VOID`, `CAST`, which can turn immutable after an
    /// operand is inlined).
    #[inline]
    fn val_cannot_become_immutable_or_alias(ast: &Ast, val: NodeId) -> bool {
        !matches!(
            val.get_token(ast),
            Token::STRINGLIT
                | Token::NUMBER
                | Token::BIGINT
                | Token::NULL
                | Token::TRUE
                | Token::FALSE
                | Token::CAST
                | Token::NOT
                | Token::VOID
                | Token::NEG
                | Token::NAME
                | Token::TEMPLATELIT
                | Token::THIS
        )
    }

    /// Rust-only (performance divergence): whether basic block `b` dominates every possible
    /// reference to variable `v` in `v`'s lexical/hoist scope (global root block, `v`'s exact
    /// scope root block, or `v`'s closest hoist scope block).
    #[inline]
    fn bb_dominates_var_scope(compiler: &AbstractCompiler, v: VarId, b: &BasicBlock) -> bool {
        if b.get_parent().is_none() {
            return true;
        }
        let v_scope = v.get_scope(compiler);
        let root = b.get_root();
        if root == v_scope.get_root_node(compiler) {
            return true;
        }
        v_scope
            .get_closest_hoist_scope(compiler)
            .is_some_and(|hs| root == hs.get_root_node(compiler))
    }

    /// Rust-only (performance divergence): classifies saturation of outer variable `v` at `base`
    /// during `InlineVariables`:
    /// - `VAR_SAT_FULL`: skip BOTH reads and writes (never inlined, never alias-waiting, never
    ///   safe to inline aliases).
    /// - `VAR_SAT_READ_ALWAYS`: skip all non-lvalue reads regardless of `base`.
    /// - `3`: skip all non-lvalue reads at this `base` (requires `provably_executes_before(base)`).
    /// - `0`: not saturated.
    #[inline]
    fn classify_inline_vars_saturation(
        compiler: &AbstractCompiler,
        v: VarId,
        refs: &ReferenceCollection,
        base: &BasicBlock,
    ) -> u8 {
        let ast = &compiler.ast;
        if ast.has_seen_name(closure_rhino::node::WatchedName::Goog)
            || ast.has_seen_name(closure_rhino::node::WatchedName::GoogDollarPrefix)
        {
            return 0;
        }
        // Never saturate implicit `arguments` (read by `vars_in_this_scope_may_be_modified_using_arguments`).
        if v.get_name_node(compiler).is_none() {
            return 0;
        }
        let list = &refs.references;
        let Some(r0) = list.first() else {
            return 0;
        };
        let n0 = r0.get_node();
        let Some(p0) = n0.get_parent(ast) else {
            return 0;
        };
        if n0.is_name(ast) && (p0.is_param_list(ast) || p0.is_catch(ast)) {
            if r0
                .get_basic_block()
                .is_some_and(|b0| Self::bb_dominates_var_scope(compiler, v, b0))
            {
                return VAR_SAT_READ_ALWAYS;
            }
            if r0
                .get_basic_block()
                .is_some_and(|b0| b0.provably_executes_before(base))
            {
                return 3;
            }
            return 0;
        }
        if !r0.is_declaration(ast) {
            return if Self::can_saturate_on_non_decl_first_ref(compiler, v) {
                VAR_SAT_READ_ALWAYS
            } else {
                0
            };
        }
        if r0.is_initializing_declaration(ast) {
            let Some(val) = r0.get_assigned_value(ast) else {
                return 0;
            };
            if !Self::val_cannot_become_immutable_or_alias(ast, val) {
                return 0;
            }
            if list.len() >= 2
                && list[1..]
                    .iter()
                    .any(|r| r.is_lvalue(ast) || r.is_initializing_declaration(ast))
            {
                return VAR_SAT_FULL;
            }
            let r0_bb = r0.get_basic_block();
            let many_or_diff_bb = list.len() >= 3
                || (list.len() == 2
                    && r0_bb
                        .zip(list[1].get_basic_block())
                        .is_some_and(|(b0, b1)| !Rc::ptr_eq(b0, b1)));
            if many_or_diff_bb {
                if r0_bb.is_some_and(|b0| Self::bb_dominates_var_scope(compiler, v, b0)) {
                    return VAR_SAT_READ_ALWAYS;
                }
                if r0_bb.is_some_and(|b0| b0.provably_executes_before(base)) {
                    return 3;
                }
            }
            return 0;
        }
        // `r0` is a non-initializing declaration (e.g. `var x;`).
        if list.len() >= 2 && (p0.is_var(ast) || p0.is_let(ast)) {
            let r1 = &list[1];
            if r1.is_simple_assignment_to_name(ast) && r0.get_input_id() == r1.get_input_id() {
                let Some(val) = r1.get_assigned_value(ast) else {
                    return 0;
                };
                if !Self::val_cannot_become_immutable_or_alias(ast, val) {
                    return 0;
                }
                if list.len() >= 3
                    && list[2..]
                        .iter()
                        .any(|r| r.is_lvalue(ast) || r.is_initializing_declaration(ast))
                {
                    return VAR_SAT_FULL;
                }
                let r0_bb = r0.get_basic_block();
                let r1_bb = r1.get_basic_block();
                let many_or_diff_bb = list.len() >= 4
                    || (list.len() == 3
                        && r0_bb.is_some_and(|b0| {
                            r1_bb.is_some_and(|b1| !Rc::ptr_eq(b0, b1))
                                || list[2]
                                    .get_basic_block()
                                    .is_some_and(|b2| !Rc::ptr_eq(b0, b2))
                        }));
                if many_or_diff_bb {
                    if r1_bb.is_some_and(|b1| Self::bb_dominates_var_scope(compiler, v, b1)) {
                        return VAR_SAT_READ_ALWAYS;
                    }
                    if r1_bb.is_some_and(|b1| b1.provably_executes_before(base)) {
                        return 3;
                    }
                }
                return 0;
            }
            if !v.is_declared_or_inferred_const(compiler)
                && list[1..]
                    .iter()
                    .any(|r| r.is_lvalue(ast) || r.is_declaration(ast))
            {
                return VAR_SAT_FULL;
            }
        }
        0
    }

    #[inline]
    fn get_cached_var_sat(&self, var: VarId) -> u8 {
        self.var_sat.get(var.index()).copied().unwrap_or(0)
    }

    #[inline]
    fn set_var_sat(var_sat: &mut Vec<u8>, var: VarId, state: u8) {
        let idx = var.index();
        if var_sat.len() <= idx {
            var_sat.resize(idx + 1, 0);
        }
        var_sat[idx] = state;
    }

    #[inline]
    fn set_cached_var_sat(&mut self, var: VarId, state: u8) {
        Self::set_var_sat(&mut self.var_sat, var, state);
    }

    /// Rust-only (performance divergence): emits free outer references from a precomputed
    /// `VariableReferenceCheck` or `InferConsts` leaf/non-leaf summary, skipping non-lvalue reads
    /// of already read-saturated outer variables and lazily allocating scope/block structures.
    #[allow(clippy::too_many_arguments)]
    fn emit_precomputed_vrc_or_infer_free_refs(
        &mut self,
        t: &mut NodeTraversal<'_>,
        fn_node: NodeId,
        enclosing_scope: ScopeId,
        free_first_names_len: usize,
        free_refs: &[(NodeId, u32)],
        has_free_lvalues: bool,
        any_pending_jump: bool,
        boundary: bool,
        pushed_block: &mut bool,
    ) {
        let skip_saturated =
            *VRC_PARALLEL_LEAF_MODE != ParallelAnalysisMode::Off && !self.has_visible_clean_frame();
        if skip_saturated && !has_free_lvalues && !any_pending_jump {
            let base = self.block_stack.back().expect("getLast");
            if self.free_vars_scratch.iter().all(|&(_, v, _, _)| {
                self.reference_map
                    .get(&v)
                    .is_some_and(|refs| Self::is_read_saturated_for_vrc_or_infer(t, refs, base))
            }) {
                return;
            }
        }
        if any_pending_jump {
            // Re-entrant hoisted jumps may recurse into `try_vrc_leaf_function` /
            // `try_precomputed_infer_consts_leaf`, so hold per-slot state in local buffers.
            type JumpSlotState = (Option<VarId>, bool, bool, Option<usize>, bool);
            let mut slot_state: Vec<JumpSlotState> =
                vec![(None, false, false, None, false); free_first_names_len];
            {
                let base = self.block_stack.back().expect("getLast");
                for &(slot, v, accepted, may_jump) in &self.free_vars_scratch {
                    let saturated = accepted
                        && skip_saturated
                        && self.reference_map.get(&v).is_some_and(|refs| {
                            Self::is_read_saturated_for_vrc_or_infer(t, refs, base)
                        });
                    slot_state[slot as usize] = (Some(v), accepted, may_jump, None, saturated);
                }
            }
            if boundary && !*pushed_block {
                self.push_new_block(t, fn_node);
                *pushed_block = true;
            }
            let mut empty_fn_scope: Option<ScopeId> = None;
            let mut fn_block: Option<Rc<BasicBlock>> = None;
            for &(name, raw_free_idx) in free_refs {
                let is_lvalue = (raw_free_idx & FREE_REF_LVALUE_BIT) != 0;
                let free_idx = (raw_free_idx & !FREE_REF_LVALUE_BIT) as usize;
                let (Some(var), accepted, may_jump, map_idx, saturated) = slot_state[free_idx]
                else {
                    continue;
                };
                if accepted && (!saturated || is_lvalue) {
                    let index = match map_idx {
                        Some(idx) => idx,
                        None => {
                            let entry = self.reference_map.entry(var);
                            let idx = entry.index();
                            entry.or_default();
                            slot_state[free_idx].3 = Some(idx);
                            idx
                        }
                    };
                    let block = fn_block.get_or_insert_with(|| {
                        BasicBlock::new(t, self.block_stack.back().cloned(), fn_node)
                    });
                    let scope = *empty_fn_scope.get_or_insert_with(|| {
                        ScopeId::create_child_scope(t.get_compiler(), enclosing_scope, fn_node)
                    });
                    t.position_at_node(name);
                    self.note_reference(t.get_compiler(), var, name, block);
                    Rc::make_mut(&mut self.reference_map[index]).add(Reference::in_scope(
                        name,
                        t,
                        block.clone(),
                        scope,
                    ));
                }
                if may_jump
                    && self
                        .pending_hoisted_function(t.get_compiler(), var)
                        .is_some()
                {
                    let scope = *empty_fn_scope.get_or_insert_with(|| {
                        ScopeId::create_child_scope(t.get_compiler(), enclosing_scope, fn_node)
                    });
                    t.position_at_node(name);
                    let saved_bindings = std::mem::take(&mut self.body_bindings);
                    let saved_seen = std::mem::take(&mut self.body_names_seen);
                    let saved_blocks = std::mem::take(&mut self.replay_block_stack);
                    let saved_scopes = std::mem::take(&mut self.scoped_replay_scopes);
                    self.maybe_jump_to_hoisted_function(var, t, scope);
                    self.body_bindings = saved_bindings;
                    self.body_names_seen = saved_seen;
                    self.replay_block_stack = saved_blocks;
                    self.scoped_replay_scopes = saved_scopes;
                    slot_state[free_idx].2 = false;
                }
            }
            return;
        }
        self.vrc_free_bindings.clear();
        self.vrc_free_bindings
            .resize(free_first_names_len, BodyBinding::default());
        {
            let base = self.block_stack.back().expect("getLast");
            for i in 0..self.free_vars_scratch.len() {
                let (slot, v, _, _) = self.free_vars_scratch[i];
                if skip_saturated
                    && let Some((idx, _, refs)) = self.reference_map.get_full(&v)
                    && Self::is_read_saturated_for_vrc_or_infer(t, refs, base)
                {
                    self.vrc_free_bindings[slot as usize] = BodyBinding {
                        var: Some(v),
                        index: Some(idx),
                        lvalues_only: true,
                        needs_note: false,
                        may_jump: false,
                    };
                } else {
                    let entry = self.reference_map.entry(v);
                    self.vrc_free_bindings[slot as usize] = BodyBinding {
                        var: Some(v),
                        index: Some(entry.index()),
                        lvalues_only: false,
                        needs_note: false,
                        may_jump: false,
                    };
                    entry.or_default();
                }
            }
        }
        let mut empty_fn_scope: Option<ScopeId> = None;
        let mut fn_block: Option<Rc<BasicBlock>> = None;
        for &(name, raw_free_idx) in free_refs {
            let is_lvalue = (raw_free_idx & FREE_REF_LVALUE_BIT) != 0;
            let free_idx = (raw_free_idx & !FREE_REF_LVALUE_BIT) as usize;
            let b = self.vrc_free_bindings[free_idx];
            if let Some(index) = b.index {
                if b.lvalues_only && !is_lvalue {
                    continue;
                }
                if boundary && !*pushed_block {
                    self.push_new_block(t, fn_node);
                    *pushed_block = true;
                }
                let block = fn_block.get_or_insert_with(|| {
                    BasicBlock::new(t, self.block_stack.back().cloned(), fn_node)
                });
                let scope = *empty_fn_scope.get_or_insert_with(|| {
                    ScopeId::create_child_scope(t.get_compiler(), enclosing_scope, fn_node)
                });
                t.position_at_node(name);
                if let Some(var) = b.var {
                    self.note_reference(t.get_compiler(), var, name, block);
                }
                Rc::make_mut(&mut self.reference_map[index]).add(Reference::in_scope(
                    name,
                    t,
                    block.clone(),
                    scope,
                ));
            }
        }
    }

    /// Rust-only (performance divergence): replays a worker-precomputed `InferConsts` leaf
    /// function (`PrecomputedInferConstLeaf`) without re-walking `body_sites` on the compiler
    /// thread.
    fn try_precomputed_infer_consts_leaf(
        &mut self,
        t: &mut NodeTraversal<'_>,
        fn_node: NodeId,
        parent: Option<NodeId>,
        leaf: &PrecomputedInferConstLeaf,
    ) -> bool {
        let enclosing_scope = t.get_scope();
        self.try_precomputed_infer_consts_leaf_in_scope(t, fn_node, parent, leaf, enclosing_scope)
    }

    fn try_precomputed_infer_consts_leaf_in_scope(
        &mut self,
        t: &mut NodeTraversal<'_>,
        fn_node: NodeId,
        parent: Option<NodeId>,
        leaf: &PrecomputedInferConstLeaf,
        enclosing_scope: ScopeId,
    ) -> bool {
        if fn_node.get_last_child(t).is_none() {
            return false;
        }
        let fn_name = fn_node.get_first_child(t).unwrap();
        let is_fn_decl = parent.is_some() && NodeUtil::is_function_declaration(t, fn_node);
        if is_fn_decl {
            t.position_at_node(fn_name);
            if self.collect_hoisted_functions_in_reference_order
                && self.needs_name(t, fn_name)
                && let Some(v) = enclosing_scope.get_var_of_node(t.get_compiler(), fn_name)
                && self.pending_hoisted_function(t.get_compiler(), v).is_some()
            {
                return false;
            }
        }
        self.free_vars_scratch.clear();
        let mut any_pending_jump = false;
        for (free_idx, &first_name) in leaf.free_first_names.iter().enumerate() {
            t.position_at_node(first_name);
            if !self.needs_name(t, first_name) {
                continue;
            }
            let var = enclosing_scope.get_var_of_node(t.get_compiler(), first_name);
            let may_jump = self.collect_hoisted_functions_in_reference_order
                && var
                    .is_some_and(|v| self.pending_hoisted_function(t.get_compiler(), v).is_some());
            if may_jump {
                if !*REPLAY_JUMPS {
                    return false;
                }
                any_pending_jump = true;
            }
            if let Some(v) = var {
                let accepted = (self.var_filter)(t.get_compiler(), v)
                    && self.behavior.needs_variable(t.get_compiler(), v);
                if accepted || may_jump {
                    self.free_vars_scratch
                        .push((free_idx as u32, v, accepted, may_jump));
                }
            }
        }

        let compiler = t.get_compiler();
        for &(name_node, declared, inferred) in &leaf.flag_updates {
            if declared {
                name_node.set_declared_constant_var(compiler, true);
            }
            if inferred {
                name_node.set_inferred_constant_var(compiler, true);
            }
        }

        let boundary = BasicBlock::is_block_boundary(t, fn_node, parent);
        let mut pushed_block = false;
        if is_fn_decl {
            if boundary {
                self.push_new_block(t, fn_node);
                pushed_block = true;
            }
            t.position_at_node(fn_name);
            if self.needs_name(t, fn_name)
                && let Some(v) = enclosing_scope.get_var_of_node(t.get_compiler(), fn_name)
            {
                self.add_reference(v, fn_name, t, enclosing_scope);
            }
        }
        if !self.free_vars_scratch.is_empty() {
            self.emit_precomputed_vrc_or_infer_free_refs(
                t,
                fn_node,
                enclosing_scope,
                leaf.free_first_names.len(),
                &leaf.free_refs,
                leaf.has_free_lvalues,
                any_pending_jump,
                boundary,
                &mut pushed_block,
            );
        }
        if pushed_block {
            self.pop_last_block(t, fn_node);
        }
        true
    }

    fn try_infer_consts_leaf_function(
        &mut self,
        t: &mut NodeTraversal<'_>,
        fn_node: NodeId,
        parent: Option<NodeId>,
    ) -> bool {
        let precomputed = self.precomputed_infer_leaves.remove(&fn_node);
        if (*VRC_PARALLEL_LEAF_MODE == ParallelAnalysisMode::On
            || self.behavior.infer_consts_force_precompute_small())
            && let Some(leaf) = &precomputed
            && self.try_precomputed_infer_consts_leaf(t, fn_node, parent, leaf)
        {
            return true;
        }
        if self.infer_leaves_precomputed {
            // Rust-only (performance divergence): `PrecomputePlan::InferConstsLeaf` already
            // evaluated every height 0..=2 function under `root`, so any miss is either a higher
            // non-leaf function or already rejected by the same predicates.
            return false;
        }
        let fn_name = fn_node.get_first_child(t).unwrap();
        let args = fn_name.get_next(t).unwrap();
        let body = args.get_next(t).unwrap();
        if !body.is_block(t) {
            return false;
        }
        let is_fn_decl = parent.is_some() && NodeUtil::is_function_declaration(t, fn_node);
        let is_fn_expr_named =
            !NodeUtil::is_function_declaration(t, fn_node) && !fn_name.get_string_ref(t).is_empty();
        if is_fn_expr_named
            && (!NodeUtil::is_function_expression(t, fn_node)
                || fn_name.get_string_ref(t) == "arguments")
        {
            return false;
        }

        // Validate simple NAME-only parameter list before building local state.
        let mut param = args.get_first_child(t);
        while let Some(p) = param {
            if !p.is_name(t) {
                return false;
            }
            let Some(spelling) = p.string_payload(t) else {
                return false;
            };
            if spelling.is_empty() || spelling == "arguments" {
                return false;
            }
            param = p.get_next(t);
        }

        let Some(body_sites) = FunctionReferenceCache::sites(t.get_compiler(), body) else {
            return false;
        };
        if body_sites.declares_in_nested_scopes {
            return false;
        }

        // Populate `fn_scope` locals (parameters first, then bleeding function expression name,
        // matching `SyntacticScopeCreator#populate`).
        self.infer_locals.clear();
        let mut param = args.get_first_child(t);
        while let Some(p) = param {
            let spelling = p.get_string_ref(t);
            if let Some(existing) = self
                .infer_locals
                .iter_mut()
                .find(|l| l.decl_node.get_string_ref(t) == spelling)
            {
                existing.assign_count = existing.assign_count.saturating_add(1);
            } else {
                self.infer_locals.push(InferConstLocal {
                    decl_node: p,
                    decl_token: Token::PARAM_LIST,
                    assign_count: 1,
                    assign_in_loop: false,
                    seen_first_ref: true,
                    first_is_init_decl: true,
                    init_block_depth: 0,
                    init_block_id: 0,
                    well_defined: true,
                });
            }
            param = p.get_next(t);
        }
        if is_fn_expr_named {
            let spelling = fn_name.get_string_ref(t);
            if let Some(existing) = self
                .infer_locals
                .iter_mut()
                .find(|l| l.decl_node.get_string_ref(t) == spelling)
            {
                existing.assign_count = existing.assign_count.saturating_add(1);
            } else {
                self.infer_locals.push(InferConstLocal {
                    decl_node: fn_name,
                    decl_token: Token::FUNCTION,
                    assign_count: 1,
                    assign_in_loop: false,
                    seen_first_ref: true,
                    first_is_init_decl: true,
                    init_block_depth: 0,
                    init_block_id: 0,
                    well_defined: true,
                });
            }
        }
        let fn_scope_local_count = self.infer_locals.len();

        // Discover `body_scope` declarations from `body_sites` in exact AST order.
        self.infer_slot_to_local.clear();
        self.infer_slot_to_local
            .resize(body_sites.first_names.len(), SLOT_UNASSIGNED);
        for &site in &body_sites.sites {
            let SiteKind::Reference(node, slot) = site.decode() else {
                continue;
            };
            if node.is_import_star(t) {
                return false;
            }
            let p = node.get_parent(t).unwrap();
            let pt = p.get_token(t);
            match pt {
                Token::VAR | Token::LET | Token::CONST => {
                    let spelling = node.get_string_ref(t);
                    if spelling.is_empty() || spelling == "arguments" {
                        return false;
                    }
                    if self.infer_slot_to_local[slot as usize] != SLOT_UNASSIGNED {
                        continue;
                    }
                    if let Some((idx, existing)) = self.infer_locals[..fn_scope_local_count]
                        .iter()
                        .enumerate()
                        .find(|(_, l)| l.decl_node.get_string_ref(t) == spelling)
                    {
                        if existing.decl_token == Token::PARAM_LIST {
                            // `isShadowingAllowed` is false for function parameters: the var
                            // redeclaration resolves to the parameter in `fn_scope`.
                            self.infer_slot_to_local[slot as usize] = idx as u32;
                        } else {
                            // Bleeding function expression name shadowed in body (rare): fall back.
                            return false;
                        }
                    } else {
                        let idx = self.infer_locals.len() as u32;
                        self.infer_locals.push(InferConstLocal {
                            decl_node: node,
                            decl_token: pt,
                            assign_count: 0,
                            assign_in_loop: false,
                            seen_first_ref: false,
                            first_is_init_decl: false,
                            init_block_depth: 0,
                            init_block_id: 0,
                            well_defined: true,
                        });
                        self.infer_slot_to_local[slot as usize] = idx;
                    }
                }
                Token::ARRAY_PATTERN
                | Token::OBJECT_PATTERN
                | Token::STRING_KEY
                | Token::COMPUTED_PROP
                | Token::ITER_REST
                | Token::OBJECT_REST
                | Token::DEFAULT_VALUE
                | Token::DESTRUCTURING_LHS
                | Token::IMPORT
                | Token::IMPORT_SPEC
                | Token::CLASS
                | Token::FUNCTION
                | Token::CATCH
                    if Reference::is_declaration_node(t, node) =>
                {
                    return false;
                }
                _ => {}
            }
        }

        // Resolve all remaining slots: `fn_scope` bindings, implicit `arguments`, or free outer vars.
        let enclosing_scope = t.get_scope();
        if is_fn_decl {
            t.position_at_node(fn_name);
            if self.collect_hoisted_functions_in_reference_order
                && self.needs_name(t, fn_name)
                && let Some(v) = enclosing_scope.get_var_of_node(t.get_compiler(), fn_name)
                && self.pending_hoisted_function(t.get_compiler(), v).is_some()
            {
                return false;
            }
        }
        let is_arrow = fn_node.is_arrow_function(t);
        self.free_vars_scratch.clear();
        for (slot, &first_name) in body_sites.first_names.iter().enumerate() {
            if self.infer_slot_to_local[slot] != SLOT_UNASSIGNED {
                continue;
            }
            let spelling = first_name.get_string_ref(t);
            if spelling.is_empty() {
                return false;
            }
            if let Some(idx) = self.infer_locals[..fn_scope_local_count]
                .iter()
                .position(|l| l.decl_node.get_string_ref(t) == spelling)
            {
                self.infer_slot_to_local[slot] = idx as u32;
                continue;
            }
            if !is_arrow && spelling == "arguments" {
                // Resolves to `fn_scope`'s implicit `arguments` var (`name_node = None`, no-op).
                continue;
            }
            t.position_at_node(first_name);
            if !self.needs_name(t, first_name) {
                continue;
            }
            let var = enclosing_scope.get_var_of_node(t.get_compiler(), first_name);
            if self.collect_hoisted_functions_in_reference_order
                && var.is_some_and(|v| self.pending_hoisted_function(t.get_compiler(), v).is_some())
            {
                return false;
            }
            if let Some(v) = var
                && (self.var_filter)(t.get_compiler(), v)
                && self.behavior.needs_variable(t.get_compiler(), v)
            {
                self.free_vars_scratch.push((slot as u32, v, true, false));
            }
        }

        // Single linear pass over `body_sites.sites` to evaluate all local variables.
        self.infer_block_stack.clear();
        self.infer_block_stack.push((0, false));
        let mut next_block_id: u32 = 1;
        let mut loop_depth: u32 = 0;
        for &site in &body_sites.sites {
            match site.decode() {
                SiteKind::Reference(node, slot) => {
                    let local_idx = self.infer_slot_to_local[slot as usize];
                    if local_idx != SLOT_UNASSIGNED {
                        let local = &mut self.infer_locals[local_idx as usize];
                        let is_init_decl = Reference::is_initializing_declaration_node(t, node);
                        let is_assign = is_init_decl || Reference::is_lvalue_node(t, node);
                        if !local.seen_first_ref {
                            local.seen_first_ref = true;
                            local.first_is_init_decl = is_init_decl;
                            let depth = (self.infer_block_stack.len() - 1) as u32;
                            local.init_block_depth = depth;
                            local.init_block_id = self.infer_block_stack[depth as usize].0;
                        } else if local.well_defined {
                            let depth = local.init_block_depth as usize;
                            if self.infer_block_stack.get(depth).map(|&(id, _)| id)
                                != Some(local.init_block_id)
                            {
                                local.well_defined = false;
                            }
                        }
                        if is_assign {
                            local.assign_count = local.assign_count.saturating_add(1);
                            if loop_depth > 0 {
                                local.assign_in_loop = true;
                            }
                        }
                    }
                }
                SiteKind::EnterBlock(n) => {
                    let is_loop = BasicBlock::is_loop_root(t, n);
                    let id = next_block_id;
                    next_block_id += 1;
                    self.infer_block_stack.push((id, is_loop));
                    if is_loop {
                        loop_depth += 1;
                    }
                }
                SiteKind::ExitBlock(_) => {
                    let (_, is_loop) = self.infer_block_stack.pop().expect("balanced block");
                    if is_loop {
                        loop_depth -= 1;
                    }
                }
                SiteKind::EnterEmptyScope(_, _)
                | SiteKind::ExitEmptyScope
                | SiteKind::EnterScope(_)
                | SiteKind::ExitScope => {}
                SiteKind::Delegate(_) => unreachable!("sites of a leaf body delegate nothing"),
            }
        }

        // Apply `declared_constant_var` and `inferred_constant_var` flags directly on each local.
        let compiler = t.get_compiler();
        for local in &self.infer_locals {
            let name_node = local.decl_node;
            let set_declared = !name_node.is_declared_constant_var(compiler)
                && (local.decl_token == Token::CONST
                    || NodeUtil::get_best_jsdoc_info(compiler, name_node)
                        .is_some_and(|d| d.is_constant()));
            let set_inferred = !name_node.is_inferred_constant_var(compiler)
                && local.assign_count == 1
                && !local.assign_in_loop
                && match local.decl_token {
                    Token::CONST | Token::PARAM_LIST | Token::FUNCTION => true,
                    Token::LET => {
                        !name_node.get_parent(compiler).unwrap().is_let(compiler)
                            || name_node.has_children(compiler)
                    }
                    Token::VAR => local.first_is_init_decl && local.well_defined,
                    _ => false,
                };
            if set_declared {
                name_node.set_declared_constant_var(compiler, true);
            }
            if set_inferred {
                name_node.set_inferred_constant_var(compiler, true);
            }
        }

        // Record outer-scope function declaration name and any active free outer references.
        let boundary = BasicBlock::is_block_boundary(t, fn_node, parent);
        let mut pushed_block = false;
        if is_fn_decl {
            if boundary {
                self.push_new_block(t, fn_node);
                pushed_block = true;
            }
            t.position_at_node(fn_name);
            if self.needs_name(t, fn_name)
                && let Some(v) = enclosing_scope.get_var_of_node(t.get_compiler(), fn_name)
            {
                self.add_reference(v, fn_name, t, enclosing_scope);
            }
        }
        if !self.free_vars_scratch.is_empty() {
            let dedup_reads = *VRC_PARALLEL_LEAF_MODE != ParallelAnalysisMode::Off;
            let skip_saturated = dedup_reads && !self.has_visible_clean_frame();
            self.body_bindings.clear();
            self.body_bindings
                .resize(body_sites.first_names.len(), BodyBinding::default());
            if dedup_reads {
                self.body_names_seen.clear();
                self.body_names_seen
                    .resize(body_sites.first_names.len(), false);
            }
            {
                let base = self.block_stack.back().expect("getLast");
                for i in 0..self.free_vars_scratch.len() {
                    let (slot, v, _, _) = self.free_vars_scratch[i];
                    if skip_saturated
                        && let Some((idx, _, refs)) = self.reference_map.get_full(&v)
                        && Self::is_read_saturated_for_vrc_or_infer(t, refs, base)
                    {
                        self.body_bindings[slot as usize] = BodyBinding {
                            var: Some(v),
                            index: Some(idx),
                            lvalues_only: false,
                            needs_note: false,
                            may_jump: false,
                        };
                        self.body_names_seen[slot as usize] = true;
                    } else {
                        let entry = self.reference_map.entry(v);
                        self.body_bindings[slot as usize] = BodyBinding {
                            var: Some(v),
                            index: Some(entry.index()),
                            lvalues_only: false,
                            needs_note: false,
                            may_jump: false,
                        };
                        entry.or_default();
                    }
                }
            }
            // For any outer variable referenced inside `fn_node`, `fn_node`'s single function
            // BasicBlock and empty child ScopeId give identical `is_assigned_once_in_lifetime`
            // (always false for assignments inside `fn_node`) and `is_well_defined` (every block
            // inside `fn_node` is a descendant of `fn_block`); keep the first read (if not already
            // read-saturated) and all lvalues per outer variable.
            let mut empty_fn_scope: Option<ScopeId> = None;
            let mut fn_block: Option<Rc<BasicBlock>> = None;
            for &site in &body_sites.sites {
                if let SiteKind::Reference(name, slot) = site.decode()
                    && let Some(index) = self.body_bindings[slot as usize].index
                {
                    if dedup_reads && !Reference::is_lvalue_node(t, name) {
                        if self.body_names_seen[slot as usize] {
                            continue;
                        }
                        self.body_names_seen[slot as usize] = true;
                    }
                    if boundary && !pushed_block {
                        self.push_new_block(t, fn_node);
                        pushed_block = true;
                    }
                    let block = fn_block.get_or_insert_with(|| {
                        BasicBlock::new(t, self.block_stack.back().cloned(), fn_node)
                    });
                    let scope = *empty_fn_scope.get_or_insert_with(|| {
                        ScopeId::create_child_scope(t.get_compiler(), enclosing_scope, fn_node)
                    });
                    t.position_at_node(name);
                    if let Some(var) = self.body_bindings[slot as usize].var {
                        self.note_reference(t.get_compiler(), var, name, block);
                    }
                    Rc::make_mut(&mut self.reference_map[index]).add(Reference::in_scope(
                        name,
                        t,
                        block.clone(),
                        scope,
                    ));
                }
            }
        }
        if pushed_block {
            self.pop_last_block(t, fn_node);
        }
        true
    }

    /// Rust-only (performance divergence): skips a top-level statement of a script
    /// (`Behavior::can_skip_top_level_statement`), provided no `NAME` in it references a pending
    /// hoisted global function whose jump may not be deferred (`pending_hoisted_deferrable`). A
    /// name in it is resolved in the global scope, which at worst finds a hoisted function a
    /// local name shadows (one more to check). The statement holds no hoisted function
    /// declaration (those are statements of their own).
    fn try_skip_top_level_statement(&mut self, t: &mut NodeTraversal<'_>, n: NodeId) -> bool {
        self.last_skip_deferred.clear();
        if !self.collect_hoisted_functions_in_reference_order || self.order_free_global_functions {
            return true;
        }
        if self
            .prechecked_clean_stmts
            .as_ref()
            .is_some_and(|stmts| stmts.contains(&n))
        {
            return true;
        }
        let global = t.get_scope();
        if !global.is_global(t.get_compiler()) {
            return false;
        }
        let hoisted_names = self
            .hoisted_global_fn_names
            .get_or_insert_with(|| global.collect_hoisted_function_names(t.get_compiler()));
        if hoisted_names.is_empty() {
            return true;
        }
        let mut hits = Vec::new();
        {
            let ast: &Ast = &t.get_compiler().ast;
            let mut pending = vec![n];
            while let Some(node) = pending.pop() {
                if node.is_name(ast)
                    && let Some(s) = node.string_payload(ast)
                    && hoisted_names.contains(s)
                {
                    hits.push(node);
                }
                let mut child = node.get_first_child(ast);
                while let Some(c) = child {
                    pending.push(c);
                    child = c.get_next(ast);
                }
            }
        }
        let mut visited = Vec::new();
        for name in hits {
            if let Some(v) = global.get_var_of_node(t.get_compiler(), name)
                && let Some((function, scope)) = self.pending_hoisted_function(t.get_compiler(), v)
            {
                if !self.pending_hoisted_deferrable(t, function, scope, &mut visited) {
                    return false;
                }
                if !self.last_skip_deferred.contains(&function) {
                    self.last_skip_deferred.push(function);
                }
            }
        }
        true
    }

    /// Rust-only (performance divergence): skips a top-level (global-scope) function when the
    /// behavior guarantees no local variable inside it needs action and global variables are
    /// ignored, provided no `NAME` inside it references a pending hoisted global function. The
    /// function may also be declared in a class scope at the top level
    /// (`Behavior::skips_global_class_members`): the hoisted functions are those of the global
    /// scope around it, and its names resolve from the class scope as the traversal resolves them.
    fn try_skip_global_function_if_no_pending_hoist(
        &mut self,
        t: &mut NodeTraversal<'_>,
        fn_node: NodeId,
        parent: Option<NodeId>,
    ) -> bool {
        self.last_skip_deferred.clear();
        if !self.collect_hoisted_functions_in_reference_order || self.order_free_global_functions {
            return true;
        }
        if self
            .prechecked_clean_stmts
            .as_ref()
            .is_some_and(|stmts| stmts.contains(&fn_node))
        {
            return true;
        }
        let enclosing_scope = t.get_scope();
        if self.hoisted_global_fn_names.is_none() {
            let compiler = t.get_compiler();
            let mut global = enclosing_scope;
            while let Some(parent) = global.get_parent(compiler) {
                global = parent;
            }
            let names = global.collect_hoisted_function_names(compiler);
            self.behavior.hoisted_names_collected(compiler, &names);
            self.hoisted_global_fn_names = Some(names);
        }
        let hoisted_names = self.hoisted_global_fn_names.as_ref().expect("just made");
        if hoisted_names.is_empty() {
            return true;
        }
        let is_fn_decl = parent.is_some() && NodeUtil::is_function_declaration(t, fn_node);
        // The name of a function expression or arrow function (a declaration's name is none of its
        // own names).
        let fn_name = fn_node.get_first_child(t).unwrap();
        let own_name = (!is_fn_decl
            && fn_name
                .string_payload(t)
                .is_some_and(|s| hoisted_names.contains(s)))
        .then_some(fn_name);
        let verify = self.behavior.verify_hoisted_hits();
        let kept = self.behavior.kept_hoisted_hits(t.get_compiler(), fn_node);
        let hits = match kept {
            Some(hits) if !verify => hits,
            _ => {
                // The free references of a function kept as clean are all its references to
                // variables declared outside it.
                let free = self.subtree_cache.and_then(|cache| {
                    match CleanSubtreeCache::lookup(t.get_compiler(), cache, fn_node) {
                        clean_subtree::CacheLookup::Clean(free, _) => Some(free),
                        _ => None,
                    }
                });
                let hits = match &free {
                    Some(free) if !verify => {
                        let ast: &Ast = &t.get_compiler().ast;
                        let hoisted_names = self.hoisted_global_fn_names.as_ref().expect("made");
                        free.first_names
                            .iter()
                            .copied()
                            .filter(|name| hoisted_names.contains(name.get_string_ref(ast)))
                            .collect()
                    }
                    _ => self.hoisted_name_hits(t, fn_node),
                };
                if verify && let Some(free) = &free {
                    self.verify_free_hoisted_hits(t, fn_node, enclosing_scope, free, &hits);
                }
                self.behavior
                    .keep_hoisted_hits(t.get_compiler(), fn_node, &hits);
                hits.into_boxed_slice()
            }
        };
        let mut visited = Vec::new();
        for name in own_name.into_iter().chain(hits) {
            if let Some(v) = enclosing_scope.get_var_of_node(t.get_compiler(), name)
                && let Some((function, scope)) = self.pending_hoisted_function(t.get_compiler(), v)
            {
                if !self.pending_hoisted_deferrable(t, function, scope, &mut visited) {
                    return false;
                }
                if !self.last_skip_deferred.contains(&function) {
                    self.last_skip_deferred.push(function);
                }
            }
        }
        true
    }

    /// Rust-only: whether the behavior has the node `n` it was about to let skip traversed instead
    /// (`Behavior::verify_skip`, with the hoisted functions the skip deferred); the region ends
    /// at the visit of `n`.
    fn verify_region(&mut self, t: &mut NodeTraversal<'_>, n: NodeId) -> bool {
        let deferred = std::mem::take(&mut self.last_skip_deferred);
        if self.behavior.verify_skip(t.get_compiler(), n, &deferred) {
            self.verify_regions.push(n);
            true
        } else {
            false
        }
    }

    /// Rust-only: `CLOSURE_RS_HOISTED_HITS=verify`: the free references kept for a clean function
    /// hold every name in it that resolves to a hoisted function not yet collected.
    fn verify_free_hoisted_hits(
        &self,
        t: &mut NodeTraversal<'_>,
        fn_node: NodeId,
        enclosing_scope: ScopeId,
        free: &FreeSites,
        hits: &[NodeId],
    ) {
        for &name in hits {
            let pending = enclosing_scope
                .get_var_of_node(t.get_compiler(), name)
                .and_then(|v| self.pending_hoisted_function(t.get_compiler(), v));
            let ast: &Ast = &t.get_compiler().ast;
            assert!(
                pending.is_none()
                    || free
                        .first_names
                        .iter()
                        .any(|f| f.get_string_ref(ast) == name.get_string_ref(ast)),
                "CLOSURE_RS_HOISTED_HITS=verify: {} in {} is no kept free reference",
                name.get_string_ref(ast).to_string_lossy(),
                fn_node.get_location(ast)
            );
        }
    }

    /// Rust-only (performance divergence): the NAME nodes in the parameters and the body of
    /// `fn_node` whose spelling is that of a hoisted global function (`hoisted_global_fn_names`,
    /// which the caller has computed).
    fn hoisted_name_hits(&self, t: &mut NodeTraversal<'_>, fn_node: NodeId) -> Vec<NodeId> {
        SyntacticScopeCache::drain_changes(t.get_compiler());
        let compiler: &AbstractCompiler = t.get_compiler();
        let hoisted = self.hoisted_global_fn_names.as_ref().unwrap();
        let mut hits: Vec<NodeId> = Vec::new();
        let args = fn_node.get_second_child(compiler).unwrap();
        for n in [args, args.get_next(compiler).unwrap()] {
            FunctionReferenceCache::for_each_spelling(compiler, n, &mut |name| {
                if name
                    .string_payload(compiler)
                    .is_some_and(|s| hoisted.contains(s))
                {
                    hits.push(name);
                }
            });
        }
        hits
    }

    /// Rust-only (performance divergence): whether a skipped function may leave the pending
    /// hoisted function `function` (declared in `scope`) pending, for a behavior that opts in
    /// (`Behavior::defers_skippable_hoisted_functions`): the traversal of the skipped function
    /// would jump to it there. That jump is deferred (to the function's declaration or to another
    /// reference), which no one sees when the function and every pending hoisted function its
    /// traversal would jump to in turn are ones the behavior lets the collector skip
    /// (`can_skip_global_function_if_no_pending_hoist`: they act on no scope exit). The names of
    /// a function are resolved from its declaring scope, which at worst finds a hoisted function
    /// a local name shadows (one more to check). At most `MAX_DEFERRED_HOISTED` functions are
    /// looked at per skip; a function found deferrable stays so while it is pending (the
    /// behavior's scope exits change only their own scopes, so no other function changes it).
    fn pending_hoisted_deferrable(
        &mut self,
        t: &mut NodeTraversal<'_>,
        function: NodeId,
        scope: ScopeId,
        visited: &mut Vec<NodeId>,
    ) -> bool {
        const MAX_DEFERRED_HOISTED: usize = 64;
        if !self.behavior.defers_skippable_hoisted_functions() {
            return false;
        }
        if self.deferrable_hoisted.contains(&function) || visited.contains(&function) {
            return true;
        }
        if visited.len() >= MAX_DEFERRED_HOISTED {
            return false;
        }
        visited.push(function);
        if !self
            .behavior
            .can_skip_global_function_if_no_pending_hoist(t.get_compiler(), function)
        {
            return false;
        }
        let hits = self.hoisted_name_hits(t, function);
        for name in hits {
            if let Some(v) = scope.get_var_of_node(t.get_compiler(), name)
                && let Some((next, next_scope)) = self.pending_hoisted_function(t.get_compiler(), v)
                && !self.pending_hoisted_deferrable(t, next, next_scope, visited)
            {
                return false;
            }
        }
        if visited.first() == Some(&function) {
            // Every function reached from here is deferrable.
            self.deferrable_hoisted.extend(visited.iter().copied());
        }
        true
    }

    /// Rust-only (performance divergence): skips entering a simple-param leaf function when the
    /// behavior guarantees no local variable declared inside it can be needed and none of the
    /// names in its parameters or cached `FunctionBodySites` pass `needs_name`.
    fn try_skip_function_with_no_needed_names(
        &mut self,
        t: &mut NodeTraversal<'_>,
        fn_node: NodeId,
        parent: Option<NodeId>,
    ) -> bool {
        let fn_name = fn_node.get_first_child(t).unwrap();
        let args = fn_name.get_next(t).unwrap();
        let body = args.get_next(t).unwrap();
        if !body.is_block(t) {
            return false;
        }
        let mut param = args.get_first_child(t);
        while let Some(p) = param {
            if !p.is_name(t) || self.needs_name(t, p) {
                return false;
            }
            param = p.get_next(t);
        }
        let is_fn_decl = parent.is_some() && NodeUtil::is_function_declaration(t, fn_node);
        if !is_fn_decl && !fn_name.get_string_ref(t).is_empty() && self.needs_name(t, fn_name) {
            return false;
        }
        // Rust-only (performance divergence): borrow cached `first_names` directly without
        // cloning `Arc<FunctionBodySites>` when already cached and current.
        let stamp = SyntacticScopeCache::subtree_stamp(t.get_compiler(), body);
        let cached_checked = {
            let compiler = t.get_compiler();
            compiler
                .function_reference_sites
                .cached_leaf_first_names(body, stamp)
                .map(|first_names| {
                    let ast = &compiler.ast;
                    first_names.iter().all(|&name| !self.needs_name(ast, name))
                })
        };
        match cached_checked {
            Some(true) => {}
            Some(false) => return false,
            None => {
                let Some(body_sites) = FunctionReferenceCache::sites(t.get_compiler(), body) else {
                    return false;
                };
                for &name in &body_sites.first_names {
                    if self.needs_name(t, name) {
                        return false;
                    }
                }
            }
        }
        if is_fn_decl && self.needs_name(t, fn_name) {
            let enclosing_scope = t.get_scope();
            t.position_at_node(fn_name);
            let var = enclosing_scope.get_var_of_node(t.get_compiler(), fn_name);
            if self.collect_hoisted_functions_in_reference_order
                && var.is_some_and(|v| self.pending_hoisted_function(t.get_compiler(), v).is_some())
            {
                return false;
            }
            if let Some(v) = var {
                let boundary = BasicBlock::is_block_boundary(t, fn_node, parent);
                if boundary {
                    self.push_new_block(t, fn_node);
                }
                self.add_reference(v, fn_name, t, enclosing_scope);
                if boundary {
                    self.pop_last_block(t, fn_node);
                }
            }
        }
        true
    }

    /// Rust-only (performance divergence): whether any visible open `clean_subtree` frame is still
    /// clean (or any frame is open when `CLOSURE_RS_RC_DIRTY_FRAME_SKIP=off`).
    #[inline]
    fn has_visible_clean_frame(&self) -> bool {
        if *clean_subtree::DIRTY_FRAME_SKIP_MODE == clean_subtree::Mode::Off {
            return !self.frames.is_empty();
        }
        if *clean_subtree::DIRTY_FRAME_SKIP_MODE == clean_subtree::Mode::Verify {
            assert_eq!(
                self.visible_clean_frames,
                clean_subtree::count_visible_clean_frames(&self.frames),
                "CLOSURE_RS_RC_DIRTY_FRAME_SKIP=verify: visible_clean_frames desync"
            );
        }
        self.visible_clean_frames > 0
    }

    /// Rust-only (performance divergence): marks visible frames deeper than `depth` dirty and
    /// updates `visible_clean_frames`.
    #[inline]
    fn mark_dirty_deeper_than(&mut self, depth: i32, why: &'static str) {
        if !self.has_visible_clean_frame() {
            return;
        }
        let dirtied = clean_subtree::mark_dirty_deeper_than(&mut self.frames, depth, why);
        self.visible_clean_frames -= dirtied;
        if *clean_subtree::DIRTY_FRAME_SKIP_MODE == clean_subtree::Mode::Verify {
            assert_eq!(
                self.visible_clean_frames,
                clean_subtree::count_visible_clean_frames(&self.frames),
                "CLOSURE_RS_RC_DIRTY_FRAME_SKIP=verify: visible_clean_frames desync after mark_dirty"
            );
        }
    }

    /// Rust-only (performance divergence): notes a reference to `var` in the frames of the
    /// functions being traversed that do not declare it (`clean_subtree`).
    #[inline]
    fn note_reference(
        &mut self,
        compiler: &AbstractCompiler,
        var: VarId,
        name: NodeId,
        block: &Rc<BasicBlock>,
    ) {
        if !self.has_visible_clean_frame() {
            return;
        }
        let depth = var.get_scope(compiler).get_depth(compiler);
        clean_subtree::note_reference(&mut self.frames, depth, name, block);
    }

    /// Rust-only (performance divergence): a name that resolved to no variable, which a scope
    /// around the functions being traversed may declare later (`clean_subtree`).
    #[inline]
    fn note_unresolved(&mut self, name: NodeId) {
        if self.has_visible_clean_frame() {
            clean_subtree::note_absent(&mut self.frames, name);
        }
    }

    /// Rust-only (performance divergence): a function skipped without noting its nested functions
    /// and free references: no function around it is kept (`clean_subtree`).
    fn note_unrecorded_skip(&mut self) {
        self.mark_dirty_deeper_than(i32::MIN, "unrecorded skip");
    }

    /// Rust-only (performance divergence): starts the frame of `fn_node`, whose function scope the
    /// traversal enters (`clean_subtree`).
    fn push_function_frame(&mut self, t: &mut NodeTraversal<'_>, fn_node: NodeId) {
        let verify = match self.verify_next.take() {
            Some((kept, free)) if kept == fn_node => Some(free),
            other => {
                self.verify_next = other;
                None
            }
        };
        // Only a function of a known source input outside the externs, in a traversal of the
        // whole tree, may be kept.
        let dirty = (!t.has_cached_source_input()
            || self.narrow_scope.is_some()
            || fn_node.is_from_externs(t))
        .then_some("not keepable");
        if dirty.is_none() {
            self.visible_clean_frames += 1;
        }
        self.frames.push(Frame::Function(FunctionFrame {
            fn_node,
            depth: t.get_scope_depth(),
            base: self.block_stack.back().expect("getLast").clone(),
            refs: Vec::new(),
            absent: Vec::new(),
            jumped: false,
            dirty,
            flag_sensitive: false,
            checked_decls: Vec::new(),
            verify,
        }));
        if *clean_subtree::DIRTY_FRAME_SKIP_MODE == clean_subtree::Mode::Verify {
            assert_eq!(
                self.visible_clean_frames,
                clean_subtree::count_visible_clean_frames(&self.frames),
                "CLOSURE_RS_RC_DIRTY_FRAME_SKIP=verify: visible_clean_frames desync after push"
            );
        }
    }

    /// Rust-only (performance divergence): after the behavior's scope exit, marks the frames it
    /// makes dirty, and finishes the frame of a function whose function scope is left
    /// (`clean_subtree`).
    fn after_scope_exit_report(&mut self, t: &mut NodeTraversal<'_>, cache: CacheOf) {
        let report = self.behavior.take_scope_exit_report();
        if self.frames.is_empty() {
            return;
        }
        if report.changed {
            self.mark_dirty_deeper_than(i32::MIN, "changed tree");
        } else {
            if let Some(depth) = report.read_depth {
                self.mark_dirty_deeper_than(depth, "outer lookup");
            }
            if self.has_visible_clean_frame() {
                if report.flag_sensitive {
                    clean_subtree::note_flag_sensitive(&mut self.frames);
                } else {
                    let decls = self.behavior.scope_exit_checked_decls();
                    if !decls.is_empty() {
                        clean_subtree::note_checked_decls(&mut self.frames, decls);
                    }
                }
            }
        }
        let root = t.get_scope_root().expect("a scope root");
        if root.is_function(t)
            && matches!(self.frames.last(), Some(Frame::Function(f)) if f.fn_node == root)
        {
            let Some(Frame::Function(frame)) = self.frames.pop() else {
                unreachable!("checked above");
            };
            if frame.dirty.is_none() {
                self.visible_clean_frames -= 1;
            }
            if *clean_subtree::DIRTY_FRAME_SKIP_MODE == clean_subtree::Mode::Verify {
                assert_eq!(
                    self.visible_clean_frames,
                    clean_subtree::count_visible_clean_frames(&self.frames),
                    "CLOSURE_RS_RC_DIRTY_FRAME_SKIP=verify: visible_clean_frames desync after pop"
                );
            }
            clean_subtree::finish_frame(t.get_compiler(), cache, frame);
        }
    }

    /// Rust-only (performance divergence): looks up or populates direct-mapped metadata for `var`
    /// (acceptance, hoisted-function identity, and scope depth) with zero hashing or allocation.
    #[inline]
    fn lookup_kept_var_meta(
        &mut self,
        compiler: &AbstractCompiler,
        var: VarId,
        acceptance_invariant: bool,
    ) -> KeptVarMeta {
        let lookup_gen = compiler.scope_lookups.generation();
        if self.kept_var_meta.is_empty() {
            self.kept_var_meta
                .resize(KEPT_VAR_META_SLOTS, KeptVarMeta::default());
        }
        let slot = var.index() & (KEPT_VAR_META_SLOTS - 1);
        let entry = self.kept_var_meta[slot];
        if entry.var == Some(var) && entry.lookup_gen == lookup_gen {
            return entry;
        }
        let hoisted_fn = var.get_parent_node(compiler).filter(|&f| {
            f.is_function(compiler) && NodeUtil::is_hoisted_function_declaration(compiler, f)
        });
        let accepted = if acceptance_invariant {
            (self.var_filter)(compiler, var) && self.behavior.needs_variable(compiler, var)
        } else {
            false
        };
        let var_depth = var.get_scope(compiler).get_depth(compiler);
        let computed = KeptVarMeta {
            var: Some(var),
            hoisted_fn,
            var_depth,
            lookup_gen,
            accepted,
        };
        self.kept_var_meta[slot] = computed;
        computed
    }

    /// Rust-only (performance divergence): per free spelling of a kept function, its variable in
    /// `enclosing_scope`, whether the filter accepts it, its entry in the reference map once made
    /// (none yet) and whether it may be a hoisted function the traversal jumps to; `None` when a
    /// spelling no longer resolves or an absent name now does (`try_skip_clean_subtree`).
    fn resolve_kept(
        &mut self,
        t: &mut NodeTraversal<'_>,
        enclosing_scope: ScopeId,
        free: &FreeSites,
        max_note_depth: Option<i32>,
        bindings: &mut Vec<KeptBinding>,
    ) -> bool {
        bindings.clear();
        bindings.reserve(free.first_names.len());
        let acceptance_invariant = self.behavior.var_acceptance_is_invariant();
        for &name in &free.first_names {
            if !self.needs_name(t, name) {
                return false;
            }
            let Some(var) = enclosing_scope.get_var_of_node(t.get_compiler(), name) else {
                return false;
            };
            let meta = self.lookup_kept_var_meta(t.get_compiler(), var, acceptance_invariant);
            let may_jump = self.collect_hoisted_functions_in_reference_order
                && meta
                    .hoisted_fn
                    .is_some_and(|f| !self.collected_hoisted_functions.contains(&f));
            let emit = if acceptance_invariant && meta.accepted {
                KeptEmit::AllExactBlock
            } else {
                KeptEmit::Skip
            };
            let needs_note = max_note_depth.is_some_and(|max_d| meta.var_depth < max_d);
            bindings.push((var, emit, None, may_jump, needs_note));
        }
        for &name in &free.absent_names {
            if enclosing_scope
                .get_var_of_node(t.get_compiler(), name)
                .is_some()
            {
                return false;
            }
        }
        if !acceptance_invariant {
            for binding in bindings.iter_mut() {
                binding.1 = if (self.var_filter)(t.get_compiler(), binding.0)
                    && self.behavior.needs_variable(t.get_compiler(), binding.0)
                {
                    KeptEmit::AllExactBlock
                } else {
                    KeptEmit::Skip
                };
            }
        }
        true
    }

    /// Rust-only (performance divergence): builds `bindings` from `resolved_vars` already
    /// resolved during `leaf_screen::keep_prescreened` / `screen_and_keep`, avoiding a second
    /// pass of `ScopeId::resolve_name` over `free.first_names` and `free.absent_names`.
    fn fill_kept_bindings_from_vars(
        &mut self,
        t: &mut NodeTraversal<'_>,
        free: &FreeSites,
        resolved_vars: &[VarId],
        max_note_depth: Option<i32>,
        bindings: &mut Vec<KeptBinding>,
    ) -> bool {
        bindings.clear();
        bindings.reserve(resolved_vars.len());
        let acceptance_invariant = self.behavior.var_acceptance_is_invariant();
        for (&name, &var) in free.first_names.iter().zip(resolved_vars) {
            if !self.needs_name(t, name) {
                return false;
            }
            let meta = self.lookup_kept_var_meta(t.get_compiler(), var, acceptance_invariant);
            let may_jump = self.collect_hoisted_functions_in_reference_order
                && meta
                    .hoisted_fn
                    .is_some_and(|f| !self.collected_hoisted_functions.contains(&f));
            let accepted = if acceptance_invariant {
                meta.accepted
            } else {
                (self.var_filter)(t.get_compiler(), var)
                    && self.behavior.needs_variable(t.get_compiler(), var)
            };
            let emit = if accepted {
                KeptEmit::AllExactBlock
            } else {
                KeptEmit::Skip
            };
            let needs_note = max_note_depth.is_some_and(|max_d| meta.var_depth < max_d);
            bindings.push((var, emit, None, may_jump, needs_note));
        }
        true
    }

    /// Rust-only (performance divergence): skips `fn_node` when it is kept as clean and unchanged
    /// (`clean_subtree`): adds its declaration's name and its free references as its traversal
    /// would, with the basic block around it if it is a block boundary.
    fn try_skip_clean_subtree(
        &mut self,
        t: &mut NodeTraversal<'_>,
        fn_node: NodeId,
        parent: Option<NodeId>,
        cache: CacheOf,
    ) -> bool {
        let lookup_res = if self.clean_cache_validated
            && *clean_subtree::MODE != clean_subtree::Mode::Verify
        {
            CleanSubtreeCache::lookup_validated(t.get_compiler(), cache, fn_node, false)
        } else {
            let res = CleanSubtreeCache::lookup(t.get_compiler(), cache, fn_node);
            if self.clean_cache_validated && *clean_subtree::MODE == clean_subtree::Mode::Verify {
                let fast =
                    CleanSubtreeCache::lookup_validated(t.get_compiler(), cache, fn_node, false);
                assert_eq!(
                    matches!(
                        fast,
                        clean_subtree::CacheLookup::Clean(_, _)
                            | clean_subtree::CacheLookup::CleanEmpty(_, _)
                    ),
                    matches!(
                        res,
                        clean_subtree::CacheLookup::Clean(_, _)
                            | clean_subtree::CacheLookup::CleanEmpty(_, _)
                    ),
                    "CLOSURE_RS_CLEAN_SUBTREES=verify: lookup_validated diverged from lookup at {}",
                    fn_node.get_location(t.get_compiler())
                );
            }
            res
        };
        let is_fn_decl = parent.is_some() && NodeUtil::is_function_declaration(t, fn_node);
        let (kept, screened_negative) = match lookup_res {
            clean_subtree::CacheLookup::CleanEmpty(entry_kind, jump_free) => {
                if !is_fn_decl && *clean_subtree::MODE != clean_subtree::Mode::Verify {
                    let max_note_depth = clean_subtree::max_visible_note_frame_depth(&self.frames);
                    if max_note_depth.is_some() {
                        if self.collect_hoisted_functions_in_reference_order && !jump_free {
                            clean_subtree::note_jump(&mut self.frames, i32::MAX);
                        }
                        if entry_kind == 0 {
                            clean_subtree::note_flag_sensitive(&mut self.frames);
                        } else if entry_kind == 2 {
                            let mut stack_decls = [(fn_node, false); 16];
                            let mut stack_len = 0usize;
                            let mut heap_decls: Option<Vec<(NodeId, bool)>> = None;
                            let has_decls = if let Some(decls) =
                                cache(t.get_compiler()).checked_decls(fn_node)
                            {
                                if decls.len() <= stack_decls.len() {
                                    stack_len = decls.len();
                                    stack_decls[..stack_len].copy_from_slice(decls);
                                } else {
                                    heap_decls = Some(decls.to_vec());
                                }
                                true
                            } else {
                                false
                            };
                            if has_decls {
                                let decls_slice =
                                    heap_decls.as_deref().unwrap_or(&stack_decls[..stack_len]);
                                clean_subtree::note_checked_decls(&mut self.frames, decls_slice);
                            } else {
                                clean_subtree::note_flag_sensitive(&mut self.frames);
                            }
                        }
                    }
                    self.behavior.before_traverse_node(t, fn_node, parent);
                    t.position_at_node(fn_node);
                    self.behavior.after_visit_node(t, fn_node, parent, None);
                    return true;
                }
                (Some((clean_subtree::empty_free_sites(), entry_kind)), false)
            }
            clean_subtree::CacheLookup::Clean(free, kind) => (Some((free, kind)), false),
            clean_subtree::CacheLookup::ScreenedNegative => (None, true),
            clean_subtree::CacheLookup::Miss => (None, false),
        };
        let kept = kept.or_else(|| {
            // Rust-only (performance divergence): without jumps, a kept function of a behavior
            // whose traversal jumps serves too, if it was traversed without jumping inside it.
            self.behavior
                .clean_subtree_fallback()
                .filter(|_| !self.collect_hoisted_functions_in_reference_order)
                .and_then(|fallback| {
                    CleanSubtreeCache::current_jump_free(t.get_compiler(), fallback, fn_node)
                })
        });
        let kind = self.behavior.leaf_screen();
        if kept.is_none() && (screened_negative || kind == LeafScreen::None) {
            return false;
        }
        // Rust-only (performance divergence): pure kept clean functions with zero free names and
        // zero absent names (neither a function declaration nor verifying) skip `t.get_scope()`
        // and `resolve_kept` completely.
        let max_note_depth = clean_subtree::max_visible_note_frame_depth(&self.frames);
        if !is_fn_decl
            && *clean_subtree::MODE != clean_subtree::Mode::Verify
            && let Some((ref free, entry_kind)) = kept
            && free.first_names.is_empty()
            && free.absent_names.is_empty()
        {
            if max_note_depth.is_some() {
                if self.collect_hoisted_functions_in_reference_order
                    && !cache(t.get_compiler()).is_jump_free(fn_node)
                {
                    clean_subtree::note_jump(&mut self.frames, i32::MAX);
                }
                if entry_kind == 0 {
                    clean_subtree::note_flag_sensitive(&mut self.frames);
                } else if entry_kind == 2 {
                    let mut stack_decls = [(fn_node, false); 16];
                    let mut stack_len = 0usize;
                    let mut heap_decls: Option<Vec<(NodeId, bool)>> = None;
                    let has_decls =
                        if let Some(decls) = cache(t.get_compiler()).checked_decls(fn_node) {
                            if decls.len() <= stack_decls.len() {
                                stack_len = decls.len();
                                stack_decls[..stack_len].copy_from_slice(decls);
                            } else {
                                heap_decls = Some(decls.to_vec());
                            }
                            true
                        } else {
                            false
                        };
                    if has_decls {
                        let decls_slice =
                            heap_decls.as_deref().unwrap_or(&stack_decls[..stack_len]);
                        clean_subtree::note_checked_decls(&mut self.frames, decls_slice);
                    } else {
                        clean_subtree::note_flag_sensitive(&mut self.frames);
                    }
                }
            }
            self.behavior.before_traverse_node(t, fn_node, parent);
            t.position_at_node(fn_node);
            self.behavior.after_visit_node(t, fn_node, parent, None);
            return true;
        }
        // Every spelling resolves in the scope around the function: no scope in it declares one.
        let enclosing_scope = t.get_scope();
        let mut bindings = std::mem::take(&mut self.kept_bindings_scratch);
        let mut resolved_ok = kept.as_ref().is_some_and(|(free, _)| {
            self.resolve_kept(t, enclosing_scope, free, max_note_depth, &mut bindings)
        });
        // Rust-only (performance divergence): a leaf function found clean without a traversal
        // (`leaf_screen`) is kept and skipped as one a traversal found clean; so is one whose kept
        // free references no longer resolve as they did (those of another behavior may have
        // resolved in other scopes). Prefer worker-precomputed screening results when available.
        let mut kept = kept;
        if !resolved_ok && !screened_negative && kind != LeafScreen::None {
            let mut resolved_vars = std::mem::take(&mut self.screened_vars_scratch);
            let skip_stamp = self.behavior.scope_exits_change_only_their_scopes()
                && *clean_subtree::MODE != clean_subtree::Mode::Verify;
            let screened = match self.prescreened.remove(&fn_node) {
                Some(Some(pre)) => leaf_screen::keep_prescreened(
                    t.get_compiler(),
                    cache,
                    fn_node,
                    enclosing_scope,
                    pre,
                    skip_stamp,
                    &mut resolved_vars,
                )
                .or_else(|| {
                    leaf_screen::screen_and_keep(
                        t.get_compiler(),
                        cache,
                        fn_node,
                        enclosing_scope,
                        kind,
                        &mut resolved_vars,
                    )
                }),
                Some(None) => {
                    CleanSubtreeCache::keep_screened_negative(t.get_compiler(), cache, fn_node);
                    None
                }
                None => leaf_screen::screen_and_keep(
                    t.get_compiler(),
                    cache,
                    fn_node,
                    enclosing_scope,
                    kind,
                    &mut resolved_vars,
                ),
            };
            if let Some((free, entry_kind)) = screened {
                resolved_ok = self.fill_kept_bindings_from_vars(
                    t,
                    &free,
                    &resolved_vars,
                    max_note_depth,
                    &mut bindings,
                );
                kept = Some((free, entry_kind));
            }
            resolved_vars.clear();
            self.screened_vars_scratch = resolved_vars;
        }
        let Some((free, entry_kind)) = kept.filter(|_| resolved_ok) else {
            bindings.clear();
            self.kept_bindings_scratch = bindings;
            return false;
        };
        if *clean_subtree::MODE == clean_subtree::Mode::Verify {
            bindings.clear();
            self.kept_bindings_scratch = bindings;
            self.verify_next = Some((fn_node, free));
            return false;
        }
        // Rust-only (performance divergence): propagate the skipped clean child's flag sensitivity
        // or checked declarations into any visible clean outer frames so outer non-leaf functions
        // also survive flag-only passes cleanly.
        if max_note_depth.is_some() {
            if self.collect_hoisted_functions_in_reference_order
                && !cache(t.get_compiler()).is_jump_free(fn_node)
            {
                // A jump in this function is one in the functions around it.
                clean_subtree::note_jump(&mut self.frames, i32::MAX);
            }
            if entry_kind == 0 {
                clean_subtree::note_flag_sensitive(&mut self.frames);
            } else if entry_kind == 2 {
                let mut stack_decls = [(fn_node, false); 16];
                let mut stack_len = 0usize;
                let mut heap_decls: Option<Vec<(NodeId, bool)>> = None;
                let has_decls = if let Some(decls) = cache(t.get_compiler()).checked_decls(fn_node)
                {
                    if decls.len() <= stack_decls.len() {
                        stack_len = decls.len();
                        stack_decls[..stack_len].copy_from_slice(decls);
                    } else {
                        heap_decls = Some(decls.to_vec());
                    }
                    true
                } else {
                    false
                };
                if has_decls {
                    let decls_slice = heap_decls.as_deref().unwrap_or(&stack_decls[..stack_len]);
                    clean_subtree::note_checked_decls(&mut self.frames, decls_slice);
                } else {
                    clean_subtree::note_flag_sensitive(&mut self.frames);
                }
            }
        }

        // What `should_traverse` and `visit` tell the behavior about the function itself.
        self.behavior.before_traverse_node(t, fn_node, parent);
        let boundary = BasicBlock::is_block_boundary(t, fn_node, parent);
        let has_free_refs = !free.sites.is_empty();
        let has_clean_frame = max_note_depth.is_some();
        let observe = self.behavior.observes_replayed_references();
        let any_accepted_or_jump_or_note = has_free_refs
            && bindings.iter().any(|&(_, emit, _, may_jump, needs_note)| {
                emit != KeptEmit::Skip || may_jump || needs_note
            });
        let need_free_refs = has_free_refs && any_accepted_or_jump_or_note;
        let mut pushed_block = false;
        if is_fn_decl {
            if boundary {
                self.push_new_block(t, fn_node);
                pushed_block = true;
            }
            // The function is collected (`should_traverse`), so its name jumps nowhere.
            let fn_name = fn_node.get_first_child(t).unwrap();
            t.position_at_node(fn_name);
            if self.needs_name(t, fn_name) {
                match enclosing_scope.get_var_of_node(t.get_compiler(), fn_name) {
                    Some(v) => {
                        if let Some((entry, index)) =
                            self.add_reference(v, fn_name, t, enclosing_scope)
                            && observe
                        {
                            let reference = &self.reference_map[entry].references[index];
                            self.behavior.after_replayed_reference(t, reference);
                        }
                    }
                    None => self.note_unresolved(fn_name),
                }
            }
        }
        // The names that resolve to nothing in the function are noted in the frames around it, as
        // its traversal notes them (the record of a function around it depends on them too).
        if has_clean_frame {
            for &name in &free.absent_names {
                self.note_unresolved(name);
            }
        }
        if need_free_refs {
            let fast_inline = !observe && self.behavior.inline_vars_read_skip();
            let verify_inline = !observe && self.behavior.verify_inline_vars_read_skip();
            let has_goog_weak = (fast_inline || verify_inline)
                && (t.has_seen_name(closure_rhino::node::WatchedName::Goog)
                    || t.has_seen_name(closure_rhino::node::WatchedName::GoogDollarPrefix));
            if fast_inline || verify_inline {
                let base = self.block_stack.back().expect("getLast");
                for (slot_idx, binding) in bindings.iter_mut().enumerate() {
                    if binding.1 == KeptEmit::Skip {
                        continue;
                    }
                    let var = binding.0;
                    if fast_inline {
                        let cached = self.get_cached_var_sat(var);
                        if cached == VAR_SAT_FULL {
                            binding.1 = KeptEmit::Skip;
                            continue;
                        }
                        if cached == VAR_SAT_READ_ALWAYS {
                            if !free.slot_has_lvalue(slot_idx) {
                                binding.1 = KeptEmit::Skip;
                                continue;
                            }
                            if let Some((idx, _, _)) = self.reference_map.get_full(&var) {
                                binding.2 = Some(idx);
                            }
                            binding.1 = KeptEmit::LvaluesOnlyFlatBlock;
                            continue;
                        }
                    }
                    if let Some((idx, _, refs)) = self.reference_map.get_full(&var) {
                        binding.2 = Some(idx);
                        let sat = Self::classify_inline_vars_saturation(
                            t.get_compiler(),
                            var,
                            refs,
                            base,
                        );
                        if sat != 0 {
                            if fast_inline {
                                if sat == VAR_SAT_FULL {
                                    Self::set_var_sat(&mut self.var_sat, var, VAR_SAT_FULL);
                                    binding.1 = KeptEmit::Skip;
                                } else {
                                    if sat == VAR_SAT_READ_ALWAYS {
                                        Self::set_var_sat(
                                            &mut self.var_sat,
                                            var,
                                            VAR_SAT_READ_ALWAYS,
                                        );
                                    }
                                    binding.1 = if free.slot_has_lvalue(slot_idx) {
                                        KeptEmit::LvaluesOnlyFlatBlock
                                    } else {
                                        KeptEmit::Skip
                                    };
                                }
                            } else {
                                self.behavior.note_verify_read_saturated(var);
                            }
                        } else if fast_inline
                            && !(refs.references.len() == 1
                                && !refs.references[0].is_initializing_declaration(t))
                        {
                            binding.1 = KeptEmit::AllFlatBlock;
                        }
                    } else if fast_inline {
                        if !has_goog_weak
                            && !binding.3
                            && !binding.4
                            && Self::can_saturate_on_non_decl_first_ref(t.get_compiler(), var)
                        {
                            binding.1 = KeptEmit::FirstReadAndLvaluesFlatBlock;
                        } else {
                            binding.1 = KeptEmit::AllFlatBlock;
                        }
                    }
                }
            }
            let still_need_sites = !fast_inline
                || bindings.iter().any(|&(_, emit, _, may_jump, needs_note)| {
                    emit != KeptEmit::Skip || may_jump || needs_note
                });
            if still_need_sites {
                let need_exact_blocks = bindings.iter().any(|&(_, emit, _, _, needs_note)| {
                    needs_note || emit == KeptEmit::AllExactBlock
                });
                let need_block_upfront =
                    need_exact_blocks || bindings.iter().any(|&(_, _, _, may_jump, _)| may_jump);
                if boundary && !pushed_block && need_block_upfront {
                    self.push_new_block(t, fn_node);
                    pushed_block = true;
                }
                let mut scope: Option<ScopeId> = None;
                let mut flat_fn_block: Option<Rc<BasicBlock>> = None;
                let mut blocks = if need_exact_blocks {
                    let mut b = std::mem::take(&mut self.kept_blocks_scratch);
                    b.clear();
                    b.resize(free.blocks.len(), None);
                    b
                } else {
                    Vec::new()
                };
                let exact_base =
                    need_exact_blocks.then(|| self.block_stack.back().expect("getLast").clone());
                for &(name, packed_slot, block_index) in &free.sites {
                    let slot = (packed_slot & !clean_subtree::FREE_SITE_LVALUE_BIT) as usize;
                    let is_lvalue = (packed_slot & clean_subtree::FREE_SITE_LVALUE_BIT) != 0;
                    let (var, emit, index, may_jump, needs_note) = bindings[slot];
                    if needs_note {
                        t.position_at_node(name);
                        let block = Self::materialize_kept_block(
                            t,
                            &free.blocks,
                            &mut blocks,
                            exact_base.as_ref().unwrap(),
                            block_index,
                        );
                        self.note_reference(t.get_compiler(), var, name, &block);
                        let emit_this = match emit {
                            KeptEmit::LvaluesOnlyFlatBlock => is_lvalue,
                            KeptEmit::AllFlatBlock
                            | KeptEmit::AllExactBlock
                            | KeptEmit::FirstReadAndLvaluesFlatBlock => true,
                            KeptEmit::Skip => false,
                        };
                        if emit_this {
                            let fn_scope = *scope.get_or_insert_with(|| {
                                ScopeId::create_child_scope(
                                    t.get_compiler(),
                                    enclosing_scope,
                                    fn_node,
                                )
                            });
                            let index = match index {
                                Some(index) => index,
                                None => {
                                    let entry = self.reference_map.entry(var);
                                    let index = entry.index();
                                    entry.or_default();
                                    bindings[slot].2 = Some(index);
                                    index
                                }
                            };
                            let references = Rc::make_mut(&mut self.reference_map[index]);
                            references.add(Reference::in_scope(name, t, block, fn_scope));
                            if observe {
                                let reference = references.references.last().expect("just added");
                                self.behavior.after_replayed_reference(t, reference);
                            }
                        }
                    } else if emit != KeptEmit::Skip {
                        let emit_this = match emit {
                            KeptEmit::LvaluesOnlyFlatBlock => is_lvalue,
                            KeptEmit::AllFlatBlock
                            | KeptEmit::AllExactBlock
                            | KeptEmit::FirstReadAndLvaluesFlatBlock => true,
                            KeptEmit::Skip => false,
                        };
                        if emit_this {
                            if boundary && !pushed_block {
                                self.push_new_block(t, fn_node);
                                pushed_block = true;
                            }
                            t.position_at_node(name);
                            let block = if emit == KeptEmit::AllExactBlock {
                                Self::materialize_kept_block(
                                    t,
                                    &free.blocks,
                                    &mut blocks,
                                    exact_base.as_ref().unwrap(),
                                    block_index,
                                )
                            } else {
                                flat_fn_block
                                    .get_or_insert_with(|| {
                                        BasicBlock::new(
                                            t,
                                            self.block_stack.back().cloned(),
                                            fn_node,
                                        )
                                    })
                                    .clone()
                            };
                            let fn_scope = *scope.get_or_insert_with(|| {
                                ScopeId::create_child_scope(
                                    t.get_compiler(),
                                    enclosing_scope,
                                    fn_node,
                                )
                            });
                            let index = match index {
                                Some(index) => index,
                                None => {
                                    let entry = self.reference_map.entry(var);
                                    let index = entry.index();
                                    entry.or_default();
                                    bindings[slot].2 = Some(index);
                                    index
                                }
                            };
                            let references = Rc::make_mut(&mut self.reference_map[index]);
                            references.add(Reference::in_scope(name, t, block, fn_scope));
                            let new_len = references.references.len();
                            if observe {
                                let reference = references.references.last().expect("just added");
                                self.behavior.after_replayed_reference(t, reference);
                            }
                            if emit == KeptEmit::FirstReadAndLvaluesFlatBlock {
                                // The first reference is now recorded (not a declaration); any
                                // further non-lvalue reads of this var are saturated unconditionally.
                                self.set_cached_var_sat(var, VAR_SAT_READ_ALWAYS);
                                bindings[slot].1 = if free.slot_has_lvalue(slot) {
                                    KeptEmit::LvaluesOnlyFlatBlock
                                } else {
                                    KeptEmit::Skip
                                };
                            } else if fast_inline && !has_goog_weak && (2..=4).contains(&new_len) {
                                let base = self.block_stack.back().expect("getLast");
                                let sat = Self::classify_inline_vars_saturation(
                                    t.get_compiler(),
                                    var,
                                    &self.reference_map[index],
                                    base,
                                );
                                if sat == VAR_SAT_FULL {
                                    Self::set_var_sat(&mut self.var_sat, var, VAR_SAT_FULL);
                                    bindings[slot].1 = KeptEmit::Skip;
                                } else if sat == VAR_SAT_READ_ALWAYS || sat == 3 {
                                    if sat == VAR_SAT_READ_ALWAYS {
                                        Self::set_var_sat(
                                            &mut self.var_sat,
                                            var,
                                            VAR_SAT_READ_ALWAYS,
                                        );
                                    }
                                    bindings[slot].1 = if free.slot_has_lvalue(slot) {
                                        KeptEmit::LvaluesOnlyFlatBlock
                                    } else {
                                        KeptEmit::Skip
                                    };
                                }
                            }
                        }
                    }
                    if may_jump {
                        let fn_scope = *scope.get_or_insert_with(|| {
                            ScopeId::create_child_scope(t.get_compiler(), enclosing_scope, fn_node)
                        });
                        t.position_at_node(name);
                        // Preserve any active `replay_scoped_body_sites` state across re-entrant jumps.
                        let saved_bindings = std::mem::take(&mut self.body_bindings);
                        let saved_seen = std::mem::take(&mut self.body_names_seen);
                        let saved_blocks = std::mem::take(&mut self.replay_block_stack);
                        let saved_scopes = std::mem::take(&mut self.scoped_replay_scopes);
                        self.maybe_jump_to_hoisted_function(var, t, fn_scope);
                        self.body_bindings = saved_bindings;
                        self.body_names_seen = saved_seen;
                        self.replay_block_stack = saved_blocks;
                        self.scoped_replay_scopes = saved_scopes;
                    }
                }
                if need_exact_blocks {
                    blocks.clear();
                    self.kept_blocks_scratch = blocks;
                }
            }
        }
        bindings.clear();
        self.kept_bindings_scratch = bindings;
        t.position_at_node(fn_node);
        self.behavior.after_visit_node(t, fn_node, parent, None);
        if pushed_block {
            self.pop_last_block(t, fn_node);
        }
        true
    }

    /// Rust-only (performance divergence): the basic block `index` of a kept function's block
    /// structure (`FreeSites::blocks`), made below `base` on first use.
    fn materialize_kept_block(
        ast: &Ast,
        kept: &[(NodeId, u32)],
        made: &mut [Option<Rc<BasicBlock>>],
        base: &Rc<BasicBlock>,
        index: u32,
    ) -> Rc<BasicBlock> {
        let Some(&(root, parent)) = kept.get(index as usize) else {
            return base.clone();
        };
        if let Some(block) = &made[index as usize] {
            return block.clone();
        }
        let parent = Self::materialize_kept_block(ast, kept, made, base, parent);
        let block = BasicBlock::new(ast, Some(parent), root);
        made[index as usize] = Some(block.clone());
        block
    }

    fn materialize_replay_scope(
        t: &mut NodeTraversal<'_>,
        root_scope: ScopeId,
        scope_stack: &mut [(NodeId, Option<ScopeId>)],
    ) -> ScopeId {
        if let Some(s) = scope_stack.last().unwrap().1 {
            return s;
        }
        // Rust-only (performance divergence): `replay_body_sites` only runs when
        // `!body.declares_in_nested_scopes`, so every frame in `scope_stack` is an empty block
        // scope (`EnterEmptyScope`) with zero bindings; creating the empty child scope directly
        // avoids `SyntacticScopeCreator` / `ScopeContext::of` / `record_changes` overhead.
        if !SyntacticScopeCache::is_verifying() {
            let compiler = t.get_compiler();
            let mut parent = root_scope;
            for (root_node, cached) in scope_stack.iter_mut() {
                parent = match *cached {
                    Some(s) => s,
                    None => {
                        let s = ScopeId::create_child_scope(compiler, parent, *root_node);
                        *cached = Some(s);
                        s
                    }
                };
            }
            return parent;
        }
        let (compiler, scope_creator) = t.get_compiler_and_scope_creator();
        let mut parent = root_scope;
        for (root_node, cached) in scope_stack.iter_mut() {
            parent = match *cached {
                Some(s) => s,
                None => {
                    let s = scope_creator.create_scope(compiler, *root_node, Some(parent));
                    *cached = Some(s);
                    s
                }
            };
        }
        parent
    }

    // port: ReferenceCollector#pushNewBlock
    fn push_new_block(&mut self, ast: &Ast, root: NodeId) {
        let block = BasicBlock::new(ast, self.block_stack.back().cloned(), root);
        self.block_stack.push_back(block);
    }

    // port: ReferenceCollector#popLastBlock
    fn pop_last_block(&mut self, ast: &Ast, root: NodeId) {
        let last = self.block_stack.pop_back().expect("removeLast");
        // Verfiy that the stack is unwound correctly.
        check_state!(root == last.get_root(), &root.to_string(ast));
    }

    /// Rust-only (performance divergence): fast `add_reference` path when `lookup_kept_var_meta`
    /// has already resolved `(accepted, var_depth)` for `v`.
    #[inline]
    fn add_reference_with_meta(
        &mut self,
        v: VarId,
        n: NodeId,
        t: &mut NodeTraversal<'_>,
        scope: ScopeId,
        accepted: bool,
        var_depth: i32,
    ) -> Option<(usize, usize)> {
        let has_clean_frame = self.has_visible_clean_frame();
        if has_clean_frame {
            let block = self.block_stack.back().expect("getLast");
            clean_subtree::note_reference(&mut self.frames, var_depth, n, block);
        }
        if !accepted {
            return None;
        }
        let observe = self.behavior.observes_replayed_references();
        let fast_inline = !has_clean_frame && !observe && self.behavior.inline_vars_read_skip();
        if fast_inline {
            let sat = self.get_cached_var_sat(v);
            if sat == VAR_SAT_FULL {
                return None;
            }
            if sat == VAR_SAT_READ_ALWAYS
                && !Reference::is_lvalue_node(t, n)
                && !Reference::is_declaration_node(t, n)
            {
                return None;
            }
        }
        let block = self.block_stack.back().expect("getLast").clone();
        let reference = Reference::in_scope(n, t, block, scope);
        let entry = self.reference_map.entry(v);
        let entry_index = entry.index();
        let collection = Rc::make_mut(entry.or_default());
        collection.add(reference);
        let new_len = collection.references.len();
        let verify_inline = !observe && self.behavior.verify_inline_vars_read_skip();
        if (fast_inline || verify_inline) && (2..=4).contains(&new_len) {
            let base = self.block_stack.back().expect("getLast");
            let sat = Self::classify_inline_vars_saturation(t.get_compiler(), v, collection, base);
            if sat == VAR_SAT_FULL || sat == VAR_SAT_READ_ALWAYS {
                if fast_inline {
                    Self::set_var_sat(&mut self.var_sat, v, sat);
                } else {
                    self.behavior.note_verify_read_saturated(v);
                }
            }
        }
        Some((entry_index, new_len - 1))
    }

    /// Java returns the added `Reference`; here it is named by the index of its var's entry in
    /// `reference_map` (entries are never removed) and its index in that collection
    /// (`added_reference`), so it is neither copied nor looked up by var again.
    // port: ReferenceCollector#addReference
    fn add_reference(
        &mut self,
        v: VarId,
        n: NodeId,
        t: &mut NodeTraversal<'_>,
        scope: ScopeId,
    ) -> Option<(usize, usize)> {
        // The frames note the free references the filter rejects too (`clean_subtree`).
        let has_clean_frame = self.has_visible_clean_frame();
        if has_clean_frame {
            let depth = v.get_scope(t.get_compiler()).get_depth(t.get_compiler());
            let block = self.block_stack.back().expect("getLast");
            clean_subtree::note_reference(&mut self.frames, depth, n, block);
        }
        let observe = self.behavior.observes_replayed_references();
        let fast_inline = !has_clean_frame && !observe && self.behavior.inline_vars_read_skip();
        if fast_inline {
            let sat = self.get_cached_var_sat(v);
            if sat == VAR_SAT_FULL {
                return None;
            }
            if sat == VAR_SAT_READ_ALWAYS
                && !Reference::is_lvalue_node(t, n)
                && !Reference::is_declaration_node(t, n)
            {
                return None;
            }
        }
        let accepted = if self.behavior.var_acceptance_is_invariant() {
            self.lookup_kept_var_meta(t.get_compiler(), v, true)
                .accepted
        } else {
            (self.var_filter)(t.get_compiler(), v)
                && self.behavior.needs_variable(t.get_compiler(), v)
        };
        if !accepted {
            return None;
        }

        // Create collection if none already
        let block = self.block_stack.back().expect("getLast").clone();
        let reference = Reference::in_scope(n, t, block, scope);
        let entry = self.reference_map.entry(v);
        let entry_index = entry.index();
        let collection = Rc::make_mut(entry.or_default());

        // Add this particular reference
        collection.add(reference);
        let new_len = collection.references.len();
        let verify_inline = !observe && self.behavior.verify_inline_vars_read_skip();
        if (fast_inline || verify_inline) && (2..=4).contains(&new_len) {
            let base = self.block_stack.back().expect("getLast");
            let sat = Self::classify_inline_vars_saturation(t.get_compiler(), v, collection, base);
            if sat == VAR_SAT_FULL || sat == VAR_SAT_READ_ALWAYS {
                if fast_inline {
                    Self::set_var_sat(&mut self.var_sat, v, sat);
                } else {
                    self.behavior.note_verify_read_saturated(v);
                }
            }
        }
        Some((entry_index, new_len - 1))
    }
}

/// Rust-only (performance divergence): the bundled extern scripts that
/// `skip_bundled_extern_prefixes` may leave out, decided at the first script of the externs.
fn skippable_bundled_prefixes(
    t: &mut NodeTraversal<'_>,
    first: NodeId,
) -> Option<IndexSet<NodeId>> {
    use crate::abstract_scope::AbstractScope;
    use closure_rhino::node::SnapshotUse;

    let externs = first.get_parent(t)?;
    let compiler = t.get_compiler();
    if compiler.get_externs_root() != Some(externs)
        || externs.get_first_child(compiler) != Some(first)
    {
        return None;
    }
    let root = externs.get_next(compiler)?;
    let mut scripts = IndexSet::default();
    let mut names: IndexSet<JsString> = IndexSet::default();
    let mut others: Vec<NodeId> = Vec::new();
    let mut other_script = false;
    let mut child = Some(first);
    while let Some(script) = child {
        child = script.get_next(t);
        if !other_script
            && let Some(record) = t.bundled_script(script, SnapshotUse::SyntaxAndNames)
            && let Some(referenced) = record.data.referenced_names()
        {
            scripts.insert(script);
            names.extend(referenced);
            if record.generated.is_some() {
                // The only name in the generated statements that the script may not use itself.
                names.insert(JsString::from("window"));
            }
            let mut statement = record.rest;
            while let Some(s) = statement {
                others.push(s);
                statement = s.get_next(t);
            }
        } else if script.has_children(t) {
            other_script = true;
            others.push(script);
        }
        // An empty script (the synthetic externs at this point) has no references.
    }
    if scripts.is_empty() {
        return None;
    }
    let global = t.get_scope();
    let compiler = t.get_compiler();
    let declared_in_scripts = |name: &JsString| {
        global
            .scope_data(compiler)
            .vars
            .get(name)
            .copied()
            .and_then(|v| v.get_name_node(compiler))
            .and_then(|n| NodeUtil::get_enclosing_script(compiler, n))
            .is_some_and(|script| scripts.contains(&script))
    };
    if !names.iter().all(declared_in_scripts) {
        return None;
    }
    others.extend(root.children(compiler));
    for n in others {
        if !n
            .get_first_child(compiler)
            .is_some_and(|c| c.is_module_body(compiler))
            && declares_any(compiler, n, &declared_in_scripts)
        {
            return None;
        }
    }
    Some(scripts)
}

/// Rust-only: whether a declaration outside functions and classes in `n` (any NAME it may bind in
/// the scope that holds `n`, or in a block or catch scope inside it) satisfies `declared`.
fn declares_any(ast: &Ast, n: NodeId, declared: &dyn Fn(&JsString) -> bool) -> bool {
    fn names_in(ast: &Ast, n: NodeId, declared: &dyn Fn(&JsString) -> bool) -> bool {
        (n.is_name(ast) && declared(n.get_string_ref(ast)))
            || n.children(ast).any(|c| names_in(ast, c, declared))
    }
    match n.get_token(ast) {
        Token::FUNCTION | Token::CLASS => {
            let name = n.get_first_child(ast).unwrap();
            name.is_name(ast) && declared(name.get_string_ref(ast))
        }
        Token::VAR | Token::LET | Token::CONST => n.children(ast).any(|target| {
            if target.is_name(ast) {
                declared(target.get_string_ref(ast))
                    || target.children(ast).any(|c| declares_any(ast, c, declared))
            } else {
                // A destructuring pattern and its initializer.
                target
                    .get_first_child(ast)
                    .is_some_and(|p| names_in(ast, p, declared))
                    || target
                        .children(ast)
                        .skip(1)
                        .any(|c| declares_any(ast, c, declared))
            }
        }),
        Token::CATCH => n.children(ast).enumerate().any(|(i, c)| {
            if i == 0 {
                names_in(ast, c, declared)
            } else {
                declares_any(ast, c, declared)
            }
        }),
        Token::IMPORT => names_in(ast, n, declared),
        Token::MODULE_BODY => false,
        _ => n.children(ast).any(|c| declares_any(ast, c, declared)),
    }
}

/// Rust-only: whether `n` is `root` or below it.
fn is_inside(ast: &Ast, n: NodeId, root: NodeId) -> bool {
    let mut node = Some(n);
    while let Some(current) = node {
        if current == root {
            return true;
        }
        node = current.get_parent(ast);
    }
    false
}

/// Returns true if `n` is the non-local name in `import {n as x}` or `export {x as n}`, which is not
/// a reference even though it is a NAME node.
// port: ReferenceCollector#isNonLocalModuleSpecifierName
fn is_non_local_module_specifier_name(ast: &Ast, n: NodeId, parent: NodeId) -> bool {
    (parent.is_import_spec(ast) && Some(n) != parent.get_last_child(ast))
        || (parent.is_export_spec(ast) && Some(n) != parent.get_first_child(ast))
}

impl<B: Behavior> Callback for CollectorCallback<'_, B> {
    fn should_traverse_script(
        &mut self,
        t: &mut NodeTraversal<'_>,
        script: NodeId,
        parent: Option<NodeId>,
    ) -> bool {
        if self.narrow_scope.is_none()
            && !script.is_from_externs(t)
            && (self.order_free_global_functions
                || self.prechecked_clean_stmts.as_ref().is_some_and(|stmts| {
                    let ast = &t.get_compiler().ast;
                    script.children(ast).all(|st| stmts.contains(&st))
                }))
            && self.behavior.can_skip_script(t.get_compiler(), script)
        {
            self.note_unrecorded_skip();
            return false;
        }
        if matches!(self.bundled_prefixes, BundledPrefixes::Undecided) {
            self.bundled_prefixes = match skippable_bundled_prefixes(t, script) {
                Some(scripts) => {
                    self.behavior.skip_bundled_extern_prefixes(&scripts);
                    BundledPrefixes::Skip(scripts)
                }
                None => BundledPrefixes::Traverse,
            };
        }
        if !self.should_traverse(t, script, parent) {
            return false;
        }
        if let BundledPrefixes::Skip(scripts) = &self.bundled_prefixes
            && scripts.contains(&script)
        {
            let record = t
                .bundled_script(script, closure_rhino::node::SnapshotUse::SyntaxAndNames)
                .expect("checked bundled script");
            t.traverse_script_suffix(script, parent, record.rest, self);
            return false;
        }
        true
    }

    #[inline(always)]
    fn passes_over(&self, token: Token, parent: Token) -> bool {
        self.behavior.allows_pass_over()
            && self.verify_regions.is_empty()
            && self.extern_scan.is_none()
            && PASS_OVER_TOKEN
                .get(token as usize)
                .copied()
                .unwrap_or(false)
            && PASS_OVER_PARENT_OK
                .get(parent as usize)
                .copied()
                .unwrap_or(false)
    }

    fn traverse_block_children(
        &mut self,
        t: &mut NodeTraversal<'_>,
        block: NodeId,
        parent: Option<NodeId>,
    ) -> bool {
        // The summary of the externs (`externs_refer_only_to_externs`) reads only NAMEs in the
        // externs, which have no cached source input.
        (self.reuse_sites
            || (self.behavior.can_reuse_function_reference_sites()
                && parent.is_some_and(|p| p.is_function(t))))
            && *REUSE_REFERENCE_SITES
            && block.has_children(t)
            && t.has_cached_source_input()
            && self.collect_body_from_sites(t, block)
    }

    /// Updates block stack.
    // port: ReferenceCollector.CollectorCallback#shouldTraverse
    fn should_traverse(
        &mut self,
        node_traversal: &mut NodeTraversal<'_>,
        n: NodeId,
        parent: Option<NodeId>,
    ) -> bool {
        // Rust-only (performance divergence): per-script extern skipping for
        // `skip_externs_when_unread()` when some other custom extern script prevents skipping the
        // entire externs root.
        if let Some(ext_root) = self.externs_skip_root
            && parent == Some(ext_root)
        {
            if self
                .skippable_extern_scripts
                .as_ref()
                .is_some_and(|s| s.contains(&n))
            {
                return false;
            }
            if let Some(absent) = self
                .conditional_extern_scripts
                .as_ref()
                .and_then(|m| m.get(&n))
            {
                let global_scope = node_traversal.get_scope();
                if global_scope.is_global(node_traversal.get_compiler())
                    && absent.iter().all(|name| {
                        global_scope
                            .get_own_slot(node_traversal.get_compiler(), name)
                            .is_none()
                    })
                {
                    return false;
                }
            }
        }
        if let Some(scan) = &mut self.extern_scan
            && parent == Some(scan.externs_root)
        {
            scan.current_script = Some((n, true, IndexSet::default()));
        }

        // When collectHoistedFunctionsInReferenceOrder is true, we automatically traverse a hoisted
        // function body when that function is first referenced, so that the reference lists are
        // in reference order.
        //
        // TODO(nicksantos): Maybe generalize this to a continuation mechanism
        // like in RemoveUnusedCode.
        let is_fn = n.is_function(node_traversal);
        #[allow(clippy::collapsible_if)] // Retain Java control flow.
        if is_fn
            && self.collect_hoisted_functions_in_reference_order
            && parent.is_none_or(|p| {
                matches!(
                    p.get_token(node_traversal),
                    Token::BLOCK | Token::SCRIPT | Token::MODULE_BODY | Token::EXPORT
                )
            })
            && NodeUtil::is_hoisted_function_declaration(node_traversal, n)
        {
            if !self.collected_hoisted_functions.insert(n) {
                if let Some(scan) = &mut self.extern_scan
                    && let Some((_, ok, absent)) = &mut scan.current_script
                    && node_traversal.in_global_scope()
                {
                    let is_empty_stub = n
                        .get_second_child(node_traversal)
                        .zip(n.get_last_child(node_traversal))
                        .is_some_and(|(params, body)| {
                            body.is_block(node_traversal)
                                && !body.has_children(node_traversal)
                                && params.children(node_traversal).all(|p| {
                                    p.is_name(node_traversal) && !p.has_children(node_traversal)
                                })
                        });
                    if !is_empty_stub {
                        *ok = false;
                        absent.clear();
                    }
                }
                return false;
            }
            self.behavior.on_hoisted_function_collected(n);
        }

        // Rust-only (performance divergence): the shortcuts below are taken only with a known
        // input. A traversal that starts at a function (the jump to a hoisted function,
        // `maybe_jump_to_hoisted_function`) has not looked up its input yet, nor has a script
        // whose names the behavior did not need so far (`Behavior::needs_name`). The lookup has
        // no other effect; without an input the ordinary visitor reports it at the first name,
        // as before. The externs have no cached source input, so a traversal that makes the summary
        // of the externs (`externs_refer_only_to_externs`), which reads only their NAMEs, takes the
        // shortcuts in the other scripts.
        if is_fn
            && !node_traversal.has_cached_source_input()
            && (parent.is_some() || node_traversal.get_scope_root().is_some())
        {
            let _ = node_traversal.get_input();
        }
        if !is_fn
            && let Some(script) = parent
            && script.is_script(node_traversal)
            && !n.is_module_body(node_traversal)
            && self.narrow_scope.is_none()
            && *REUSE_REFERENCE_SITES
            && self
                .behavior
                .can_skip_top_level_statement(node_traversal, n)
        {
            let _ = node_traversal.get_input();
            if node_traversal.has_cached_source_input()
                && self.try_skip_top_level_statement(node_traversal, n)
                && !self.verify_region(node_traversal, n)
            {
                self.note_unrecorded_skip();
                return false;
            }
        }
        if is_fn
            && (parent.is_some() || node_traversal.get_scope_root().is_some())
            && self.narrow_scope.is_none()
            && *REUSE_REFERENCE_SITES
            && node_traversal.has_cached_source_input()
        {
            let mut verifying = false;
            if (node_traversal.in_global_scope()
                || (self.behavior.skips_global_class_members()
                    && in_global_class_scope(node_traversal)))
                && self
                    .behavior
                    .can_skip_global_function_if_no_pending_hoist(node_traversal.get_compiler(), n)
                && self.try_skip_global_function_if_no_pending_hoist(node_traversal, n, parent)
            {
                if !self.verify_region(node_traversal, n) {
                    self.behavior
                        .on_global_function_skipped(node_traversal.get_compiler(), n);
                    self.note_unrecorded_skip();
                    return false;
                }
                // Traversed as Java does: no other shortcut either.
                verifying = true;
            }
            if !verifying
                && self.order_free_global_functions
                && node_traversal.in_global_scope()
                && *clean_subtree::MODE != clean_subtree::Mode::Verify
                && self.behavior.skips_prescreened_global_functions()
            {
                if self.prescreened.get(&n).is_some_and(Option::is_some) {
                    let pre = self.prescreened.remove(&n).flatten().unwrap();
                    self.behavior.record_clean_global_function(
                        node_traversal.get_compiler(),
                        n,
                        pre.flag_sensitive,
                        &pre.decls,
                    );
                    self.note_unrecorded_skip();
                    return false;
                }
                if let Some(cache) = self.subtree_cache {
                    let enclosing_scope = node_traversal.get_scope();
                    if let Some((screened_kind, decls)) =
                        CleanSubtreeCache::lookup_clean_for_locals_only(
                            node_traversal.get_compiler(),
                            cache,
                            n,
                            enclosing_scope,
                        )
                    {
                        self.behavior.record_clean_global_function(
                            node_traversal.get_compiler(),
                            n,
                            screened_kind == 0,
                            &decls,
                        );
                        self.note_unrecorded_skip();
                        return false;
                    }
                }
            }
            if !verifying
                && let Some(cache) = self.subtree_cache
                && self.skip_clean_subtree_once.take() != Some(n)
                && self.try_skip_clean_subtree(node_traversal, n, parent, cache)
            {
                return false;
            }
            if !verifying
                && self.behavior.use_inline_vars_clean_cache()
                && self.try_skip_clean_leaf_function(node_traversal, n, parent)
            {
                return false;
            }
            if !verifying
                && self.behavior.infer_consts_leaf_fast_path()
                && self.try_infer_consts_leaf_function(node_traversal, n, parent)
            {
                self.note_unrecorded_skip();
                return false;
            }
            if !verifying
                && self.behavior.vrc_leaf_fast_path().is_some()
                && self.try_vrc_leaf_function(node_traversal, n, parent)
            {
                self.note_unrecorded_skip();
                return false;
            }
            if !verifying
                && self
                    .behavior
                    .can_skip_entire_function_subtree_with_compiler(
                        node_traversal.get_compiler(),
                        n,
                    )
            {
                self.last_skip_deferred.clear();
                if !self.verify_region(node_traversal, n) {
                    self.note_unrecorded_skip();
                    return false;
                }
                verifying = true;
            }
            if !verifying
                && self
                    .behavior
                    .can_skip_function_with_no_needed_names(node_traversal, n)
                && self.try_skip_function_with_no_needed_names(node_traversal, n, parent)
            {
                self.note_unrecorded_skip();
                return false;
            }
        }

        self.behavior
            .before_traverse_node(node_traversal, n, parent);

        // If node is a new basic block, put on basic block stack
        if BasicBlock::is_block_boundary(node_traversal, n, parent) {
            self.push_new_block(node_traversal, n);
        }
        true
    }

    /// For each node, update the block stack and reference collection as appropriate.
    // port: ReferenceCollector.CollectorCallback#visit
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, parent: Option<NodeId>) {
        let mut added_reference = None;
        let tok = n.get_token(t);
        if (tok == Token::NAME || tok == Token::IMPORT_STAR)
            && self.needs_name(t, n)
            && !is_non_local_module_specifier_name(t, n, parent.unwrap())
        {
            let scope = t.get_scope();
            let v = scope.get_var_of_node(t.get_compiler(), n);

            // Rust-only (performance divergence): per-script summary of the externs (see
            // `skip_externs_when_unread`). The empty NAME of a function expression resolves to no
            // var.
            if let Some(scan) = &mut self.extern_scan
                && let Some((_, ok, absent)) = &mut scan.current_script
                && *ok
                && !n.get_string_ref(t).is_empty()
            {
                if let Some(v) = v {
                    let compiler = t.get_compiler();
                    let is_extern_var = v.get_input(compiler).is_some_and(|i| i.is_extern())
                        || v.get_scope(compiler)
                            .get_root_node(compiler)
                            .is_from_externs(compiler);
                    if !is_extern_var {
                        *ok = false;
                        absent.clear();
                    }
                } else {
                    let spelling = n.get_string_ref(t);
                    if !absent.contains(spelling) {
                        absent.insert(spelling.clone());
                    }
                }
            }

            if let Some(v) = v {
                if self.behavior.var_acceptance_is_invariant() {
                    let meta = self.lookup_kept_var_meta(t.get_compiler(), v, true);
                    added_reference =
                        self.add_reference_with_meta(v, n, t, scope, meta.accepted, meta.var_depth);
                    if self.collect_hoisted_functions_in_reference_order
                        && let Some(hoisted_fn) = meta.hoisted_fn
                        && !self.collected_hoisted_functions.contains(&hoisted_fn)
                    {
                        self.maybe_jump_to_hoisted_function(v, t, scope);
                    }
                } else {
                    added_reference = self.add_reference(v, n, t, scope);
                    if self.collect_hoisted_functions_in_reference_order {
                        self.maybe_jump_to_hoisted_function(v, t, scope);
                    }
                }
            } else if !n.get_string_ref(t).is_empty() {
                // The empty name of a function expression never resolves.
                self.note_unresolved(n);
            }
        }

        let added_reference = added_reference
            .map(|(entry_index, index)| &self.reference_map[entry_index].references[index]);
        self.behavior
            .after_visit_node(t, n, parent, added_reference);
        if self.verify_regions.last() == Some(&n) {
            self.verify_regions.pop();
            self.behavior.end_verify_region(t, n);
        }
        if self
            .verify_vrc_stack
            .last()
            .is_some_and(|(fn_node, _, _, _, _)| *fn_node == n)
        {
            let (_, leaf, errs_before, warns_before, handoff_before) =
                self.verify_vrc_stack.pop().unwrap();
            self.behavior.verify_vrc_leaf(
                t.get_compiler(),
                &leaf.diags,
                &leaf.infer_consts_decisions,
                &errs_before,
                &warns_before,
                handoff_before,
            );
        }

        // Rust-only (performance divergence): a block boundary pushed in should_traverse must sit
        // at the top of block_stack on exit, avoiding a second is_block_boundary check per node.
        if self.block_stack.back().is_some_and(|b| b.get_root() == n)
            && BasicBlock::is_block_boundary(t, n, parent)
        {
            self.pop_last_block(t, n);
        }

        if let Some(scan) = &mut self.extern_scan
            && parent == Some(scan.externs_root)
            && scan
                .current_script
                .as_ref()
                .is_some_and(|(script, _, _)| *script == n)
        {
            let (script, ok, absent) = scan.current_script.take().unwrap();
            if !ok {
                scan.any_non_extern = true;
            } else if absent.is_empty() {
                scan.pure_scripts.insert(script);
            } else {
                scan.conditional_scripts
                    .insert(script, absent.into_iter().collect());
            }
        }
    }

    fn as_scoped_callback(&mut self) -> Option<&mut dyn ScopedCallback> {
        Some(self)
    }
}

impl<B: Behavior> ScopedCallback for CollectorCallback<'_, B> {
    /// Updates block stack and invokes any additional behavior.
    // port: ReferenceCollector.CollectorCallback#enterScope
    fn enter_scope(&mut self, t: &mut NodeTraversal<'_>) {
        // Don't add all ES6 scope roots to blockStack, only those that are also scopes according
        // to the ES5 scoping rules. Other nodes that ought to be considered the root of a
        // BasicBlock are added in shouldTraverse() or processScope() and removed in visit().
        if t.is_hoist_scope() {
            let root = t.get_scope_root().unwrap();
            if self.subtree_cache.is_some() && root.is_function(t) {
                self.push_function_frame(t, root);
            }
            self.push_new_block(t, root);
        }
        if self.behavior.needs_enter_scope() {
            self.behavior.after_enter_scope(t);
        }
    }

    /// Updates block stack and invokes any additional behavior.
    // port: ReferenceCollector.CollectorCallback#exitScope
    fn exit_scope(&mut self, t: &mut NodeTraversal<'_>) {
        if t.is_hoist_scope() {
            let root = t.get_scope_root().unwrap();
            self.pop_last_block(t, root);
        }
        // Java passes the collector itself (`ReferenceCollector.this`, a ReferenceMap); here the
        // behavior is borrowed from the same object, so a view of its reference map stands in.
        let Self {
            behavior,
            reference_map,
            ..
        } = self;
        behavior.after_exit_scope(t, &CollectedReferenceMap { reference_map });
        if let Some(cache) = self.subtree_cache {
            self.after_scope_exit_report(t, cache);
        }
    }
}

/// Rust-only: the `ReferenceMap` view of the collector's references that its behavior gets in
/// `afterExitScope` (see `exit_scope`).
struct CollectedReferenceMap<'m> {
    reference_map: &'m IndexMap<VarId, Rc<ReferenceCollection>>,
}

impl ReferenceMap for CollectedReferenceMap<'_> {
    // port: ReferenceCollector#getReferences
    fn get_references(&self, var: VarId) -> Option<&ReferenceCollection> {
        self.reference_map.get(&var).map(Rc::as_ref)
    }

    fn shared_references(&self, var: VarId) -> Option<Rc<ReferenceCollection>> {
        self.reference_map.get(&var).cloned()
    }
}

/// Way for callers to add specific behavior during traversal that utilizes the built-up
/// reference information.
///
/// Note: These hooks are called in AST order only when the collector is made with
/// `collect_hoisted_functions_in_reference_order = false`
/// ([`ReferenceCollector::new_with_hoisted_function_order`]). When it is true (the default),
/// hoisted functions are traversed out-of-order upon first reference via
/// `maybe_jump_to_hoisted_function`:
///
/// - Hooks fire for the hoisted function and its body before `after_visit_node` fires for the
///   referencing `NAME` node.
/// - No hooks fire when the outer traversal later reaches the hoisted function declaration.
/// - The function declaration reference added for the hoisted function does not pass through
///   `after_visit_node`.
///
/// Behaviors that rely on strict AST or statement order (such as grouping references by top-level
/// statement) should ensure `collect_hoisted_functions_in_reference_order` is false.
pub trait Behavior {
    /// Rust-only (performance divergence): whether `before_traverse_node` and `after_visit_node`
    /// do nothing on plain expression/literal/statement tokens (so `NodeTraversal::passes_over`
    /// can bypass `should_traverse` and `visit` on non-NAME, non-scope, non-boundary nodes).
    fn allows_pass_over(&self) -> bool {
        false
    }

    /// Whether this NAME needs to be resolved. A behavior that narrows lookup must
    /// retain every possible hoisted target and implicit slot as well as its own references.
    fn needs_name(&self, _ast: &Ast, _node: NodeId) -> bool {
        true
    }

    /// A behavior may select the resolved bindings it consumes and remember their scopes.
    /// Cached function bodies call this once per spelling instead of once per occurrence.
    fn needs_variable(&mut self, _compiler: &AbstractCompiler, _var: VarId) -> bool {
        true
    }

    /// Rust-only: opt in when the behavior observes only scope exits and its variable filter
    /// depends only on the binding and AST. ReferenceCollector may then reuse ordered sites in a
    /// single-scope function body and evaluate the filter once per spelling in that body.
    fn can_reuse_function_reference_sites(&self) -> bool {
        false
    }

    /// Rust-only (performance divergence): whether `ReferenceCollector::process` should run
    /// whole-AST `PrecomputePlan::SitesOnly` before traversing. Behaviors that skip nearly all
    /// functions (e.g. `InlineObjectLiterals`) disable this to avoid precomputing bodies they
    /// will never enter.
    fn should_precompute_sites(&self) -> bool {
        true
    }

    /// Rust-only (performance divergence): whether a skip-verification mode is active that needs
    /// `verify_skip` to run even on delegated fast-skip paths.
    fn is_verifying_skip(&self) -> bool {
        false
    }

    /// Rust-only (performance divergence): opt in when `after_exit_scope` changes the tree only
    /// inside the subtree of the scope's root, so that a replayed function body may jump to a
    /// pending hoisted function (`replay_body_sites_with_jumps`): the scope exits in that
    /// function then leave the rest of the body, whose sites were read before the jump, as it was.
    fn scope_exits_change_only_their_scopes(&self) -> bool {
        false
    }

    /// Rust-only (performance divergence): whether `after_replayed_reference` must be called for
    /// the references added from the cached sites of a function body. A behavior that reads
    /// `added_reference` in `after_visit_node` and opts into `can_reuse_function_reference_sites`
    /// needs it, because no node of a replayed body is visited.
    fn observes_replayed_references(&self) -> bool {
        false
    }
    /// Rust-only (performance divergence): called for each reference added from the cached sites
    /// of a function body, in the order `after_visit_node` would have received them.
    fn after_replayed_reference(&mut self, _t: &mut NodeTraversal<'_>, _reference: &Reference) {}
    /// Rust-only (performance divergence): opt in for `InlineVariables` to skip unchanged clean
    /// leaf functions via `AbstractCompiler::inline_vars_clean_cache`.
    fn use_inline_vars_clean_cache(&self) -> bool {
        false
    }

    /// Rust-only (performance divergence): where the collector keeps the clean functions of this
    /// behavior and skips them while they are unchanged (`clean_subtree`), for a behavior that
    /// observes only scope exits, needs every name and accepts every variable (in its filter and
    /// `needs_variable`), reads the scope of a reference to a variable declared outside a function
    /// in it only as `clean_subtree` describes, decides at a scope exit only from what lies in
    /// the scope's subtree, the references collected and the variables it looks up by name,
    /// and reports both in `take_scope_exit_report`.
    fn clean_subtree_cache(&self) -> Option<CacheOf> {
        None
    }

    /// Rust-only (performance divergence): for a behavior with `clean_subtree_cache` whose scope
    /// exits `leaf_screen::screen` knows, which: a leaf function the traversal reaches without a
    /// kept entry is then screened, and kept and skipped when found clean.
    fn leaf_screen(&self) -> LeafScreen {
        LeafScreen::None
    }

    /// Rust-only (performance divergence): whether parallel `leaf_screen` precomputation should
    /// scan all leaf functions under `root` (first run for an empty clean-subtree cache) rather
    /// than only `SyntacticScopeCache::take_changed_functions` (subsequent runs).
    fn take_leaf_screen_seed_all(&self, _compiler: &mut AbstractCompiler) -> bool {
        true
    }

    /// Rust-only (performance divergence): for a behavior with `clean_subtree_cache` whose
    /// traversal makes no jumps to hoisted functions, the kept clean functions of another
    /// behavior whose traversal makes them, which this one may use as its own when they were
    /// traversed without a jump inside: their free references and block structure depend on the
    /// subtree alone, and the filter is applied when they are added.
    fn clean_subtree_fallback(&self) -> Option<CacheOf> {
        None
    }

    /// Rust-only (performance divergence): what the last `after_exit_scope` did, for a behavior
    /// with `clean_subtree_cache`.
    fn take_scope_exit_report(&mut self) -> ScopeExitReport {
        ScopeExitReport::default()
    }

    /// Rust-only (performance divergence): local `(decl_node, is_constant)` pairs observed during
    /// the last `after_exit_scope`, read only when a visible clean outer frame is open and
    /// `ScopeExitReport::flag_sensitive` is false.
    fn scope_exit_checked_decls(&self) -> &[(NodeId, bool)] {
        &[]
    }

    /// Rust-only (performance divergence): whether `needs_variable(compiler, v)` is pure and
    /// invariant for a given `VarId` across an entire `ReferenceCollector` pass, allowing
    /// `try_skip_clean_subtree` to cache acceptance per `VarId`.
    fn var_acceptance_is_invariant(&self) -> bool {
        false
    }

    /// Rust-only (performance divergence): opt in for `InferConsts` to evaluate simple-param leaf
    /// functions directly from `FunctionBodySites` without allocating local scopes or references.
    fn infer_consts_leaf_fast_path(&self) -> bool {
        false
    }

    /// Rust-only (verify mode): forces `InferConstsLeaf` precomputation even below the large-job
    /// threshold so `CLOSURE_RS_VRC_PARALLEL_LEAF=verify` exercises small benchmarks as well.
    fn infer_consts_force_precompute_small(&self) -> bool {
        false
    }

    /// Rust-only (performance divergence): opt in for `VariableReferenceCheck` to precompute leaf
    /// functions on `&Ast` workers (`Some(want_handoff)`).
    fn vrc_leaf_fast_path(&self) -> Option<bool> {
        None
    }

    /// Rust-only (performance divergence): replays diagnostics and `InferConstsHandoff` decisions
    /// from a precomputed `VariableReferenceCheck` leaf function with the block `body`.
    fn replay_vrc_leaf(
        &mut self,
        _compiler: &mut AbstractCompiler,
        _body: NodeId,
        _diags: &[VrcLeafDiag],
        _infer_consts_decisions: &[(NodeId, bool, bool)],
    ) {
    }

    /// Rust-only (verify mode): snapshots `HandoffBuilder` var count before traversing a leaf.
    fn vrc_verify_handoff_count(&self) -> usize {
        0
    }

    /// Rust-only (verify mode): asserts a precomputed VRC leaf matches serial traversal.
    fn verify_vrc_leaf(
        &self,
        _compiler: &AbstractCompiler,
        _diags: &[VrcLeafDiag],
        _infer_consts_decisions: &[(NodeId, bool, bool)],
        _errs_before: &[crate::js_error::JSError],
        _warns_before: &[crate::js_error::JSError],
        _handoff_before: usize,
    ) {
    }

    /// Rust-only (performance divergence): opt in when `fn_node` and all of its descendants contain
    /// no names needed by this behavior and no scope exit or node hook acts inside it, allowing
    /// `ReferenceCollector` to skip entering `fn_node` completely (including non-leaf functions).
    fn can_skip_entire_function_subtree(&self, _fn_node: NodeId) -> bool {
        false
    }

    /// Rust-only (performance divergence): like [`Self::can_skip_entire_function_subtree`], with
    /// mutable compiler access so behaviors can consult cached clean-subtree summaries.
    fn can_skip_entire_function_subtree_with_compiler(
        &self,
        _compiler: &mut AbstractCompiler,
        fn_node: NodeId,
    ) -> bool {
        self.can_skip_entire_function_subtree(fn_node)
    }

    /// Rust-only (performance divergence): when `order_free_global_functions()` is enabled (or all
    /// statements of `script` are in `prechecked_clean_stmts`), allows a behavior to skip
    /// traversing an entire non-extern `SCRIPT` in `should_traverse_script`.
    fn can_skip_script(&self, _compiler: &mut AbstractCompiler, _script: NodeId) -> bool {
        false
    }

    /// Rust-only (performance divergence): whether `order_free_global_functions` traversals that
    /// ignore global variables may skip a top-level function immediately in O(1) when
    /// `TreeScreener` already proved it clean (`prescreened[n] == Some(Some(_))`), without
    /// resolving its free global references.
    fn skips_prescreened_global_functions(&self) -> bool {
        false
    }

    /// Rust-only (performance divergence): records a global-scope function skipped via
    /// `skips_prescreened_global_functions` into the behavior's clean global-function cache.
    fn record_clean_global_function(
        &mut self,
        _compiler: &mut AbstractCompiler,
        _fn_node: NodeId,
        _flag_sensitive: bool,
        _decls: &[(NodeId, bool)],
    ) {
    }

    /// Rust-only (performance divergence): opt in for `InlineVariables` to skip non-lvalue reads of
    /// read-saturated outer variables and use a flat function block when skipping clean subtrees
    /// with no open clean outer frame.
    fn inline_vars_read_skip(&self) -> bool {
        false
    }

    /// Rust-only (verify mode): when `CLOSURE_RS_INLINE_VARS_SKIP_EXTERN=verify`, classify
    /// read-saturated outer variables in skipped clean subtrees and report them via
    /// `note_verify_read_saturated` while still collecting all references.
    fn verify_inline_vars_read_skip(&self) -> bool {
        false
    }

    /// Rust-only (verify mode): records an outer variable that would have been read-saturated in
    /// `try_skip_clean_subtree` so `InlineVariables` can assert it never inlines or waits on aliases.
    fn note_verify_read_saturated(&mut self, _var: VarId) {}

    /// Rust-only (performance divergence): opt in when `fn_node` declares no variables needed by
    /// this behavior, allowing `ReferenceCollector` to skip entering `fn_node` if its parameters
    /// and cached `FunctionBodySites` contain no `needs_name` spellings.
    fn can_skip_function_with_no_needed_names(&self, _ast: &Ast, _fn_node: NodeId) -> bool {
        false
    }

    /// Rust-only (performance divergence): opt in for a behavior that ignores global variables
    /// when a top-level function `fn_node` cannot produce any local rewrites (e.g. contains no
    /// candidates or is cached clean), allowing `ReferenceCollector` to skip the entire subtree
    /// (leaf or non-leaf) if no pending hoisted global function is referenced inside it.
    fn can_skip_global_function_if_no_pending_hoist(
        &self,
        _compiler: &mut AbstractCompiler,
        _fn_node: NodeId,
    ) -> bool {
        false
    }

    /// Rust-only (performance divergence): called right after `can_skip_global_function_if_no_pending_hoist`
    /// skips `fn_node` so the behavior can propagate `flag_sensitive` / `checked_decls` into its
    /// enclosing script frame.
    fn on_global_function_skipped(&mut self, _compiler: &AbstractCompiler, _fn_node: NodeId) {}

    /// Rust-only (performance divergence): the names of the hoisted global functions the collector
    /// checks a function with before it skips it (`can_skip_global_function_if_no_pending_hoist`),
    /// told once per traversal before the calls below.
    fn hoisted_names_collected(
        &self,
        _compiler: &mut AbstractCompiler,
        _names: &IndexSet<JsString>,
    ) {
    }

    /// Rust-only (performance divergence): what `keep_hoisted_hits` kept for the function
    /// `fn_node`, which `can_skip_global_function_if_no_pending_hoist` just found unchanged: a
    /// NAME of each spelling in its parameters and body that is the name of a hoisted global
    /// function (maybe also of one that is there no more).
    fn kept_hoisted_hits(
        &self,
        _compiler: &AbstractCompiler,
        _fn_node: NodeId,
    ) -> Option<Box<[NodeId]>> {
        None
    }

    /// Rust-only (performance divergence): offers the names `kept_hoisted_hits` would return.
    fn keep_hoisted_hits(
        &self,
        _compiler: &mut AbstractCompiler,
        _fn_node: NodeId,
        _hits: &[NodeId],
    ) {
    }

    /// Rust-only: whether the collector looks for the names again although they are kept.
    fn verify_hoisted_hits(&self) -> bool {
        false
    }

    /// Rust-only (performance divergence): opt in to be asked
    /// `can_skip_global_function_if_no_pending_hoist` also for a function whose enclosing scopes
    /// up to the global scope are class scopes (`in_global_class_scope`: a member function, or a
    /// function in the heritage or a computed key, of a class at the top level), for a behavior
    /// to which the variables of class scopes do not matter either.
    fn skips_global_class_members(&self) -> bool {
        false
    }

    /// Rust-only (performance divergence): opt in for a behavior whose skippable functions act on
    /// no scope exit and whose scope exits change only their own scopes: a skipped function may
    /// leave a pending hoisted function pending when every function its jump would reach is
    /// skippable too (`ReferenceCollector`'s `pending_hoisted_deferrable`).
    fn defers_skippable_hoisted_functions(&self) -> bool {
        false
    }

    /// Rust-only (performance divergence): opt in for a behavior that ignores global variables
    /// when the top-level statement `n` of a script (no function and no module body) holds
    /// nothing its scope exits could act on, allowing `ReferenceCollector` to skip it if no
    /// `NAME` in it references a pending hoisted global function (or every such function may be
    /// deferred, `defers_skippable_hoisted_functions`).
    fn can_skip_top_level_statement(&self, _ast: &Ast, _n: NodeId) -> bool {
        false
    }

    /// Rust-only (performance divergence): called whenever the collector is about to skip the
    /// function or top-level statement `n` (`can_skip_global_function_if_no_pending_hoist`,
    /// `can_skip_top_level_statement`), with the pending hoisted functions the skip defers (the
    /// ones `n` names; empty when it defers none). Returning true has `n` traversed as Java
    /// traverses it instead (with the jumps it makes, and no other shortcut for `n` itself),
    /// for a verify mode; `end_verify_region` is called at its visit.
    fn verify_skip(
        &mut self,
        _compiler: &mut AbstractCompiler,
        _n: NodeId,
        _deferred: &[NodeId],
    ) -> bool {
        false
    }

    /// Rust-only: the visit of a node `verify_skip` had traversed.
    fn end_verify_region(&mut self, _t: &mut NodeTraversal<'_>, _n: NodeId) {}

    /// Rust-only (performance divergence): whether `after_enter_scope` should be called when
    /// entering scopes (including `SiteKind::EnterScope` in `replay_scoped_body_sites`).
    fn needs_enter_scope(&self) -> bool {
        false
    }

    /// Rust-only (performance divergence): called when entering a scope (only if
    /// `needs_enter_scope()` is true), enabling scoped active-candidate tracking.
    fn after_enter_scope(&mut self, _t: &mut NodeTraversal<'_>) {}

    /// Rust-only (performance divergence): called when a hoisted function declaration is first
    /// marked collected (`collected_hoisted_functions.insert(fn_node)`).
    fn on_hoisted_function_collected(&mut self, _fn_node: NodeId) {}

    /// Called before traversing a node.
    // port: ReferenceCollector.Behavior#beforeTraverseNode
    fn before_traverse_node(
        &mut self,
        _t: &mut NodeTraversal<'_>,
        _n: NodeId,
        _parent: Option<NodeId>,
    ) {
    }

    /// Called after visiting a node, passing any reference recorded for `n`.
    ///
    /// `added_reference` is set only if a [`Reference`] was recorded for `n`. If the variable for
    /// `n` was rejected by the `var_filter`, `added_reference` is `None`. See the trait
    /// documentation for execution order considerations when
    /// `collect_hoisted_functions_in_reference_order` is true.
    // port: ReferenceCollector.Behavior#afterVisitNode
    fn after_visit_node(
        &mut self,
        _t: &mut NodeTraversal<'_>,
        _n: NodeId,
        _parent: Option<NodeId>,
        _added_reference: Option<&Reference>,
    ) {
    }

    /// Rust-only: the collector left out the original statements of these bundled extern scripts
    /// (`ReferenceCollector::skip_bundled_extern_prefixes`).
    fn skip_bundled_extern_prefixes(&mut self, _scripts: &IndexSet<NodeId>) {}

    /// Called after we finish with a scope.
    // port: ReferenceCollector.Behavior#afterExitScope
    fn after_exit_scope(&mut self, t: &mut NodeTraversal<'_>, reference_map: &dyn ReferenceMap);
}

/// Rust-only (performance divergence): whether the traversal's current scope is a class scope
/// with only class scopes between it and the global scope (`Behavior::skips_global_class_members`).
pub(crate) fn in_global_class_scope(t: &mut NodeTraversal<'_>) -> bool {
    let mut scope = t.get_scope();
    let compiler = t.get_compiler();
    let mut class_scopes = 0;
    while scope.get_root_node(compiler).is_class(compiler) {
        class_scopes += 1;
        match scope.get_parent(compiler) {
            Some(parent) => scope = parent,
            None => return false,
        }
    }
    class_scopes > 0 && scope.is_global(compiler)
}

// Rust-only forwarding so callers can lend a behavior they keep using afterwards.
impl<T: Behavior + ?Sized> Behavior for &mut T {
    fn allows_pass_over(&self) -> bool {
        (**self).allows_pass_over()
    }
    fn needs_name(&self, ast: &Ast, node: NodeId) -> bool {
        (**self).needs_name(ast, node)
    }
    fn can_skip_entire_function_subtree(&self, fn_node: NodeId) -> bool {
        (**self).can_skip_entire_function_subtree(fn_node)
    }

    fn can_skip_entire_function_subtree_with_compiler(
        &self,
        compiler: &mut AbstractCompiler,
        fn_node: NodeId,
    ) -> bool {
        (**self).can_skip_entire_function_subtree_with_compiler(compiler, fn_node)
    }

    fn can_skip_script(&self, compiler: &mut AbstractCompiler, script: NodeId) -> bool {
        (**self).can_skip_script(compiler, script)
    }
    fn skips_prescreened_global_functions(&self) -> bool {
        (**self).skips_prescreened_global_functions()
    }
    fn record_clean_global_function(
        &mut self,
        compiler: &mut AbstractCompiler,
        fn_node: NodeId,
        flag_sensitive: bool,
        decls: &[(NodeId, bool)],
    ) {
        (**self).record_clean_global_function(compiler, fn_node, flag_sensitive, decls)
    }
    fn inline_vars_read_skip(&self) -> bool {
        (**self).inline_vars_read_skip()
    }
    fn verify_inline_vars_read_skip(&self) -> bool {
        (**self).verify_inline_vars_read_skip()
    }
    fn note_verify_read_saturated(&mut self, var: VarId) {
        (**self).note_verify_read_saturated(var);
    }
    fn can_skip_function_with_no_needed_names(&self, ast: &Ast, fn_node: NodeId) -> bool {
        (**self).can_skip_function_with_no_needed_names(ast, fn_node)
    }
    fn can_skip_global_function_if_no_pending_hoist(
        &self,
        compiler: &mut AbstractCompiler,
        fn_node: NodeId,
    ) -> bool {
        (**self).can_skip_global_function_if_no_pending_hoist(compiler, fn_node)
    }
    fn on_global_function_skipped(&mut self, compiler: &AbstractCompiler, fn_node: NodeId) {
        (**self).on_global_function_skipped(compiler, fn_node);
    }
    fn hoisted_names_collected(&self, compiler: &mut AbstractCompiler, names: &IndexSet<JsString>) {
        (**self).hoisted_names_collected(compiler, names)
    }
    fn kept_hoisted_hits(
        &self,
        compiler: &AbstractCompiler,
        fn_node: NodeId,
    ) -> Option<Box<[NodeId]>> {
        (**self).kept_hoisted_hits(compiler, fn_node)
    }
    fn keep_hoisted_hits(&self, compiler: &mut AbstractCompiler, fn_node: NodeId, hits: &[NodeId]) {
        (**self).keep_hoisted_hits(compiler, fn_node, hits)
    }
    fn verify_hoisted_hits(&self) -> bool {
        (**self).verify_hoisted_hits()
    }
    fn skips_global_class_members(&self) -> bool {
        (**self).skips_global_class_members()
    }
    fn defers_skippable_hoisted_functions(&self) -> bool {
        (**self).defers_skippable_hoisted_functions()
    }
    fn can_skip_top_level_statement(&self, ast: &Ast, n: NodeId) -> bool {
        (**self).can_skip_top_level_statement(ast, n)
    }
    fn verify_skip(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        deferred: &[NodeId],
    ) -> bool {
        (**self).verify_skip(compiler, n, deferred)
    }
    fn end_verify_region(&mut self, t: &mut NodeTraversal<'_>, n: NodeId) {
        (**self).end_verify_region(t, n);
    }
    fn needs_variable(&mut self, compiler: &AbstractCompiler, var: VarId) -> bool {
        (**self).needs_variable(compiler, var)
    }
    fn can_reuse_function_reference_sites(&self) -> bool {
        (**self).can_reuse_function_reference_sites()
    }
    fn should_precompute_sites(&self) -> bool {
        (**self).should_precompute_sites()
    }
    fn is_verifying_skip(&self) -> bool {
        (**self).is_verifying_skip()
    }
    fn infer_consts_leaf_fast_path(&self) -> bool {
        (**self).infer_consts_leaf_fast_path()
    }
    fn infer_consts_force_precompute_small(&self) -> bool {
        (**self).infer_consts_force_precompute_small()
    }
    fn vrc_leaf_fast_path(&self) -> Option<bool> {
        (**self).vrc_leaf_fast_path()
    }
    fn replay_vrc_leaf(
        &mut self,
        compiler: &mut AbstractCompiler,
        body: NodeId,
        diags: &[VrcLeafDiag],
        infer_consts_decisions: &[(NodeId, bool, bool)],
    ) {
        (**self).replay_vrc_leaf(compiler, body, diags, infer_consts_decisions);
    }
    fn vrc_verify_handoff_count(&self) -> usize {
        (**self).vrc_verify_handoff_count()
    }
    fn verify_vrc_leaf(
        &self,
        compiler: &AbstractCompiler,
        diags: &[VrcLeafDiag],
        infer_consts_decisions: &[(NodeId, bool, bool)],
        errs_before: &[crate::js_error::JSError],
        warns_before: &[crate::js_error::JSError],
        handoff_before: usize,
    ) {
        (**self).verify_vrc_leaf(
            compiler,
            diags,
            infer_consts_decisions,
            errs_before,
            warns_before,
            handoff_before,
        );
    }
    fn clean_subtree_cache(&self) -> Option<CacheOf> {
        (**self).clean_subtree_cache()
    }
    fn clean_subtree_fallback(&self) -> Option<CacheOf> {
        (**self).clean_subtree_fallback()
    }
    fn leaf_screen(&self) -> LeafScreen {
        (**self).leaf_screen()
    }
    fn take_leaf_screen_seed_all(&self, compiler: &mut AbstractCompiler) -> bool {
        (**self).take_leaf_screen_seed_all(compiler)
    }
    fn take_scope_exit_report(&mut self) -> ScopeExitReport {
        (**self).take_scope_exit_report()
    }
    fn scope_exit_checked_decls(&self) -> &[(NodeId, bool)] {
        (**self).scope_exit_checked_decls()
    }
    fn var_acceptance_is_invariant(&self) -> bool {
        (**self).var_acceptance_is_invariant()
    }
    fn scope_exits_change_only_their_scopes(&self) -> bool {
        (**self).scope_exits_change_only_their_scopes()
    }
    fn observes_replayed_references(&self) -> bool {
        (**self).observes_replayed_references()
    }
    fn after_replayed_reference(&mut self, t: &mut NodeTraversal<'_>, reference: &Reference) {
        (**self).after_replayed_reference(t, reference);
    }
    fn needs_enter_scope(&self) -> bool {
        (**self).needs_enter_scope()
    }
    fn after_enter_scope(&mut self, t: &mut NodeTraversal<'_>) {
        (**self).after_enter_scope(t);
    }
    fn on_hoisted_function_collected(&mut self, fn_node: NodeId) {
        (**self).on_hoisted_function_collected(fn_node);
    }
    fn before_traverse_node(
        &mut self,
        t: &mut NodeTraversal<'_>,
        n: NodeId,
        parent: Option<NodeId>,
    ) {
        (**self).before_traverse_node(t, n, parent);
    }
    fn after_visit_node(
        &mut self,
        t: &mut NodeTraversal<'_>,
        n: NodeId,
        parent: Option<NodeId>,
        added_reference: Option<&Reference>,
    ) {
        (**self).after_visit_node(t, n, parent, added_reference);
    }
    fn after_exit_scope(&mut self, t: &mut NodeTraversal<'_>, reference_map: &dyn ReferenceMap) {
        (**self).after_exit_scope(t, reference_map);
    }
}

/// Java's anonymous `DO_NOTHING_BEHAVIOR`.
#[derive(Debug, Clone, Copy, Default)]
pub struct DoNothingBehavior;

impl Behavior for DoNothingBehavior {
    // port: ReferenceCollector.DO_NOTHING_BEHAVIOR#afterExitScope
    fn after_exit_scope(&mut self, _t: &mut NodeTraversal<'_>, _reference_map: &dyn ReferenceMap) {}
}
