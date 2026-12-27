/*
 * Copyright 2011 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/InlineObjectLiterals.java.

use crate::{
    abstract_compiler::AbstractCompiler,
    compiler_pass::CompilerPass,
    node_traversal::NodeTraversal,
    node_util::NodeUtil,
    reference::Reference,
    reference_collection::ReferenceCollection,
    reference_collector::{Behavior, ExternsReferenceSummary, ReferenceCollector},
    reference_map::ReferenceMap,
    scope::ScopeId,
    source_file::{bundled_externs::ScriptNames, bundled_script::BundledScript},
    syntactic_scope_cache::{DeepFunctionStamp, SyntacticScopeCache},
    syntactic_scope_creator::SyntacticScopeCreator,
    var::VarId,
};
use closure_parsing::parser::feature_set::Feature;
use closure_rhino::fast_hash::{IndexMap, IndexSet, LookupMap, LookupSet};
use closure_rhino::{
    check_state,
    ir::IR,
    js_string::JsString,
    jscomp_base::tri::Tri,
    node::{Ast, NodeId, SnapshotUse},
    token::Token,
    token_stream::TokenStream,
};
use std::sync::{Arc, LazyLock};

static INLINE_OBJ_CACHE_ENABLED: LazyLock<bool> =
    LazyLock::new(|| std::env::var("CLOSURE_RS_INLINE_VARS_CACHE").as_deref() != Ok("off"));

/// `CLOSURE_RS_IOL_DRY_RUN`: `off` disables the dry run of `InlineObjectLiterals` (see
/// `process`); `verify` runs the pass in full after every dry run too and checks that it splits
/// nothing when the dry run found nothing to split.
static DRY_RUN_MODE: LazyLock<DryRunMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_IOL_DRY_RUN").as_deref() {
            Ok("off") => DryRunMode::Off,
            Ok("verify") => DryRunMode::Verify,
            _ => DryRunMode::On,
        },
    );

/// `CLOSURE_RS_IOL_CLASS_MEMBERS=off` keeps and skips only clean functions declared in the global
/// scope; `=verify` also keeps the clean member functions of top-level classes, but has every
/// function the collector would skip for this pass (kept clean or no candidate, global ones too)
/// traversed instead and checks that no scope exit in it splits an object (`verify_skip`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum ClassMembersMode {
    Off,
    On,
    Verify,
}

/// `CLOSURE_RS_IOL_STATEMENTS=off` traverses every top-level statement; `=verify` has every
/// statement the collector would skip traversed instead and checks that no scope exit in it
/// splits an object (`verify_skip`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum StatementsMode {
    Off,
    On,
    Verify,
}

static STATEMENTS_MODE: LazyLock<StatementsMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_IOL_STATEMENTS").as_deref() {
            Ok("off") => StatementsMode::Off,
            Ok("verify") => StatementsMode::Verify,
            _ => StatementsMode::On,
        },
    );

/// `CLOSURE_RS_IOL_DEFER_HOISTED=off` skips no function or statement whose traversal would jump
/// to a pending hoisted function (`Behavior::defers_skippable_hoisted_functions`); `=verify`
/// takes the same decisions, but has every node whose skip deferred such a jump traversed as Java
/// traverses it (making the jumps there) and checks that no scope exit in it, nor in a function it
/// jumps to, splits an object (`verify_skip`). The skip decisions are those of the other modes
/// whatever the other verify switches are, so the check is reached with them on `verify` too.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DeferMode {
    Off,
    On,
    Verify,
}

static DEFER_HOISTED: LazyLock<DeferMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_IOL_DEFER_HOISTED").as_deref() {
            Ok("off") => DeferMode::Off,
            Ok("verify") => DeferMode::Verify,
            _ => DeferMode::On,
        },
    );

/// Rust-only: with `CLOSURE_RS_IOL_DEBUG_COUNTS` set, each traversal of the pass prints how many
/// skips deferred a jump to a pending hoisted function and how many skipped nodes a verify mode
/// had traversed.
static DEBUG_COUNTS: LazyLock<bool> =
    LazyLock::new(|| std::env::var_os("CLOSURE_RS_IOL_DEBUG_COUNTS").is_some());

static CLASS_MEMBERS_MODE: LazyLock<ClassMembersMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_IOL_CLASS_MEMBERS").as_deref() {
            Ok("off") => ClassMembersMode::Off,
            Ok("verify") => ClassMembersMode::Verify,
            _ => ClassMembersMode::On,
        },
    );

#[derive(Clone, Copy, PartialEq, Eq)]
enum DryRunMode {
    Off,
    On,
    Verify,
}

/// `CLOSURE_RS_IOL_NESTED_CLEAN=off` disables caching clean nested functions (and Run 1 parallel
/// leaf pre-screening); `=verify` keeps and pre-screens them, but includes their `OBJECTLIT`s in
/// `CandidateNames` so `ReferenceCollector` traverses them and `after_exit_scope` panics if any
/// cached clean nested function splits an object or assigns an `OBJECTLIT` to an outer variable.
#[derive(Clone, Copy, PartialEq, Eq)]
enum NestedCleanMode {
    Off,
    On,
    Verify,
}

static NESTED_CLEAN_MODE: LazyLock<NestedCleanMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_IOL_NESTED_CLEAN").as_deref() {
            Ok("off") => NestedCleanMode::Off,
            Ok("verify") => NestedCleanMode::Verify,
            _ => NestedCleanMode::On,
        },
    );

/// `CLOSURE_RS_IOL_SCOPED_SKIP=off` disables scoped active-candidate nested function skipping and
/// Run 5 non-deferrable global-hoisted pruning; `=verify` runs scoped skipping in verify mode so
/// every function skipped by `can_skip_entire_function_subtree` is traversed instead and checked
/// to split nothing (`verify_skip`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum ScopedSkipMode {
    Off,
    On,
    Verify,
}

static SCOPED_SKIP_MODE: LazyLock<ScopedSkipMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_IOL_SCOPED_SKIP").as_deref() {
            Ok("off") => ScopedSkipMode::Off,
            Ok("verify") => ScopedSkipMode::Verify,
            _ => ScopedSkipMode::On,
        },
    );

/// Rust-only (performance divergence): per-function cached state for `clean_local_fns`:
/// - `Clean(stamp)`: unchanged function proven to perform no object-literal splitting anywhere in
///   its subtree AND whose `OBJECTLIT` assignments all target variables declared strictly inside
///   it.
/// - `ScreenedNotClean(stamp)`: leaf function already pre-screened conservatively as potentially
///   splittable so subsequent runs do not re-screen it while unchanged.
#[derive(Clone, Copy)]
pub(crate) enum LocalFnCacheEntry {
    Clean(DeepFunctionStamp),
    ScreenedNotClean(u32),
}

/// Rust-only (performance divergence): cross-round cache of unchanged top-level functions known
/// to perform no object-literal splitting in `InlineObjectLiterals`: functions declared in the
/// global scope and, unless `CLOSURE_RS_IOL_CLASS_MEMBERS=off`, functions declared in a class scope
/// of a class at the top level (member functions; `in_global_class_scope`). Also caches unchanged
/// nested functions (e.g. inside top-level IIFEs) proven clean with only local-variable `OBJECTLIT`
/// assignments (`clean_local_fns`, unless `CLOSURE_RS_IOL_NESTED_CLEAN=off`).
#[derive(Default)]
pub(crate) struct InlineObjectLiteralsCleanCache {
    pub(crate) clean_fns: LookupMap<NodeId, DeepFunctionStamp>,
    pub(crate) clean_local_fns: LookupMap<NodeId, LocalFnCacheEntry>,
    pub(crate) has_completed_run: bool,
}

/// Using the infrastructure provided by ReferenceCollector, identify variables that are only ever
/// assigned to object literals and that are never used in entirety, and expand the objects into
/// individual variables.
///
/// Based on the InlineVariables pass
pub struct InlineObjectLiterals {
    safe_name_id_supplier: Arc<dyn Fn() -> String + Send + Sync>,
}

impl InlineObjectLiterals {
    pub const VAR_PREFIX: &'static str = "JSCompiler_object_inline_";
    pub const STRING_KEY_IDENTIFIER: &'static str = "string_key";

    // port: InlineObjectLiterals#InlineObjectLiterals
    pub fn new(safe_name_id_supplier: Arc<dyn Fn() -> String + Send + Sync>) -> Self {
        Self {
            safe_name_id_supplier,
        }
    }
}

#[derive(Clone, Copy)]
enum ObjLitTargetKind {
    /// `var x = {}` — targets only the innermost enclosing hoist scope.
    VarDecl(NodeId),
    /// `let x = {}` / `const x = {}` — targets only the immediate enclosing block/container scope.
    BlockDecl(NodeId),
    /// `x = {}` (EXPR_RESULT ASSIGN) or synthetic non-decl parent — may target any enclosing scope.
    AnyEnclosing,
}

/// The pass can split a binding only if some declaration or assignment supplies an OBJECTLIT.
/// Keep every binding of those spellings, plus hoisted function declaration names so
/// `ReferenceCollector` still performs hoisted jumps in exact reference order.
#[derive(Default)]
struct CandidateNames {
    assigned_objects: LookupSet<JsString>,
    /// Rust-only (performance divergence): spellings of hoisted global function declarations (plus
    /// `assigned_objects` for unit-test compatibility). In `!order_free` runs, narrowed to only
    /// non-deferrable global hoisted functions when reverse reachability proves the rest clean.
    to_resolve: LookupSet<JsString>,
    /// Rust-only (performance divergence): spellings of global hoisted function declarations that
    /// may still require jumps when `!order_free`.
    global_hoisted_names: LookupSet<JsString>,
    /// Rust-only (performance divergence): per non-global scope root, the exact spellings that can
    /// receive a surviving `OBJECTLIT` assignment if declared in that scope.
    scope_candidate_vars: LookupMap<NodeId, LookupSet<JsString>>,
    /// Rust-only (performance divergence): whether any surviving candidate `OBJECTLIT` already
    /// targets a `VAR_PREFIX`-generated name.
    saw_generated: bool,
    /// Rust-only (performance divergence): all `FUNCTION` nodes that contain (directly or in a
    /// nested function) at least one candidate `OBJECTLIT` assignment. A `FUNCTION` absent from
    /// this set cannot declare any inlinable object variable.
    candidate_fns: LookupSet<NodeId>,
    /// Rust-only (performance divergence): for each function of `candidate_fns`, the names in it that
    /// a candidate `OBJECTLIT` is assigned to without declaring them (`x = {}`), in the function
    /// itself or in one nested in it. `after_exit_scope` asks it whether the function assigns an
    /// object to a variable declared outside it. The traversal cannot tell: it does not visit the
    /// `OBJECTLIT`s of a body whose reference sites are replayed.
    assigned_names: LookupMap<NodeId, Vec<NodeId>>,
    /// Rust-only (performance divergence): hoisted global function declarations present in
    /// `candidate_fns`. When all of these are cached clean (or the list is empty), no hoisted
    /// global jump can split an object, so the full mutating run can use
    /// `order_free_global_functions()` directly and skip the dry run.
    global_hoisted_candidates: Vec<NodeId>,
    has_script_level_object_lit: bool,
    /// Rust-only (performance divergence): the top-level statements of scripts (the children of
    /// a SCRIPT) that hold a candidate `OBJECTLIT` assignment. A variable the pass can split is
    /// declared in the scope of such an assignment: in a function around it (a candidate
    /// function) or, outside functions, in a block in the same statement (a `let` or `const` of a
    /// script is a global variable, which the pass never splits). So the traversal of any other
    /// statement makes no scope exit split anything (`isInlinableObject` needs an object literal
    /// assigned to the variable), and splits in other statements change only their own scopes.
    candidate_statements: IndexSet<NodeId>,
    /// Rust-only (performance divergence): whether `collect_global_hoisted_names` has populated
    /// `global_hoisted_names` (deferred lazily when `order_free` can be used).
    global_hoisted_collected: bool,
    /// Rust-only (performance divergence): `SCRIPT` nodes containing at least one statement in
    /// `candidate_statements`, so `order_free` traversals skip non-candidate scripts in O(1).
    candidate_scripts: LookupSet<NodeId>,
    /// Rust-only: under `CLOSURE_RS_IOL_NESTED_CLEAN=verify`, the functions whose `OBJECTLIT`s
    /// would have been skipped via `clean_local_fns`, verified during traversal to split nothing
    /// and assign no `OBJECTLIT` to an outer variable.
    verify_clean_local_fns: LookupSet<NodeId>,
    /// Rust-only: whether any candidate `OBJECTLIT` lay outside a `SCRIPT` statement (e.g. direct
    /// child of a synthetic `ROOT` in unit tests).
    has_non_script_objlit: bool,
}

impl CandidateNames {
    /// Rust-only (performance divergence): visits every `SCRIPT` below `scope_root` (excluding
    /// `excluded`) and collects direct-child hoisted global function declaration names into
    /// `global_hoisted_names` and `to_resolve`, avoiding scanning all `Token::FUNCTION` postings.
    fn collect_global_hoisted_names(
        ast: &Ast,
        scope_root: NodeId,
        excluded: Option<NodeId>,
        global_hoisted_names: &mut LookupSet<JsString>,
        to_resolve: &mut LookupSet<JsString>,
    ) {
        let mut stack = Vec::with_capacity(8);
        let mut c = scope_root.get_first_child(ast);
        while let Some(child) = c {
            stack.push(child);
            c = child.get_next(ast);
        }
        while let Some(n) = stack.pop() {
            if Some(n) == excluded {
                continue;
            }
            if n.is_root(ast) {
                let mut ch = n.get_first_child(ast);
                while let Some(child) = ch {
                    stack.push(child);
                    ch = child.get_next(ast);
                }
            } else if n.is_script(ast) {
                let mut st = n.get_first_child(ast);
                // Rust-only (performance divergence): the build recorded the declarations of the
                // unchanged bundled externs.
                if let Some(record) = ast.parsed_script_record_with_generated::<BundledScript>(
                    n,
                    SnapshotUse::SyntaxAndNonParamNames,
                ) && let Some(names) = ScriptNames::of(ast, n, record.data)
                {
                    for name in names.globals() {
                        let name_string = name.get_string_ref(ast);
                        if name.get_parent(ast).is_some_and(|p| p.is_function(ast))
                            && !global_hoisted_names.contains(name_string)
                        {
                            global_hoisted_names.insert(name_string.clone());
                            to_resolve.insert(name_string.clone());
                        }
                    }
                    st = record.rest;
                }
                while let Some(stmt) = st {
                    if stmt.is_function(ast)
                        && NodeUtil::is_hoisted_function_declaration(ast, stmt)
                        && let Some(name) = stmt.get_first_child(ast).filter(|k| k.is_name(ast))
                        && let Some(s) = name.string_payload(ast)
                        && !s.is_empty()
                        && !global_hoisted_names.contains(s)
                    {
                        let owned = s.clone();
                        global_hoisted_names.insert(owned.clone());
                        if !to_resolve.contains(&owned) {
                            to_resolve.insert(owned);
                        }
                    }
                    st = stmt.get_next(ast);
                }
            }
        }
    }

    /// Rust-only (performance divergence): records which non-global scope root(s) could declare
    /// the target variable of an `OBJECTLIT` assignment `lhs` with spelling `lhs_name`.
    fn record_target_scopes(
        ast: &Ast,
        scope_root: NodeId,
        lhs: NodeId,
        kind: ObjLitTargetKind,
        lhs_name: &JsString,
        scope_candidate_vars: &mut LookupMap<NodeId, LookupSet<JsString>>,
    ) {
        match kind {
            ObjLitTargetKind::VarDecl(decl) => {
                let mut cur = decl.get_parent(ast);
                while let Some(n) = cur {
                    if n == scope_root || n.is_script(ast) || n.is_root(ast) {
                        break;
                    }
                    if n.is_module_body(ast)
                        || n.is_function(ast)
                        || NodeUtil::is_function_block(ast, n)
                        || NodeUtil::is_class_static_block(ast, n)
                    {
                        scope_candidate_vars
                            .entry(n)
                            .or_default()
                            .insert(lhs_name.clone());
                        break;
                    }
                    cur = n.get_parent(ast);
                }
            }
            ObjLitTargetKind::BlockDecl(decl) => {
                let mut cur = decl.get_parent(ast);
                while let Some(n) = cur {
                    if n == scope_root || n.is_script(ast) || n.is_root(ast) {
                        break;
                    }
                    // Note: `Token::CATCH` is NOT a scope root in Closure's AST; its inner body
                    // `BLOCK` has `creates_block_scope == false`, and `CATCH`'s parent `BLOCK`
                    // (the second child of `TRY`) is the block scope root for both the catch
                    // parameter and any `let`/`const` declarations in the catch body.
                    if NodeUtil::creates_block_scope(ast, n)
                        || n.is_module_body(ast)
                        || n.is_function(ast)
                    {
                        scope_candidate_vars
                            .entry(n)
                            .or_default()
                            .insert(lhs_name.clone());
                        break;
                    }
                    cur = n.get_parent(ast);
                }
            }
            ObjLitTargetKind::AnyEnclosing => {
                let mut cur = lhs.get_parent(ast);
                while let Some(n) = cur {
                    if n == scope_root || n.is_script(ast) || n.is_root(ast) {
                        break;
                    }
                    if NodeUtil::creates_scope(ast, n) {
                        scope_candidate_vars
                            .entry(n)
                            .or_default()
                            .insert(lhs_name.clone());
                    }
                    cur = n.get_parent(ast);
                }
            }
        }
    }

    fn rebuild_candidate_scripts(&mut self, ast: &Ast) {
        self.candidate_scripts.clear();
        for &stmt in &self.candidate_statements {
            if let Some(parent) = stmt.get_parent(ast)
                && parent.is_script(ast)
            {
                self.candidate_scripts.insert(parent);
            }
        }
    }

    fn ensure_global_hoisted_names(
        &mut self,
        compiler: &AbstractCompiler,
        externs: NodeId,
        root: NodeId,
    ) {
        if self.global_hoisted_collected {
            return;
        }
        let Some(scope_root) = externs.get_parent(compiler) else {
            return;
        };
        if root.get_parent(compiler) != Some(scope_root) {
            return;
        }
        let excluded = ExternsReferenceSummary::can_skip(compiler, externs).then_some(externs);
        Self::collect_global_hoisted_names(
            &compiler.ast,
            scope_root,
            excluded,
            &mut self.global_hoisted_names,
            &mut self.to_resolve,
        );
        self.global_hoisted_collected = true;
    }

    fn collect(
        compiler: &mut AbstractCompiler,
        externs: NodeId,
        root: NodeId,
        use_nested_clean: bool,
        collect_global_hoisted: bool,
    ) -> Option<Self> {
        // The global scope scans this common parent. A reference can jump to a hoisted
        // function in a sibling of either traversal root. Leave invalid roots to NodeTraversal.
        let scope_root = externs.get_parent(compiler)?;
        if root.get_parent(compiler) != Some(scope_root) {
            return None;
        }
        let excluded = ExternsReferenceSummary::can_skip(compiler, externs).then_some(externs);
        struct RawObjLit {
            lhs: NodeId,
            target_kind: ObjLitTargetKind,
            is_generated: bool,
            statement: Option<NodeId>,
            has_local_scope: bool,
            encl_start: u32,
            encl_len: u32,
        }
        let nested_mode = *NESTED_CLEAN_MODE;
        let use_nested = use_nested_clean && nested_mode != NestedCleanMode::Off;
        let verify_nested = nested_mode == NestedCleanMode::Verify;
        let allow_clean_fns_filter = !verify_nested
            && *CLASS_MEMBERS_MODE != ClassMembersMode::Verify
            && *STATEMENTS_MODE != StatementsMode::Verify
            && *DEFER_HOISTED != DeferMode::Verify;
        if use_nested {
            // Sync change stamps BEFORE scanning postings so cached-clean functions short-circuit
            // ancestor walks in O(1) directly inside `with_token_candidates`.
            SyntacticScopeCache::subtree_stamp(compiler, root);
        }
        let can_early_skip_clean = use_nested && !verify_nested;
        // Rust-only (performance divergence): scan ONLY `Token::OBJECTLIT` postings (never
        // `Token::FUNCTION` — local hoisted functions are discovered directly per entered scope
        // via `InliningBehavior::after_enter_scope`, avoiding iterating ~57K function postings on
        // every run while keeping `Ast`'s 2-slot LRU cache untouched).
        let (raw_objlits, encl_pool) = {
            let scope_cache = &compiler.syntactic_scope_cache;
            let clean_cache = &compiler.inline_object_literals_clean_cache;
            compiler
                .ast
                .with_token_candidates(&[Token::OBJECTLIT], |ast, candidates| {
                    let mut raw_objlits: Vec<RawObjLit> = Vec::new();
                    let mut encl_pool: Vec<NodeId> = Vec::new();
                    let mut enclosing_fns = Vec::new();
                    for &node in candidates {
                        // Postings can include detached nodes and nodes whose token changed.
                        if node.get_token(ast) != Token::OBJECTLIT {
                            continue;
                        }
                        let Some(parent) = node.get_parent(ast) else {
                            continue;
                        };
                        let (lhs, target_kind) = if parent.is_assign(ast) {
                            // An ASSIGN only passes `is_var_or_assign_expr_lhs` when `node` is the
                            // RHS and the ASSIGN is a direct child of `EXPR_RESULT`.
                            if parent.get_second_child(ast) != Some(node)
                                || !parent
                                    .get_parent(ast)
                                    .is_some_and(|gp| gp.is_expr_result(ast))
                            {
                                continue;
                            }
                            (parent.get_first_child(ast), ObjLitTargetKind::AnyEnclosing)
                        } else {
                            let kind = match parent.get_parent(ast) {
                                Some(decl) if decl.is_var(ast) => {
                                    if decl
                                        .get_parent(ast)
                                        .is_some_and(|gp| NodeUtil::is_any_for(ast, gp))
                                    {
                                        continue;
                                    }
                                    ObjLitTargetKind::VarDecl(decl)
                                }
                                Some(decl) if decl.is_let(ast) || decl.is_const(ast) => {
                                    if decl
                                        .get_parent(ast)
                                        .is_some_and(|gp| NodeUtil::is_any_for(ast, gp))
                                    {
                                        continue;
                                    }
                                    ObjLitTargetKind::BlockDecl(decl)
                                }
                                _ => ObjLitTargetKind::AnyEnclosing,
                            };
                            (Some(parent), kind)
                        };
                        let Some(lhs) = lhs.filter(|n| n.is_name(ast) || n.is_import_star(ast))
                        else {
                            continue;
                        };
                        let is_generated = lhs.string_payload(ast).is_some_and(|s| {
                            s.as_units().first() == Some(&(b'J' as u16)) && Self::generated(s)
                        });
                        let early_skip = can_early_skip_clean && !is_generated;
                        enclosing_fns.clear();
                        let mut statement = None;
                        let mut has_local_scope = false;
                        if !Self::collect_enclosing_fns_in_scanned_tree(
                            ast,
                            node,
                            scope_root,
                            excluded,
                            early_skip,
                            allow_clean_fns_filter,
                            scope_cache,
                            clean_cache,
                            &mut enclosing_fns,
                            &mut statement,
                            &mut has_local_scope,
                        ) {
                            continue;
                        }
                        if early_skip && !has_local_scope {
                            continue;
                        }
                        let encl_start = encl_pool.len() as u32;
                        encl_pool.extend_from_slice(&enclosing_fns);
                        raw_objlits.push(RawObjLit {
                            lhs,
                            target_kind,
                            is_generated,
                            statement,
                            has_local_scope,
                            encl_start,
                            encl_len: enclosing_fns.len() as u32,
                        });
                    }
                    (raw_objlits, encl_pool)
                })
        };
        let mut names = Self::default();
        if raw_objlits.is_empty() {
            return Some(names);
        }

        if use_nested {
            // Check cached clean status of enclosing functions (`clean_local_fns`, and
            // `clean_fns` when skip-verify modes are inactive).
            let mut clean_status: LookupMap<NodeId, bool> = LookupMap::default();
            let mut clean_global_status: LookupMap<NodeId, bool> = LookupMap::default();
            let check_cached = |compiler: &mut AbstractCompiler,
                                clean_status: &mut LookupMap<NodeId, bool>,
                                fn_node: NodeId|
             -> Option<bool> {
                if let Some(&is_clean) = clean_status.get(&fn_node) {
                    return Some(is_clean);
                }
                let entry = compiler
                    .inline_object_literals_clean_cache
                    .clean_local_fns
                    .get(&fn_node)
                    .copied();
                match entry {
                    Some(LocalFnCacheEntry::Clean(stamp)) => {
                        if compiler
                            .syntactic_scope_cache
                            .recorded_deep_stamp(fn_node)
                            .structural_eq(stamp)
                        {
                            clean_status.insert(fn_node, true);
                            Some(true)
                        } else {
                            compiler
                                .inline_object_literals_clean_cache
                                .clean_local_fns
                                .remove(&fn_node);
                            None
                        }
                    }
                    Some(LocalFnCacheEntry::ScreenedNotClean(stamp)) => {
                        if compiler
                            .syntactic_scope_cache
                            .recorded_subtree_stamp(fn_node)
                            == stamp
                        {
                            clean_status.insert(fn_node, false);
                            Some(false)
                        } else {
                            compiler
                                .inline_object_literals_clean_cache
                                .clean_local_fns
                                .remove(&fn_node);
                            None
                        }
                    }
                    None => None,
                }
            };
            let check_clean_global = |compiler: &mut AbstractCompiler,
                                      clean_global_status: &mut LookupMap<NodeId, bool>,
                                      fn_node: NodeId|
             -> bool {
                if let Some(&is_clean) = clean_global_status.get(&fn_node) {
                    return is_clean;
                }
                let is_clean = match compiler
                    .inline_object_literals_clean_cache
                    .clean_fns
                    .get(&fn_node)
                    .copied()
                {
                    Some(stamp) => {
                        if compiler
                            .syntactic_scope_cache
                            .recorded_deep_stamp(fn_node)
                            .structural_eq(stamp)
                        {
                            true
                        } else {
                            compiler
                                .inline_object_literals_clean_cache
                                .clean_fns
                                .remove(&fn_node);
                            false
                        }
                    }
                    None => false,
                };
                clean_global_status.insert(fn_node, is_clean);
                is_clean
            };

            // Seed `clean_status` from cached `clean_local_fns`.
            for raw in &raw_objlits {
                if raw.encl_len == 0 || raw.is_generated {
                    continue;
                }
                let encl =
                    &encl_pool[raw.encl_start as usize..(raw.encl_start + raw.encl_len) as usize];
                for &f in encl {
                    if check_cached(compiler, &mut clean_status, f) == Some(true) {
                        break;
                    }
                }
            }

            // Bottom-up wave pre-screening: once all nested `OBJECTLIT` functions inside an
            // enclosing function `F` are `Clean`, `F` itself becomes eligible for
            // `screen_fn_clean` on the next wave (since its nested `OBJECTLIT` functions neither
            // split nor assign to outer variables).
            let root_chars = crate::parallel_parse::root_source_chars(&compiler.ast, root);
            let mut gen_blocked: LookupSet<NodeId> = LookupSet::default();
            let mut active_raw: Vec<usize> = Vec::new();
            for (idx, raw) in raw_objlits.iter().enumerate() {
                if raw.encl_len == 0 {
                    continue;
                }
                let encl =
                    &encl_pool[raw.encl_start as usize..(raw.encl_start + raw.encl_len) as usize];
                if raw.is_generated {
                    if raw.encl_len > 1 {
                        for &f in &encl[1..] {
                            if !gen_blocked.insert(f) {
                                break;
                            }
                        }
                    }
                    continue;
                }
                let already_clean = encl
                    .iter()
                    .any(|f| clean_status.get(f).copied() == Some(true))
                    || (allow_clean_fns_filter
                        && encl
                            .iter()
                            .any(|&f| check_clean_global(compiler, &mut clean_global_status, f)));
                if !already_clean {
                    active_raw.push(idx);
                }
            }
            let mut blocked: LookupSet<NodeId> = LookupSet::default();
            let mut to_prescreen: Vec<NodeId> = Vec::new();
            let mut seen_prescreen: LookupSet<NodeId> = LookupSet::default();
            for _wave in 0..8 {
                if active_raw.is_empty() {
                    break;
                }
                blocked.clear();
                to_prescreen.clear();
                seen_prescreen.clear();
                for &idx in &active_raw {
                    let raw = &raw_objlits[idx];
                    if raw.encl_len > 1 {
                        let encl = &encl_pool
                            [raw.encl_start as usize..(raw.encl_start + raw.encl_len) as usize];
                        for &f in &encl[1..] {
                            if !blocked.insert(f) {
                                break;
                            }
                        }
                    }
                }
                for &idx in &active_raw {
                    let raw = &raw_objlits[idx];
                    let innermost = encl_pool[raw.encl_start as usize];
                    if !blocked.contains(&innermost)
                        && !gen_blocked.contains(&innermost)
                        && !clean_status.contains_key(&innermost)
                        && seen_prescreen.insert(innermost)
                    {
                        to_prescreen.push(innermost);
                    }
                }
                if to_prescreen.is_empty() {
                    break;
                }
                let prescreen_chars: usize = to_prescreen
                    .iter()
                    .map(|&f| f.get_length(&compiler.ast).max(0) as usize)
                    .sum();
                let threads = if root_chars >= 2_000_000
                    && *crate::parallel_parse::PARALLEL_ANALYSIS
                        != crate::parallel_parse::ParallelAnalysisMode::Off
                {
                    crate::parallel_parse::parallel_thread_count_for_chars(
                        to_prescreen.len(),
                        128,
                        prescreen_chars,
                        750_000,
                        8,
                    )
                } else {
                    1
                };
                let mut results = vec![false; to_prescreen.len()];
                {
                    let ast: &Ast = &compiler.ast;
                    let cc = compiler.get_coding_convention();
                    let scope_cache = &compiler.syntactic_scope_cache;
                    let sites_cache = &compiler.function_reference_sites;
                    let clean_subtrees = &compiler.inline_vars_clean_cache.clean_subtrees;
                    if threads < 2 {
                        for (slot, &fn_node) in results.iter_mut().zip(&to_prescreen) {
                            *slot = screen_fn_clean(
                                ast,
                                cc,
                                scope_cache,
                                sites_cache,
                                clean_subtrees,
                                fn_node,
                            );
                        }
                    } else {
                        let order = crate::function_vars::lpt_indices(to_prescreen.len(), |i| {
                            to_prescreen[i].get_length(ast).max(0) as usize
                        });
                        let num_batches = (threads * 4).min(order.len());
                        let batch_size = order.len().div_ceil(num_batches);
                        let batches: Vec<&[usize]> = order.chunks(batch_size).collect();
                        for worker_out in crate::parallel_parse::run_scoped_indexed(
                            "closure-iol-screen",
                            threads,
                            &batches,
                            |_, slice| {
                                let mut out = Vec::with_capacity(slice.len());
                                for &idx in *slice {
                                    out.push((
                                        idx,
                                        screen_fn_clean(
                                            ast,
                                            cc,
                                            scope_cache,
                                            sites_cache,
                                            clean_subtrees,
                                            to_prescreen[idx],
                                        ),
                                    ));
                                }
                                Some(out)
                            },
                        ) {
                            for (_, out) in worker_out {
                                for (idx, is_clean) in out {
                                    results[idx] = is_clean;
                                }
                            }
                        }
                    }
                }
                let mut any_new_clean = false;
                for (&fn_node, is_clean) in to_prescreen.iter().zip(results) {
                    let entry = if is_clean {
                        any_new_clean = true;
                        let stamp = compiler.syntactic_scope_cache.recorded_deep_stamp(fn_node);
                        LocalFnCacheEntry::Clean(stamp)
                    } else {
                        let stamp = compiler
                            .syntactic_scope_cache
                            .recorded_subtree_stamp(fn_node);
                        LocalFnCacheEntry::ScreenedNotClean(stamp)
                    };
                    compiler
                        .inline_object_literals_clean_cache
                        .clean_local_fns
                        .insert(fn_node, entry);
                    clean_status.insert(fn_node, is_clean);
                }
                if !any_new_clean {
                    break;
                }
                active_raw.retain(|&idx| {
                    let raw = &raw_objlits[idx];
                    let encl = &encl_pool
                        [raw.encl_start as usize..(raw.encl_start + raw.encl_len) as usize];
                    !encl
                        .iter()
                        .any(|f| clean_status.get(f).copied() == Some(true))
                });
            }

            for raw in raw_objlits {
                let is_generated = raw.is_generated;
                // Rust-only (performance divergence): an `OBJECTLIT` directly in global scope
                // (not inside any function, module, block, loop, switch, catch, or class scope)
                // can only target a global variable, which `InlineObjectLiterals` never splits.
                if !raw.has_local_scope && !is_generated && !verify_nested {
                    continue;
                }
                let encl =
                    &encl_pool[raw.encl_start as usize..(raw.encl_start + raw.encl_len) as usize];
                let clean_encl = if !is_generated {
                    encl.iter()
                        .copied()
                        .find(|f| clean_status.get(f).copied() == Some(true))
                } else {
                    None
                };
                if let Some(clean_fn) = clean_encl {
                    if verify_nested {
                        names.verify_clean_local_fns.insert(clean_fn);
                    } else {
                        continue;
                    }
                }
                if !is_generated
                    && allow_clean_fns_filter
                    && encl
                        .iter()
                        .any(|&f| check_clean_global(compiler, &mut clean_global_status, f))
                {
                    continue;
                }
                if is_generated {
                    names.saw_generated = true;
                }
                if let Some(statement) = raw.statement {
                    names.candidate_statements.insert(statement);
                } else {
                    names.has_non_script_objlit = true;
                }
                let lhs_name = raw.lhs.get_string(&compiler.ast);
                Self::record_target_scopes(
                    &compiler.ast,
                    scope_root,
                    raw.lhs,
                    raw.target_kind,
                    &lhs_name,
                    &mut names.scope_candidate_vars,
                );
                if encl.is_empty() {
                    names.has_script_level_object_lit = true;
                } else {
                    if matches!(raw.target_kind, ObjLitTargetKind::AnyEnclosing) {
                        for &fn_node in encl {
                            names
                                .assigned_names
                                .entry(fn_node)
                                .or_default()
                                .push(raw.lhs);
                        }
                    }
                    let ast = &compiler.ast;
                    for &fn_node in encl {
                        if !names.candidate_fns.insert(fn_node) {
                            break;
                        }
                        if fn_node.get_parent(ast).is_some_and(|p| p.is_script(ast))
                            && NodeUtil::is_hoisted_function_declaration(ast, fn_node)
                        {
                            names.global_hoisted_candidates.push(fn_node);
                        }
                    }
                }
                if names.assigned_objects.insert(lhs_name.clone()) {
                    names.to_resolve.insert(lhs_name);
                }
            }
        } else {
            for raw in raw_objlits {
                if raw.is_generated {
                    names.saw_generated = true;
                }
                let encl =
                    &encl_pool[raw.encl_start as usize..(raw.encl_start + raw.encl_len) as usize];
                if let Some(statement) = raw.statement {
                    names.candidate_statements.insert(statement);
                } else {
                    names.has_non_script_objlit = true;
                }
                let lhs_name = raw.lhs.get_string(&compiler.ast);
                Self::record_target_scopes(
                    &compiler.ast,
                    scope_root,
                    raw.lhs,
                    raw.target_kind,
                    &lhs_name,
                    &mut names.scope_candidate_vars,
                );
                if encl.is_empty() {
                    names.has_script_level_object_lit = true;
                } else {
                    if matches!(raw.target_kind, ObjLitTargetKind::AnyEnclosing) {
                        for &fn_node in encl {
                            names
                                .assigned_names
                                .entry(fn_node)
                                .or_default()
                                .push(raw.lhs);
                        }
                    }
                    let ast = &compiler.ast;
                    for &fn_node in encl {
                        if !names.candidate_fns.insert(fn_node) {
                            break;
                        }
                        if fn_node.get_parent(ast).is_some_and(|p| p.is_script(ast))
                            && NodeUtil::is_hoisted_function_declaration(ast, fn_node)
                        {
                            names.global_hoisted_candidates.push(fn_node);
                        }
                    }
                }
                if names.assigned_objects.insert(lhs_name.clone()) {
                    names.to_resolve.insert(lhs_name);
                }
            }
        }

        if names.assigned_objects.is_empty() {
            return Some(names);
        }

        names.rebuild_candidate_scripts(&compiler.ast);
        if collect_global_hoisted {
            Self::collect_global_hoisted_names(
                &compiler.ast,
                scope_root,
                excluded,
                &mut names.global_hoisted_names,
                &mut names.to_resolve,
            );
            names.global_hoisted_collected = true;
        }

        Some(names)
    }

    /// Collects all enclosing `FUNCTION` nodes of `node` (innermost first) if `node` lies in the
    /// scanned tree below `scope_root` (excluding `excluded`).
    /// Also sets `statement` to the top-level statement (the child of a SCRIPT) `node` is in and
    /// `has_local_scope` if any non-global scope-creating node encloses `node`.
    /// When `early_skip_clean` is true, immediately returns `false` on encountering any enclosing
    /// function with a current `Clean` stamp in `clean_cache`.
    #[allow(clippy::too_many_arguments)]
    fn collect_enclosing_fns_in_scanned_tree(
        ast: &Ast,
        mut node: NodeId,
        scope_root: NodeId,
        excluded: Option<NodeId>,
        early_skip_clean: bool,
        allow_clean_fns_filter: bool,
        scope_cache: &SyntacticScopeCache,
        clean_cache: &InlineObjectLiteralsCleanCache,
        out: &mut Vec<NodeId>,
        statement: &mut Option<NodeId>,
        has_local_scope: &mut bool,
    ) -> bool {
        // Arena postings include unreachable nodes. An unrelated cyclic parent chain
        // cannot belong to the scanned tree.
        for _ in 0..ast.node_count() {
            if Some(node) == excluded {
                return false;
            }
            match node.get_token(ast) {
                Token::FUNCTION => {
                    if early_skip_clean {
                        if let Some(LocalFnCacheEntry::Clean(stamp)) =
                            clean_cache.clean_local_fns.get(&node)
                            && scope_cache.recorded_deep_stamp(node).structural_eq(*stamp)
                        {
                            return false;
                        }
                        if allow_clean_fns_filter
                            && let Some(stamp) = clean_cache.clean_fns.get(&node)
                            && scope_cache.recorded_deep_stamp(node).structural_eq(*stamp)
                        {
                            return false;
                        }
                    }
                    *has_local_scope = true;
                    out.push(node);
                }
                Token::MODULE_BODY
                | Token::BLOCK
                | Token::FOR
                | Token::FOR_IN
                | Token::FOR_OF
                | Token::FOR_AWAIT_OF
                | Token::SWITCH_BODY
                | Token::CATCH
                | Token::CLASS => {
                    *has_local_scope = true;
                }
                _ => {}
            }
            let Some(parent) = node.get_parent(ast) else {
                return false;
            };
            if parent.is_script(ast) {
                *statement = Some(node);
            }
            if parent == scope_root {
                return true;
            }
            node = parent;
        }
        false
    }

    #[cfg(test)]
    fn is_in_scanned_tree(
        ast: &Ast,
        mut node: NodeId,
        scope_root: NodeId,
        excluded: Option<NodeId>,
    ) -> bool {
        for _ in 0..ast.node_count() {
            if Some(node) == excluded {
                return false;
            }
            let Some(parent) = node.get_parent(ast) else {
                return false;
            };
            if parent == scope_root {
                return true;
            }
            node = parent;
        }
        false
    }

    /// Splitting a property can introduce an object initializer or turn a property assignment
    /// into a name assignment. Every new target has VAR_PREFIX. Include existing references
    /// to those spellings even before the scope-exit callback that creates the assignment.
    fn generated(name: &JsString) -> bool {
        name.starts_with(InlineObjectLiterals::VAR_PREFIX)
    }
}

/// Rust-only (performance divergence): result of reverse-reachability analysis on global hoisted
/// functions when a targeted dry run finds `>= 2` splitting hoisted global functions.
enum GlobalHoistedReachability {
    /// No statement precedes a non-deferrable global hoisted function that it references: the
    /// full run can use `order_free_global_functions()` directly.
    OrderFree,
    /// Only `non_deferrable_names` can transitively reach a splitting hoisted global function, and
    /// `prechecked_clean_stmts` are top-level statements/functions already proven not to reference
    /// any non-deferrable hoisted function declared after them.
    Narrowed {
        non_deferrable_names: IndexSet<JsString>,
        prechecked_clean_stmts: LookupSet<NodeId>,
    },
}

/// Rust-only (performance divergence): given `splitting_hoisted` (every global hoisted function
/// proven by targeted dry run to split an object), computes the reverse-reachable closure `R` of
/// global hoisted functions that can transitively reference `splitting_hoisted`, then checks in
/// parallel whether any top-level statement precedes a function in `R` that it references.
fn compute_non_deferrable_global_hoisted(
    compiler: &mut AbstractCompiler,
    externs: NodeId,
    root: NodeId,
    splitting_hoisted: &[NodeId],
) -> Option<GlobalHoistedReachability> {
    // Sync structural change stamps before consulting `recorded_subtree_stamp` for cached leaf
    // `FunctionBodySites` below (even when `CLOSURE_RS_IOL_NESTED_CLEAN=off`).
    SyntacticScopeCache::subtree_stamp(compiler, root);
    let ast = &compiler.ast;
    let scope_root = externs.get_parent(ast)?;
    if root.get_parent(ast) != Some(scope_root) {
        return None;
    }
    let excluded = ExternsReferenceSummary::can_skip(compiler, externs).then_some(externs);
    fn collect_scripts_in_order(
        ast: &Ast,
        node: NodeId,
        excluded: Option<NodeId>,
        out: &mut Vec<NodeId>,
    ) {
        if Some(node) == excluded {
            return;
        }
        if node.is_script(ast) {
            out.push(node);
            return;
        }
        let mut c = node.get_first_child(ast);
        while let Some(child) = c {
            collect_scripts_in_order(ast, child, excluded, out);
            c = child.get_next(ast);
        }
    }
    let mut scripts = Vec::new();
    collect_scripts_in_order(ast, scope_root, excluded, &mut scripts);

    // Collect all top-level statements in exact traversal order and index global hoisted functions.
    let mut all_stmts: Vec<NodeId> = Vec::new();
    let mut global_hoisted: Vec<(usize, NodeId, JsString)> = Vec::new();
    let mut fn_to_idx: LookupMap<NodeId, usize> = LookupMap::default();
    let mut name_to_global_fns: LookupMap<JsString, Vec<usize>> = LookupMap::default();
    for script in scripts {
        let mut st = script.get_first_child(ast);
        while let Some(stmt) = st {
            let order_idx = all_stmts.len();
            all_stmts.push(stmt);
            if stmt.is_function(ast)
                && NodeUtil::is_hoisted_function_declaration(ast, stmt)
                && let Some(name_node) = stmt.get_first_child(ast).filter(|k| k.is_name(ast))
                && let Some(s) = name_node.string_payload(ast)
                && !s.is_empty()
            {
                let idx = global_hoisted.len();
                let owned = s.clone();
                global_hoisted.push((order_idx, stmt, owned.clone()));
                fn_to_idx.insert(stmt, idx);
                name_to_global_fns.entry(owned).or_default().push(idx);
            }
            st = stmt.get_next(ast);
        }
    }

    let mut reachable = vec![false; global_hoisted.len()];
    let mut queue: Vec<usize> = Vec::with_capacity(splitting_hoisted.len());
    for &f in splitting_hoisted {
        let &idx = fn_to_idx.get(&f)?;
        if !reachable[idx] {
            reachable[idx] = true;
            queue.push(idx);
        }
    }

    // Scan each non-splitting global hoisted function for references to any global hoisted name.
    let sites_cache = &compiler.function_reference_sites;
    let scope_cache = &compiler.syntactic_scope_cache;
    let clean_subtrees = &compiler.inline_vars_clean_cache.clean_subtrees;
    let mut ghoist_bloom = [0u64; 64];
    for (_, _, name) in &global_hoisted {
        let h1 = (name.hash_code() as u32).wrapping_mul(0x9e37_79b1);
        let h2 = h1.rotate_left(13).wrapping_mul(0x85eb_ca6b);
        ghoist_bloom[((h1 >> 26) & 63) as usize] |= 1u64 << ((h1 >> 20) & 63);
        ghoist_bloom[((h2 >> 26) & 63) as usize] |= 1u64 << ((h2 >> 20) & 63);
    }
    let lookup_global_targets = |s: &JsString| -> Option<&[usize]> {
        let h1 = (s.hash_code() as u32).wrapping_mul(0x9e37_79b1);
        if (ghoist_bloom[((h1 >> 26) & 63) as usize] & (1u64 << ((h1 >> 20) & 63))) == 0 {
            return None;
        }
        let h2 = h1.rotate_left(13).wrapping_mul(0x85eb_ca6b);
        if (ghoist_bloom[((h2 >> 26) & 63) as usize] & (1u64 << ((h2 >> 20) & 63))) == 0 {
            return None;
        }
        name_to_global_fns.get(s).map(Vec::as_slice)
    };
    let to_scan: Vec<usize> = (0..global_hoisted.len())
        .filter(|&i| !reachable[i])
        .collect();
    let scan_fn_targets = |i: usize| -> Vec<usize> {
        let fn_node = global_hoisted[i].1;
        let mut targets: Vec<usize> = Vec::new();
        if let Some((first_names, absent_names)) =
            clean_subtrees.free_names_if_structurally_current(ast, scope_cache, fn_node)
        {
            if let Some(fn_name) = fn_node.get_first_child(ast)
                && fn_name.is_name(ast)
                && let Some(s) = fn_name.string_payload(ast)
                && let Some(idxs) = lookup_global_targets(s)
            {
                targets.extend_from_slice(idxs);
            }
            for &name in first_names.iter().chain(absent_names.iter()) {
                if let Some(s) = name.string_payload(ast)
                    && let Some(idxs) = lookup_global_targets(s)
                {
                    targets.extend_from_slice(idxs);
                }
            }
            return targets;
        }
        let mut stack: Vec<NodeId> = Vec::with_capacity(32);
        if let Some(fn_name) = fn_node.get_first_child(ast) {
            if fn_name.is_name(ast)
                && let Some(s) = fn_name.string_payload(ast)
                && let Some(idxs) = lookup_global_targets(s)
            {
                targets.extend_from_slice(idxs);
            }
            if let Some(args) = fn_name.get_next(ast) {
                stack.push(args);
                if let Some(body) = args.get_next(ast) {
                    if body.is_block(ast)
                        && let Some(sites) = sites_cache
                            .cached_sites_with_stamp(body, scope_cache.recorded_subtree_stamp(body))
                    {
                        for &name in &sites.first_names {
                            if let Some(s) = name.string_payload(ast)
                                && let Some(idxs) = lookup_global_targets(s)
                            {
                                targets.extend_from_slice(idxs);
                            }
                        }
                        sites.for_each_delegate(|d| stack.push(d));
                    } else {
                        stack.push(body);
                    }
                }
            }
        }
        while let Some(n) = stack.pop() {
            let tok = n.get_token(ast);
            if tok == Token::NAME {
                if let Some(s) = n.string_payload(ast)
                    && let Some(idxs) = lookup_global_targets(s)
                {
                    targets.extend_from_slice(idxs);
                }
                if let Some(c) = n.get_first_child(ast) {
                    stack.push(c);
                }
                continue;
            }
            if tok == Token::FUNCTION {
                if let Some((first_names, absent_names)) =
                    clean_subtrees.free_names_if_structurally_current(ast, scope_cache, n)
                {
                    if let Some(fn_name) = n.get_first_child(ast)
                        && let Some(s) = fn_name.string_payload(ast)
                        && !s.is_empty()
                        && let Some(idxs) = lookup_global_targets(s)
                    {
                        targets.extend_from_slice(idxs);
                    }
                    for &name in first_names.iter().chain(absent_names.iter()) {
                        if let Some(s) = name.string_payload(ast)
                            && let Some(idxs) = lookup_global_targets(s)
                        {
                            targets.extend_from_slice(idxs);
                        }
                    }
                    continue;
                }
                if let Some(fn_name) = n.get_first_child(ast)
                    && let Some(args) = fn_name.get_next(ast)
                    && let Some(body) = args.get_next(ast)
                    && body.is_block(ast)
                    && let Some(sites) = sites_cache
                        .cached_sites_with_stamp(body, scope_cache.recorded_subtree_stamp(body))
                {
                    if let Some(s) = fn_name.string_payload(ast)
                        && !s.is_empty()
                        && let Some(idxs) = lookup_global_targets(s)
                    {
                        targets.extend_from_slice(idxs);
                    }
                    for &name in &sites.first_names {
                        if let Some(s) = name.string_payload(ast)
                            && let Some(idxs) = lookup_global_targets(s)
                        {
                            targets.extend_from_slice(idxs);
                        }
                    }
                    sites.for_each_delegate(|d| stack.push(d));
                    if args.has_children(ast) {
                        stack.push(args);
                    }
                    continue;
                }
            }
            let mut ch = n.get_first_child(ast);
            while let Some(c) = ch {
                stack.push(c);
                ch = c.get_next(ast);
            }
        }
        targets
    };

    let root_chars = crate::parallel_parse::root_source_chars(ast, root);
    let allow_parallel = root_chars >= 2_000_000
        && *crate::parallel_parse::PARALLEL_ANALYSIS
            != crate::parallel_parse::ParallelAnalysisMode::Off;
    let mut reverse_edges: Vec<Vec<usize>> = vec![Vec::new(); global_hoisted.len()];
    let scan_chars: usize = to_scan
        .iter()
        .map(|&i| global_hoisted[i].1.get_length(ast).max(0) as usize)
        .sum();
    let fn_threads = if allow_parallel {
        crate::parallel_parse::parallel_thread_count_for_chars(
            to_scan.len(),
            128,
            scan_chars,
            750_000,
            8,
        )
    } else {
        1
    };
    if fn_threads < 2 {
        for &i in &to_scan {
            for target in scan_fn_targets(i) {
                reverse_edges[target].push(i);
            }
        }
    } else {
        let order = crate::function_vars::lpt_indices(to_scan.len(), |k| {
            global_hoisted[to_scan[k]].1.get_length(ast).max(0) as usize
        });
        let num_batches = (fn_threads * 4).min(order.len());
        let batch_size = order.len().div_ceil(num_batches);
        let batches: Vec<&[usize]> = order.chunks(batch_size).collect();
        for worker_out in crate::parallel_parse::run_scoped_indexed(
            "closure-iol-hoist-reach",
            fn_threads,
            &batches,
            |_, slice| {
                let mut out = Vec::with_capacity(slice.len());
                for &k in *slice {
                    let i = to_scan[k];
                    let targets = scan_fn_targets(i);
                    if !targets.is_empty() {
                        out.push((i, targets));
                    }
                }
                Some(out)
            },
        ) {
            for (_, out) in worker_out {
                for (i, targets) in out {
                    for target in targets {
                        reverse_edges[target].push(i);
                    }
                }
            }
        }
    }

    // Backwards BFS from `splitting_hoisted` to find every global hoisted function reaching it.
    let mut head = 0usize;
    while head < queue.len() {
        let cur = queue[head];
        head += 1;
        for &caller in &reverse_edges[cur] {
            if !reachable[caller] {
                reachable[caller] = true;
                queue.push(caller);
            }
        }
    }

    let mut non_deferrable_names: IndexSet<JsString> = IndexSet::default();
    let mut max_order_by_name: LookupMap<JsString, usize> = LookupMap::default();
    let mut max_r_order = 0usize;
    for (i, (_, _, name)) in global_hoisted.iter().enumerate() {
        if reachable[i] {
            non_deferrable_names.insert(name.clone());
        }
    }
    for &(order_idx, _, ref name) in &global_hoisted {
        if non_deferrable_names.contains(name) {
            let entry = max_order_by_name.entry(name.clone()).or_insert(0);
            if order_idx > *entry {
                *entry = order_idx;
            }
            if order_idx > max_r_order {
                max_r_order = order_idx;
            }
        }
    }

    // Check top-level statements before `max_r_order` for any forward reference to `R`.
    // Split giant top-level IIFEs into per-statement work items and use cached leaf `first_names`
    // so a single multi-megabyte IIFE fans out cleanly across all worker threads.
    let mut name_bloom = [0u64; 8];
    for name in &non_deferrable_names {
        let h = (name.hash_code() as u32).wrapping_mul(0x9e37_79b1);
        name_bloom[((h >> 29) & 7) as usize] |= 1u64 << ((h >> 23) & 63);
    }
    let matches_forward_name = |order_idx: usize, s: &JsString| -> bool {
        let h = (s.hash_code() as u32).wrapping_mul(0x9e37_79b1);
        (name_bloom[((h >> 29) & 7) as usize] & (1u64 << ((h >> 23) & 63))) != 0
            && max_order_by_name
                .get(s)
                .is_some_and(|&max_ord| max_ord > order_idx)
    };
    let subtree_has_forward_ref = |order_idx: usize, root_node: NodeId| -> bool {
        let mut stack: Vec<NodeId> = Vec::with_capacity(64);
        stack.push(root_node);
        while let Some(n) = stack.pop() {
            let tok = n.get_token(ast);
            if tok == Token::NAME {
                if let Some(s) = n.string_payload(ast)
                    && matches_forward_name(order_idx, s)
                {
                    return true;
                }
                // Do NOT `continue` unconditionally: `NAME` nodes under `VAR`/`LET`/`CONST`
                // carry their initializer expression as a child.
                if let Some(c) = n.get_first_child(ast) {
                    stack.push(c);
                }
                continue;
            }
            if tok == Token::FUNCTION {
                if let Some((first_names, absent_names)) =
                    clean_subtrees.free_names_if_structurally_current(ast, scope_cache, n)
                {
                    if let Some(fn_name) = n.get_first_child(ast)
                        && let Some(s) = fn_name.string_payload(ast)
                        && !s.is_empty()
                        && matches_forward_name(order_idx, s)
                    {
                        return true;
                    }
                    for &name in first_names.iter().chain(absent_names.iter()) {
                        if let Some(s) = name.string_payload(ast)
                            && matches_forward_name(order_idx, s)
                        {
                            return true;
                        }
                    }
                    continue;
                }
                if let Some(fn_name) = n.get_first_child(ast)
                    && let Some(args) = fn_name.get_next(ast)
                    && let Some(body) = args.get_next(ast)
                    && body.is_block(ast)
                    && let Some(sites) = sites_cache
                        .cached_sites_with_stamp(body, scope_cache.recorded_subtree_stamp(body))
                {
                    if let Some(s) = fn_name.string_payload(ast)
                        && !s.is_empty()
                        && matches_forward_name(order_idx, s)
                    {
                        return true;
                    }
                    for &name in &sites.first_names {
                        if let Some(s) = name.string_payload(ast)
                            && matches_forward_name(order_idx, s)
                        {
                            return true;
                        }
                    }
                    sites.for_each_delegate(|d| stack.push(d));
                    if args.has_children(ast) {
                        stack.push(args);
                    }
                    continue;
                }
            }
            let mut ch = n.get_first_child(ast);
            while let Some(c) = ch {
                stack.push(c);
                ch = c.get_next(ast);
            }
        }
        false
    };

    let prefix_len = max_r_order.min(all_stmts.len());
    let mut has_forward_ref = vec![false; prefix_len];
    // Expand any giant top-level statement (> 16K chars) one level deep (or into IIFE body
    // statements) so parallel workers balance evenly even on single-IIFE bundles.
    let mut work_items: Vec<(usize, NodeId)> = Vec::with_capacity(prefix_len);
    for (order_idx, &stmt) in all_stmts[..prefix_len].iter().enumerate() {
        // Any global hoisted function already scanned above that is NOT in `reachable` is proven
        // to contain zero references to any name in `non_deferrable_names`.
        if stmt.is_function(ast)
            && let Some(&gidx) = fn_to_idx.get(&stmt)
            && !reachable[gidx]
        {
            continue;
        }
        let len = stmt.get_length(ast).max(0) as usize;
        if len >= 16_000 {
            let mut expanded = false;
            let (decl_name, init_expr) = match stmt.get_token(ast) {
                Token::EXPR_RESULT => (None, stmt.get_first_child(ast)),
                Token::VAR | Token::LET | Token::CONST => {
                    let name = stmt
                        .get_first_child(ast)
                        .filter(|n| n.is_name(ast) && n.get_next(ast).is_none());
                    (name, name.and_then(|n| n.get_first_child(ast)))
                }
                _ => (None, None),
            };
            if let Some(mut expr) = init_expr {
                let mut extra_lhs = [None; 3];
                let mut extra_lhs_len = 0usize;
                for _ in 0..3 {
                    match expr.get_token(ast) {
                        Token::NOT | Token::VOID | Token::POS | Token::NEG | Token::BITNOT => {
                            if let Some(c) = expr.get_first_child(ast) {
                                expr = c;
                            }
                        }
                        Token::ASSIGN => {
                            if let Some(lhs) = expr.get_first_child(ast) {
                                extra_lhs[extra_lhs_len] = Some(lhs);
                                extra_lhs_len += 1;
                            }
                            if let Some(rhs) = expr.get_last_child(ast) {
                                expr = rhs;
                            }
                        }
                        _ => break,
                    }
                }
                if expr.is_call(ast)
                    && let Some(callee) = expr.get_first_child(ast)
                {
                    let fn_node = if callee.is_function(ast) {
                        Some(callee)
                    } else if callee.is_get_prop(ast) {
                        callee.get_first_child(ast).filter(|r| r.is_function(ast))
                    } else {
                        None
                    };
                    if let Some(fn_node) = fn_node
                        && let Some(fn_name) = fn_node.get_first_child(ast)
                        && let Some(args) = fn_name.get_next(ast)
                        && let Some(body) = args.get_next(ast)
                        && body.is_block(ast)
                        && body.has_children(ast)
                    {
                        if let Some(dn) = decl_name
                            && let Some(s) = dn.string_payload(ast)
                            && matches_forward_name(order_idx, s)
                        {
                            has_forward_ref[order_idx] = true;
                        }
                        for lhs in extra_lhs[..extra_lhs_len].iter().flatten() {
                            work_items.push((order_idx, *lhs));
                        }
                        work_items.push((order_idx, fn_name));
                        work_items.push((order_idx, args));
                        let mut arg = callee.get_next(ast);
                        while let Some(a) = arg {
                            work_items.push((order_idx, a));
                            arg = a.get_next(ast);
                        }
                        let mut child = body.get_first_child(ast);
                        while let Some(c) = child {
                            work_items.push((order_idx, c));
                            child = c.get_next(ast);
                        }
                        expanded = true;
                    }
                }
            }
            if !expanded {
                work_items.push((order_idx, stmt));
            }
        } else {
            work_items.push((order_idx, stmt));
        }
    }
    let prefix_chars: usize = all_stmts[..prefix_len]
        .iter()
        .map(|&s| s.get_length(ast).max(0) as usize)
        .sum();
    let stmt_threads = if allow_parallel {
        crate::parallel_parse::parallel_thread_count_for_chars(
            work_items.len(),
            64,
            prefix_chars,
            750_000,
            8,
        )
    } else {
        1
    };
    if stmt_threads < 2 {
        for &(order_idx, node) in &work_items {
            if !has_forward_ref[order_idx] && subtree_has_forward_ref(order_idx, node) {
                has_forward_ref[order_idx] = true;
            }
        }
    } else {
        let order = crate::function_vars::lpt_indices(work_items.len(), |i| {
            work_items[i].1.get_length(ast).max(0) as usize
        });
        let num_batches = (stmt_threads * 4).min(order.len());
        let batch_size = order.len().div_ceil(num_batches);
        let batches: Vec<&[usize]> = order.chunks(batch_size).collect();
        for worker_out in crate::parallel_parse::run_scoped_indexed(
            "closure-iol-stmt-hoist",
            stmt_threads,
            &batches,
            |_, slice| {
                let mut out = Vec::new();
                for &k in *slice {
                    let (order_idx, node) = work_items[k];
                    if subtree_has_forward_ref(order_idx, node) {
                        out.push(order_idx);
                    }
                }
                Some(out)
            },
        ) {
            for (_, out) in worker_out {
                for order_idx in out {
                    has_forward_ref[order_idx] = true;
                }
            }
        }
    }

    if !has_forward_ref.iter().any(|&hit| hit) {
        return Some(GlobalHoistedReachability::OrderFree);
    }

    let mut prechecked_clean_stmts: LookupSet<NodeId> = LookupSet::with_capacity(all_stmts.len());
    for (order_idx, &stmt) in all_stmts.iter().enumerate() {
        // Never mark a global hoisted function in `R` as prechecked-clean: when jumped to from an
        // earlier statement (at `caller_ord < target_ord < order_idx`), targets declared before
        // `stmt` are still pending and must still trigger a hoisted jump.
        if fn_to_idx.get(&stmt).is_some_and(|&idx| {
            reachable[idx] || non_deferrable_names.contains(&global_hoisted[idx].2)
        }) {
            continue;
        }
        if order_idx >= prefix_len || !has_forward_ref[order_idx] {
            prechecked_clean_stmts.insert(stmt);
        }
    }
    Some(GlobalHoistedReachability::Narrowed {
        non_deferrable_names,
        prechecked_clean_stmts,
    })
}

/// Rust-only (performance divergence): conservative read-only pre-screener run in parallel across
/// `&Ast` workers on uncached candidate functions with no nested `OBJECTLIT` functions. Returns
/// `true` only when every `OBJECTLIT` assignment in `fn_node`'s own body targets a single
/// unambiguous variable declared strictly inside `fn_node`, and every such variable hits an
/// unconditional disqualifier of `is_inlinable_object` or `is_var_inline_forbidden` (monotonically
/// valid even when nested closures are present; the `read_props`-not-in-`written_props` check is
/// used only for true leaf functions).
/// Rust-only (performance divergence): extracts every binding `NAME` from a parameter or
/// destructuring LHS pattern into `names`, pushing any embedded default-value or computed-key
/// expressions into `exprs` so references/object literals inside them are still scanned.
fn extract_pattern_names(
    ast: &Ast,
    node: NodeId,
    names: &mut Vec<NodeId>,
    exprs: &mut Vec<NodeId>,
) -> bool {
    match node.get_token(ast) {
        Token::NAME => {
            names.push(node);
            true
        }
        Token::ITER_REST | Token::OBJECT_REST => node
            .get_first_child(ast)
            .is_some_and(|c| extract_pattern_names(ast, c, names, exprs)),
        Token::DEFAULT_VALUE | Token::DESTRUCTURING_LHS => {
            let Some(lhs) = node.get_first_child(ast) else {
                return false;
            };
            if let Some(rhs) = lhs.get_next(ast) {
                exprs.push(rhs);
            }
            extract_pattern_names(ast, lhs, names, exprs)
        }
        Token::ARRAY_PATTERN => {
            let mut ch = node.get_first_child(ast);
            while let Some(c) = ch {
                if !c.is_empty(ast) && !extract_pattern_names(ast, c, names, exprs) {
                    return false;
                }
                ch = c.get_next(ast);
            }
            true
        }
        Token::OBJECT_PATTERN => {
            let mut ch = node.get_first_child(ast);
            while let Some(c) = ch {
                match c.get_token(ast) {
                    Token::STRING_KEY => {
                        let Some(target) = c.get_first_child(ast) else {
                            return false;
                        };
                        if !extract_pattern_names(ast, target, names, exprs) {
                            return false;
                        }
                    }
                    Token::COMPUTED_PROP => {
                        let Some(key_expr) = c.get_first_child(ast) else {
                            return false;
                        };
                        let Some(target) = key_expr.get_next(ast) else {
                            return false;
                        };
                        exprs.push(key_expr);
                        if !extract_pattern_names(ast, target, names, exprs) {
                            return false;
                        }
                    }
                    Token::OBJECT_REST => {
                        let Some(target) = c.get_first_child(ast) else {
                            return false;
                        };
                        if !extract_pattern_names(ast, target, names, exprs) {
                            return false;
                        }
                    }
                    _ => return false,
                }
                ch = c.get_next(ast);
            }
            true
        }
        _ => false,
    }
}

/// Rust-only (performance divergence): whether `node` lies strictly inside `ancestor` (stopping
/// at `stop_root`).
#[inline]
fn is_descendant_within(ast: &Ast, mut node: NodeId, ancestor: NodeId, stop_root: NodeId) -> bool {
    while node != stop_root {
        if node == ancestor {
            return true;
        }
        let Some(p) = node.get_parent(ast) else {
            return false;
        };
        node = p;
    }
    false
}

/// Rust-only (performance divergence): checks whether `u` (a `NAME` reference to `vs`) lies
/// inside the value subtree of any `OBJECTLIT` assigned to `vs` (self-referential `{a: x.b}`).
#[inline]
fn is_self_referential_objlit_ref(ast: &Ast, u: NodeId, objlits: &[NodeId]) -> bool {
    let mut cur = u.get_parent(ast);
    while let Some(n) = cur {
        if NodeUtil::is_statement_block(ast, n) {
            break;
        }
        if let Some(p) = n.get_parent(ast)
            && matches!(
                p.get_token(ast),
                Token::STRING_KEY | Token::MEMBER_FUNCTION_DEF
            )
            && let Some(gp) = p.get_parent(ast)
            && objlits.contains(&gp)
        {
            return true;
        }
        cur = n.get_parent(ast);
    }
    false
}

/// Rust-only (performance divergence): conservative read-only pre-screener run in parallel across
/// `&Ast` workers on uncached candidate functions with no remaining unscreened nested `OBJECTLIT`
/// functions. Handles default/rest/destructuring params and decls, nested `let`/`const` blocks,
/// self-referential `{a: x.b}`, and nested closures (tracking shadowed names and `eval`/`with`
/// per variable so disqualifiers and `read_props`/`written_props` remain 100% sound).
fn screen_fn_clean<'a>(
    ast: &'a Ast,
    coding_convention: &dyn crate::coding_convention::CodingConvention,
    scope_cache: &crate::syntactic_scope_cache::SyntacticScopeCache,
    sites_cache: &crate::reference_collector::FunctionReferenceCache,
    clean_subtrees: &crate::reference_collector::KeptCleanSubtrees,
    fn_node: NodeId,
) -> bool {
    if !fn_node.is_function(ast) {
        return false;
    }
    let Some(fn_name_node) = fn_node.get_first_child(ast) else {
        return false;
    };
    let Some(params) = fn_name_node.get_next(ast) else {
        return false;
    };
    let Some(body) = params.get_next(ast) else {
        return false;
    };
    if !body.is_block(ast) {
        return false;
    }

    #[derive(Default)]
    struct DeclInfo {
        is_param: bool,
        has_var: bool,
        top_block_decls: u32,
        nested_block_decls: u32,
        nested_block_scope: Option<NodeId>,
        ambiguous: bool,
        has_objlit: bool,
    }
    let mut decls: IndexMap<&JsString, DeclInfo> = IndexMap::default();
    let is_arrow = fn_node.is_arrow_function(ast);

    // Named function expression's inner name is scoped inside the function; mark ambiguous so we
    // never assume a same-named var is unambiguous.
    if fn_name_node.is_name(ast)
        && !fn_name_node.get_string_ref(ast).is_empty()
        && !NodeUtil::is_function_declaration(ast, fn_node)
    {
        decls
            .entry(fn_name_node.get_string_ref(ast))
            .or_default()
            .ambiguous = true;
    }

    let mut stack: Vec<NodeId> = Vec::with_capacity(64);
    let mut pat_names: Vec<NodeId> = Vec::new();
    let mut p = params.get_first_child(ast);
    while let Some(param) = p {
        pat_names.clear();
        if !extract_pattern_names(ast, param, &mut pat_names, &mut stack) {
            return false;
        }
        for &pn in &pat_names {
            let s = pn.get_string_ref(ast);
            if CandidateNames::generated(s) {
                return false;
            }
            let info = decls.entry(s).or_default();
            if info.is_param {
                info.ambiguous = true;
            }
            info.is_param = true;
        }
        p = param.get_next(ast);
    }

    let mut c = body.get_first_child(ast);
    while let Some(child) = c {
        stack.push(child);
        c = child.get_next(ast);
    }
    let mut name_nodes: Vec<NodeId> = Vec::new();
    let mut objlit_lhs_nodes: Vec<(NodeId, NodeId)> = Vec::new();
    let mut inner_fns: Vec<NodeId> = Vec::new();
    while let Some(n) = stack.pop() {
        let tok = n.get_token(ast);
        match tok {
            Token::CLASS | Token::WITH | Token::IMPORT_STAR => return false,
            Token::FUNCTION => {
                inner_fns.push(n);
                if NodeUtil::is_function_declaration(ast, n)
                    && let Some(fn_name) = n.get_first_child(ast)
                    && fn_name.is_name(ast)
                    && !fn_name.get_string_ref(ast).is_empty()
                {
                    decls
                        .entry(fn_name.get_string_ref(ast))
                        .or_default()
                        .ambiguous = true;
                }
                continue;
            }
            Token::CATCH => {
                if let Some(catch_param) = n.get_first_child(ast)
                    && !catch_param.is_empty(ast)
                {
                    pat_names.clear();
                    if !extract_pattern_names(ast, catch_param, &mut pat_names, &mut stack) {
                        return false;
                    }
                    for &cn in &pat_names {
                        decls.entry(cn.get_string_ref(ast)).or_default().ambiguous = true;
                    }
                }
                // Descend only into the catch body (skip catch param pattern already handled).
                if let Some(catch_param) = n.get_first_child(ast)
                    && let Some(catch_body) = catch_param.get_next(ast)
                {
                    stack.push(catch_body);
                }
                continue;
            }
            Token::VAR | Token::LET | Token::CONST => {
                let is_var = tok == Token::VAR;
                let decl_parent = n.get_parent(ast);
                let in_top_block = decl_parent == Some(body);
                let plain_block_scope = if !is_var && !in_top_block {
                    decl_parent.filter(|&dp| {
                        dp.is_block(ast)
                            && dp.get_parent(ast).is_some_and(|gp| {
                                !matches!(
                                    gp.get_token(ast),
                                    Token::CASE | Token::DEFAULT_CASE | Token::CATCH | Token::TRY
                                )
                            })
                    })
                } else {
                    None
                };
                let mut d = n.get_first_child(ast);
                while let Some(dc) = d {
                    if dc.is_name(ast) {
                        let s = dc.get_string_ref(ast);
                        if CandidateNames::generated(s) {
                            return false;
                        }
                        let info = decls.entry(s).or_default();
                        if is_var {
                            info.has_var = true;
                        } else if in_top_block {
                            info.top_block_decls += 1;
                        } else if let Some(bscope) = plain_block_scope {
                            info.nested_block_decls += 1;
                            info.nested_block_scope = Some(bscope);
                        } else {
                            info.ambiguous = true;
                        }
                        stack.push(dc);
                    } else {
                        pat_names.clear();
                        if !extract_pattern_names(ast, dc, &mut pat_names, &mut stack) {
                            return false;
                        }
                        for &pn in &pat_names {
                            let s = pn.get_string_ref(ast);
                            if CandidateNames::generated(s) {
                                return false;
                            }
                            decls.entry(s).or_default().ambiguous = true;
                        }
                    }
                    d = dc.get_next(ast);
                }
                continue;
            }
            Token::OBJECTLIT => {
                if let Some(parent) = n.get_parent(ast) {
                    let lhs = if parent.is_assign(ast) {
                        parent.get_first_child(ast)
                    } else {
                        Some(parent)
                    };
                    if let Some(lhs) = lhs {
                        if lhs.is_import_star(ast) {
                            return false;
                        }
                        if lhs.is_name(ast) {
                            let s = lhs.get_string_ref(ast);
                            if CandidateNames::generated(s) {
                                return false;
                            }
                            decls.entry(s).or_default().has_objlit = true;
                            objlit_lhs_nodes.push((lhs, n));
                        }
                    }
                }
            }
            Token::NAME => {
                let s = n.get_string_ref(ast);
                if *s == "eval" || CandidateNames::generated(s) {
                    return false;
                }
                name_nodes.push(n);
            }
            _ => {}
        }
        let mut child = n.get_first_child(ast);
        while let Some(ch) = child {
            stack.push(ch);
            child = ch.get_next(ast);
        }
    }
    if objlit_lhs_nodes.is_empty() {
        return false;
    }

    // Verify every variable receiving an OBJECTLIT is declared unambiguously inside `fn_node`.
    struct VarScreen<'a> {
        disqualified: bool,
        unknown_writes: bool,
        decl_scope: Option<NodeId>,
        written_props: LookupSet<&'a JsString>,
        read_props: Vec<&'a JsString>,
        objlits: Vec<NodeId>,
        refs: Vec<NodeId>,
    }
    let mut vars: IndexMap<&'a JsString, VarScreen<'a>> = IndexMap::default();
    for (name, info) in decls {
        if !info.has_objlit {
            continue;
        }
        if !is_arrow && *name == "arguments" {
            return false;
        }
        let decl_scope = if !info.ambiguous
            && info.nested_block_decls == 1
            && !info.is_param
            && !info.has_var
            && info.top_block_decls == 0
        {
            info.nested_block_scope
        } else {
            let declared_locally = info.is_param || info.has_var || info.top_block_decls == 1;
            let shadowed = info.ambiguous
                || info.top_block_decls > 1
                || info.nested_block_decls > 0
                || (info.top_block_decls > 0 && (info.has_var || info.is_param));
            if !declared_locally || shadowed {
                return false;
            }
            None
        };
        let disqualified = info.is_param || coding_convention.is_exported(name, true);
        vars.insert(
            name,
            VarScreen {
                disqualified,
                unknown_writes: false,
                decl_scope,
                written_props: LookupSet::default(),
                read_props: Vec::new(),
                objlits: Vec::new(),
                refs: Vec::new(),
            },
        );
    }
    if vars.is_empty() {
        return false;
    }
    // For nested block `let`/`const` candidates, ensure every `OBJECTLIT` assignment to that
    // spelling in `fn_node` lies inside its declaring block (otherwise an outer variable shares
    // the spelling and receives an `OBJECTLIT`).
    for &(lhs, objlit) in &objlit_lhs_nodes {
        let s = lhs.get_string_ref(ast);
        if let Some(vs) = vars.get_mut(s) {
            if let Some(bscope) = vs.decl_scope
                && !is_descendant_within(ast, lhs, bscope, fn_node)
            {
                return false;
            }
            vs.objlits.push(objlit);
        }
    }

    let check_ref = |vs: &mut VarScreen<'a>, u: NodeId| -> bool {
        if vs.disqualified {
            return true;
        }
        let Some(p) = u.get_parent(ast) else {
            return true;
        };
        let gp = p.get_parent(ast);
        if NodeUtil::is_normal_or_opt_chain_get_prop(ast, p) {
            if p.get_first_child(ast) != Some(u)
                || NodeUtil::is_invocation_target(ast, p)
                || gp.is_some_and(|g| g.is_del_prop(ast))
            {
                vs.disqualified = true;
            } else if gp.is_some_and(|g| NodeUtil::is_name_decl_or_simple_assign_lhs(ast, p, g)) {
                vs.written_props.insert(p.get_string_ref(ast));
            } else {
                vs.read_props.push(p.get_string_ref(ast));
            }
            return true;
        }
        if !InliningBehavior::is_var_or_assign_expr_lhs_ast(ast, u) {
            vs.disqualified = true;
            return true;
        }
        if NodeUtil::is_name_declaration(ast, Some(p))
            && gp.is_some_and(|g| NodeUtil::is_any_for(ast, g))
        {
            vs.disqualified = true;
            return true;
        }
        let val = if NodeUtil::is_name_declaration(ast, Some(p)) {
            u.get_first_child(ast)
        } else {
            p.get_second_child(ast)
        };
        if let Some(val) = val {
            if !val.is_object_lit(ast) {
                vs.disqualified = true;
                return true;
            }
            let mut kc = val.get_first_child(ast);
            while let Some(k) = kc {
                match k.get_token(ast) {
                    Token::GETTER_DEF
                    | Token::SETTER_DEF
                    | Token::COMPUTED_PROP
                    | Token::OBJECT_SPREAD => {
                        vs.disqualified = true;
                        break;
                    }
                    Token::MEMBER_FUNCTION_DEF | Token::STRING_KEY => {
                        vs.written_props.insert(k.get_string_ref(ast));
                    }
                    _ => return false,
                }
                kc = k.get_next(ast);
            }
        }
        true
    };

    for u in name_nodes {
        let name = u.get_string_ref(ast);
        let Some(vs) = vars.get_mut(name) else {
            continue;
        };
        if let Some(bscope) = vs.decl_scope
            && !is_descendant_within(ast, u, bscope, fn_node)
        {
            continue;
        }
        if !vs.disqualified {
            vs.refs.push(u);
            if !check_ref(vs, u) {
                return false;
            }
        }
    }

    // Check self-referential `{a: x.b}` within `fn_node`'s own body.
    for vs in vars.values_mut() {
        if !vs.disqualified && !vs.objlits.is_empty() {
            for &u in &vs.refs {
                if is_self_referential_objlit_ref(ast, u, &vs.objlits) {
                    vs.disqualified = true;
                    break;
                }
            }
        }
    }

    // Inspect nested functions for any candidate variable not yet disqualified.
    if !inner_fns.is_empty() && vars.values().any(|vs| !vs.disqualified) {
        const MAX_INNER_NODES: usize = 4096;
        let mut inner_nodes_visited: usize = 0;
        let mut inner_stack: Vec<NodeId> = Vec::with_capacity(64);
        let mut inner_pat: Vec<NodeId> = Vec::new();
        let mut inner_exprs: Vec<NodeId> = Vec::new();
        let mut inner_names: Vec<NodeId> = Vec::new();
        let mut shadowed: Vec<bool> = vec![false; vars.len()];
        let mut fn_queue: Vec<NodeId> = inner_fns;
        while let Some(ifn) = fn_queue.pop() {
            if !vars.values().any(|vs| !vs.disqualified) {
                break;
            }
            // Fast O(free_names) skip via `CleanSubtreeCache`: if `ifn` is structurally current
            // and none of its free/absent names is `"eval"`, generated, or in `vars`, then neither
            // `ifn` nor any deeper function inside it can reference any candidate variable.
            if let Some((first_names, absent_names)) =
                clean_subtrees.free_names_if_structurally_current(ast, scope_cache, ifn)
            {
                let touches_candidate = first_names.iter().chain(absent_names.iter()).any(|&nm| {
                    let s = nm.get_string_ref(ast);
                    *s == "eval" || CandidateNames::generated(s) || vars.contains_key(s)
                });
                if !touches_candidate {
                    continue;
                }
            }
            if inner_nodes_visited >= MAX_INNER_NODES {
                for vs in vars.values_mut() {
                    vs.unknown_writes = true;
                }
                break;
            }
            shadowed.fill(false);
            inner_names.clear();
            inner_stack.clear();
            let mut unsafe_inner = false;
            // Collect all declarations inside `ifn` (stopping at deeper nested functions, which
            // are queued separately unless `ifn` itself shadows a variable) so we know with 100%
            // certainty whether each outer candidate variable is unshadowed in `ifn`.
            let Some(ifn_name) = ifn.get_first_child(ast) else {
                for vs in vars.values_mut() {
                    vs.unknown_writes = true;
                }
                continue;
            };
            let Some(ifn_params) = ifn_name.get_next(ast) else {
                for vs in vars.values_mut() {
                    vs.unknown_writes = true;
                }
                continue;
            };
            let Some(ifn_body) = ifn_params.get_next(ast) else {
                for vs in vars.values_mut() {
                    vs.unknown_writes = true;
                }
                continue;
            };
            // Fast O(first_names) skip via `FunctionReferenceCache`: if `ifn` has simple
            // non-shadowing params, does not shadow via function-expression name or nested
            // function declarations, and its cached body sites mention none of `vars` / `"eval"` /
            // generated names, skip walking `ifn_body` (queuing any nested functions directly).
            if ifn_body.is_block(ast)
                && let Some(sites) = sites_cache
                    .cached_sites_with_stamp(ifn_body, scope_cache.recorded_subtree_stamp(ifn_body))
            {
                let fn_expr_shadows = ifn_name.is_name(ast)
                    && !ifn_name.get_string_ref(ast).is_empty()
                    && !NodeUtil::is_function_declaration(ast, ifn)
                    && vars.contains_key(ifn_name.get_string_ref(ast));
                let simple_non_shadowing_params = !fn_expr_shadows && {
                    let mut ok = true;
                    let mut ip = ifn_params.get_first_child(ast);
                    while let Some(param) = ip {
                        if !param.is_name(ast)
                            || param.has_children(ast)
                            || vars.contains_key(param.get_string_ref(ast))
                        {
                            ok = false;
                            break;
                        }
                        ip = param.get_next(ast);
                    }
                    ok
                };
                if simple_non_shadowing_params
                    && !sites.first_names.iter().any(|&nm| {
                        let s = nm.get_string_ref(ast);
                        *s == "eval" || CandidateNames::generated(s) || vars.contains_key(s)
                    })
                {
                    if !sites.has_delegates {
                        continue;
                    }
                    let mut delegate_shadows = false;
                    let mut has_non_fn = false;
                    sites.for_each_delegate(|d| {
                        if !d.is_function(ast) {
                            has_non_fn = true;
                        } else if NodeUtil::is_function_declaration(ast, d)
                            && let Some(dn) = d.get_first_child(ast)
                            && dn.is_name(ast)
                            && vars.contains_key(dn.get_string_ref(ast))
                        {
                            delegate_shadows = true;
                        }
                    });
                    if !delegate_shadows {
                        if has_non_fn {
                            for vs in vars.values_mut() {
                                vs.unknown_writes = true;
                            }
                        } else {
                            sites.for_each_delegate(|d| fn_queue.push(d));
                        }
                        continue;
                    }
                }
            }
            if ifn_name.is_name(ast)
                && !ifn_name.get_string_ref(ast).is_empty()
                && !NodeUtil::is_function_declaration(ast, ifn)
                && let Some(idx) = vars.get_index_of(ifn_name.get_string_ref(ast))
            {
                shadowed[idx] = true;
            }
            let mut ip = ifn_params.get_first_child(ast);
            while let Some(param) = ip {
                inner_pat.clear();
                inner_exprs.clear();
                if !extract_pattern_names(ast, param, &mut inner_pat, &mut inner_exprs) {
                    unsafe_inner = true;
                    break;
                }
                for &pn in &inner_pat {
                    if let Some(idx) = vars.get_index_of(pn.get_string_ref(ast)) {
                        shadowed[idx] = true;
                    }
                }
                inner_stack.extend_from_slice(&inner_exprs);
                ip = param.get_next(ast);
            }
            if !unsafe_inner {
                if ifn_body.is_block(ast) {
                    let mut ic = ifn_body.get_first_child(ast);
                    while let Some(ch) = ic {
                        inner_stack.push(ch);
                        ic = ch.get_next(ast);
                    }
                } else {
                    inner_stack.push(ifn_body);
                }
            }
            let mut deeper_fns: Vec<NodeId> = Vec::new();
            while !unsafe_inner && let Some(n) = inner_stack.pop() {
                inner_nodes_visited += 1;
                if inner_nodes_visited > MAX_INNER_NODES {
                    unsafe_inner = true;
                    break;
                }
                match n.get_token(ast) {
                    Token::WITH | Token::CLASS | Token::IMPORT_STAR => {
                        unsafe_inner = true;
                        break;
                    }
                    Token::FUNCTION => {
                        if NodeUtil::is_function_declaration(ast, n)
                            && let Some(fn_nm) = n.get_first_child(ast)
                            && fn_nm.is_name(ast)
                            && let Some(idx) = vars.get_index_of(fn_nm.get_string_ref(ast))
                        {
                            shadowed[idx] = true;
                            vars[idx].unknown_writes = true;
                        }
                        deeper_fns.push(n);
                        continue;
                    }
                    Token::CATCH => {
                        if let Some(cp) = n.get_first_child(ast) {
                            if !cp.is_empty(ast) {
                                inner_pat.clear();
                                inner_exprs.clear();
                                if !extract_pattern_names(ast, cp, &mut inner_pat, &mut inner_exprs)
                                {
                                    unsafe_inner = true;
                                    break;
                                }
                                for &cn in &inner_pat {
                                    if let Some(idx) = vars.get_index_of(cn.get_string_ref(ast)) {
                                        shadowed[idx] = true;
                                        vars[idx].unknown_writes = true;
                                    }
                                }
                                inner_stack.extend_from_slice(&inner_exprs);
                            }
                            if let Some(cb) = cp.get_next(ast) {
                                inner_stack.push(cb);
                            }
                        }
                        continue;
                    }
                    Token::VAR | Token::LET | Token::CONST => {
                        let is_var = n.is_var(ast);
                        let mut d = n.get_first_child(ast);
                        while let Some(dc) = d {
                            if dc.is_name(ast) {
                                if let Some(idx) = vars.get_index_of(dc.get_string_ref(ast)) {
                                    shadowed[idx] = true;
                                    if !is_var {
                                        vars[idx].unknown_writes = true;
                                    }
                                }
                                if let Some(init) = dc.get_first_child(ast) {
                                    inner_stack.push(init);
                                }
                            } else {
                                inner_pat.clear();
                                inner_exprs.clear();
                                if !extract_pattern_names(ast, dc, &mut inner_pat, &mut inner_exprs)
                                {
                                    unsafe_inner = true;
                                    break;
                                }
                                for &pn in &inner_pat {
                                    if let Some(idx) = vars.get_index_of(pn.get_string_ref(ast)) {
                                        shadowed[idx] = true;
                                        if !is_var {
                                            vars[idx].unknown_writes = true;
                                        }
                                    }
                                }
                                inner_stack.extend_from_slice(&inner_exprs);
                            }
                            d = dc.get_next(ast);
                        }
                        continue;
                    }
                    Token::NAME => {
                        let s = n.get_string_ref(ast);
                        if *s == "eval" || CandidateNames::generated(s) {
                            unsafe_inner = true;
                            break;
                        }
                        if vars.contains_key(s) {
                            inner_names.push(n);
                        }
                    }
                    _ => {}
                }
                let mut ch = n.get_first_child(ast);
                while let Some(child) = ch {
                    inner_stack.push(child);
                    ch = child.get_next(ast);
                }
            }
            if unsafe_inner {
                for vs in vars.values_mut() {
                    vs.unknown_writes = true;
                }
                continue;
            }
            // If `ifn` does not shadow ALL non-disqualified vars, queue deeper nested functions
            // (and if `ifn` shadowed some var `k` via `let`/`const`, `vars[k].unknown_writes` is
            // already marked true; if shadowed via `var`/param, deeper nested functions inside
            // `ifn` see `ifn`'s `var`, NOT `fn_node`'s!).
            let any_shadowed_non_disq = shadowed
                .iter()
                .enumerate()
                .any(|(idx, &sh)| sh && !vars[idx].disqualified);
            if !deeper_fns.is_empty() {
                if any_shadowed_non_disq {
                    // Conservatively mark vars that are NOT shadowed in `ifn` as `unknown_writes`
                    // if we skip `deeper_fns`, OR only skip if ALL non-disq are shadowed.
                    if vars
                        .values()
                        .enumerate()
                        .all(|(idx, vs)| vs.disqualified || shadowed[idx])
                    {
                        // Every remaining candidate var is shadowed by `ifn` itself; deeper fns
                        // cannot refer to `fn_node`'s candidate vars.
                    } else {
                        for (idx, vs) in vars.values_mut().enumerate() {
                            if !vs.disqualified && !shadowed[idx] {
                                vs.unknown_writes = true;
                            }
                        }
                    }
                } else {
                    fn_queue.extend(deeper_fns);
                }
            }
            for u in &inner_names {
                let Some((idx, _, vs)) = vars.get_full_mut(u.get_string_ref(ast)) else {
                    continue;
                };
                if shadowed[idx] || vs.disqualified {
                    continue;
                }
                if let Some(bscope) = vs.decl_scope
                    && !is_descendant_within(ast, ifn, bscope, fn_node)
                {
                    continue;
                }
                if !check_ref(vs, *u) {
                    return false;
                }
            }
        }
    }

    vars.into_values().all(|vs| {
        vs.disqualified
            || (!vs.unknown_writes
                && vs
                    .read_props
                    .iter()
                    .any(|prop| !vs.written_props.contains(prop)))
    })
}

impl CompilerPass for InlineObjectLiterals {
    // port: InlineObjectLiterals#process
    fn process(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, root: NodeId) {
        check_state!(compiler.get_life_cycle_stage().is_normalized());
        let use_cache =
            *INLINE_OBJ_CACHE_ENABLED && compiler.get_coding_convention().export_tests_are_pure();
        if !use_cache {
            compiler
                .inline_object_literals_clean_cache
                .clean_fns
                .clear();
            compiler
                .inline_object_literals_clean_cache
                .clean_local_fns
                .clear();
            compiler
                .inline_object_literals_clean_cache
                .has_completed_run = false;
        }
        let candidates = CandidateNames::collect(compiler, externs, root, use_cache, false);
        if candidates
            .as_ref()
            .is_some_and(|names| names.assigned_objects.is_empty())
        {
            return;
        }
        let mut candidates = candidates;
        let dry_run_mode = *DRY_RUN_MODE;
        let any_skip_verify = *CLASS_MEMBERS_MODE == ClassMembersMode::Verify
            || *STATEMENTS_MODE == StatementsMode::Verify
            || *DEFER_HOISTED == DeferMode::Verify
            || *NESTED_CLEAN_MODE == NestedCleanMode::Verify;

        // Rust-only (performance divergence): hoisted global function jumps only affect
        // `InlineObjectLiterals` when at least one hoisted global function can actually split an
        // object (changing `safe_name_id_supplier` order). We determine that using a targeted
        // dry run over ONLY the uncached-clean candidate hoisted global functions (skipping giant
        // IIFEs and all other statements):
        // - If zero hoisted global functions remain uncached-clean (Theorem 1), skip the dry run
        //   entirely and run `full` directly with `order_free_global_functions()`.
        // - Otherwise, run a targeted order-free dry run over ONLY `unclean_global_hoisted`
        //   (~1–2ms): every non-splitting hoisted global function is cached clean, and if none of
        //   them split, we immediately run `full` ONCE with `order_free_global_functions()`!
        let unclean_global_hoisted: Vec<NodeId> = match &candidates {
            Some(names) if use_cache => names
                .global_hoisted_candidates
                .iter()
                .copied()
                .filter(|&f| {
                    compiler
                        .inline_object_literals_clean_cache
                        .clean_fns
                        .get(&f)
                        .copied()
                        .is_none_or(|stamp| {
                            !SyntacticScopeCache::deep_function_stamp(compiler, f)
                                .structural_eq(stamp)
                        })
                })
                .collect(),
            _ => Vec::new(),
        };

        let mut dry_run_found_split = true;
        let mut dry_run_has_splitting_global_hoisted = true;
        let mut dry_run_verify_info: Option<(LookupSet<NodeId>, LookupSet<NodeId>, bool, bool)> =
            None;
        let mut full_order_free = false;
        let mut narrowed_global_hoisted: Option<(IndexSet<JsString>, LookupSet<NodeId>)> = None;

        if use_cache
            && dry_run_mode == DryRunMode::On
            && !any_skip_verify
            && *STATEMENTS_MODE == StatementsMode::On
            && candidates
                .as_ref()
                .is_some_and(|names| !names.has_non_script_objlit)
        {
            if unclean_global_hoisted.is_empty() {
                // Theorem 1: zero hoisted global functions are non-clean candidates.
                full_order_free = true;
            } else {
                // Targeted dry run over ONLY the uncached-clean hoisted global functions.
                let mut targeted_stmts = IndexSet::with_capacity_and_hasher(
                    unclean_global_hoisted.len(),
                    Default::default(),
                );
                for &f in &unclean_global_hoisted {
                    targeted_stmts.insert(f);
                }
                let (orig_stmts, orig_scripts, orig_script_level) = {
                    let names = candidates.as_mut().unwrap();
                    let orig_stmts =
                        std::mem::replace(&mut names.candidate_statements, targeted_stmts);
                    let orig_scripts = std::mem::take(&mut names.candidate_scripts);
                    names.rebuild_candidate_scripts(&compiler.ast);
                    let orig_script_level = names.has_script_level_object_lit;
                    names.has_script_level_object_lit = false;
                    (orig_stmts, orig_scripts, orig_script_level)
                };
                let behavior = self.behavior(candidates, use_cache, true, true, false);
                let mut scope_creator = SyntacticScopeCreator::new();
                let mut callback = ReferenceCollector::new(compiler, behavior, &mut scope_creator);
                callback.reuse_reference_sites();
                callback.skip_externs_when_unread();
                callback.order_free_global_functions();
                CompilerPass::process(&mut callback, compiler, externs, root);
                let behavior = callback.into_behavior();
                behavior.print_debug_counts("dry");
                candidates = behavior.candidates;
                compiler.start_scope_handout_round();

                if let Some(names) = candidates.as_mut() {
                    names.candidate_statements = orig_stmts;
                    names.candidate_scripts = orig_scripts;
                    names.has_script_level_object_lit = orig_script_level;
                    // Every `f` in `unclean_global_hoisted` that did not split is now proven clean
                    // (and cached in `clean_fns`); drop it from `candidate_statements` and
                    // `candidate_fns` so `full` skips it immediately.
                    let mut splitting_hoisted: Vec<NodeId> = Vec::new();
                    let mut removed_any = false;
                    for &f in &unclean_global_hoisted {
                        if behavior.split_fns.contains(&f) {
                            splitting_hoisted.push(f);
                        } else {
                            names.candidate_statements.swap_remove(&f);
                            names.candidate_fns.remove(&f);
                            removed_any = true;
                        }
                    }
                    if removed_any {
                        names.rebuild_candidate_scripts(&compiler.ast);
                    }
                    if !behavior.found_split {
                        if names.candidate_statements.is_empty()
                            && !names.has_script_level_object_lit
                        {
                            compiler
                                .inline_object_literals_clean_cache
                                .has_completed_run = true;
                            return;
                        }
                        full_order_free = true;
                    } else if splitting_hoisted.len() == 1 {
                        if names.candidate_statements.len() <= 1
                            && !names.has_script_level_object_lit
                        {
                            full_order_free = true;
                        } else {
                            // Exactly one hoisted global function splits. Check with an
                            // early-stopping order-free dry run whether ANY other statement
                            // splits: if none does, we narrow `full` to only that single hoisted
                            // function with `order_free_global_functions()`!
                            let sole_hoisted = splitting_hoisted[0];
                            names.candidate_statements.swap_remove(&sole_hoisted);
                            names.candidate_fns.remove(&sole_hoisted);
                            names.rebuild_candidate_scripts(&compiler.ast);
                            let other_behavior =
                                self.behavior(candidates, use_cache, true, true, true);
                            let mut other_scope_creator = SyntacticScopeCreator::new();
                            let mut other_callback = ReferenceCollector::new(
                                compiler,
                                other_behavior,
                                &mut other_scope_creator,
                            );
                            other_callback.reuse_reference_sites();
                            other_callback.skip_externs_when_unread();
                            other_callback.order_free_global_functions();
                            CompilerPass::process(&mut other_callback, compiler, externs, root);
                            let other_behavior = other_callback.into_behavior();
                            other_behavior.print_debug_counts("dry-other");
                            candidates = other_behavior.candidates;
                            compiler.start_scope_handout_round();
                            if let Some(names) = candidates.as_mut() {
                                names.candidate_fns.insert(sole_hoisted);
                                if !other_behavior.found_split {
                                    names.candidate_statements.clear();
                                    names.candidate_statements.insert(sole_hoisted);
                                    names.has_script_level_object_lit = false;
                                    full_order_free = true;
                                } else {
                                    names.candidate_statements.insert(sole_hoisted);
                                }
                                names.rebuild_candidate_scripts(&compiler.ast);
                            }
                        }
                    } else if *DEFER_HOISTED == DeferMode::On
                        && *SCOPED_SKIP_MODE != ScopedSkipMode::Off
                    {
                        // Rust-only (performance divergence): `splitting_hoisted.len() >= 2`.
                        // Every other global hoisted function is already proven clean; compute
                        // reverse reachability to `splitting_hoisted` so deferrable global
                        // hoisted functions never block skips or trigger AST walks.
                        if let Some(reach) = compute_non_deferrable_global_hoisted(
                            compiler,
                            externs,
                            root,
                            &splitting_hoisted,
                        ) {
                            match reach {
                                GlobalHoistedReachability::OrderFree => {
                                    full_order_free = true;
                                }
                                GlobalHoistedReachability::Narrowed {
                                    non_deferrable_names,
                                    prechecked_clean_stmts,
                                } => {
                                    names.global_hoisted_names.clear();
                                    for name in &non_deferrable_names {
                                        names.global_hoisted_names.insert(name.clone());
                                    }
                                    narrowed_global_hoisted =
                                        Some((non_deferrable_names, prechecked_clean_stmts));
                                }
                            }
                        }
                    }
                }
            }
        } else if use_cache && dry_run_mode == DryRunMode::Verify {
            // Complete order-free dry run to verify all skip/narrowing invariants against `full`.
            let behavior = self.behavior(candidates, use_cache, true, true, false);
            let mut scope_creator = SyntacticScopeCreator::new();
            let mut callback = ReferenceCollector::new(compiler, behavior, &mut scope_creator);
            callback.reuse_reference_sites();
            callback.skip_externs_when_unread();
            callback.order_free_global_functions();
            CompilerPass::process(&mut callback, compiler, externs, root);
            let mut behavior = callback.into_behavior();
            behavior.print_debug_counts("dry");
            dry_run_found_split = behavior.found_split;
            dry_run_has_splitting_global_hoisted = behavior.has_splitting_global_hoisted;
            candidates = behavior.candidates.take();
            dry_run_verify_info = Some((
                std::mem::take(&mut behavior.split_fns),
                std::mem::take(&mut behavior.split_statements),
                behavior.has_script_level_split,
                behavior.saw_non_script_split,
            ));
            compiler.start_scope_handout_round();
        }

        if !full_order_free
            && narrowed_global_hoisted.is_none()
            && let Some(names) = candidates.as_mut()
        {
            names.ensure_global_hoisted_names(compiler, externs, root);
        }
        let behavior = self.behavior(candidates, use_cache, false, full_order_free, false);
        let mut scope_creator = SyntacticScopeCreator::new();
        let mut callback = ReferenceCollector::new(compiler, behavior, &mut scope_creator);
        // Rust-only (performance divergence): vars declared in the externs are never inlined.
        callback.reuse_reference_sites();
        callback.skip_externs_when_unread();
        if full_order_free {
            callback.order_free_global_functions();
        } else if let Some((names, clean_stmts)) = narrowed_global_hoisted {
            callback.set_non_deferrable_global_hoisted(names, Some(clean_stmts));
        }
        CompilerPass::process(&mut callback, compiler, externs, root);
        let behavior = callback.into_behavior();
        behavior.print_debug_counts("full");
        if use_cache {
            compiler
                .inline_object_literals_clean_cache
                .has_completed_run = true;
        }
        assert!(
            dry_run_found_split || !behavior.found_split,
            "InlineObjectLiterals split an object after a dry run found nothing to split"
        );
        if let Some((dry_fns, dry_stmts, dry_script_level, dry_non_script)) = dry_run_verify_info {
            assert!(
                dry_run_has_splitting_global_hoisted || !behavior.has_splitting_global_hoisted,
                "CLOSURE_RS_IOL_DRY_RUN=verify: full run split inside a hoisted global function \
                 not predicted by dry run"
            );
            for scope_root in behavior.verify_split_scopes {
                let mut cur = Some(scope_root);
                let mut saw_fn = false;
                while let Some(node) = cur {
                    if node.is_function(compiler) {
                        saw_fn = true;
                        assert!(
                            dry_fns.contains(&node),
                            "CLOSURE_RS_IOL_DRY_RUN=verify: full run split inside function {} \
                             not predicted by dry run",
                            node.to_string(compiler)
                        );
                    }
                    let parent = node.get_parent(compiler);
                    if let Some(p) = parent
                        && p.is_script(compiler)
                    {
                        if !dry_non_script {
                            assert!(
                                dry_stmts.contains(&node),
                                "CLOSURE_RS_IOL_DRY_RUN=verify: full run split inside statement {} \
                                 not predicted by dry run",
                                node.to_string(compiler)
                            );
                        }
                        break;
                    }
                    cur = parent;
                }
                if !saw_fn {
                    assert!(
                        dry_script_level,
                        "CLOSURE_RS_IOL_DRY_RUN=verify: full run had script-level split not \
                         predicted by dry run"
                    );
                }
            }
        }
    }
}

impl InlineObjectLiterals {
    fn behavior(
        &self,
        candidates: Option<CandidateNames>,
        use_cache: bool,
        dry_run: bool,
        order_free: bool,
        early_stop_on_split: bool,
    ) -> InliningBehavior {
        let any_skip_verify = *CLASS_MEMBERS_MODE == ClassMembersMode::Verify
            || *STATEMENTS_MODE == StatementsMode::Verify
            || *DEFER_HOISTED == DeferMode::Verify
            || *NESTED_CLEAN_MODE == NestedCleanMode::Verify;
        let scoped_skip_mode = *SCOPED_SKIP_MODE;
        let scoped_subtree_skip = use_cache
            && order_free
            && !any_skip_verify
            && scoped_skip_mode != ScopedSkipMode::Off
            && candidates
                .as_ref()
                .is_some_and(|c| !c.has_non_script_objlit);
        InliningBehavior {
            candidates,
            use_cache,
            dry_run,
            order_free,
            early_stop_on_split,
            scoped_subtree_skip,
            found_split: false,
            referenced_scopes: LookupSet::default(),
            safe_name_id_supplier: self.safe_name_id_supplier.clone(),
            stale_vars: LookupSet::default(),
            fn_stack: Vec::new(),
            scope_frames: Vec::new(),
            active_var_counts: LookupMap::default(),
            active_var_names_stack: Vec::new(),
            active_vars: LookupSet::default(),
            active_hoisted_counts: LookupMap::default(),
            pending_hoisted_index: LookupMap::default(),
            pending_candidate_local_hoisted_total: 0,
            split_fns: LookupSet::default(),
            split_statements: LookupSet::default(),
            has_script_level_split: false,
            saw_non_script_split: false,
            has_splitting_global_hoisted: false,
            verify_split_scopes: Vec::new(),
            verify_regions: Vec::new(),
            deferred_skips: 0,
            verified_skips: 0,
        }
    }
}

/// Rust-only (performance divergence): frame pushed while traversing a non-global scope that
/// declares at least one potentially inlinable variable or local hoisted function.
struct ActiveScopeFrame {
    scope_root: NodeId,
    var_names_pushed: u32,
    pending_hoisted: Vec<NodeId>,
}

/// Rust-only (performance divergence): frame pushed while traversing a `FUNCTION` to track
/// whether any object literal split occurred inside it.
struct ActiveFnFrame {
    fn_node: NodeId,
    is_global_or_class_member: bool,
    did_split: bool,
}

/// Builds up information about nodes in each scope. When exiting the scope, inspects all variables
/// in that scope, and inlines any that we can.
// port: InlineObjectLiterals.InliningBehavior
struct InliningBehavior {
    candidates: Option<CandidateNames>,
    use_cache: bool,
    /// Rust-only (performance divergence): look for objects to split without mutating the AST
    /// (see `InlineObjectLiterals::process`).
    dry_run: bool,
    /// Rust-only (performance divergence): whether `ReferenceCollector::order_free_global_functions`
    /// is enabled for this traversal (uses `dry_run_names` instead of `to_resolve`).
    order_free: bool,
    /// Rust-only (performance divergence): in an order-free dry run that only tests whether ANY
    /// remaining statement splits, skip all remaining statements/functions once `found_split` is
    /// set (without caching any incomplete functions as clean).
    early_stop_on_split: bool,
    /// Rust-only (performance divergence): when true (`order_free` enabled and
    /// `CLOSURE_RS_IOL_SCOPED_SKIP != off`), any non-candidate `FUNCTION` subtree (even nested
    /// inside a giant IIFE) is skipped in O(1) whenever no active enclosing scope declares a
    /// potentially-inlinable variable or still-pending candidate local hoisted function.
    scoped_subtree_skip: bool,
    /// Whether an object was split (or, in a dry run, found splittable).
    found_split: bool,
    referenced_scopes: LookupSet<NodeId>,
    // Java: the outer class's safeNameIdSupplier, read by this inner class.
    safe_name_id_supplier: Arc<dyn Fn() -> String + Send + Sync>,
    /// A list of variables that should not be inlined, because their reference information is out
    /// of sync with the state of the AST.
    // Java: Set<Var> (LinkedHashSet). Var's equals/hashCode are ScopedName's (name and scope
    // root), so the set is keyed by exactly those two values.
    stale_vars: LookupSet<(JsString, NodeId)>,
    /// Rust-only (performance divergence): stack of currently active functions (global, class
    /// member, and nested) used to populate `clean_fns` and `clean_local_fns`.
    fn_stack: Vec<ActiveFnFrame>,
    /// Rust-only (performance divergence): stack of open non-global scopes with active candidate
    /// variables or local hoisted function declarations.
    scope_frames: Vec<ActiveScopeFrame>,
    /// Rust-only (performance divergence): reference-counted spellings of potentially-inlinable
    /// variables declared in currently open non-global scopes.
    active_var_counts: LookupMap<JsString, u32>,
    active_var_names_stack: Vec<JsString>,
    /// Rust-only (performance divergence): the variables whose spelling `active_var_counts` holds
    /// from the entry of their scope to its exit, so that `needs_name` accepts every reference to
    /// them. The references to any other variable may be incomplete (`needs_variable`).
    active_vars: LookupSet<VarId>,
    /// Rust-only (performance divergence): reference-counted spellings of still-pending local
    /// hoisted function declarations in currently open non-global scopes.
    active_hoisted_counts: LookupMap<JsString, u32>,
    /// Rust-only (performance divergence): map from still-pending local hoisted `FUNCTION` node to
    /// `(spelling, is_in_candidate_fns)` for O(1) retirement on `on_hoisted_function_collected`.
    pending_hoisted_index: LookupMap<NodeId, (JsString, bool)>,
    /// Rust-only (performance divergence): count of still-pending local hoisted functions across
    /// all currently open non-global scopes that are members of `candidate_fns`.
    pending_candidate_local_hoisted_total: u32,
    /// Rust-only (performance divergence): enclosing functions and top-level statements that
    /// actually split during a complete dry run, used to narrow the subsequent mutating pass.
    split_fns: LookupSet<NodeId>,
    split_statements: LookupSet<NodeId>,
    has_script_level_split: bool,
    saw_non_script_split: bool,
    has_splitting_global_hoisted: bool,
    /// Rust-only: under `CLOSURE_RS_IOL_DRY_RUN=verify`, records splitting scope roots of the full
    /// run to assert they are covered by the dry run's predictions.
    verify_split_scopes: Vec<NodeId>,
    /// Rust-only: the nodes a verify mode had traversed instead of skipped (`verify_skip`), with
    /// the pending hoisted functions their skip deferred, innermost last.
    verify_regions: Vec<(NodeId, Vec<NodeId>)>,
    /// Rust-only: skips that deferred a jump, and skipped nodes traversed for a verify mode
    /// (`CLOSURE_RS_IOL_DEBUG_COUNTS`).
    deferred_skips: u32,
    verified_skips: u32,
}

impl Behavior for InliningBehavior {
    fn allows_pass_over(&self) -> bool {
        *NESTED_CLEAN_MODE != NestedCleanMode::Verify
    }

    fn can_reuse_function_reference_sites(&self) -> bool {
        true
    }

    fn should_precompute_sites(&self) -> bool {
        false
    }

    fn is_verifying_skip(&self) -> bool {
        *CLASS_MEMBERS_MODE == ClassMembersMode::Verify
            || *STATEMENTS_MODE == StatementsMode::Verify
            || *DEFER_HOISTED == DeferMode::Verify
            || *SCOPED_SKIP_MODE == ScopedSkipMode::Verify
    }

    // Splitting an object rewrites the references and declaration of a variable of the scope,
    // all in the scope's subtree.
    fn scope_exits_change_only_their_scopes(&self) -> bool {
        true
    }

    fn can_skip_entire_function_subtree(&self, fn_node: NodeId) -> bool {
        if self.early_stop_on_split && self.found_split {
            return true;
        }
        if self.scoped_subtree_skip
            && self.active_var_counts.is_empty()
            && self.pending_candidate_local_hoisted_total == 0
        {
            return self
                .candidates
                .as_ref()
                .is_some_and(|names| !names.candidate_fns.contains(&fn_node));
        }
        false
    }

    fn can_skip_entire_function_subtree_with_compiler(
        &self,
        compiler: &mut AbstractCompiler,
        fn_node: NodeId,
    ) -> bool {
        if self.can_skip_entire_function_subtree(fn_node) {
            return true;
        }
        if !self.use_cache
            || *SCOPED_SKIP_MODE == ScopedSkipMode::Off
            || *CLASS_MEMBERS_MODE == ClassMembersMode::Verify
            || *STATEMENTS_MODE == StatementsMode::Verify
            || *DEFER_HOISTED == DeferMode::Verify
            || *NESTED_CLEAN_MODE == NestedCleanMode::Verify
            || !self
                .candidates
                .as_ref()
                .is_some_and(|names| !names.candidate_fns.contains(&fn_node))
        {
            return false;
        }
        SyntacticScopeCache::drain_changes(compiler);
        let ast = &compiler.ast;
        let is_fn_decl = NodeUtil::is_function_declaration(ast, fn_node);
        if is_fn_decl && let Some(fn_name) = fn_node.get_first_child(ast).filter(|n| n.is_name(ast))
        {
            let s = fn_name.get_string_ref(ast);
            if self.active_var_counts.contains_key(s)
                || (s.as_units().first() == Some(&(b'J' as u16)) && CandidateNames::generated(s))
            {
                return false;
            }
        }
        if let Some((first_names, absent_names)) = compiler
            .inline_vars_clean_cache
            .clean_subtrees
            .free_names_if_structurally_current(ast, &compiler.syntactic_scope_cache, fn_node)
        {
            return !first_names.iter().any(|&n| self.needs_name(ast, n))
                && !absent_names.iter().any(|&n| self.needs_name(ast, n));
        }
        // Rust-only (performance divergence): fallback to cached leaf `FunctionBodySites` when
        // `clean_subtrees` missed (e.g. non-clean leaf functions or `SIMPLE` builds), avoiding
        // entering `NodeTraversal` and `SyntacticScopeCreator` for non-candidate leaf functions.
        if let Some(fn_name) = fn_node.get_first_child(ast)
            && let Some(args) = fn_name.get_next(ast)
            && let Some(body) = args.get_next(ast)
            && body.is_block(ast)
        {
            if !is_fn_decl
                && fn_name.is_name(ast)
                && !fn_name.get_string_ref(ast).is_empty()
                && self.needs_name(ast, fn_name)
            {
                return false;
            }
            let mut p = args.get_first_child(ast);
            while let Some(param) = p {
                if !param.is_name(ast) || self.needs_name(ast, param) {
                    return false;
                }
                p = param.get_next(ast);
            }
            if !body.has_children(ast) {
                return true;
            }
            let stamp = compiler.syntactic_scope_cache.recorded_subtree_stamp(body);
            if let Some(first_names) = compiler
                .function_reference_sites
                .cached_leaf_first_names(body, stamp)
            {
                return !first_names.iter().any(|&n| self.needs_name(ast, n));
            }
        }
        false
    }

    fn can_skip_script(&self, _compiler: &mut AbstractCompiler, script: NodeId) -> bool {
        if self.early_stop_on_split && self.found_split {
            return true;
        }
        if *STATEMENTS_MODE != StatementsMode::On || self.is_verifying_skip() {
            return false;
        }
        self.candidates.as_ref().is_some_and(|names| {
            !names.has_non_script_objlit && !names.candidate_scripts.contains(&script)
        })
    }

    fn can_skip_function_with_no_needed_names(&self, _ast: &Ast, fn_node: NodeId) -> bool {
        if self.early_stop_on_split && self.found_split {
            return true;
        }
        self.candidates
            .as_ref()
            .is_some_and(|names| !names.candidate_fns.contains(&fn_node))
    }

    fn can_skip_global_function_if_no_pending_hoist(
        &self,
        compiler: &mut AbstractCompiler,
        fn_node: NodeId,
    ) -> bool {
        if self.early_stop_on_split && self.found_split {
            return true;
        }
        if self
            .candidates
            .as_ref()
            .is_some_and(|names| !names.candidate_fns.contains(&fn_node))
        {
            return true;
        }
        if !self.use_cache {
            return false;
        }
        let Some(&stamp) = compiler
            .inline_object_literals_clean_cache
            .clean_fns
            .get(&fn_node)
        else {
            return false;
        };
        let current =
            SyntacticScopeCache::deep_function_stamp(compiler, fn_node).structural_eq(stamp);
        if !current {
            compiler
                .inline_object_literals_clean_cache
                .clean_fns
                .remove(&fn_node);
        }
        current
    }

    fn skips_global_class_members(&self) -> bool {
        *CLASS_MEMBERS_MODE != ClassMembersMode::Off
    }

    // A function this behavior lets the collector skip splits nothing: it is no candidate (no
    // object literal is assigned to a name in it) or kept clean with current stamps. Its
    // traversal, wherever it happens, adds references only to variables whose scope exits it
    // reaches, all inside it, and acts on none of them; the order of the scope exits that do
    // split (which decides the generated names) is that of the functions that are traversed.
    fn defers_skippable_hoisted_functions(&self) -> bool {
        *DEFER_HOISTED != DeferMode::Off
    }

    // A skip claims that the skipped node makes no scope exit split anything (it is no
    // candidate, or kept clean) and, when it defers jumps, that the same holds for the functions
    // it would jump to. A verify mode has the node traversed as Java traverses it, jumps included,
    // and `after_exit_scope` panics at a split inside it. With no split there, the splits outside
    // come in the same order with and without the skip: the skip only leaves out, or moves to a
    // later point, traversals in which no scope exit acts, and those depend on the subtree of the
    // function alone, which no split elsewhere changes (`scope_exits_change_only_their_scopes`).
    fn verify_skip(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        deferred: &[NodeId],
    ) -> bool {
        if !deferred.is_empty() {
            self.deferred_skips += 1;
        }
        let verify = (!deferred.is_empty() && *DEFER_HOISTED == DeferMode::Verify)
            || (n.is_function(compiler)
                && (*CLASS_MEMBERS_MODE == ClassMembersMode::Verify
                    || (*SCOPED_SKIP_MODE == ScopedSkipMode::Verify && !self.dry_run)))
            || (!n.is_function(compiler) && *STATEMENTS_MODE == StatementsMode::Verify);
        if verify {
            self.verified_skips += 1;
            self.verify_regions.push((n, deferred.to_vec()));
        }
        verify
    }

    fn end_verify_region(&mut self, _t: &mut NodeTraversal<'_>, n: NodeId) {
        if self
            .verify_regions
            .last()
            .is_some_and(|(node, _)| *node == n)
        {
            self.verify_regions.pop();
        }
    }

    fn can_skip_top_level_statement(&self, _ast: &Ast, n: NodeId) -> bool {
        if self.early_stop_on_split && self.found_split {
            return true;
        }
        let mode = *STATEMENTS_MODE;
        mode != StatementsMode::Off
            && self
                .candidates
                .as_ref()
                .is_some_and(|names| !names.candidate_statements.contains(&n))
    }

    fn needs_enter_scope(&self) -> bool {
        self.candidates.is_some()
    }

    fn after_enter_scope(&mut self, t: &mut NodeTraversal<'_>) {
        if self.early_stop_on_split && self.found_split {
            return;
        }
        let Some(names) = &self.candidates else {
            return;
        };
        let Some(scope_root) = t.get_scope_root() else {
            return;
        };
        let ast = &t.get_compiler().ast;
        if scope_root.is_root(ast) || scope_root.is_script(ast) {
            return;
        }
        let has_cand_vars = names.scope_candidate_vars.contains_key(&scope_root);
        let is_local_hoist_container =
            NodeUtil::is_function_block(ast, scope_root) || scope_root.is_module_body(ast);
        if !has_cand_vars && !is_local_hoist_container {
            return;
        }
        // Rust-only (performance divergence): when `scope_root` has no candidate variables of its
        // own, scan its direct children on `&Ast` for local hoisted function declarations without
        // forcing `NodeTraversal::get_scope()` to materialize a `ScopeId`.
        if !has_cand_vars {
            let mut pending_hoisted: Vec<NodeId> = Vec::new();
            let mut child = scope_root.get_first_child(ast);
            while let Some(c) = child {
                let fn_node =
                    if c.is_function(ast) && NodeUtil::is_hoisted_function_declaration(ast, c) {
                        Some(c)
                    } else if c.is_export(ast) {
                        c.get_first_child(ast).filter(|f| {
                            f.is_function(ast) && NodeUtil::is_hoisted_function_declaration(ast, *f)
                        })
                    } else {
                        None
                    };
                if let Some(p) = fn_node
                    && let Some(name_node) = p.get_first_child(ast).filter(|k| k.is_name(ast))
                    && let Some(s) = name_node.string_payload(ast)
                    && !s.is_empty()
                {
                    let is_cand = names.candidate_fns.contains(&p);
                    if self
                        .pending_hoisted_index
                        .insert(p, (s.clone(), is_cand))
                        .is_none()
                    {
                        *self.active_hoisted_counts.entry(s.clone()).or_insert(0) += 1;
                        if is_cand {
                            self.pending_candidate_local_hoisted_total += 1;
                        }
                        pending_hoisted.push(p);
                    }
                }
                child = c.get_next(ast);
            }
            if !pending_hoisted.is_empty() {
                self.scope_frames.push(ActiveScopeFrame {
                    scope_root,
                    var_names_pushed: 0,
                    pending_hoisted,
                });
            }
            return;
        }
        let scope = t.get_scope();
        let compiler = t.get_compiler();
        if scope.is_global(compiler) {
            return;
        }
        let cand_vars = names.scope_candidate_vars.get(&scope_root);
        let mut var_names_pushed = 0u32;
        let mut pending_hoisted: Vec<NodeId> = Vec::new();
        for v in scope.get_var_iterable(compiler) {
            if is_local_hoist_container
                && let Some(p) = v.get_parent_node(compiler)
                && p.is_function(compiler)
                && NodeUtil::is_hoisted_function_declaration(compiler, p)
            {
                let name = v.get_name(compiler);
                let is_cand = names.candidate_fns.contains(&p);
                if self
                    .pending_hoisted_index
                    .insert(p, (name.clone(), is_cand))
                    .is_none()
                {
                    *self.active_hoisted_counts.entry(name).or_insert(0) += 1;
                    if is_cand {
                        self.pending_candidate_local_hoisted_total += 1;
                    }
                    pending_hoisted.push(p);
                }
                continue;
            }
            if v.is_extern(compiler) {
                continue;
            }
            let name = v.get_name(compiler);
            let is_generated =
                name.as_units().first() == Some(&(b'J' as u16)) && CandidateNames::generated(&name);
            if !is_generated && !cand_vars.is_some_and(|set| set.contains(&name)) {
                continue;
            }
            if let Some(name_node) = v.get_name_node(compiler) {
                let Some(decl_parent) = name_node.get_parent(compiler) else {
                    continue;
                };
                if !NodeUtil::is_name_declaration(compiler, Some(decl_parent)) {
                    continue;
                }
                if decl_parent
                    .get_parent(compiler)
                    .is_some_and(|gp| NodeUtil::is_any_for(compiler, gp))
                {
                    continue;
                }
                if let Some(init) = name_node.get_first_child(compiler)
                    && !init.is_object_lit(compiler)
                {
                    continue;
                }
                if self.is_var_inline_forbidden(compiler, v) {
                    continue;
                }
            }
            *self.active_var_counts.entry(name.clone()).or_insert(0) += 1;
            self.active_var_names_stack.push(name);
            self.active_vars.insert(v);
            var_names_pushed += 1;
        }
        if var_names_pushed > 0 || !pending_hoisted.is_empty() {
            self.scope_frames.push(ActiveScopeFrame {
                scope_root,
                var_names_pushed,
                pending_hoisted,
            });
        }
    }

    fn on_hoisted_function_collected(&mut self, fn_node: NodeId) {
        if let Some((name, is_cand)) = self.pending_hoisted_index.remove(&fn_node) {
            if let Some(count) = self.active_hoisted_counts.get_mut(&name) {
                if *count <= 1 {
                    self.active_hoisted_counts.remove(&name);
                } else {
                    *count -= 1;
                }
            }
            if is_cand {
                self.pending_candidate_local_hoisted_total -= 1;
            }
        }
    }

    fn before_traverse_node(
        &mut self,
        t: &mut NodeTraversal<'_>,
        n: NodeId,
        parent: Option<NodeId>,
    ) {
        if !self.use_cache || (self.early_stop_on_split && self.found_split) {
            return;
        }
        if n.is_function(t) {
            let is_global_or_class_member = t.in_global_scope()
                || (*CLASS_MEMBERS_MODE != ClassMembersMode::Off
                    && crate::reference_collector::in_global_class_scope(t));
            let track_nested = *NESTED_CLEAN_MODE != NestedCleanMode::Off
                && self
                    .candidates
                    .as_ref()
                    .is_none_or(|c| c.candidate_fns.contains(&n));
            if is_global_or_class_member || track_nested {
                self.fn_stack.push(ActiveFnFrame {
                    fn_node: n,
                    is_global_or_class_member,
                    did_split: false,
                });
            }
        } else if *NESTED_CLEAN_MODE == NestedCleanMode::Verify
            && !self.fn_stack.is_empty()
            && n.is_object_lit(t)
            && let Some(p) = parent
            && p.is_assign(t)
            && let Some(lhs) = p.get_first_child(t)
            && (lhs.is_name(t) || lhs.is_import_star(t))
        {
            let scope = t.get_scope();
            let var = scope.get_var_of_node(t.get_compiler(), lhs);
            if let Some(names) = &self.candidates {
                let var_scope_root = var.map(|v| v.get_scope_root(t.get_compiler()));
                let mut cur = parent;
                while let Some(anc) = cur {
                    if Some(anc) == var_scope_root {
                        break;
                    }
                    if anc.is_function(t) && names.verify_clean_local_fns.contains(&anc) {
                        panic!(
                            "CLOSURE_RS_IOL_NESTED_CLEAN=verify: cached clean nested function {} \
                             assigns an OBJECTLIT to outer variable {}",
                            anc.to_string(t.get_compiler()),
                            lhs.to_string(t.get_compiler())
                        );
                    }
                    cur = anc.get_parent(t);
                }
            }
        }
    }

    fn needs_name(&self, ast: &Ast, node: NodeId) -> bool {
        if self.early_stop_on_split && self.found_split {
            return false;
        }
        let Some(names) = &self.candidates else {
            return true;
        };
        let name = node.get_string_ref(ast);
        if *SCOPED_SKIP_MODE != ScopedSkipMode::On {
            if names.assigned_objects.contains(name) {
                return true;
            }
            if self.active_hoisted_counts.contains_key(name) {
                return true;
            }
            if !self.order_free && names.global_hoisted_names.contains(name) {
                return true;
            }
            return name.as_units().first() == Some(&(b'J' as u16))
                && CandidateNames::generated(name);
        }
        if self.active_var_counts.contains_key(name) {
            return true;
        }
        if (!self.active_var_counts.is_empty()
            || self.pending_candidate_local_hoisted_total > 0
            || !self.order_free)
            && self.active_hoisted_counts.contains_key(name)
        {
            return true;
        }
        if !self.order_free && names.global_hoisted_names.contains(name) {
            return true;
        }
        name.as_units().first() == Some(&(b'J' as u16)) && CandidateNames::generated(name)
    }

    fn needs_variable(&mut self, compiler: &AbstractCompiler, var: VarId) -> bool {
        if self.early_stop_on_split && self.found_split {
            return false;
        }
        if var.is_global(compiler) || var.is_extern(compiler) {
            return false;
        }
        let scope_root = var.get_scope_root(compiler);
        if let Some(names) = &self.candidates {
            let name = var.get_name(compiler);
            let is_generated =
                name.as_units().first() == Some(&(b'J' as u16)) && CandidateNames::generated(&name);
            if !is_generated {
                // Java never splits the variable of a function declaration, whose name is one of its
                // references. That reference must not be relied on here: a skipped function does
                // not record it, and `needs_name` accepts the spelling only until the function is
                // collected, so the references would be a part of Java's. `active_vars` leaves out
                // these variables, and the others whose declaration keeps Java from splitting them.
                let keep = if *SCOPED_SKIP_MODE == ScopedSkipMode::On {
                    self.active_vars.contains(&var)
                } else {
                    names.assigned_objects.contains(&name)
                        && !var
                            .get_parent_node(compiler)
                            .is_some_and(|p| p.is_function(compiler))
                };
                if !keep {
                    return false;
                }
            }
        }
        self.referenced_scopes.insert(scope_root);
        true
    }

    // port: InlineObjectLiterals.InliningBehavior#afterExitScope
    fn after_exit_scope(&mut self, t: &mut NodeTraversal<'_>, reference_map: &dyn ReferenceMap) {
        if self.early_stop_on_split && self.found_split {
            return;
        }
        let scope_root = t.get_scope_root().unwrap();
        let mut did_split_here = false;
        if self.referenced_scopes.contains(&scope_root) {
            let scope = t.get_scope();
            let compiler = t.get_compiler();
            for v in scope.get_var_iterable(compiler) {
                if self.is_var_inline_forbidden(compiler, v) {
                    continue;
                }

                // ReferenceMap only creates collections for variables that have references.
                // A variable declared in a scope (e.g. unreferenced catch parameter or block-scoped
                // function declaration) without references will return null.
                let Some(reference_info) = reference_map.get_references(v) else {
                    continue;
                };

                if self.is_inlinable_object(compiler, reference_info) {
                    if *SCOPED_SKIP_MODE == ScopedSkipMode::Verify
                        && let Some(names) = &self.candidates
                    {
                        let v_name = v.get_name(compiler);
                        let is_generated = v_name.as_units().first() == Some(&(b'J' as u16))
                            && CandidateNames::generated(&v_name);
                        if !is_generated {
                            assert!(
                                names
                                    .scope_candidate_vars
                                    .get(&scope_root)
                                    .is_some_and(|set| set.contains(&v_name)),
                                "CLOSURE_RS_IOL_SCOPED_SKIP=verify: variable {} of scope {} split \
                                 without being recorded in scope_candidate_vars",
                                v_name.to_string_lossy(),
                                scope_root.to_string(compiler)
                            );
                            assert!(
                                self.active_var_counts.contains_key(&v_name),
                                "CLOSURE_RS_IOL_SCOPED_SKIP=verify: variable {} of scope {} split \
                                 without being tracked in active_var_counts",
                                v_name.to_string_lossy(),
                                scope_root.to_string(compiler)
                            );
                        }
                    }
                    if *NESTED_CLEAN_MODE == NestedCleanMode::Verify
                        && let Some(names) = &self.candidates
                    {
                        // Neither the scope nor an assignment of an object to the variable may
                        // lie in such a function.
                        let assigned = reference_info
                            .references
                            .iter()
                            .filter(|r| r.get_parent(compiler).is_assign(compiler));
                        let starts =
                            std::iter::once(scope_root).chain(assigned.map(|r| r.get_node()));
                        let ancestors = starts.flat_map(|start| {
                            std::iter::successors(Some(start), |n| n.get_parent(compiler))
                        });
                        for anc in ancestors {
                            if anc.is_function(compiler)
                                && names.verify_clean_local_fns.contains(&anc)
                            {
                                panic!(
                                    "CLOSURE_RS_IOL_NESTED_CLEAN=verify: cached clean nested \
                                     function {} splits variable {} of scope {}",
                                    anc.to_string(compiler),
                                    v.get_name(compiler).to_string_lossy(),
                                    scope_root.to_string(compiler)
                                );
                            }
                        }
                    }
                    if let Some((node, deferred)) = self.verify_regions.last() {
                        let deferred: Vec<String> = deferred
                            .iter()
                            .map(|f| {
                                f.get_first_child(compiler)
                                    .unwrap()
                                    .get_string(compiler)
                                    .to_string_lossy()
                            })
                            .collect();
                        panic!(
                            "InlineObjectLiterals: a node the pass would have skipped splits an \
                             object: skipped {} (deferring the hoisted functions {:?}); split: the \
                             variable {} of the scope at {}",
                            node.to_string(compiler),
                            deferred,
                            v.get_name(compiler).to_string_lossy(),
                            scope_root.to_string(compiler)
                        );
                    }
                    self.found_split = true;
                    did_split_here = true;
                    if self.dry_run {
                        break;
                    }
                    // Skiplist the object itself, as well as any other values
                    // that it refers to, since they will have been moved around.
                    Self::add_stale_var(&mut self.stale_vars, compiler, Some(v));

                    let init = reference_info.get_initializing_reference(compiler);

                    // Split up the object into individual variables if the object
                    // is never referenced directly in full.
                    self.split_object(compiler, v, init, reference_info);
                }
            }
        }
        if did_split_here {
            if self.dry_run || *DRY_RUN_MODE == DryRunMode::Verify {
                self.record_split_location(&t.get_compiler().ast, scope_root);
            }
            for frame in &mut self.fn_stack {
                frame.did_split = true;
            }
        }
        if let Some(frame) = self.scope_frames.pop_if(|f| f.scope_root == scope_root) {
            for _ in 0..frame.var_names_pushed {
                if let Some(name) = self.active_var_names_stack.pop()
                    && let Some(count) = self.active_var_counts.get_mut(&name)
                {
                    if *count <= 1 {
                        self.active_var_counts.remove(&name);
                    } else {
                        *count -= 1;
                    }
                }
            }
            for fn_node in frame.pending_hoisted {
                if let Some((name, is_cand)) = self.pending_hoisted_index.remove(&fn_node) {
                    if let Some(count) = self.active_hoisted_counts.get_mut(&name) {
                        if *count <= 1 {
                            self.active_hoisted_counts.remove(&name);
                        } else {
                            *count -= 1;
                        }
                    }
                    if is_cand {
                        self.pending_candidate_local_hoisted_total -= 1;
                    }
                }
            }
        }
        if let Some(frame) = self.fn_stack.pop_if(|frame| frame.fn_node == scope_root)
            && self.use_cache
            && !frame.did_split
            && !(self.early_stop_on_split && self.found_split)
        {
            let cache_local = *NESTED_CLEAN_MODE != NestedCleanMode::Off
                && self
                    .candidates
                    .as_ref()
                    .is_some_and(|c| c.candidate_fns.contains(&frame.fn_node))
                && !self.may_assign_object_to_outer_variable(t, frame.fn_node);
            if frame.is_global_or_class_member || cache_local {
                let compiler = t.get_compiler();
                let stamp = SyntacticScopeCache::deep_function_stamp(compiler, frame.fn_node);
                if frame.is_global_or_class_member {
                    compiler
                        .inline_object_literals_clean_cache
                        .clean_fns
                        .insert(frame.fn_node, stamp);
                }
                if cache_local {
                    compiler
                        .inline_object_literals_clean_cache
                        .clean_local_fns
                        .insert(frame.fn_node, LocalFnCacheEntry::Clean(stamp));
                }
            }
        }
    }
}

impl InliningBehavior {
    /// Rust-only (performance divergence): whether a candidate `OBJECTLIT` in `fn_node`, whose scope
    /// is being left, may be assigned to a variable declared outside the function: a variable that
    /// is visible around the function has the name it is assigned to. Such a function must not be
    /// kept in `clean_local_fns`, since that drops its `OBJECTLIT`s from the candidates, and with
    /// them the variable, which a later run may split.
    fn may_assign_object_to_outer_variable(
        &self,
        t: &mut NodeTraversal<'_>,
        fn_node: NodeId,
    ) -> bool {
        let Some(assigned) = self
            .candidates
            .as_ref()
            .and_then(|names| names.assigned_names.get(&fn_node))
        else {
            return false;
        };
        let scope = t.get_scope();
        let compiler = t.get_compiler();
        scope.get_parent(compiler).is_none_or(|outer| {
            assigned
                .iter()
                .any(|&name| outer.get_var_of_node(compiler, name).is_some())
        })
    }

    /// Rust-only: records enclosing functions, top-level statement, and hoisted-global status of a
    /// scope that splits an object literal.
    fn record_split_location(&mut self, ast: &Ast, scope_root: NodeId) {
        if !self.dry_run {
            self.verify_split_scopes.push(scope_root);
        }
        let mut cur = Some(scope_root);
        let mut saw_fn = false;
        let mut saw_script_stmt = false;
        while let Some(node) = cur {
            if node.is_function(ast) {
                saw_fn = true;
                if self.dry_run {
                    self.split_fns.insert(node);
                }
            }
            let parent = node.get_parent(ast);
            if let Some(p) = parent
                && p.is_script(ast)
            {
                saw_script_stmt = true;
                if self.dry_run {
                    self.split_statements.insert(node);
                }
                if node.is_function(ast) && NodeUtil::is_hoisted_function_declaration(ast, node) {
                    self.has_splitting_global_hoisted = true;
                }
                break;
            }
            cur = parent;
        }
        if !saw_fn {
            self.has_script_level_split = true;
        }
        if !saw_script_stmt {
            self.saw_non_script_split = true;
        }
    }

    /// Rust-only: see `DEBUG_COUNTS`.
    fn print_debug_counts(&self, run: &str) {
        if *DEBUG_COUNTS {
            eprintln!(
                "InlineObjectLiterals {run} run: {} skips deferred a hoisted jump, {} skipped nodes \
                 traversed for verify (order_free={}, global_hoisted={}, cand_fns={})",
                self.deferred_skips,
                self.verified_skips,
                self.order_free,
                self.candidates
                    .as_ref()
                    .map_or(0, |c| c.global_hoisted_names.len()),
                self.candidates
                    .as_ref()
                    .map_or(0, |c| c.candidate_fns.len()),
            );
        }
    }

    // Java: staleVars.add(var) (ScopedName equality; a null Var is never looked up again).
    fn add_stale_var(
        stale_vars: &mut LookupSet<(JsString, NodeId)>,
        compiler: &AbstractCompiler,
        var: Option<VarId>,
    ) {
        if let Some(var) = var {
            stale_vars.insert((var.get_name(compiler), var.get_scope_root(compiler)));
        }
    }

    /// If there are any variable references in the given node tree, skiplist them to prevent the
    /// pass from trying to inline the variable. Any code modifications will have potentially made
    /// the ReferenceCollection invalid.
    // port: InlineObjectLiterals.InliningBehavior#recordStaleVarReferencesInTree
    fn record_stale_var_references_in_tree(
        &mut self,
        compiler: &mut AbstractCompiler,
        root: NodeId,
        scope: ScopeId,
    ) {
        // The visitor only reads the tree; Scope#getVar needs the compiler (lazy implicit vars),
        // so the NAME strings are collected in visit order and looked up in that order.
        let mut names: Vec<JsString> = Vec::new();
        NodeUtil::visit_pre_order_with_predicate(
            compiler,
            root,
            &mut |ast: &mut closure_rhino::node::Ast, node: NodeId| {
                if node.is_name(ast) {
                    names.push(node.get_string(ast));
                }
            },
            &NodeUtil::MATCH_NOT_FUNCTION,
        );
        for name in names {
            let var = scope.get_var(compiler, name);
            Self::add_stale_var(&mut self.stale_vars, compiler, var);
        }
    }

    /// Whether the given variable is forbidden from being inlined.
    // port: InlineObjectLiterals.InliningBehavior#isVarInlineForbidden
    fn is_var_inline_forbidden(&self, compiler: &AbstractCompiler, var: VarId) -> bool {
        // A variable may not be inlined if:
        // 1) The variable is defined in the externs
        // 2) The variable is exported,
        // 3) Don't inline the special RENAME_PROPERTY_FUNCTION_NAME
        // 4) A reference to the variable has been inlined. We're downstream
        //    of the mechanism that creates variable references, so we don't
        //    have a good way to update the reference. Just punt on it.

        // Additionally, exclude global variables for now.

        var.is_global(compiler)
            || var.is_extern(compiler)
            || compiler
                .get_coding_convention()
                .is_exported(&var.get_name(compiler), /* local= */ true)
            || compiler
                .get_coding_convention()
                .is_property_rename_function(compiler, var.get_name_node(compiler).unwrap())
            || self
                .stale_vars
                .contains(&(var.get_name(compiler), var.get_scope_root(compiler)))
    }

    /// Counts the number of direct (full) references to an object. Specifically, we check for
    /// references of the following type:
    ///
    /// ```text
    ///   x;
    ///   x.fn();
    /// ```
    // port: InlineObjectLiterals.InliningBehavior#isInlinableObject
    fn is_inlinable_object(
        &self,
        compiler: &AbstractCompiler,
        reference_info: &ReferenceCollection,
    ) -> bool {
        let refs = &reference_info.references;
        let ast = compiler;
        let mut ret = false;
        let mut valid_properties: LookupSet<&JsString> = LookupSet::default();
        let mut is_well_defined = Tri::UNKNOWN;
        for r in refs {
            let name = r.get_node();
            let parent = r.get_parent(ast);
            let grandparent = r.get_grandparent(ast);

            // Ignore most indirect references, like x.y (but not x.y(),
            // since the function referenced by y might reference 'this').
            //
            if NodeUtil::is_normal_or_opt_chain_get_prop(ast, parent) {
                check_state!(parent.get_first_child(ast) == Some(name));
                if parent.is_opt_chain_get_prop(ast) {
                    // Lazily compute isWellDefined.
                    if is_well_defined == Tri::UNKNOWN {
                        is_well_defined = Tri::for_boolean(reference_info.is_well_defined(ast));
                    }
                    if is_well_defined == Tri::FALSE {
                        // If `a` may still be `undefined` at `a?.x.y`, splitting `a` and demoting
                        // `.y` would throw TypeError instead of short-circuiting to `undefined`.
                        return false;
                    }
                }
                // A call target may be using the object as a 'this' value.
                if NodeUtil::is_invocation_target(ast, parent) {
                    return false;
                }

                // Deleting a property has different semantics from deleting
                // a variable, so deleted properties should not be inlined.
                let grandparent = grandparent.unwrap();
                if grandparent.is_del_prop(ast) {
                    return false;
                }

                // NOTE(nicksantos): This pass's object-splitting algorithm has
                // a blind spot. It assumes that if a property isn't defined on an
                // object, then the value is undefined. This is not true, because
                // Object.prototype can have arbitrary properties on it.
                //
                // We short-circuit this problem by bailing out if we see a reference
                // to a property that isn't defined on the object literal. This
                // isn't a perfect algorithm, but it should catch most cases.
                let prop_name = parent.get_string_ref(ast);
                if !valid_properties.contains(prop_name) {
                    if NodeUtil::is_name_decl_or_simple_assign_lhs(ast, parent, grandparent) {
                        valid_properties.insert(prop_name);
                    } else {
                        return false;
                    }
                }
                continue;
            }

            // Only rewrite VAR declarations or simple assignment statements
            if !Self::is_var_or_assign_expr_lhs(compiler, name) {
                return false;
            }

            // Don't try to handle rewriting VAR/CONST/LET declarations inside for loops.
            // Currently, normalization moves var declarations out of for loop initializers anyway.
            // let/const are more difficult. Declaring each property outside the for loop puts them
            // in an incorrect scope. Declaring them in the loop would initialize them multiple
            // times.
            if NodeUtil::is_name_declaration(ast, Some(parent))
                && NodeUtil::is_any_for(ast, grandparent.unwrap())
            {
                return false;
            }

            let Some(val) = r.get_assigned_value(ast) else {
                // A var with no assignment.
                continue;
            };

            // We're looking for object literal assignments only.
            if !val.is_object_lit(ast) {
                return false;
            }

            // Make sure that the value is not self-referential. IOW,
            // disallow things like x = {b: x.a}.
            //
            // TODO(dimvar): Only exclude unorderable self-referential
            // assignments. i.e. x = {a: x.b, b: x.a} is not orderable,
            // but x = {a: 1, b: x.a} is.
            //
            // Also, ES5 getters/setters aren't handled by this pass.
            let mut child = val.get_first_child(ast);
            while let Some(c) = child {
                match c.get_token(ast) {
                    Token::GETTER_DEF
                    | Token::SETTER_DEF
                    | Token::COMPUTED_PROP
                    | Token::OBJECT_SPREAD => {
                        // ES5 get/set not supported.
                        // Don't inline computed property names
                        // Spread can overwrite any preceding prop if there are matching keys.
                        // TODO(b/126567617): Allow inlining props declared after the SPREAD.
                        return false;
                    }
                    Token::MEMBER_FUNCTION_DEF | Token::STRING_KEY => {}
                    _ => panic!("Unexpected child of OBJECTLIT: {}", c.to_string_tree(ast)),
                }

                valid_properties.insert(c.get_string_ref(ast));

                let child_val = c.get_first_child(ast);
                // Check if childVal is the parent of any of the passed in
                // references, as that is how self-referential assignments
                // will happen.
                for t in refs {
                    let mut ref_node = t.get_parent(ast);
                    while !NodeUtil::is_statement_block(ast, ref_node) {
                        if Some(ref_node) == child_val {
                            // There's a self-referential assignment
                            return false;
                        }
                        ref_node = ref_node.get_parent(ast).unwrap();
                    }
                }
                child = c.get_next(ast);
            }

            // We have found an acceptable object literal assignment. As
            // long as there are no other assignments that mess things up,
            // we can inline.
            ret = true;
        }
        ret
    }

    // port: InlineObjectLiterals.InliningBehavior#isVarOrAssignExprLhs
    fn is_var_or_assign_expr_lhs(compiler: &AbstractCompiler, n: NodeId) -> bool {
        Self::is_var_or_assign_expr_lhs_ast(compiler, n)
    }

    #[inline]
    fn is_var_or_assign_expr_lhs_ast(ast: &Ast, n: NodeId) -> bool {
        let parent = n.get_parent(ast).unwrap();
        NodeUtil::is_name_declaration(ast, Some(parent))
            || (parent.is_assign(ast)
                && parent.get_first_child(ast) == Some(n)
                && parent.get_parent(ast).unwrap().is_expr_result(ast))
    }

    /// Computes a list of ever-referenced keys in the object being inlined, and returns a mapping
    /// of key name -> generated variable name.
    // port: InlineObjectLiterals.InliningBehavior#computeVarList
    fn compute_var_list(
        &self,
        compiler: &AbstractCompiler,
        reference_info: &ReferenceCollection,
    ) -> IndexMap<JsString, JsString> {
        let ast = compiler;
        let mut varmap: IndexMap<JsString, JsString> = IndexMap::<_, _>::default();

        for r in &reference_info.references {
            if r.is_lvalue(ast) || r.is_initializing_declaration(ast) {
                if let Some(val) = r.get_assigned_value(ast) {
                    check_state!(val.is_object_lit(ast), "%s", val.to_string(ast));
                    let mut child = val.get_first_child(ast);
                    while let Some(c) = child {
                        let varname = c.get_string(ast);
                        if varmap.contains_key(&varname) {
                            child = c.get_next(ast);
                            continue;
                        }
                        let mut var = varname.clone();
                        if !TokenStream::is_js_identifier(&varname) {
                            var = JsString::from(InlineObjectLiterals::STRING_KEY_IDENTIFIER);
                        }
                        var = JsString::from(InlineObjectLiterals::VAR_PREFIX)
                            .concat(&var)
                            .concat(&JsString::from("_"))
                            .concat(&JsString::from((self.safe_name_id_supplier)()));
                        varmap.insert(varname, var);
                        child = c.get_next(ast);
                    }
                }
            } else if NodeUtil::is_name_declaration(ast, Some(r.get_parent(ast))) {
                // This is the var. There is no value.
            } else {
                let getprop = r.get_parent(ast);
                check_state!(
                    NodeUtil::is_normal_or_opt_chain_get_prop(ast, getprop),
                    "%s",
                    getprop.to_string(ast)
                );

                // The key being looked up in the original map.
                let varname = getprop.get_string(ast);
                if varmap.contains_key(&varname) {
                    continue;
                }

                let var = JsString::from(InlineObjectLiterals::VAR_PREFIX)
                    .concat(&varname)
                    .concat(&JsString::from("_"))
                    .concat(&JsString::from((self.safe_name_id_supplier)()));
                varmap.insert(varname, var);
            }
        }

        varmap
    }

    /// Populates a map of key names -> initial assigned values. The object literal these are being
    /// pulled from is invalidated as a result.
    // port: InlineObjectLiterals.InliningBehavior#fillInitialValues
    fn fill_initial_values(
        compiler: &mut AbstractCompiler,
        init: &Reference,
        initvals: &mut IndexMap<JsString, Option<NodeId>>,
    ) {
        let object = init.get_assigned_value(compiler).unwrap();
        check_state!(
            object.is_object_lit(compiler),
            "%s",
            object.to_string(compiler)
        );
        let mut key = object.get_first_child(compiler);
        while let Some(k) = key {
            let name = k.get_string(compiler);
            let value = k.remove_first_child(compiler);
            initvals.insert(name, value);
            key = k.get_next(compiler);
        }
    }

    /// Replaces an assignment like x = {...} with t1=a,t2=b,t3=c,true. Note that the resulting
    /// expression will always evaluate to true, as would the x = {...} expression.
    // port: InlineObjectLiterals.InliningBehavior#replaceAssignmentExpression
    fn replace_assignment_expression(
        &mut self,
        compiler: &mut AbstractCompiler,
        v: VarId,
        r: &Reference,
        varmap: &IndexMap<JsString, JsString>,
    ) {
        // Compute all of the assignments necessary
        let mut nodes: Vec<NodeId> = Vec::new();
        let val = r.get_assigned_value(compiler).unwrap();
        let scope = v.get_scope(compiler);
        self.record_stale_var_references_in_tree(compiler, val, scope);
        check_state!(val.is_object_lit(compiler), "%s", val.to_string(compiler));
        let mut all: IndexSet<JsString> = varmap.keys().cloned().collect();
        let mut key = val.get_first_child(compiler);
        while let Some(k) = key {
            let var = k.get_string(compiler);
            let value = k.remove_first_child(compiler).unwrap();
            // TODO(user): Copy type information.
            let name = IR::name(compiler, varmap[&var].clone());
            nodes.push(IR::assign(compiler, name, value));
            all.shift_remove(&var);
            key = k.get_next(compiler);
        }

        // TODO(user): Better source information.
        for var in &all {
            let name = IR::name(compiler, varmap[var].clone());
            let undefined = NodeUtil::new_undefined_node(compiler, None);
            nodes.push(IR::assign(compiler, name, undefined));
        }

        let replacement;
        if nodes.is_empty() {
            replacement = IR::true_node(compiler);
        } else {
            // All assignments evaluate to true, so make sure that the
            // expr statement evaluates to true in case it matters.
            nodes.push(IR::true_node(compiler));

            // Join these using COMMA.  A COMMA node must have 2 children, so we
            // create a tree. In the tree the first child be the COMMA to match
            // the parser, otherwise tree equality tests fail.
            nodes.reverse();
            replacement = compiler.new_node(Token::COMMA);
            let mut cur = replacement;
            let mut i = 0;
            while i < nodes.len() - 2 {
                cur.add_child_to_front(compiler, nodes[i]);
                let t = compiler.new_node(Token::COMMA);
                cur.add_child_to_front(compiler, t);
                cur = t;
                i += 1;
            }
            cur.add_child_to_front(compiler, nodes[i]);
            cur.add_child_to_front(compiler, nodes[i + 1]);
        }

        let replace = r.get_parent(compiler);
        replacement.srcref_tree_if_missing(compiler, replace);

        if NodeUtil::is_name_declaration(compiler, Some(replace)) {
            let expr = NodeUtil::new_expr(compiler, replacement);
            replace.replace_with(compiler, expr);
        } else {
            replace.replace_with(compiler, replacement);
        }
    }

    /// Splits up the object literal into individual variables, and updates all uses.
    // port: InlineObjectLiterals.InliningBehavior#splitObject
    fn split_object(
        &mut self,
        compiler: &mut AbstractCompiler,
        v: VarId,
        init: Option<&Reference>,
        reference_info: &ReferenceCollection,
    ) {
        // First figure out the FULL set of possible keys, so that they
        // can all be properly set as necessary.
        let varmap = self.compute_var_list(compiler, reference_info);

        let mut initvals: IndexMap<JsString, Option<NodeId>> = IndexMap::<_, _>::default();
        // Figure out the top-level of the var assign node. If it's a plain
        // ASSIGN, then there's an EXPR_STATEMENT above it, if it's a
        // VAR then it should be directly replaced.
        let mut vnode;
        let is_block_scoped = v.is_let(compiler) || v.is_const(compiler);
        let defined = reference_info.is_well_defined(compiler)
            && NodeUtil::is_name_declaration(compiler, Some(init.unwrap().get_parent(compiler)));
        if defined {
            let init = init.unwrap();
            vnode = init.get_parent(compiler);
            Self::fill_initial_values(compiler, init, &mut initvals);
        } else if is_block_scoped {
            // Find the beginning of the current scope.
            let scope_root = v.get_scope(compiler).get_root_node(compiler);
            // Assuming scopeRoot is a BLOCK, then we want to insert at the top of the block,
            // before the first statement.
            vnode = scope_root.get_first_child(compiler).unwrap();
            // Some scope-creating nodes might not be BLOCK nodes
            if !NodeUtil::is_statement(compiler, vnode)
                && NodeUtil::is_statement(compiler, scope_root)
            {
                vnode = scope_root;
            } else if scope_root.is_switch_body(compiler) {
                vnode = scope_root.get_parent(compiler).unwrap();
            }
        } else {
            // Find the beginning of the function body / script.
            vnode = v
                .get_scope(compiler)
                .get_closest_hoist_scope(compiler)
                .unwrap()
                .get_root_node(compiler)
                .get_first_child(compiler)
                .unwrap();
        }

        check_state!(
            NodeUtil::is_statement(compiler, vnode),
            "%s",
            vnode.to_string(compiler)
        );

        if is_block_scoped && !varmap.is_empty() {
            let script = NodeUtil::get_enclosing_script(compiler, vnode);
            if let Some(script) = script {
                NodeUtil::add_feature_to_script(compiler, script, Feature::LET_DECLARATIONS);
            }
        }

        for (key, value) in &varmap {
            let val = initvals.get(key).copied().flatten();
            let lhs = IR::name(compiler, value.clone());
            let declaration_type = if is_block_scoped {
                Token::LET
            } else {
                Token::VAR
            };
            let new_var_node;
            match val {
                None => {
                    new_var_node = IR::declaration(compiler, lhs, declaration_type);
                    new_var_node.srcref_tree_if_missing(compiler, vnode);
                }
                Some(val) => {
                    new_var_node = IR::declaration_with_value(compiler, lhs, val, declaration_type);
                    new_var_node.srcref_tree_if_missing(compiler, val);
                    let scope = v.get_scope(compiler);
                    self.record_stale_var_references_in_tree(compiler, val, scope);
                }
            }
            new_var_node.insert_before(compiler, vnode);
            compiler.report_change_to_enclosing_scope(vnode);
        }

        if defined {
            let vnode_parent = vnode.get_parent(compiler).unwrap();
            compiler.report_change_to_enclosing_scope(vnode_parent);
            vnode.detach(compiler);
        }

        for r in &reference_info.references {
            // The init/decl have already been converted.
            if defined && init.is_some_and(|init| std::ptr::eq(r, init)) {
                continue;
            }
            compiler.report_change_to_enclosing_scope(r.get_node());

            if r.is_lvalue(compiler) {
                // Assignments have to be handled specially, since they
                // expand out into multiple assignments.
                self.replace_assignment_expression(compiler, v, r, &varmap);
            } else if NodeUtil::is_name_declaration(compiler, Some(r.get_parent(compiler))) {
                // The old variable declaration. It didn't have a
                // value. Remove it entirely as it should now be unused.
                r.get_parent(compiler).detach(compiler);
            } else {
                // Make sure that the reference is a GETPROP as we expect it to be.
                let getprop = r.get_parent(compiler);
                check_state!(
                    NodeUtil::is_normal_or_opt_chain_get_prop(compiler, getprop),
                    "%s",
                    getprop.to_string(compiler)
                );

                // The key being looked up in the original map.
                let var = getprop.get_string(compiler);

                // If the variable hasn't already been declared, add an empty
                // declaration near all the other declarations.
                check_state!(varmap.contains_key(&var));

                // Replace the GETPROP node with a NAME.
                let replacement = IR::name(compiler, varmap[&var].clone());
                replacement.srcref_if_missing(compiler, getprop);
                NodeUtil::replace_with_and_repair_opt_chain(compiler, getprop, replacement);
            }
        }
    }
}

