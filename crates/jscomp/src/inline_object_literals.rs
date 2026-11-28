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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 143e31c:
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
    syntactic_scope_cache::{DeepFunctionStamp, SyntacticScopeCache},
    syntactic_scope_creator::SyntacticScopeCreator,
    var::VarId,
};
use closure_parsing::parser::feature_set::Feature;
use closure_rhino::fast_hash::{IndexMap, IndexSet};
use closure_rhino::{
    check_state,
    ir::IR,
    js_string::JsString,
    node::{Ast, NodeId},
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

/// Rust-only (performance divergence): cross-round cache of unchanged top-level functions known
/// to perform no object-literal splitting in `InlineObjectLiterals`: functions declared in the
/// global scope and, unless `CLOSURE_RS_IOL_CLASS_MEMBERS=off`, functions declared in a class scope
/// of a class at the top level (member functions; `in_global_class_scope`). The pass splits only
/// local variables: what a skipped function would add are references to variables declared
/// outside it, which are global (never split) or the inner name of a class expression, whose
/// declaration (the class's NAME, a reference the traversal of the class always records) is no
/// declaration or assignment an object can be split from (`isInlinableObject` refuses it whatever
/// the other references are). A split elsewhere marks as stale only variables referenced outside
/// functions in the tree it moves, never a variable of a skipped function. The skip itself is the
/// `ReferenceCollector`'s, which keeps the order of the jumps to hoisted functions.
#[derive(Default)]
pub(crate) struct InlineObjectLiteralsCleanCache {
    pub(crate) clean_fns: IndexMap<NodeId, DeepFunctionStamp>,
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

/// The pass can split a binding only if some declaration or assignment supplies an OBJECTLIT.
/// Keep every binding of those spellings, plus hoisted function declaration names so
/// `ReferenceCollector` still performs hoisted jumps in exact reference order.
#[derive(Default)]
struct CandidateNames {
    assigned_objects: IndexSet<JsString>,
    to_resolve: IndexSet<JsString>,
    /// Rust-only (performance divergence): the spellings a dry run resolves (see
    /// `InlineObjectLiterals::process`): `assigned_objects` and the names of the hoisted functions
    /// not declared directly in a script. A dry run does not jump to a hoisted global function, so
    /// it need not resolve their names.
    dry_run_names: IndexSet<JsString>,
    /// Rust-only (performance divergence): all `FUNCTION` nodes that contain (directly or in a
    /// nested function) at least one candidate `OBJECTLIT` assignment. A `FUNCTION` absent from
    /// this set cannot declare any inlinable object variable.
    candidate_fns: IndexSet<NodeId>,
    has_script_level_object_lit: bool,
    /// Rust-only (performance divergence): the top-level statements of scripts (the children of
    /// a SCRIPT) that hold a candidate `OBJECTLIT` assignment. A variable the pass can split is
    /// declared in the scope of such an assignment: in a function around it (a candidate
    /// function) or, outside functions, in a block in the same statement (a `let` or `const` of a
    /// script is a global variable, which the pass never splits). So the traversal of any other
    /// statement makes no scope exit split anything (`isInlinableObject` needs an object literal
    /// assigned to the variable), and splits in other statements change only their own scopes.
    candidate_statements: IndexSet<NodeId>,
}

impl CandidateNames {
    fn collect(compiler: &mut AbstractCompiler, externs: NodeId, root: NodeId) -> Option<Self> {
        // The global scope scans this common parent. A reference can jump to a hoisted
        // function in a sibling of either traversal root. Leave invalid roots to NodeTraversal.
        let scope_root = externs.get_parent(compiler)?;
        if root.get_parent(compiler) != Some(scope_root) {
            return None;
        }
        let excluded = ExternsReferenceSummary::can_skip(compiler, externs).then_some(externs);
        let mut names = compiler.with_token_candidates(
            &[Token::OBJECTLIT, Token::FUNCTION],
            |ast, candidates| {
                let mut names = Self::default();
                let mut enclosing_fns = Vec::new();
                for &node in candidates {
                    // Postings can include detached nodes and nodes whose token changed.
                    match node.get_token(ast) {
                        Token::OBJECTLIT => {
                            let Some(parent) = node.get_parent(ast) else {
                                continue;
                            };
                            let lhs = if parent.is_assign(ast) {
                                parent.get_first_child(ast)
                            } else {
                                Some(parent)
                            };
                            let Some(lhs) = lhs.filter(|n| n.is_name(ast) || n.is_import_star(ast))
                            else {
                                continue;
                            };
                            enclosing_fns.clear();
                            let mut statement = None;
                            if !Self::collect_enclosing_fns_in_scanned_tree(
                                ast,
                                node,
                                scope_root,
                                excluded,
                                &mut enclosing_fns,
                                &mut statement,
                            ) {
                                continue;
                            }
                            if let Some(statement) = statement {
                                names.candidate_statements.insert(statement);
                            }
                            if enclosing_fns.is_empty() {
                                names.has_script_level_object_lit = true;
                            } else {
                                for &fn_node in &enclosing_fns {
                                    if !names.candidate_fns.insert(fn_node) {
                                        break;
                                    }
                                }
                            }
                            if !lhs
                                .string_payload(ast)
                                .is_some_and(|name| names.assigned_objects.contains(name))
                            {
                                names.assigned_objects.insert(lhs.get_string(ast));
                            }
                        }
                        Token::FUNCTION => {
                            // In a detached subtree the parent of a function may have no parent
                            // of its own, which `is_hoisted_function_declaration` relies on.
                            if node
                                .get_parent(ast)
                                .and_then(|parent| parent.get_parent(ast))
                                .is_none()
                                || !NodeUtil::is_hoisted_function_declaration(ast, node)
                            {
                                continue;
                            }
                            let Some(name) = node.get_first_child(ast).filter(|n| n.is_name(ast))
                            else {
                                continue;
                            };
                            if name.string_payload(ast).is_some_and(JsString::is_empty) {
                                continue;
                            }
                            let in_script = node.get_parent(ast).is_some_and(|p| p.is_script(ast));
                            if name.string_payload(ast).is_some_and(|s| {
                                names.to_resolve.contains(s)
                                    && (in_script || names.dry_run_names.contains(s))
                            }) {
                                continue;
                            }
                            if Self::is_in_scanned_tree(ast, node, scope_root, excluded) {
                                if !in_script {
                                    names.dry_run_names.insert(name.get_string(ast));
                                }
                                names.to_resolve.insert(name.get_string(ast));
                            }
                        }
                        _ => continue,
                    }
                }
                names
            },
        );
        names
            .to_resolve
            .extend(names.assigned_objects.iter().cloned());
        names
            .dry_run_names
            .extend(names.assigned_objects.iter().cloned());
        Some(names)
    }

    /// Collects all enclosing `FUNCTION` nodes of `node` (innermost first) if `node` lies in the
    /// scanned tree below `scope_root` (excluding `excluded`).
    /// Also sets `statement` to the top-level statement (the child of a SCRIPT) `node` is in.
    fn collect_enclosing_fns_in_scanned_tree(
        ast: &Ast,
        mut node: NodeId,
        scope_root: NodeId,
        excluded: Option<NodeId>,
        out: &mut Vec<NodeId>,
        statement: &mut Option<NodeId>,
    ) -> bool {
        // Arena postings include unreachable nodes. An unrelated cyclic parent chain
        // cannot belong to the scanned tree.
        for _ in 0..ast.node_count() {
            if Some(node) == excluded {
                return false;
            }
            if node.is_function(ast) {
                out.push(node);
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

    fn enclosing_function(ast: &Ast, mut node: NodeId) -> Option<NodeId> {
        loop {
            if node.is_function(ast) {
                return Some(node);
            }
            if node.is_script(ast) || node.is_root(ast) {
                return None;
            }
            node = node.get_parent(ast)?;
        }
    }

    /// Splitting a property can introduce an object initializer or turn a property assignment
    /// into a name assignment. Every new target has VAR_PREFIX. Include existing references
    /// to those spellings even before the scope-exit callback that creates the assignment.
    fn generated(name: &JsString) -> bool {
        name.starts_with(InlineObjectLiterals::VAR_PREFIX)
    }
}

impl CompilerPass for InlineObjectLiterals {
    // port: InlineObjectLiterals#process
    fn process(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, root: NodeId) {
        check_state!(compiler.get_life_cycle_stage().is_normalized());
        let candidates = CandidateNames::collect(compiler, externs, root);
        if candidates
            .as_ref()
            .is_some_and(|names| names.assigned_objects.is_empty())
        {
            return;
        }
        let use_cache =
            *INLINE_OBJ_CACHE_ENABLED && compiler.get_coding_convention().export_tests_are_pure();
        if !use_cache {
            compiler
                .inline_object_literals_clean_cache
                .clean_fns
                .clear();
        }
        let mut candidates = candidates;
        // Rust-only (performance divergence): the pass splits only local variables, and whether
        // it splits one depends on the references inside the function that declares it, so as
        // long as it splits nothing, the order in which it looks at functions does not matter.
        // A dry run that changes nothing looks at every function that is not cached clean
        // (`InlineObjectLiteralsCleanCache`), whatever it references, and when it finds nothing
        // to split, neither would the pass: the pass would find the first split in some function,
        // with the tree unchanged up to then, and the dry run looks at that function the same way
        // or knows it clean. Only when the dry run finds something to split does the pass run
        // (in Java's order, which decides the generated names). Before any function is kept
        // clean (the first run) the dry run would look at every function the pass looks at, so it
        // saves nothing when it finds nothing and doubles the work when it finds a split: the
        // pass runs at once then (the dry run changes nothing either way).
        let dry_run_mode = *DRY_RUN_MODE;
        let mut dry_run_found_split = true;
        if use_cache
            && dry_run_mode != DryRunMode::Off
            && (dry_run_mode == DryRunMode::Verify
                || !compiler
                    .inline_object_literals_clean_cache
                    .clean_fns
                    .is_empty())
        {
            let behavior = self.behavior(candidates, use_cache, true);
            let mut scope_creator = SyntacticScopeCreator::new();
            let mut callback = ReferenceCollector::new(compiler, behavior, &mut scope_creator);
            callback.reuse_reference_sites();
            callback.skip_externs_when_unread();
            callback.order_free_global_functions();
            CompilerPass::process(&mut callback, compiler, externs, root);
            let behavior = callback.into_behavior();
            behavior.print_debug_counts("dry");
            dry_run_found_split = behavior.found_split;
            if !dry_run_found_split && dry_run_mode == DryRunMode::On {
                return;
            }
            candidates = behavior.candidates;
            // The dry run changed no scope it received.
            compiler.start_scope_handout_round();
        }
        let behavior = self.behavior(candidates, use_cache, false);
        let mut scope_creator = SyntacticScopeCreator::new();
        let mut callback = ReferenceCollector::new(compiler, behavior, &mut scope_creator);
        // Rust-only (performance divergence): vars declared in the externs are never inlined.
        callback.reuse_reference_sites();
        callback.skip_externs_when_unread();
        CompilerPass::process(&mut callback, compiler, externs, root);
        let behavior = callback.into_behavior();
        behavior.print_debug_counts("full");
        assert!(
            dry_run_found_split || !behavior.found_split,
            "InlineObjectLiterals split an object after a dry run found nothing to split"
        );
    }
}

impl InlineObjectLiterals {
    fn behavior(
        &self,
        candidates: Option<CandidateNames>,
        use_cache: bool,
        dry_run: bool,
    ) -> InliningBehavior {
        InliningBehavior {
            candidates,
            use_cache,
            dry_run,
            found_split: false,
            referenced_scopes: IndexSet::default(),
            safe_name_id_supplier: self.safe_name_id_supplier.clone(),
            stale_vars: IndexSet::<_>::default(),
            last_scope_enclosing_fn: None,
            global_fn_stack: Vec::new(),
            verify_regions: Vec::new(),
            deferred_skips: 0,
            verified_skips: 0,
        }
    }
}

/// Builds up information about nodes in each scope. When exiting the scope, inspects all variables
/// in that scope, and inlines any that we can.
// port: InlineObjectLiterals.InliningBehavior
struct InliningBehavior {
    candidates: Option<CandidateNames>,
    use_cache: bool,
    /// Rust-only (performance divergence): look for an object to split without splitting it
    /// (see `InlineObjectLiterals::process`).
    dry_run: bool,
    /// Whether an object was split (or, in a dry run, found splittable).
    found_split: bool,
    referenced_scopes: IndexSet<NodeId>,
    // Java: the outer class's safeNameIdSupplier, read by this inner class.
    safe_name_id_supplier: Arc<dyn Fn() -> String + Send + Sync>,
    /// A list of variables that should not be inlined, because their reference information is out
    /// of sync with the state of the AST.
    // Java: Set<Var> (LinkedHashSet). Var's equals/hashCode are ScopedName's (name and scope
    // root), so the set is keyed by exactly those two values.
    stale_vars: IndexSet<(JsString, NodeId)>,
    /// One-entry cache mapping a scope root to its immediate enclosing FUNCTION (if any).
    last_scope_enclosing_fn: Option<(NodeId, Option<NodeId>)>,
    /// Rust-only (performance divergence): stack of currently active top-level functions and
    /// whether any object literal inside them was split during this traversal.
    global_fn_stack: Vec<(NodeId, bool)>,
    /// Rust-only: the nodes a verify mode had traversed instead of skipped (`verify_skip`), with
    /// the pending hoisted functions their skip deferred, innermost last.
    verify_regions: Vec<(NodeId, Vec<NodeId>)>,
    /// Rust-only: skips that deferred a jump, and skipped nodes traversed for a verify mode
    /// (`CLOSURE_RS_IOL_DEBUG_COUNTS`).
    deferred_skips: u32,
    verified_skips: u32,
}

impl Behavior for InliningBehavior {
    fn can_reuse_function_reference_sites(&self) -> bool {
        true
    }

    // Splitting an object rewrites the references and declaration of a variable of the scope,
    // all in the scope's subtree.
    fn scope_exits_change_only_their_scopes(&self) -> bool {
        true
    }

    fn can_skip_function_with_no_needed_names(&self, _ast: &Ast, fn_node: NodeId) -> bool {
        self.candidates
            .as_ref()
            .is_some_and(|names| !names.candidate_fns.contains(&fn_node))
    }

    fn can_skip_global_function_if_no_pending_hoist(
        &self,
        compiler: &mut AbstractCompiler,
        fn_node: NodeId,
    ) -> bool {
        if self
            .candidates
            .as_ref()
            .is_some_and(|names| !names.candidate_fns.contains(&fn_node))
            || (self.dry_run && self.found_split)
        {
            return true;
        }
        if !self.use_cache
            || !compiler
                .inline_object_literals_clean_cache
                .clean_fns
                .contains_key(&fn_node)
        {
            return false;
        }
        let own = SyntacticScopeCache::subtree_stamp_with_flags(compiler, fn_node);
        let current = compiler
            .inline_object_literals_clean_cache
            .clean_fns
            .get(&fn_node)
            .is_some_and(|stamp| {
                compiler
                    .syntactic_scope_cache
                    .deep_function_stamp_is_current(own, stamp)
            });
        if !current {
            compiler
                .inline_object_literals_clean_cache
                .clean_fns
                .swap_remove(&fn_node);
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
        // Once the dry run found a split it skips everything: those skips claim nothing.
        if self.dry_run && self.found_split {
            return false;
        }
        let verify = (!deferred.is_empty() && *DEFER_HOISTED == DeferMode::Verify)
            || (n.is_function(compiler) && *CLASS_MEMBERS_MODE == ClassMembersMode::Verify)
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
        let mode = *STATEMENTS_MODE;
        mode != StatementsMode::Off
            && self
                .candidates
                .as_ref()
                .is_some_and(|names| !names.candidate_statements.contains(&n))
    }

    fn before_traverse_node(
        &mut self,
        t: &mut NodeTraversal<'_>,
        n: NodeId,
        _parent: Option<NodeId>,
    ) {
        if self.use_cache
            && n.is_function(t)
            && (t.in_global_scope()
                || (*CLASS_MEMBERS_MODE != ClassMembersMode::Off
                    && crate::reference_collector::in_global_class_scope(t)))
        {
            self.global_fn_stack.push((n, false));
        }
    }

    fn needs_name(&self, ast: &Ast, node: NodeId) -> bool {
        let name = node.get_string_ref(ast);
        self.candidates.as_ref().is_none_or(|names| {
            let resolved = if self.dry_run {
                &names.dry_run_names
            } else {
                &names.to_resolve
            };
            resolved.contains(name) || CandidateNames::generated(name)
        })
    }

    fn needs_variable(&mut self, compiler: &AbstractCompiler, var: VarId) -> bool {
        if var.is_global(compiler) || var.is_extern(compiler) {
            return false;
        }
        let scope_root = var.get_scope_root(compiler);
        if let Some(names) = &self.candidates {
            let name = var.get_name(compiler);
            let is_generated = CandidateNames::generated(&name);
            if !is_generated {
                if !names.assigned_objects.contains(&name) {
                    return false;
                }
                let enclosing_fn = match self.last_scope_enclosing_fn {
                    Some((cached_root, enclosing_fn)) if cached_root == scope_root => enclosing_fn,
                    _ => {
                        let enclosing_fn = CandidateNames::enclosing_function(compiler, scope_root);
                        self.last_scope_enclosing_fn = Some((scope_root, enclosing_fn));
                        enclosing_fn
                    }
                };
                match enclosing_fn {
                    Some(fn_node) => {
                        if !names.candidate_fns.contains(&fn_node) {
                            return false;
                        }
                    }
                    None => {
                        if !names.has_script_level_object_lit {
                            return false;
                        }
                    }
                }
            }
        }
        self.referenced_scopes.insert(scope_root);
        true
    }

    // port: InlineObjectLiterals.InliningBehavior#afterExitScope
    fn after_exit_scope(&mut self, t: &mut NodeTraversal<'_>, reference_map: &dyn ReferenceMap) {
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

                if self.is_inlinable_object(compiler, &reference_info.references) {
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
        if did_split_here && let Some((_, did_split)) = self.global_fn_stack.last_mut() {
            *did_split = true;
        }
        if self
            .global_fn_stack
            .last()
            .is_some_and(|&(fn_node, _)| fn_node == scope_root)
        {
            let (fn_node, did_split) = self.global_fn_stack.pop().unwrap();
            if self.use_cache && !did_split {
                let compiler = t.get_compiler();
                let stamp = SyntacticScopeCache::deep_function_stamp(compiler, fn_node);
                compiler
                    .inline_object_literals_clean_cache
                    .clean_fns
                    .insert(fn_node, stamp);
            }
        }
    }
}

impl InliningBehavior {
    /// Rust-only: see `DEBUG_COUNTS`.
    fn print_debug_counts(&self, run: &str) {
        if *DEBUG_COUNTS {
            eprintln!(
                "InlineObjectLiterals {run} run: {} skips deferred a hoisted jump, {} skipped nodes \
                 traversed for verify",
                self.deferred_skips, self.verified_skips
            );
        }
    }

    // Java: staleVars.add(var) (ScopedName equality; a null Var is never looked up again).
    fn add_stale_var(
        stale_vars: &mut IndexSet<(JsString, NodeId)>,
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
    fn is_inlinable_object(&self, compiler: &AbstractCompiler, refs: &[Reference]) -> bool {
        let ast = compiler;
        let mut ret = false;
        let mut valid_properties: IndexSet<JsString> = IndexSet::<_>::default();
        for r in refs {
            let name = r.get_node();
            let parent = r.get_parent(ast);
            let grandparent = r.get_grandparent(ast);

            // Ignore most indirect references, like x.y (but not x.y(),
            // since the function referenced by y might reference 'this').
            //
            if NodeUtil::is_normal_or_opt_chain_get_prop(ast, parent) {
                check_state!(parent.get_first_child(ast) == Some(name));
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
                let prop_name = parent.get_string(ast);
                if !valid_properties.contains(&prop_name) {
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

                valid_properties.insert(c.get_string(ast));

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
        let ast = compiler;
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
                r.get_parent(compiler).replace_with(compiler, replacement);
            }
        }
    }
}

#[cfg(test)]
mod candidate_tests {
    use super::*;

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

        let collect = |c: &mut AbstractCompiler| CandidateNames::collect(c, externs, root).unwrap();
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
}