#[cfg(test)]
mod candidate_tests {
    use super::*;
    use crate::abstract_compiler::LifeCycleStage;
    use crate::compiler::Compiler;
    use crate::compiler_options::CompilerOptions;

    #[test]
    fn indexed_names_follow_attachment_token_changes_and_sibling_roots() {
        let mut compiler = AbstractCompiler::new();
        let ast = &mut compiler.ast;
        let externs = ast.new_node(Token::ROOT);
        let root = ast.new_node(Token::ROOT);
        let sibling = ast.new_node(Token::SCRIPT);
        let scope_root = ast.new_node_with_children3(Token::ROOT, externs, root, sibling);
        let value = ast.new_node(Token::EMPTY);
        let name = ast.new_string_with_token(Token::NAME, "object");
        name.add_child_to_back(ast, value);
        sibling.add_child_to_back(ast, name);
        let function_name = ast.new_string_with_token(Token::NAME, "hoisted");
        let function = ast.new_node_with_child(Token::FUNCTION, function_name);

        let detached_name = ast.new_string_with_token(Token::NAME, "detached");
        let detached_value = ast.new_node_with_child(Token::OBJECTLIT, detached_name);
        detached_name.add_child_to_back(ast, detached_value);

        let collect = |c: &mut AbstractCompiler| {
            CandidateNames::collect(c, externs, root, false, true).unwrap()
        };
        assert!(collect(&mut compiler).assigned_objects.is_empty());
        compiler
            .ast
            .with_token_candidates(&[Token::CALL], |_, _| ());
        value.set_token(&mut compiler.ast, Token::OBJECTLIT);
        sibling.add_child_to_back(&mut compiler.ast, function);
        let names = collect(&mut compiler);
        assert!(names.assigned_objects.contains(&JsString::from("object")));
        assert!(names.to_resolve.contains(&JsString::from("hoisted")));
        assert!(!CandidateNames::is_in_scanned_tree(
            &compiler.ast,
            value,
            scope_root,
            Some(sibling)
        ));

        name.detach(&mut compiler.ast);
        function.set_token(&mut compiler.ast, Token::BLOCK);
        let names = collect(&mut compiler);
        assert!(names.assigned_objects.is_empty());
        assert!(!names.to_resolve.contains(&JsString::from("hoisted")));
    }

    fn normalized_roots(compiler: &mut Compiler, js: &str) -> (NodeId, NodeId) {
        compiler.init_options(CompilerOptions::new());
        let externs_script = compiler.parse_test_code("function use(x) {}");
        let js_script = compiler.parse_test_code(js);
        let externs = IR::root(compiler, &[externs_script]);
        let root = IR::root(compiler, &[js_script]);
        let _scope_root = IR::root(compiler, &[externs, root]);
        compiler.set_life_cycle_stage(LifeCycleStage::NORMALIZED);
        (externs, root)
    }

    fn run_iol_with_ids(js: &str) -> String {
        let mut compiler = Compiler::new();
        let (externs, root) = normalized_roots(&mut compiler, js);
        let mut pass = InlineObjectLiterals::new(compiler.get_unique_name_id_supplier());
        CompilerPass::process(&mut pass, &mut compiler, externs, root);
        compiler.to_source_for_node(root)
    }

    #[test]
    fn object_assigned_to_a_hoisted_function_is_not_split() {
        // The name of the declaration of `n` is a reference that forbids the split. The traversal
        // jumps to `n` at its first reference; the ones after it must not be judged alone.
        for (read, rest) in [
            ("use(n.b);", ""),
            ("use(function() { return n; });", ", o"),
            ("", ""),
        ] {
            let js = format!(
                "function f() {{ var o = {{a: 1}}; use(o); \
                 use(function() {{ function n() {{}} n = {{b: 2}}; {read} }}{rest}); }} f();"
            );
            let out = run_iol_with_ids(&js);
            assert!(
                out.contains("n={b:2}") && !out.contains("JSCompiler_object_inline"),
                "unexpected split: {out}"
            );
        }
    }

    #[test]
    fn object_assigned_to_an_outer_variable_is_split_in_a_later_run() {
        // The dead read of `m` prevents the split in the first run. The nested function assigns an
        // object to `m`, whether its body is traversed or replayed, so it is not kept as clean.
        let mut compiler = Compiler::new();
        let (externs, root) = normalized_roots(
            &mut compiler,
            "function f() { var m; use(m); use(function() { m = {x: 1}; }); use(m.x); } f();",
        );
        let run = |compiler: &mut Compiler| {
            let mut pass = InlineObjectLiterals::new(compiler.get_unique_name_id_supplier());
            CompilerPass::process(&mut pass, compiler, externs, root);
            compiler.to_source_for_node(root)
        };
        assert!(run(&mut compiler).contains("m={x:1}"));
        // Another run without a change has the reference sites of the body.
        assert!(run(&mut compiler).contains("m={x:1}"));
        let body = root
            .get_first_child(&compiler)
            .and_then(|script| script.get_first_child(&compiler))
            .and_then(|function| function.get_last_child(&compiler))
            .unwrap();
        let dead_read = body.get_second_child(&compiler).unwrap();
        compiler.report_change_to_enclosing_scope(dead_read);
        dead_read.detach(&mut compiler.ast);
        let out = run(&mut compiler);
        assert!(
            out.contains("JSCompiler_object_inline_x_0") && !out.contains("m={x:1}"),
            "expected m to be split: {out}"
        );
    }

    #[test]
    fn narrowed_global_hoisted_preserves_jump_through_later_clean_hoisted_fn() {
        // `laterRelay` is a clean global hoisted function declared AFTER both `splitA` and
        // `splitB`. When statement 0 jumps forward to `laterRelay`, `splitA` and `splitB` are
        // still pending and must split BEFORE the middle IIFE's `midProp`.
        let js = "laterRelay();\n\
                  (function() { var m = {midProp: 1}; use(m.midProp); })();\n\
                  function splitA() { var a = {aProp: 1}; use(a.aProp); }\n\
                  function splitB() { var b = {bProp: 2}; use(b.bProp); }\n\
                  function laterRelay() { splitA(); splitB(); }\n";
        let out = run_iol_with_ids(js);
        assert!(
            out.contains("JSCompiler_object_inline_aProp_0")
                && out.contains("JSCompiler_object_inline_bProp_1")
                && out.contains("JSCompiler_object_inline_midProp_2"),
            "unexpected split ID order: {out}"
        );

        // Also assert directly that `compute_non_deferrable_global_hoisted` never puts
        // `laterRelay` (a global hoisted function in `R`) into `prechecked_clean_stmts`.
        use crate::compiler::Compiler;
        use crate::compiler_options::CompilerOptions;
        let mut compiler = Compiler::new();
        compiler.init_options(CompilerOptions::new());
        let externs_script = compiler.parse_test_code("function use(x) {}");
        let js_script = compiler.parse_test_code(js);
        let externs = IR::root(&mut compiler, &[externs_script]);
        let root = IR::root(&mut compiler, &[js_script]);
        let _scope_root = IR::root(&mut compiler, &[externs, root]);
        let stmts: Vec<NodeId> = {
            let mut v = Vec::new();
            let mut c = js_script.get_first_child(&compiler.ast);
            while let Some(n) = c {
                v.push(n);
                c = n.get_next(&compiler.ast);
            }
            v
        };
        let reach = compute_non_deferrable_global_hoisted(
            &mut compiler,
            externs,
            root,
            &[stmts[2], stmts[3]],
        );
        match reach {
            Some(GlobalHoistedReachability::Narrowed {
                non_deferrable_names,
                prechecked_clean_stmts,
            }) => {
                assert!(non_deferrable_names.contains(&JsString::from("laterRelay")));
                assert!(!prechecked_clean_stmts.contains(&stmts[0]));
                assert!(!prechecked_clean_stmts.contains(&stmts[4]));
            }
            _ => panic!("expected Narrowed reachability"),
        }
    }

    #[test]
    fn narrowed_global_hoisted_detects_forward_ref_in_var_initializer() {
        // Forward reference to `laterRelay` lives inside the initializer child of `NAME trigger`
        // under a top-level `VAR` statement. `compute_non_deferrable_global_hoisted` must descend
        // into `Token::NAME` children rather than returning `OrderFree`.
        let js = "var trigger = laterRelay();\n\
                  (function() { var m = {midProp: 1}; use(m.midProp); })();\n\
                  function splitA() { var a = {aProp: 1}; use(a.aProp); }\n\
                  function splitB() { var b = {bProp: 2}; use(b.bProp); }\n\
                  function laterRelay() { splitA(); splitB(); }\n";
        let out = run_iol_with_ids(js);
        assert!(
            out.contains("JSCompiler_object_inline_aProp_0")
                && out.contains("JSCompiler_object_inline_bProp_1")
                && out.contains("JSCompiler_object_inline_midProp_2"),
            "unexpected split ID order: {out}"
        );

        use crate::compiler::Compiler;
        use crate::compiler_options::CompilerOptions;
        let mut compiler = Compiler::new();
        compiler.init_options(CompilerOptions::new());
        let externs_script = compiler.parse_test_code("function use(x) {}");
        let js_script = compiler.parse_test_code(js);
        let externs = IR::root(&mut compiler, &[externs_script]);
        let root = IR::root(&mut compiler, &[js_script]);
        let _scope_root = IR::root(&mut compiler, &[externs, root]);
        let stmts: Vec<NodeId> = {
            let mut v = Vec::new();
            let mut c = js_script.get_first_child(&compiler.ast);
            while let Some(n) = c {
                v.push(n);
                c = n.get_next(&compiler.ast);
            }
            v
        };
        let reach = compute_non_deferrable_global_hoisted(
            &mut compiler,
            externs,
            root,
            &[stmts[2], stmts[3]],
        );
        match reach {
            Some(GlobalHoistedReachability::Narrowed {
                prechecked_clean_stmts,
                ..
            }) => {
                assert!(!prechecked_clean_stmts.contains(&stmts[0]));
            }
            _ => panic!("expected Narrowed reachability for var-init forward ref"),
        }
    }

    #[test]
    fn splits_object_literals_in_all_block_and_catch_scopes() {
        // `catch` block with `const`, `let` declaration, `let` deferred assignment, nested
        // closure capturing `const` in `catch`, and `var` inside `catch` inside a function.
        let catch_const = run_iol_with_ids(
            "try { 0; } catch (err) { const o = {a: 1, b: err <<= 0}; use(o.a); }",
        );
        assert!(
            catch_const.contains("JSCompiler_object_inline_a_0")
                && !catch_const.contains("const o="),
            "expected catch const object literal to split: {catch_const}"
        );

        let catch_let =
            run_iol_with_ids("try { 0; } catch (err) { let o = {a: 1, b: 2}; use(o.a, o.b); }");
        assert!(
            catch_let.contains("JSCompiler_object_inline_a_0")
                && catch_let.contains("JSCompiler_object_inline_b_1"),
            "expected catch let object literal to split: {catch_let}"
        );

        let catch_inner_let_assign = run_iol_with_ids(
            "try { 0; } catch (err) { { let o; o = {a: 1, b: 2}; use(o.a, o.b); } }",
        );
        assert!(
            catch_inner_let_assign.contains("JSCompiler_object_inline_a_0")
                && catch_inner_let_assign.contains("JSCompiler_object_inline_b_1"),
            "expected inner-block let-assigned object literal in catch to split: {catch_inner_let_assign}"
        );

        let catch_nested_fn = run_iol_with_ids(
            "try { 0; } catch (err) { const o = {a: 1}; (function() { use(o.a); })(); }",
        );
        assert!(
            catch_nested_fn.contains("JSCompiler_object_inline_a_0"),
            "expected catch const object literal used in inner fn to split: {catch_nested_fn}"
        );

        let catch_var_in_fn = run_iol_with_ids(
            "function f() { try { 0; } catch (err) { var o = {a: 1}; use(o.a); } } f();",
        );
        assert!(
            catch_var_in_fn.contains("JSCompiler_object_inline_a_0"),
            "expected var inside catch inside fn to split: {catch_var_in_fn}"
        );

        // `try` / `catch` / `finally` all at script level.
        let try_catch_finally = run_iol_with_ids(
            "try { const t = {a: 1}; use(t.a); } \
             catch (e) { let c = {b: 2}; use(c.b); } \
             finally { const f = {d: 3}; use(f.d); }",
        );
        assert!(
            try_catch_finally.contains("JSCompiler_object_inline_a_0")
                && try_catch_finally.contains("JSCompiler_object_inline_b_1")
                && try_catch_finally.contains("JSCompiler_object_inline_d_2"),
            "expected try/catch/finally block objects to split: {try_catch_finally}"
        );

        // `switch` case (`SWITCH_BODY` scope) and nested block inside `case`.
        let switch_case = run_iol_with_ids(
            "switch (x) { \
               case 1: const o1 = {a: 1}; use(o1.a); break; \
               default: { let o2 = {b: 2}; use(o2.b); } \
             }",
        );
        assert!(
            switch_case.contains("JSCompiler_object_inline_b_0")
                && switch_case.contains("JSCompiler_object_inline_a_1"),
            "expected switch case object literals to split: {switch_case}"
        );

        // `class` static initialization block (`static {}`) with both `const` and `var`.
        let static_block = run_iol_with_ids(
            "class C { static { const o1 = {a: 1}; var o2 = {b: 2}; use(o1.a, o2.b); } }",
        );
        assert!(
            static_block.contains("JSCompiler_object_inline_a_0")
                && static_block.contains("JSCompiler_object_inline_b_1"),
            "expected class static block object literals to split: {static_block}"
        );

        // Script-level bare block `{ ... }` and `for` loop body block.
        let bare_and_for = run_iol_with_ids(
            "{ const o1 = {a: 1}; use(o1.a); }\n\
             for (let i = 0; i < 1; i++) { let o2 = {b: 2}; use(o2.b); }",
        );
        assert!(
            bare_and_for.contains("JSCompiler_object_inline_a_0")
                && bare_and_for.contains("JSCompiler_object_inline_b_1"),
            "expected bare block and for-body object literals to split: {bare_and_for}"
        );
    }
}
