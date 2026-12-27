/*
 * Copyright 2014 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/InferConsts.java.

//! Port of `InferConsts.java`.

use crate::abstract_compiler::AbstractCompiler;
use crate::abstract_var::AbstractVar;
use crate::compiler_pass::CompilerPass;
use crate::node_traversal::NodeTraversal;
use crate::node_util::NodeUtil;
use crate::reference_collection::ReferenceCollection;
use crate::reference_collector::{Behavior, FunctionReferenceCache, ReferenceCollector};
use crate::reference_map::ReferenceMap;
use crate::syntactic_scope_cache::{ChangeMark, SyntacticScopeCache};
use crate::syntactic_scope_creator::SyntacticScopeCreator;
use crate::var::VarId;
use closure_rhino::fast_hash::{IndexMap, IndexSet, LookupMap, LookupSet};
use closure_rhino::js_string::JsString;
use closure_rhino::node::{Ast, NodeId};
use closure_rhino::token::Token;
use std::sync::LazyLock;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum HandoffMode {
    Off,
    On,
    Verify,
}

/// `CLOSURE_RS_INFER_CONSTS_HANDOFF=off` collects the references again in the InferConsts run
/// after VariableReferenceCheck; `=verify` collects them again and compares (see
/// `InferConstsHandoff`).
pub(crate) static HANDOFF_MODE: LazyLock<HandoffMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_INFER_CONSTS_HANDOFF").as_deref() {
            Ok("off") => HandoffMode::Off,
            Ok("verify") => HandoffMode::Verify,
            _ => HandoffMode::On,
        },
    );

/// Rust-only (performance divergence, crates/DESIGN.md): what VariableReferenceCheck, which
/// collects the references of every variable, found out for the InferConsts run that follows it
/// in the checks. Java's InferConsts collects the references of the code (not the externs) again
/// and calls `considerVar` for every variable that its filter passes; the only thing it reads from
/// the references is `isInferredConst`. VariableReferenceCheck learns all references of a variable
/// at the exit of its scope, and there evaluates the filter and `isInferredConst` for every
/// variable declared in the code; InferConsts then calls `considerVar` with that answer instead of
/// collecting.
///
/// Why the answers are the same: both collectors traverse the code in the same order with the same
/// hoisted-function jumps, so a variable declared in a function, block or module of the code has
/// the same references with blocks and scopes of the same shape (VariableReferenceCheck's global
/// block is rooted at the ROOT, InferConsts' at the root of the code; both are global blocks).
/// InferConsts' filter only leaves out references, never jumps. A global variable of the code has
/// in VariableReferenceCheck also the references from the externs: one with any such reference
/// makes the handoff unusable (a jump from the externs into the code would also reorder
/// references); a name the externs declare as well is a different variable in the two global
/// scopes, so InferConsts uses the handoff only when every global variable of its own scope that
/// its filter passes was answered. The answers hold while the code does not change: InferConsts
/// uses them only when no node below the root of the code was stamped by the scope cache for a
/// structural or an in-place JSDoc or constant flag change since the end of VariableReferenceCheck
/// (changes to the externs, such as VarCheck's synthetic declarations, do not count), so the
/// filter, the JSDoc and the flags `considerVar` reads are also the same. An answer that
/// `isInferredConst` would
/// have to give by throwing makes the handoff unusable, and so does a variable without a name
/// node that the filter passes. The externs are considered as before.
pub(crate) struct InferConstsHandoff {
    js_root: NodeId,
    mark: ChangeMark,
    /// Each variable the filter passed, with `isInferredConst` of its references when its name
    /// node was not yet inferred constant, and whether it was declared in global scope.
    vars: Vec<(VarId, Option<bool>, bool)>,
    /// Rust-only (performance divergence): `(name_node, declared, inferred)` decisions precomputed
    /// for local variables of leaf functions skipped by `VariableReferenceCheck`'s parallel leaf
    /// fast path (`CLOSURE_RS_VRC_PARALLEL_LEAF`).
    leaf_decisions: Vec<(NodeId, bool, bool)>,
    /// The name nodes of the global variables among `vars`.
    globals: LookupSet<NodeId>,
    /// Rust-only (performance divergence): `(assigned_once, first_is_init_decl, well_defined,
    /// first_hoisted_js_name, has_later_hoisted)` summaries for global variables declared in both
    /// `externs` and `js`, computed from their `js`-only references. When `has_later_hoisted` is
    /// true, only `assigned_once` is valid (for a `js` `Token::FUNCTION` hoisted declaration,
    /// where `is_inferred_const` checks only `is_assigned_once_in_lifetime`, which is
    /// order-independent).
    extern_redeclared_globals: LookupMap<JsString, (bool, bool, bool, Option<NodeId>, bool)>,
    /// Whether an extern reference jumped into a hoisted function in `js`, which could reorder
    /// global variable references (local variables remain valid).
    global_hoisted_jump_from_externs: bool,
}

/// Rust-only: makes an `InferConstsHandoff` during VariableReferenceCheck.
pub(crate) struct HandoffBuilder {
    vars: Vec<(VarId, Option<bool>, bool)>,
    leaf_decisions: Vec<(NodeId, bool, bool)>,
    globals: LookupSet<NodeId>,
    extern_redeclared_globals: LookupMap<JsString, (bool, bool, bool, Option<NodeId>, bool)>,
    global_hoisted_jump_from_externs: bool,
    usable: bool,
}

impl HandoffBuilder {
    /// A builder for a VariableReferenceCheck run that InferConsts follows, or None.
    pub(crate) fn for_run(compiler: &AbstractCompiler) -> Option<Self> {
        (*HANDOFF_MODE != HandoffMode::Off && compiler.get_options().should_infer_consts()).then(
            || Self {
                vars: Vec::new(),
                leaf_decisions: Vec::new(),
                globals: LookupSet::default(),
                extern_redeclared_globals: LookupMap::default(),
                global_hoisted_jump_from_externs: false,
                usable: true,
            },
        )
    }

    /// Rust-only (performance divergence): records precomputed `(name_node, declared, inferred)`
    /// decisions for local variables of a leaf function skipped by `VariableReferenceCheck`.
    pub(crate) fn note_leaf_decisions(&mut self, decisions: &[(NodeId, bool, bool)]) {
        if self.usable {
            self.leaf_decisions.extend_from_slice(decisions);
        }
    }

    /// Rust-only (verify mode): current number of noted vars (for per-leaf verification).
    pub(crate) fn noted_var_count(&self) -> usize {
        self.vars.len()
    }

    /// Rust-only (verify mode): snapshot of handoff state for bundled-extern skip verification.
    pub(crate) fn verify_state(&self) -> (usize, bool, bool) {
        (
            self.vars.len(),
            self.global_hoisted_jump_from_externs,
            self.usable,
        )
    }

    /// Rust-only (verify mode): decisions produced by `vars[start..]`.
    pub(crate) fn decisions_since(
        &self,
        compiler: &AbstractCompiler,
        start: usize,
    ) -> Vec<(NodeId, bool, bool)> {
        self.vars[start..]
            .iter()
            .filter_map(|&(v, answer, _)| InferConsts::decide(compiler, v, answer))
            .collect()
    }

    /// At the exit of the scope declaring `v`, with all of its references.
    pub(crate) fn note(
        &mut self,
        compiler: &mut AbstractCompiler,
        global: bool,
        v: VarId,
        references: &ReferenceCollection,
    ) {
        if !self.usable {
            return;
        }
        // A variable declared in the externs (read from the scope arena before the name node).
        // `ReferenceCollector::pending_hoisted_function` only jumps to `v.get_parent_node()`, so
        // an extern-declared var can only jump into `js` if its declaring node itself is a
        // non-extern hoisted function declaration.
        if v.input_ref(compiler).is_some_and(|input| input.is_extern()) {
            if global {
                if v.get_parent_node(compiler).is_some_and(|p| {
                    !p.is_from_externs(compiler)
                        && NodeUtil::is_hoisted_function_declaration(compiler, p)
                }) && references
                    .references
                    .iter()
                    .any(|r| r.get_node().is_from_externs(compiler))
                {
                    self.global_hoisted_jump_from_externs = true;
                } else if !self.global_hoisted_jump_from_externs
                    && references.references.iter().any(|r| {
                        !r.get_node().is_from_externs(compiler) && r.is_declaration(compiler)
                    })
                {
                    // Rust-only (performance divergence): a global declared in both `externs` and
                    // `js` appears as a distinct `js`-rooted global var in `InferConsts`. Summarize
                    // its `js`-only references now (unless a `js` declaration is a hoisted function
                    // that `InferConsts` would jump into differently) so `InferConsts` needs no
                    // `MissingGlobalsBehavior` pass over the AST.
                    let js_only = ReferenceCollection {
                        references: references
                            .references
                            .iter()
                            .filter(|r| !r.get_node().is_from_externs(compiler))
                            .cloned()
                            .collect(),
                    };
                    let first_is_hoisted = js_only
                        .references
                        .first()
                        .is_some_and(|r| r.is_hoisted_function(compiler));
                    let has_later_hoisted = !first_is_hoisted
                        && js_only
                            .references
                            .iter()
                            .any(|r| r.is_hoisted_function(compiler));
                    let assigned_once = js_only.is_assigned_once_in_lifetime(compiler);
                    let first_is_init_decl = !has_later_hoisted
                        && assigned_once
                        && js_only.first_reference_is_assigning_declaration(compiler);
                    let well_defined = !has_later_hoisted
                        && first_is_init_decl
                        && js_only.is_well_defined(compiler);
                    let first_hoisted = first_is_hoisted.then(|| js_only.references[0].get_node());
                    self.extern_redeclared_globals.insert(
                        v.get_name(compiler),
                        (
                            assigned_once,
                            first_is_init_decl,
                            well_defined,
                            first_hoisted,
                            has_later_hoisted,
                        ),
                    );
                }
            }
            return;
        }
        let Some(name_node) = v.get_name_node(compiler) else {
            if var_needs_const_analysis(compiler, v) {
                self.usable = false;
            }
            return;
        };
        if name_node.is_from_externs(compiler) {
            return;
        }
        if global
            && references
                .references
                .iter()
                .any(|r| r.get_node().is_from_externs(compiler))
        {
            // Rust-only (performance divergence): if an extern reference jumped into a hoisted
            // function declared in `js`, other globals may have reordered references, so mark all
            // globals excluded while keeping local functions. Otherwise no extern->js jump
            // occurred, so filtering out the extern references yields the exact `js`-only
            // `ReferenceCollection` in the same order with the same relative basic blocks.
            if v.get_parent_node(compiler)
                .is_some_and(|p| NodeUtil::is_hoisted_function_declaration(compiler, p))
            {
                self.global_hoisted_jump_from_externs = true;
                return;
            }
            if !var_needs_const_analysis(compiler, v) {
                return;
            }
            let answer = if name_node.is_inferred_constant_var(compiler) {
                None
            } else {
                let js_only = ReferenceCollection {
                    references: references
                        .references
                        .iter()
                        .filter(|r| !r.get_node().is_from_externs(compiler))
                        .cloned()
                        .collect(),
                };
                match InferConsts::inferred_const_from_references(compiler, v, &js_only) {
                    Some(answer) => Some(answer),
                    None => {
                        self.usable = false;
                        return;
                    }
                }
            };
            self.globals.insert(name_node);
            self.vars.push((v, answer, global));
            return;
        }
        if !var_needs_const_analysis(compiler, v) {
            return;
        }
        let answer = if name_node.is_inferred_constant_var(compiler) {
            None
        } else {
            match InferConsts::inferred_const_from_references(compiler, v, references) {
                Some(answer) => Some(answer),
                None => {
                    self.usable = false;
                    return;
                }
            }
        };
        if global {
            self.globals.insert(name_node);
        }
        self.vars.push((v, answer, global));
    }

    /// The handoff, at the end of VariableReferenceCheck on `js_root`.
    pub(crate) fn finish(
        self,
        compiler: &mut AbstractCompiler,
        js_root: NodeId,
    ) -> Option<InferConstsHandoff> {
        self.usable.then(|| InferConstsHandoff {
            js_root,
            mark: SyntacticScopeCache::change_mark(compiler),
            vars: self.vars,
            leaf_decisions: self.leaf_decisions,
            globals: self.globals,
            extern_redeclared_globals: self.extern_redeclared_globals,
            global_hoisted_jump_from_externs: self.global_hoisted_jump_from_externs,
        })
    }
}

impl InferConstsHandoff {
    /// Rust-only (performance divergence): whether no structural or flag changes have occurred
    /// below `js` since `self.mark`, for `CheckSideEffects::protect_side_effects`.
    pub(crate) fn is_clean_below(&self, compiler: &mut AbstractCompiler, js: NodeId) -> bool {
        if self.js_root != js {
            return false;
        }
        for flags in [false, true] {
            match SyntacticScopeCache::nodes_changed_since(compiler, &self.mark, flags) {
                Some(changed) if !crate::strict_mode_check::any_below(compiler, &changed, js) => {}
                _ => return false,
            }
        }
        true
    }

    /// Rust-only (performance divergence): advances `self.mark` past `CheckSideEffects`
    /// `JSCOMPILER_PRESERVE` wrapping (which adds no declarations, writes, blocks, or references
    /// to code variables).
    pub(crate) fn advance_mark(&mut self, mark: ChangeMark) {
        self.mark = mark;
    }

    /// Whether the InferConsts run on `js` may use this handoff, returning the set of global
    /// variable name nodes in `js` that were excluded (e.g. referenced/declared in externs) and
    /// must still be collected separately, plus any decisions resolved from
    /// `extern_redeclared_globals`.
    #[allow(clippy::type_complexity)]
    fn missing_globals_if_usable(
        &self,
        compiler: &mut AbstractCompiler,
        js: NodeId,
    ) -> Option<(LookupSet<NodeId>, Vec<NodeId>, Vec<(NodeId, bool, bool)>)> {
        if !self.is_clean_below(compiler, js) {
            return None;
        }
        let global_scope = SyntacticScopeCreator::new().create_scope(compiler, js, None);
        let mut missing = LookupSet::default();
        let mut missing_list = Vec::new();
        let mut extra_decisions = Vec::new();
        for v in global_scope.get_var_iterable(compiler) {
            if v.is_implicit_goog_namespace(compiler) || !var_needs_const_analysis(compiler, v) {
                continue;
            }
            let name_node = v.get_name_node(compiler)?;
            if self.global_hoisted_jump_from_externs || !self.globals.contains(&name_node) {
                if !self.global_hoisted_jump_from_externs
                    && let Some(&(
                        assigned_once,
                        first_is_init_decl,
                        well_defined,
                        first_hoisted,
                        has_later_hoisted,
                    )) = self
                        .extern_redeclared_globals
                        .get(&v.var_data(compiler).name)
                {
                    let is_hoisted = v.get_parent_node(compiler).is_some_and(|p| {
                        p.is_function(compiler)
                            && NodeUtil::is_hoisted_function_declaration(compiler, p)
                    });
                    // For a hoisted `Token::FUNCTION` declaration in `js`, `is_inferred_const`
                    // depends solely on `is_assigned_once_in_lifetime`, which is order-independent
                    // even when a `js` reference preceded the hoisted declaration.
                    if is_hoisted || !has_later_hoisted {
                        let ok = if has_later_hoisted {
                            is_hoisted
                        } else {
                            !is_hoisted || first_hoisted == Some(name_node)
                        };
                        if ok {
                            let answer = if name_node.is_inferred_constant_var(compiler) {
                                None
                            } else {
                                Some(InferConsts::inferred_const_from_summary(
                                    compiler,
                                    v,
                                    assigned_once,
                                    first_is_init_decl,
                                    well_defined,
                                )?)
                            };
                            if let Some(decision) = InferConsts::decide(compiler, v, answer) {
                                extra_decisions.push(decision);
                            }
                            continue;
                        }
                    }
                }
                if missing.insert(name_node) {
                    missing_list.push(name_node);
                }
            }
        }
        Some((missing, missing_list, extra_decisions))
    }

    /// What `considerVar` sets for each variable: `(name node, declared, inferred)`.
    fn decisions(
        &self,
        compiler: &AbstractCompiler,
        include_globals: bool,
    ) -> Vec<(NodeId, bool, bool)> {
        let mut out: Vec<(NodeId, bool, bool)> = self
            .vars
            .iter()
            .filter(|&&(_, _, is_global)| include_globals || !is_global)
            .filter_map(|&(v, answer, _)| InferConsts::decide(compiler, v, answer))
            .collect();
        for &(name_node, declared, inferred) in &self.leaf_decisions {
            let d = declared && !name_node.is_declared_constant_var(compiler);
            let i = inferred && !name_node.is_inferred_constant_var(compiler);
            if d || i {
                out.push((name_node, d, i));
            }
        }
        out
    }
}

/// Rust-only (performance divergence): enables `ReferenceCollector`'s zero-allocation leaf and
/// bottom-up non-leaf function fast path for `InferConsts`.
struct InferConstsBehavior {
    leaf_fast_path: bool,
    force_precompute_small: bool,
}

impl Behavior for InferConstsBehavior {
    fn allows_pass_over(&self) -> bool {
        true
    }

    fn infer_consts_leaf_fast_path(&self) -> bool {
        self.leaf_fast_path
    }

    fn infer_consts_force_precompute_small(&self) -> bool {
        self.force_precompute_small
    }

    // The scope exits do nothing.
    fn scope_exits_change_only_their_scopes(&self) -> bool {
        true
    }

    fn after_exit_scope(&mut self, _t: &mut NodeTraversal<'_>, _reference_map: &dyn ReferenceMap) {}
}

/// Rust-only (performance divergence): selective behavior for collecting only the few global
/// variables excluded from `InferConstsHandoff` (e.g. globals also referenced/declared in externs).
/// Resolves only those global spellings plus hoisted function declaration names whose subtree
/// mentions a missing global (or transitively references a visible hoisted function that does),
/// backed by a 4096-bit Bloom filter so unrelated functions are skipped cleanly.
struct MissingGlobalsBehavior {
    needed_names: LookupSet<JsString>,
    bloom: [u64; 64],
    /// `FUNCTION` nodes whose subtree contains at least one `NAME`/`IMPORT_STAR` in
    /// `needed_names`. Any `FUNCTION` absent from this set (including non-leaf functions and
    /// giant IIFEs) is skipped in O(1) without entering its scope or probing `FunctionBodySites`.
    fns_with_needed_names: LookupSet<NodeId>,
}

#[inline]
fn bloom_word_bit(name: &JsString) -> (usize, u64) {
    let h = (name.hash_code() as u32).wrapping_mul(0x9e37_79b1);
    (((h >> 26) & 63) as usize, 1u64 << ((h >> 20) & 63))
}

#[inline]
fn bloom_insert(bloom: &mut [u64; 64], name: &JsString) {
    let (word, bit) = bloom_word_bit(name);
    bloom[word] |= bit;
}

#[inline]
fn bloom_contains(bloom: &[u64; 64], name: &JsString) -> bool {
    let (word, bit) = bloom_word_bit(name);
    bloom[word] & bit != 0
}

impl MissingGlobalsBehavior {
    fn new(compiler: &mut AbstractCompiler, js: NodeId, missing_list: &[NodeId]) -> Self {
        const IIFE_SPLIT_CHARS: usize = 16_000;
        const WORKER_LOCAL_BIT: u32 = 1 << 31;

        SyntacticScopeCache::drain_changes(compiler);
        let ast = &compiler.ast;
        let sites_cache = &compiler.function_reference_sites;
        let scope_cache = &compiler.syntactic_scope_cache;

        #[inline]
        fn cached_leaf_names<'a>(
            sites_cache: &'a FunctionReferenceCache,
            scope_cache: &SyntacticScopeCache,
            body: NodeId,
        ) -> Option<&'a [NodeId]> {
            let stamp = scope_cache.recorded_subtree_stamp(body);
            sites_cache.cached_leaf_first_names(body, stamp)
        }

        struct EnclosingHoistedScope<'a> {
            parent: Option<usize>,
            by_name: LookupMap<&'a JsString, u32>,
            /// Combined Bloom of this scope and all ancestor scopes.
            bloom: [u64; 64],
        }

        struct WorkUnit {
            node: NodeId,
            enclosing_scope: usize,
            /// Pre-assigned hoisted ID if `node` itself is a hoisted function declaration in
            /// `enclosing_scope`.
            root_hoisted_id: Option<u32>,
            /// Enclosing split IIFE `FUNCTION` node (if this unit came from splitting a giant IIFE).
            enclosing_iife: Option<NodeId>,
        }

        struct WorkerHoistedResult {
            /// Direct `missing_names` hits for pre-assigned hoisted IDs.
            preassigned_missing: Vec<u32>,
            /// Edges `(caller, callee)` where caller/callee may have `WORKER_LOCAL_BIT` set.
            edges: Vec<(u32, u32)>,
            /// Worker-local hoisted functions discovered inside nested scopes: `(name, direct_missing)`.
            local_fns: Vec<(JsString, bool)>,
            /// `FUNCTION` nodes whose subtree directly mentions a name in `missing_names`.
            fns_with_missing: Vec<NodeId>,
            /// Whether this unit's subtree directly mentioned any name in `missing_names`.
            found_missing: bool,
        }

        fn unwrap_splittable_iife(
            ast: &Ast,
            stmt: NodeId,
        ) -> Option<(NodeId, NodeId, NodeId, Option<NodeId>)> {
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
                    Token::ASSIGN => {
                        if assign_lhs.is_some() {
                            return None;
                        }
                        assign_lhs = cur.get_first_child(ast);
                        cur = cur.get_last_child(ast)?;
                    }
                    Token::CALL => break,
                    _ => return None,
                }
            }
            if !cur.is_call(ast) {
                return None;
            }
            let callee = cur.get_first_child(ast)?;
            let fn_node = if callee.is_function(ast) {
                callee
            } else if callee.is_get_prop(ast) {
                let prop = callee.get_string_ref(ast);
                if prop == "call" || prop == "apply" {
                    callee.get_first_child(ast).filter(|r| r.is_function(ast))?
                } else {
                    return None;
                }
            } else {
                return None;
            };
            if (fn_node.get_length(ast).max(0) as usize) < IIFE_SPLIT_CHARS {
                return None;
            }
            let body = fn_node.get_last_child(ast)?;
            if !body.is_block(ast) || !body.has_children(ast) {
                return None;
            }
            Some((cur, fn_node, body, assign_lhs))
        }

        fn register_hoisted_in<'a>(
            ast: &'a Ast,
            parent: NodeId,
            names: &mut Vec<JsString>,
            by_name: &mut LookupMap<&'a JsString, u32>,
            bloom: &mut [u64; 64],
            node_to_id: &mut LookupMap<NodeId, u32>,
        ) {
            let mut child = parent.get_first_child(ast);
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
                if let Some(f) = fn_node {
                    let fn_name = f.get_first_child(ast).unwrap().get_string_ref(ast);
                    if !fn_name.is_empty() {
                        let id = match by_name.get(fn_name) {
                            Some(&existing) => existing,
                            None => {
                                let id = names.len() as u32;
                                names.push(fn_name.clone());
                                by_name.insert(fn_name, id);
                                bloom_insert(bloom, fn_name);
                                id
                            }
                        };
                        node_to_id.insert(f, id);
                    }
                }
                child = c.get_next(ast);
            }
        }

        let mut missing_names = LookupSet::with_capacity(missing_list.len());
        let mut missing_bloom = [0u64; 64];
        for &name_node in missing_list {
            let name = name_node.get_string_ref(ast);
            bloom_insert(&mut missing_bloom, name);
            if !missing_names.contains(name) {
                missing_names.insert(name.clone());
            }
        }

        // Pre-scan top-level global scope, module bodies, and giant splittable IIFEs so work units
        // can scan their subtrees in parallel with immutable enclosing hoisted-scope tables.
        let mut preassigned_names: Vec<JsString> = Vec::new();
        let mut global_by_name: LookupMap<&JsString, u32> = LookupMap::default();
        let mut global_bloom = [0u64; 64];
        let mut preassigned_node_to_id: LookupMap<NodeId, u32> = LookupMap::default();

        let mut scripts = Vec::new();
        if js.is_root(ast) {
            let mut c = js.get_first_child(ast);
            while let Some(s) = c {
                if s.is_script(ast) {
                    scripts.push(s);
                }
                c = s.get_next(ast);
            }
        } else if js.is_script(ast) {
            scripts.push(js);
        }

        for &script in &scripts {
            if !script
                .get_first_child(ast)
                .is_some_and(|c| c.is_module_body(ast))
            {
                register_hoisted_in(
                    ast,
                    script,
                    &mut preassigned_names,
                    &mut global_by_name,
                    &mut global_bloom,
                    &mut preassigned_node_to_id,
                );
            }
        }
        let global_hoisted_count = preassigned_names.len();

        let mut enclosing_scopes: Vec<EnclosingHoistedScope<'_>> = vec![EnclosingHoistedScope {
            parent: None,
            by_name: global_by_name,
            bloom: global_bloom,
        }];
        let mut units: Vec<WorkUnit> = Vec::new();

        fn push_stmt_units<'a>(
            ast: &'a Ast,
            stmt: NodeId,
            scope_idx: usize,
            enclosing_scopes: &mut Vec<EnclosingHoistedScope<'a>>,
            preassigned_names: &mut Vec<JsString>,
            preassigned_node_to_id: &mut LookupMap<NodeId, u32>,
            units: &mut Vec<WorkUnit>,
        ) {
            if let Some((call_node, fn_node, body, assign_lhs)) = unwrap_splittable_iife(ast, stmt)
            {
                let mut iife_by_name: LookupMap<&'a JsString, u32> = LookupMap::default();
                let mut iife_bloom = enclosing_scopes[scope_idx].bloom;
                register_hoisted_in(
                    ast,
                    body,
                    preassigned_names,
                    &mut iife_by_name,
                    &mut iife_bloom,
                    preassigned_node_to_id,
                );
                let iife_scope_idx = if iife_by_name.is_empty() {
                    scope_idx
                } else {
                    let idx = enclosing_scopes.len();
                    enclosing_scopes.push(EnclosingHoistedScope {
                        parent: Some(scope_idx),
                        by_name: iife_by_name,
                        bloom: iife_bloom,
                    });
                    idx
                };
                if let Some(lhs) = assign_lhs {
                    units.push(WorkUnit {
                        node: lhs,
                        enclosing_scope: scope_idx,
                        root_hoisted_id: None,
                        enclosing_iife: None,
                    });
                }
                if let Some(fn_name) = fn_node.get_first_child(ast)
                    && !fn_name.get_string_ref(ast).is_empty()
                {
                    units.push(WorkUnit {
                        node: fn_name,
                        enclosing_scope: iife_scope_idx,
                        root_hoisted_id: None,
                        enclosing_iife: Some(fn_node),
                    });
                }
                if let Some(params) = fn_node.get_second_child(ast)
                    && params.has_children(ast)
                {
                    units.push(WorkUnit {
                        node: params,
                        enclosing_scope: iife_scope_idx,
                        root_hoisted_id: None,
                        enclosing_iife: Some(fn_node),
                    });
                }
                // Scan any arguments passed to the IIFE call (in case they contain nested hoisted
                // functions).
                if let Some(callee) = call_node.get_first_child(ast) {
                    let mut arg = callee.get_next(ast);
                    while let Some(a) = arg {
                        units.push(WorkUnit {
                            node: a,
                            enclosing_scope: scope_idx,
                            root_hoisted_id: None,
                            enclosing_iife: None,
                        });
                        arg = a.get_next(ast);
                    }
                }
                let mut child = body.get_first_child(ast);
                while let Some(c) = child {
                    let root_hoisted_id = preassigned_node_to_id.get(&c).copied();
                    units.push(WorkUnit {
                        node: c,
                        enclosing_scope: iife_scope_idx,
                        root_hoisted_id,
                        enclosing_iife: Some(fn_node),
                    });
                    child = c.get_next(ast);
                }
            } else {
                let root_hoisted_id = if stmt.is_export(ast) {
                    stmt.get_first_child(ast)
                        .and_then(|f| preassigned_node_to_id.get(&f).copied())
                } else {
                    preassigned_node_to_id.get(&stmt).copied()
                };
                units.push(WorkUnit {
                    node: stmt,
                    enclosing_scope: scope_idx,
                    root_hoisted_id,
                    enclosing_iife: None,
                });
            }
        }

        if scripts.is_empty() {
            units.push(WorkUnit {
                node: js,
                enclosing_scope: 0,
                root_hoisted_id: None,
                enclosing_iife: None,
            });
        } else {
            for &script in &scripts {
                if let Some(body) = script
                    .get_first_child(ast)
                    .filter(|c| c.is_module_body(ast))
                {
                    let mut mod_by_name: LookupMap<&JsString, u32> = LookupMap::default();
                    let mut mod_bloom = enclosing_scopes[0].bloom;
                    register_hoisted_in(
                        ast,
                        body,
                        &mut preassigned_names,
                        &mut mod_by_name,
                        &mut mod_bloom,
                        &mut preassigned_node_to_id,
                    );
                    let mod_scope_idx = if mod_by_name.is_empty() {
                        0
                    } else {
                        let idx = enclosing_scopes.len();
                        enclosing_scopes.push(EnclosingHoistedScope {
                            parent: Some(0),
                            by_name: mod_by_name,
                            bloom: mod_bloom,
                        });
                        idx
                    };
                    let mut child = body.get_first_child(ast);
                    while let Some(c) = child {
                        push_stmt_units(
                            ast,
                            c,
                            mod_scope_idx,
                            &mut enclosing_scopes,
                            &mut preassigned_names,
                            &mut preassigned_node_to_id,
                            &mut units,
                        );
                        child = c.get_next(ast);
                    }
                } else {
                    let mut child = script.get_first_child(ast);
                    while let Some(c) = child {
                        push_stmt_units(
                            ast,
                            c,
                            0,
                            &mut enclosing_scopes,
                            &mut preassigned_names,
                            &mut preassigned_node_to_id,
                            &mut units,
                        );
                        child = c.get_next(ast);
                    }
                }
            }
        }

        fn lookup_enclosing(
            enclosing_scopes: &[EnclosingHoistedScope<'_>],
            scope_idx: usize,
            spelling: &JsString,
        ) -> Option<u32> {
            if !bloom_contains(&enclosing_scopes[scope_idx].bloom, spelling) {
                return None;
            }
            let mut cur = Some(scope_idx);
            while let Some(idx) = cur {
                if let Some(&id) = enclosing_scopes[idx].by_name.get(spelling) {
                    return Some(id);
                }
                cur = enclosing_scopes[idx].parent;
            }
            None
        }

        #[allow(clippy::too_many_arguments)]
        fn check_name_for_scan<'a>(
            ast: &'a Ast,
            n: NodeId,
            enclosing_scopes: &[EnclosingHoistedScope<'a>],
            enclosing_scope_idx: usize,
            missing_names: &LookupSet<JsString>,
            missing_bloom: &[u64; 64],
            active_hoisted: &[u32],
            local_scopes: &[LookupMap<&'a JsString, u32>],
            out: &mut WorkerHoistedResult,
        ) -> bool {
            let spelling = n.get_string_ref(ast);
            if spelling.is_empty() {
                return false;
            }
            let mut found_missing = false;
            if bloom_contains(missing_bloom, spelling) && missing_names.contains(spelling) {
                found_missing = true;
                for &caller in active_hoisted {
                    if caller & WORKER_LOCAL_BIT != 0 {
                        out.local_fns[(caller & !WORKER_LOCAL_BIT) as usize].1 = true;
                    } else {
                        out.preassigned_missing.push(caller);
                    }
                }
            }
            if !active_hoisted.is_empty() {
                let mut target = None;
                for scope in local_scopes.iter().rev() {
                    if let Some(&id) = scope.get(spelling) {
                        target = Some(id);
                        break;
                    }
                }
                if target.is_none() {
                    target = lookup_enclosing(enclosing_scopes, enclosing_scope_idx, spelling);
                }
                if let Some(callee) = target {
                    for &caller in active_hoisted {
                        if caller != callee {
                            out.edges.push((caller, callee));
                        }
                    }
                }
            }
            found_missing
        }

        #[allow(clippy::too_many_arguments)]
        fn scan_node<'a>(
            ast: &'a Ast,
            sites_cache: &FunctionReferenceCache,
            scope_cache: &SyntacticScopeCache,
            n: NodeId,
            enclosing_scopes: &[EnclosingHoistedScope<'a>],
            enclosing_scope_idx: usize,
            missing_names: &LookupSet<JsString>,
            missing_bloom: &[u64; 64],
            active_hoisted: &mut Vec<u32>,
            local_scopes: &mut Vec<LookupMap<&'a JsString, u32>>,
            out: &mut WorkerHoistedResult,
            is_unit_root_hoisted: bool,
        ) -> bool {
            let token = n.get_token(ast);
            if token == Token::FUNCTION {
                let pushed_hoisted = if !is_unit_root_hoisted
                    && NodeUtil::is_hoisted_function_declaration(ast, n)
                {
                    let fn_name = n.get_first_child(ast).unwrap().get_string_ref(ast);
                    if !fn_name.is_empty()
                        && let Some(id) = local_scopes.last().and_then(|s| s.get(fn_name).copied())
                    {
                        active_hoisted.push(id);
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                let mut found_missing = false;
                if let Some(name_node) = n.get_first_child(ast) {
                    found_missing |= check_name_for_scan(
                        ast,
                        name_node,
                        enclosing_scopes,
                        enclosing_scope_idx,
                        missing_names,
                        missing_bloom,
                        active_hoisted,
                        local_scopes,
                        out,
                    );
                    if let Some(params) = name_node.get_next(ast) {
                        if params.has_children(ast) {
                            found_missing |= scan_node(
                                ast,
                                sites_cache,
                                scope_cache,
                                params,
                                enclosing_scopes,
                                enclosing_scope_idx,
                                missing_names,
                                missing_bloom,
                                active_hoisted,
                                local_scopes,
                                out,
                                false,
                            );
                        }
                        if let Some(body) = params.get_next(ast) {
                            if body.is_block(ast) {
                                // Rust-only (performance divergence): a cached non-delegating leaf
                                // body holds no nested functions or hoisted declarations, and
                                // `first_names` deduplicates every referenceable NAME/IMPORT_STAR.
                                if let Some(first_names) =
                                    cached_leaf_names(sites_cache, scope_cache, body)
                                {
                                    for &name in first_names {
                                        found_missing |= check_name_for_scan(
                                            ast,
                                            name,
                                            enclosing_scopes,
                                            enclosing_scope_idx,
                                            missing_names,
                                            missing_bloom,
                                            active_hoisted,
                                            local_scopes,
                                            out,
                                        );
                                    }
                                } else {
                                    // Scan direct children of `body` for hoisted function declarations.
                                    let mut nested_map: Option<LookupMap<&'a JsString, u32>> = None;
                                    let mut c = body.get_first_child(ast);
                                    while let Some(stmt) = c {
                                        if stmt.is_function(ast)
                                            && NodeUtil::is_hoisted_function_declaration(ast, stmt)
                                        {
                                            let fn_name = stmt
                                                .get_first_child(ast)
                                                .unwrap()
                                                .get_string_ref(ast);
                                            if !fn_name.is_empty() {
                                                let map = nested_map
                                                    .get_or_insert_with(LookupMap::default);
                                                map.entry(fn_name).or_insert_with(|| {
                                                    let local_idx = out.local_fns.len() as u32;
                                                    out.local_fns.push((fn_name.clone(), false));
                                                    WORKER_LOCAL_BIT | local_idx
                                                });
                                            }
                                        }
                                        c = stmt.get_next(ast);
                                    }
                                    let pushed_scope = if let Some(map) = nested_map {
                                        local_scopes.push(map);
                                        true
                                    } else {
                                        false
                                    };
                                    let mut c = body.get_first_child(ast);
                                    while let Some(stmt) = c {
                                        found_missing |= scan_node(
                                            ast,
                                            sites_cache,
                                            scope_cache,
                                            stmt,
                                            enclosing_scopes,
                                            enclosing_scope_idx,
                                            missing_names,
                                            missing_bloom,
                                            active_hoisted,
                                            local_scopes,
                                            out,
                                            false,
                                        );
                                        c = stmt.get_next(ast);
                                    }
                                    if pushed_scope {
                                        local_scopes.pop();
                                    }
                                }
                            } else {
                                found_missing |= scan_node(
                                    ast,
                                    sites_cache,
                                    scope_cache,
                                    body,
                                    enclosing_scopes,
                                    enclosing_scope_idx,
                                    missing_names,
                                    missing_bloom,
                                    active_hoisted,
                                    local_scopes,
                                    out,
                                    false,
                                );
                            }
                        }
                    }
                }
                if found_missing {
                    out.fns_with_missing.push(n);
                }
                if pushed_hoisted {
                    active_hoisted.pop();
                }
                return found_missing;
            }

            let mut found_missing = false;
            if token == Token::NAME || token == Token::IMPORT_STAR {
                found_missing |= check_name_for_scan(
                    ast,
                    n,
                    enclosing_scopes,
                    enclosing_scope_idx,
                    missing_names,
                    missing_bloom,
                    active_hoisted,
                    local_scopes,
                    out,
                );
            }

            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                let c_token = c.get_token(ast);
                if c_token == Token::NAME || c_token == Token::IMPORT_STAR {
                    found_missing |= check_name_for_scan(
                        ast,
                        c,
                        enclosing_scopes,
                        enclosing_scope_idx,
                        missing_names,
                        missing_bloom,
                        active_hoisted,
                        local_scopes,
                        out,
                    );
                    if let Some(gc) = c.get_first_child(ast) {
                        let mut sub = Some(gc);
                        while let Some(s) = sub {
                            found_missing |= scan_node(
                                ast,
                                sites_cache,
                                scope_cache,
                                s,
                                enclosing_scopes,
                                enclosing_scope_idx,
                                missing_names,
                                missing_bloom,
                                active_hoisted,
                                local_scopes,
                                out,
                                false,
                            );
                            sub = s.get_next(ast);
                        }
                    }
                } else if c.get_first_child(ast).is_some() || c_token == Token::FUNCTION {
                    found_missing |= scan_node(
                        ast,
                        sites_cache,
                        scope_cache,
                        c,
                        enclosing_scopes,
                        enclosing_scope_idx,
                        missing_names,
                        missing_bloom,
                        active_hoisted,
                        local_scopes,
                        out,
                        false,
                    );
                }
                child = c.get_next(ast);
            }
            found_missing
        }

        let scan_unit = |unit: &WorkUnit| -> Option<WorkerHoistedResult> {
            let mut out = WorkerHoistedResult {
                preassigned_missing: Vec::new(),
                edges: Vec::new(),
                local_fns: Vec::new(),
                fns_with_missing: Vec::new(),
                found_missing: false,
            };
            let mut active_hoisted = Vec::new();
            let mut local_scopes = Vec::new();
            let (node, is_root_hoisted) = if let Some(id) = unit.root_hoisted_id {
                active_hoisted.push(id);
                let target = if unit.node.is_export(ast) {
                    unit.node.get_first_child(ast).unwrap()
                } else {
                    unit.node
                };
                (target, true)
            } else {
                (unit.node, false)
            };
            let found_missing = scan_node(
                ast,
                sites_cache,
                scope_cache,
                node,
                &enclosing_scopes,
                unit.enclosing_scope,
                &missing_names,
                &missing_bloom,
                &mut active_hoisted,
                &mut local_scopes,
                &mut out,
                is_root_hoisted,
            );
            out.found_missing = found_missing;
            if found_missing && let Some(iife_fn) = unit.enclosing_iife {
                out.fns_with_missing.push(iife_fn);
            }
            if !out.found_missing
                && out.preassigned_missing.is_empty()
                && out.edges.is_empty()
                && out.local_fns.is_empty()
                && out.fns_with_missing.is_empty()
            {
                None
            } else {
                Some(out)
            }
        };

        let root_chars = crate::parallel_parse::root_source_chars(ast, js);
        let parallel_threads = if *crate::parallel_parse::PARALLEL_ANALYSIS
            != crate::parallel_parse::ParallelAnalysisMode::Off
            && root_chars >= 500_000
            && units.len() >= 16
        {
            crate::parallel_parse::parallel_thread_count_for_chars(
                units.len(),
                4,
                root_chars,
                500_000,
                8,
            )
        } else {
            1
        };
        let worker_results: Vec<(usize, WorkerHoistedResult)> = if parallel_threads > 1 {
            crate::parallel_parse::run_scoped_indexed(
                "closure-ic-hoist",
                parallel_threads,
                &units,
                |_idx, unit| scan_unit(unit),
            )
            .into_iter()
            .flatten()
            .collect()
        } else {
            units
                .iter()
                .enumerate()
                .filter_map(|(idx, unit)| scan_unit(unit).map(|r| (idx, r)))
                .collect()
        };

        // Merge pre-assigned and worker-local hoisted functions into a single reachability graph.
        let mut all_names = preassigned_names;
        let mut reaches = vec![false; all_names.len()];
        let mut rev_edges: Vec<Vec<u32>> = Vec::new();
        let mut fns_with_missing: LookupSet<NodeId> = LookupSet::default();
        let mut iifes_with_missing: LookupSet<NodeId> = LookupSet::default();
        let mut scopes_with_missing: LookupSet<usize> = LookupSet::default();
        let mut unit_has_missing: LookupSet<usize> = LookupSet::default();

        for (unit_idx, res) in worker_results {
            if res.found_missing {
                let unit = &units[unit_idx];
                if let Some(iife_fn) = unit.enclosing_iife {
                    iifes_with_missing.insert(iife_fn);
                }
                if unit.enclosing_scope != 0 {
                    scopes_with_missing.insert(unit.enclosing_scope);
                }
                if unit.enclosing_iife.is_none() && unit.enclosing_scope == 0 {
                    unit_has_missing.insert(unit_idx);
                }
            }
            let base = all_names.len() as u32;
            for (name, direct_missing) in res.local_fns {
                all_names.push(name);
                reaches.push(direct_missing);
            }
            for id in res.preassigned_missing {
                reaches[id as usize] = true;
            }
            for fn_node in res.fns_with_missing {
                fns_with_missing.insert(fn_node);
            }
            if rev_edges.len() < all_names.len() {
                rev_edges.resize_with(all_names.len(), Vec::new);
            }
            let remap = |id: u32| -> u32 {
                if id & WORKER_LOCAL_BIT != 0 {
                    base + (id & !WORKER_LOCAL_BIT)
                } else {
                    id
                }
            };
            for (caller, callee) in res.edges {
                let caller = remap(caller);
                let callee = remap(callee);
                if caller != callee {
                    rev_edges[callee as usize].push(caller);
                }
            }
        }

        // Propagate reachability backwards from hoisted functions that directly mention a missing
        // global to any hoisted function that can transitively jump to them.
        let mut worklist: Vec<u32> = reaches
            .iter()
            .enumerate()
            .filter_map(|(i, &r)| r.then_some(i as u32))
            .collect();
        while let Some(callee) = worklist.pop() {
            if let Some(callers) = rev_edges.get(callee as usize) {
                for &caller in callers {
                    if !reaches[caller as usize] {
                        reaches[caller as usize] = true;
                        worklist.push(caller);
                    }
                }
            }
        }

        let initial_missing_len = missing_names.len();
        let mut needed_names = missing_names;
        let mut bloom = missing_bloom;
        let mut global_needed_names: LookupSet<JsString> = LookupSet::default();
        let mut global_needed_bloom = [0u64; 64];
        let mut added_global_hoisted = false;
        for (id, reachable) in reaches.into_iter().enumerate() {
            if reachable {
                let name = &all_names[id];
                bloom_insert(&mut bloom, name);
                if !needed_names.contains(name) {
                    needed_names.insert(name.clone());
                    if id < global_hoisted_count {
                        added_global_hoisted = true;
                        bloom_insert(&mut global_needed_bloom, name);
                        global_needed_names.insert(name.clone());
                    }
                }
            }
        }

        // Collect all `FUNCTION` nodes whose subtree may reach a missing global directly or via a
        // hoisted jump. If BFS added no new hoisted function names, `fns_with_missing` is already
        // exact. If BFS added new global hoisted function names, first find any additional
        // containers (IIFEs / module bodies / top-level units) mentioning those global names; then
        // scan ONLY containers that mention a missing global or reachable global hoisted function
        // with the full `needed_names` set so unrelated IIFEs never pay for local-name collisions.
        let fns_with_needed_names = if needed_names.len() == initial_missing_len {
            fns_with_missing
        } else {
            fn mark_needed_fns(
                ast: &Ast,
                sites_cache: &FunctionReferenceCache,
                scope_cache: &SyntacticScopeCache,
                n: NodeId,
                needed_names: &LookupSet<JsString>,
                bloom: &[u64; 64],
                out: &mut Vec<NodeId>,
            ) -> bool {
                let token = n.get_token(ast);
                if token == Token::FUNCTION {
                    let mut found = false;
                    if let Some(name_node) = n.get_first_child(ast) {
                        let s = name_node.get_string_ref(ast);
                        if !s.is_empty() && bloom_contains(bloom, s) && needed_names.contains(s) {
                            found = true;
                        }
                        if let Some(params) = name_node.get_next(ast) {
                            if params.has_children(ast) {
                                found |= mark_needed_fns(
                                    ast,
                                    sites_cache,
                                    scope_cache,
                                    params,
                                    needed_names,
                                    bloom,
                                    out,
                                );
                            }
                            if let Some(body) = params.get_next(ast) {
                                if body.is_block(ast)
                                    && let Some(first_names) =
                                        cached_leaf_names(sites_cache, scope_cache, body)
                                {
                                    if !found {
                                        for &name in first_names {
                                            let s = name.get_string_ref(ast);
                                            if !s.is_empty()
                                                && bloom_contains(bloom, s)
                                                && needed_names.contains(s)
                                            {
                                                found = true;
                                                break;
                                            }
                                        }
                                    }
                                } else {
                                    found |= mark_needed_fns(
                                        ast,
                                        sites_cache,
                                        scope_cache,
                                        body,
                                        needed_names,
                                        bloom,
                                        out,
                                    );
                                }
                            }
                        }
                    }
                    if found {
                        out.push(n);
                    }
                    return found;
                }
                let mut found = (token == Token::NAME || token == Token::IMPORT_STAR) && {
                    let s = n.get_string_ref(ast);
                    !s.is_empty() && bloom_contains(bloom, s) && needed_names.contains(s)
                };
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    let c_token = c.get_token(ast);
                    if c_token == Token::NAME || c_token == Token::IMPORT_STAR {
                        let s = c.get_string_ref(ast);
                        if !s.is_empty() && bloom_contains(bloom, s) && needed_names.contains(s) {
                            found = true;
                        }
                        if let Some(gc) = c.get_first_child(ast) {
                            let mut sub = Some(gc);
                            while let Some(sub_n) = sub {
                                found |= mark_needed_fns(
                                    ast,
                                    sites_cache,
                                    scope_cache,
                                    sub_n,
                                    needed_names,
                                    bloom,
                                    out,
                                );
                                sub = sub_n.get_next(ast);
                            }
                        }
                    } else if c.get_first_child(ast).is_some() || c_token == Token::FUNCTION {
                        found |= mark_needed_fns(
                            ast,
                            sites_cache,
                            scope_cache,
                            c,
                            needed_names,
                            bloom,
                            out,
                        );
                    }
                    child = c.get_next(ast);
                }
                found
            }
            if added_global_hoisted {
                fn contains_any_name(
                    ast: &Ast,
                    sites_cache: &FunctionReferenceCache,
                    scope_cache: &SyntacticScopeCache,
                    n: NodeId,
                    names: &LookupSet<JsString>,
                    bloom: &[u64; 64],
                ) -> bool {
                    let token = n.get_token(ast);
                    if token == Token::FUNCTION {
                        if let Some(name_node) = n.get_first_child(ast) {
                            let s = name_node.get_string_ref(ast);
                            if !s.is_empty() && bloom_contains(bloom, s) && names.contains(s) {
                                return true;
                            }
                            if let Some(params) = name_node.get_next(ast) {
                                if params.has_children(ast)
                                    && contains_any_name(
                                        ast,
                                        sites_cache,
                                        scope_cache,
                                        params,
                                        names,
                                        bloom,
                                    )
                                {
                                    return true;
                                }
                                if let Some(body) = params.get_next(ast) {
                                    if body.is_block(ast)
                                        && let Some(first_names) =
                                            cached_leaf_names(sites_cache, scope_cache, body)
                                    {
                                        return first_names.iter().any(|&name| {
                                            let s = name.get_string_ref(ast);
                                            !s.is_empty()
                                                && bloom_contains(bloom, s)
                                                && names.contains(s)
                                        });
                                    }
                                    return contains_any_name(
                                        ast,
                                        sites_cache,
                                        scope_cache,
                                        body,
                                        names,
                                        bloom,
                                    );
                                }
                            }
                        }
                        return false;
                    }
                    if (token == Token::NAME || token == Token::IMPORT_STAR) && {
                        let s = n.get_string_ref(ast);
                        !s.is_empty() && bloom_contains(bloom, s) && names.contains(s)
                    } {
                        return true;
                    }
                    let mut child = n.get_first_child(ast);
                    while let Some(c) = child {
                        let c_token = c.get_token(ast);
                        if c_token == Token::NAME || c_token == Token::IMPORT_STAR {
                            let s = c.get_string_ref(ast);
                            if !s.is_empty() && bloom_contains(bloom, s) && names.contains(s) {
                                return true;
                            }
                            if let Some(gc) = c.get_first_child(ast) {
                                let mut sub = Some(gc);
                                while let Some(sub_n) = sub {
                                    if contains_any_name(
                                        ast,
                                        sites_cache,
                                        scope_cache,
                                        sub_n,
                                        names,
                                        bloom,
                                    ) {
                                        return true;
                                    }
                                    sub = sub_n.get_next(ast);
                                }
                            }
                        } else if (c.get_first_child(ast).is_some() || c_token == Token::FUNCTION)
                            && contains_any_name(ast, sites_cache, scope_cache, c, names, bloom)
                        {
                            return true;
                        }
                        child = c.get_next(ast);
                    }
                    false
                }
                let scan_global_hit = |idx: usize, unit: &WorkUnit| -> Option<()> {
                    let already = unit
                        .enclosing_iife
                        .is_some_and(|f| iifes_with_missing.contains(&f))
                        || (unit.enclosing_scope != 0
                            && scopes_with_missing.contains(&unit.enclosing_scope))
                        || unit_has_missing.contains(&idx);
                    if already {
                        return None;
                    }
                    contains_any_name(
                        ast,
                        sites_cache,
                        scope_cache,
                        unit.node,
                        &global_needed_names,
                        &global_needed_bloom,
                    )
                    .then_some(())
                };
                let extra_hits: Vec<usize> = if parallel_threads > 1 {
                    crate::parallel_parse::run_scoped_indexed(
                        "closure-ic-ghit",
                        parallel_threads,
                        &units,
                        |idx, unit| scan_global_hit(idx, unit),
                    )
                    .into_iter()
                    .flat_map(|batch| batch.into_iter().map(|(idx, ())| idx))
                    .collect()
                } else {
                    units
                        .iter()
                        .enumerate()
                        .filter_map(|(idx, unit)| scan_global_hit(idx, unit).map(|()| idx))
                        .collect()
                };
                for idx in extra_hits {
                    let unit = &units[idx];
                    if let Some(iife_fn) = unit.enclosing_iife {
                        iifes_with_missing.insert(iife_fn);
                    }
                    if unit.enclosing_scope != 0 {
                        scopes_with_missing.insert(unit.enclosing_scope);
                    }
                    if unit.enclosing_iife.is_none() && unit.enclosing_scope == 0 {
                        unit_has_missing.insert(idx);
                    }
                }
            }
            let scan_needed = |unit: &WorkUnit| -> Option<Vec<NodeId>> {
                let mut out = Vec::new();
                let found = mark_needed_fns(
                    ast,
                    sites_cache,
                    scope_cache,
                    unit.node,
                    &needed_names,
                    &bloom,
                    &mut out,
                );
                if found && let Some(iife_fn) = unit.enclosing_iife {
                    out.push(iife_fn);
                }
                (!out.is_empty()).then_some(out)
            };
            let mut set = fns_with_missing;
            let active_units: Vec<usize> = units
                .iter()
                .enumerate()
                .filter_map(|(idx, unit)| {
                    let in_missing_container = unit
                        .enclosing_iife
                        .is_some_and(|f| iifes_with_missing.contains(&f))
                        || (unit.enclosing_scope != 0
                            && scopes_with_missing.contains(&unit.enclosing_scope))
                        || unit_has_missing.contains(&idx);
                    in_missing_container.then_some(idx)
                })
                .collect();
            if parallel_threads > 1 && active_units.len() >= 16 {
                for batch in crate::parallel_parse::run_scoped_indexed(
                    "closure-ic-fns",
                    parallel_threads,
                    &active_units,
                    |_i, &idx| scan_needed(&units[idx]),
                ) {
                    for (_, fns) in batch {
                        for fn_node in fns {
                            set.insert(fn_node);
                        }
                    }
                }
            } else {
                for idx in active_units {
                    if let Some(fns) = scan_needed(&units[idx]) {
                        for fn_node in fns {
                            set.insert(fn_node);
                        }
                    }
                }
            }
            set
        };

        Self {
            needed_names,
            bloom,
            fns_with_needed_names,
        }
    }
}

impl Behavior for MissingGlobalsBehavior {
    fn allows_pass_over(&self) -> bool {
        true
    }

    fn scope_exits_change_only_their_scopes(&self) -> bool {
        true
    }

    #[inline]
    fn needs_name(&self, ast: &Ast, node: NodeId) -> bool {
        let name = node.get_string_ref(ast);
        bloom_contains(&self.bloom, name) && self.needed_names.contains(name)
    }

    #[inline]
    fn can_skip_entire_function_subtree(&self, fn_node: NodeId) -> bool {
        !self.fns_with_needed_names.contains(&fn_node)
    }

    fn after_exit_scope(&mut self, _t: &mut NodeTraversal<'_>, _reference_map: &dyn ReferenceMap) {}
}

/// Rust-only (performance divergence): `InferConsts` only sets monotone `declared_constant_var`
/// and `inferred_constant_var` flags, so variables already marked inferred-const whose declared
/// status cannot change need no reference collection on subsequent rounds.
pub(crate) fn var_needs_const_analysis(compiler: &AbstractCompiler, v: VarId) -> bool {
    if v.is_implicit_goog_namespace(compiler) {
        return false;
    }
    let Some(name_node) = v.get_name_node(compiler) else {
        return v.get_jsdoc_info(compiler).is_some_and(|d| d.is_constant());
    };
    if !name_node.is_inferred_constant_var(compiler) {
        return true;
    }
    !name_node.is_declared_constant_var(compiler)
        && (name_node
            .get_parent(compiler)
            .is_some_and(|p| p.is_const(compiler))
            || v.get_jsdoc_info(compiler).is_some_and(|d| d.is_constant()))
}

/// Attaches the CONST_VAR annotation to any variable that's
/// 1) Provably well-defined and assigned once in its lifetime.
/// 2) Annotated 'const'
/// 3) Declared with the 'const' keyword.
///
/// These 3 are considered semantically equivalent. Notice that a variable in a loop is never
/// considered const.
///
/// Note that criteria (1) is only used for normal code, not externs.
#[derive(Debug, Default)]
pub struct InferConsts;

impl InferConsts {
    // port: InferConsts#InferConsts
    pub fn new(_compiler: &AbstractCompiler) -> Self {
        Self
    }

    // port: InferConsts#considerVar
    fn consider_var(
        &mut self,
        compiler: &mut AbstractCompiler,
        v: VarId,
        ref_collection: Option<&ReferenceCollection>,
    ) {
        if v.is_implicit_goog_namespace(compiler) {
            return; // no name node for provided variables.
        }

        let name_node = v.get_name_node(compiler);
        if !name_node.is_some_and(|n| n.is_declared_constant_var(compiler)) {
            let doc_info = v.get_jsdoc_info(compiler);
            if doc_info.is_some_and(|doc_info| doc_info.is_constant()) {
                name_node
                    .expect("InferConsts#considerVar nameNode")
                    .set_declared_constant_var(compiler, true);
            } else if name_node
                .is_some_and(|name_node| name_node.get_parent(compiler).unwrap().is_const(compiler))
            {
                name_node.unwrap().set_declared_constant_var(compiler, true);
            }
        }

        if !name_node.is_some_and(|n| n.is_inferred_constant_var(compiler))
            && Self::is_inferred_const(compiler, v, ref_collection)
        {
            name_node.unwrap().set_inferred_constant_var(compiler, true);
        }
    }

    // port: InferConsts#isInferredConst
    fn is_inferred_const(
        compiler: &mut AbstractCompiler,
        v: VarId,
        ref_collection: Option<&ReferenceCollection>,
    ) -> bool {
        let name_node = v.get_name_node(compiler);
        let (Some(name_node), Some(ref_collection)) = (name_node, ref_collection) else {
            return false;
        };
        if !ref_collection.is_assigned_once_in_lifetime(compiler) {
            return false;
        }

        if v.is_implicit_goog_namespace(compiler) {
            return false;
        }

        let declaration_type = v.declaration_type(compiler);
        match declaration_type {
            Some(Token::LET) => {
                // Check that non-destructuring let names are actually assigned at declaration.
                !name_node.get_parent(compiler).unwrap().is_let(compiler)
                    || name_node.has_children(compiler)
            }
            Some(
                Token::CONST
                | Token::CATCH
                | Token::CLASS
                | Token::PARAM_LIST // Parameters cannot be referenced before declaration.
                | Token::FUNCTION, // Function hoisting means no references before declaration.
            ) => true,
            Some(Token::IMPORT) => {
                // ES module exports are mutable.
                // TODO(lharker): make this check smarter if we start optimizing unrewritten
                // modules.
                false
            }
            Some(Token::VAR) => {
                // var hoisting requires this extra work to make sure the 'declaration' is also the
                // first reference.
                ref_collection.first_reference_is_assigning_declaration(compiler)
                    && ref_collection.is_well_defined(compiler)
            }
            // Java's switch on a null enum throws NullPointerException before any case.
            None => panic!("NullPointerException: InferConsts#isInferredConst declarationType"),
            Some(declaration_type) => {
                panic!("Unrecognized declaration type {declaration_type}")
            }
        }
    }

    /// Rust-only (performance divergence): `isInferredConst` of a variable from its precomputed
    /// `(assigned_once, first_is_init_decl, well_defined)` reference summary, or `None` where Java
    /// would throw (`InferConstsHandoff`).
    fn inferred_const_from_summary(
        compiler: &AbstractCompiler,
        v: VarId,
        assigned_once: bool,
        first_is_init_decl: bool,
        well_defined: bool,
    ) -> Option<bool> {
        let name_node = v.get_name_node(compiler)?;
        if !assigned_once || v.is_implicit_goog_namespace(compiler) {
            return Some(false);
        }
        // AbstractVar#declarationType without its checkState.
        let mut current = v.get_node(compiler);
        let declaration_type = loop {
            match current {
                Some(n)
                    if matches!(
                        n.get_token(compiler),
                        Token::VAR
                            | Token::LET
                            | Token::CONST
                            | Token::FUNCTION
                            | Token::CLASS
                            | Token::CATCH
                            | Token::IMPORT
                            | Token::PARAM_LIST
                    ) =>
                {
                    break n.get_token(compiler);
                }
                Some(n) => current = n.get_parent(compiler),
                None => return None,
            }
        };
        Some(match declaration_type {
            Token::LET => {
                !name_node.get_parent(compiler).unwrap().is_let(compiler)
                    || name_node.has_children(compiler)
            }
            Token::CONST | Token::CATCH | Token::CLASS | Token::PARAM_LIST | Token::FUNCTION => {
                true
            }
            Token::IMPORT => false,
            Token::VAR => first_is_init_decl && well_defined,
            _ => return None,
        })
    }

    /// Rust-only (performance divergence): `isInferredConst` of a variable with a name node and
    /// all of its `references`, or None where Java would throw (`InferConstsHandoff`).
    pub(crate) fn inferred_const_from_references(
        compiler: &mut AbstractCompiler,
        v: VarId,
        references: &ReferenceCollection,
    ) -> Option<bool> {
        let name_node = v.get_name_node(compiler)?;
        if !references.is_assigned_once_in_lifetime(compiler) {
            return Some(false);
        }
        if v.is_implicit_goog_namespace(compiler) {
            return Some(false);
        }
        // AbstractVar#declarationType without its checkState.
        let mut current = v.get_node(compiler);
        let declaration_type = loop {
            match current {
                Some(n)
                    if matches!(
                        n.get_token(compiler),
                        Token::VAR
                            | Token::LET
                            | Token::CONST
                            | Token::FUNCTION
                            | Token::CLASS
                            | Token::CATCH
                            | Token::IMPORT
                            | Token::PARAM_LIST
                    ) =>
                {
                    break n.get_token(compiler);
                }
                Some(n) => current = n.get_parent(compiler),
                None => return None,
            }
        };
        Some(match declaration_type {
            Token::LET => {
                !name_node.get_parent(compiler).unwrap().is_let(compiler)
                    || name_node.has_children(compiler)
            }
            Token::CONST | Token::CATCH | Token::CLASS | Token::PARAM_LIST | Token::FUNCTION => {
                true
            }
            Token::IMPORT => false,
            Token::VAR => {
                references.first_reference_is_assigning_declaration(compiler)
                    && references.is_well_defined(compiler)
            }
            _ => return None,
        })
    }

    /// Rust-only (performance divergence): what `considerVar` sets for a variable with a name
    /// node given `isInferredConst` (`answer`, None when its name node is already inferred
    /// constant): `(name node, declared, inferred)`, or None when it sets nothing.
    #[inline]
    fn decide(
        compiler: &AbstractCompiler,
        v: VarId,
        answer: Option<bool>,
    ) -> Option<(NodeId, bool, bool)> {
        if v.is_implicit_goog_namespace(compiler) {
            return None;
        }
        let name_node = v.get_name_node(compiler)?;
        let declared = !name_node.is_declared_constant_var(compiler)
            && (name_node.get_parent(compiler).unwrap().is_const(compiler)
                || v.get_jsdoc_info(compiler).is_some_and(|d| d.is_constant()));
        let inferred = !name_node.is_inferred_constant_var(compiler)
            && answer.expect("an answer for a name node not inferred constant");
        (declared || inferred).then_some((name_node, declared, inferred))
    }

    /// `considerVar` for every variable of the code from `handoff`, applying constant flags in
    /// place without allocating an intermediate `decisions` vector.
    fn consider_handed_off(
        compiler: &mut AbstractCompiler,
        handoff: &InferConstsHandoff,
        include_globals: bool,
    ) {
        for &(v, answer, is_global) in &handoff.vars {
            if !include_globals && is_global {
                continue;
            }
            if let Some((name_node, declared, inferred)) = Self::decide(compiler, v, answer) {
                if declared {
                    name_node.set_declared_constant_var(compiler, true);
                }
                if inferred {
                    name_node.set_inferred_constant_var(compiler, true);
                }
            }
        }
        for &(name_node, declared, inferred) in &handoff.leaf_decisions {
            if declared && !name_node.is_declared_constant_var(compiler) {
                name_node.set_declared_constant_var(compiler, true);
            }
            if inferred && !name_node.is_inferred_constant_var(compiler) {
                name_node.set_inferred_constant_var(compiler, true);
            }
        }
    }

    /// Rust-only (performance divergence): collects references only for excluded global variables
    /// whose answers were omitted from `InferConstsHandoff`.
    fn collect_and_consider_globals(
        &mut self,
        compiler: &mut AbstractCompiler,
        js: NodeId,
        missing_globals: LookupSet<NodeId>,
        missing_list: &[NodeId],
    ) {
        let behavior = MissingGlobalsBehavior::new(compiler, js, missing_list);
        let mut scope_creator = SyntacticScopeCreator::new();
        let mut collector = ReferenceCollector::new_with_filter(
            compiler,
            behavior,
            &mut scope_creator,
            Box::new(move |compiler, v| {
                v.get_scope(compiler).is_global(compiler)
                    && v.get_name_node(compiler)
                        .is_some_and(|n| missing_globals.contains(&n))
            }),
        );
        collector.reuse_reference_sites();
        collector.process(compiler, js);

        for v in collector.get_all_symbols() {
            self.consider_var(compiler, v, collector.get_references(v));
        }
    }

    /// Rust-only (verify mode): computes `(name_node, declared, inferred)` decisions for excluded
    /// global variables without mutating AST flags.
    fn collect_global_decisions_for_verify(
        compiler: &mut AbstractCompiler,
        js: NodeId,
        missing_globals: LookupSet<NodeId>,
        missing_list: &[NodeId],
    ) -> Vec<(NodeId, bool, bool)> {
        let behavior = MissingGlobalsBehavior::new(compiler, js, missing_list);
        let mut scope_creator = SyntacticScopeCreator::new();
        let mut collector = ReferenceCollector::new_with_filter(
            compiler,
            behavior,
            &mut scope_creator,
            Box::new(move |compiler, v| {
                v.get_scope(compiler).is_global(compiler)
                    && v.get_name_node(compiler)
                        .is_some_and(|n| missing_globals.contains(&n))
            }),
        );
        collector.reuse_reference_sites();
        collector.process(compiler, js);

        let mut decisions = Vec::new();
        for v in collector.get_all_symbols() {
            let Some(name_node) = v.get_name_node(compiler) else {
                continue;
            };
            let answer = if name_node.is_inferred_constant_var(compiler) {
                None
            } else {
                Some(Self::is_inferred_const(
                    compiler,
                    v,
                    collector.get_references(v),
                ))
            };
            if let Some(decision) = Self::decide(compiler, v, answer) {
                decisions.push(decision);
            }
        }
        decisions
    }

    /// The constant flags of every NAME or IMPORT_STAR node below `root` that has any.
    fn constant_flags(compiler: &AbstractCompiler, root: NodeId) -> IndexMap<NodeId, (bool, bool)> {
        let mut flags = IndexMap::default();
        let mut pending = vec![root];
        while let Some(n) = pending.pop() {
            if n.is_name(compiler) || n.is_import_star(compiler) {
                let declared = n.is_declared_constant_var(compiler);
                let inferred = n.is_inferred_constant_var(compiler);
                if declared || inferred {
                    flags.insert(n, (declared, inferred));
                }
            }
            pending.extend(n.children(compiler));
        }
        flags
    }

    // port: InferConsts#process (the reference collection and the considerVar calls for the code)
    fn collect_and_consider_with(
        &mut self,
        compiler: &mut AbstractCompiler,
        js: NodeId,
        behavior: InferConstsBehavior,
    ) {
        let mut scope_creator = SyntacticScopeCreator::new();
        let mut collector = ReferenceCollector::new_with_filter(
            compiler,
            behavior,
            &mut scope_creator,
            Box::new(var_needs_const_analysis),
        );
        collector.reuse_reference_sites();
        collector.process(compiler, js);

        for v in collector.get_all_symbols() {
            self.consider_var(compiler, v, collector.get_references(v));
        }
    }

    fn collect_and_consider(&mut self, compiler: &mut AbstractCompiler, js: NodeId) {
        if *crate::reference_collector::VRC_PARALLEL_LEAF_MODE
            == crate::parallel_parse::ParallelAnalysisMode::Verify
        {
            let before = Self::constant_flags(compiler, js);
            self.collect_and_consider_with(
                compiler,
                js,
                InferConstsBehavior {
                    leaf_fast_path: true,
                    force_precompute_small: true,
                },
            );
            let fast_after = Self::constant_flags(compiler, js);
            for &node in fast_after.keys() {
                let (declared, inferred) = before.get(&node).copied().unwrap_or((false, false));
                node.set_declared_constant_var(compiler, declared);
                node.set_inferred_constant_var(compiler, inferred);
            }
            self.collect_and_consider_with(
                compiler,
                js,
                InferConstsBehavior {
                    leaf_fast_path: false,
                    force_precompute_small: false,
                },
            );
            let serial_after = Self::constant_flags(compiler, js);
            if fast_after != serial_after {
                let nodes: IndexSet<NodeId> = fast_after
                    .keys()
                    .chain(serial_after.keys())
                    .copied()
                    .collect();
                let mut differences = Vec::new();
                for n in nodes {
                    let fast = fast_after.get(&n).copied().unwrap_or_default();
                    let serial = serial_after.get(&n).copied().unwrap_or_default();
                    if fast != serial {
                        differences.push(format!(
                            "{} (declared, inferred): before {:?}, fast {:?}, serial {:?}",
                            n.to_string(compiler),
                            before.get(&n).copied().unwrap_or_default(),
                            fast,
                            serial
                        ));
                    }
                }
                panic!(
                    "CLOSURE_RS_VRC_PARALLEL_LEAF=verify: InferConsts constant flags differ:\n{}",
                    differences.join("\n")
                );
            }
            return;
        }
        self.collect_and_consider_with(
            compiler,
            js,
            InferConstsBehavior {
                leaf_fast_path: true,
                force_precompute_small: false,
            },
        );
    }
}

impl CompilerPass for InferConsts {
    // port: InferConsts#process
    fn process(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, js: NodeId) {
        let handoff = compiler.infer_consts_handoff.take().and_then(|handoff| {
            let (missing_globals, missing_list, extra_decisions) =
                handoff.missing_globals_if_usable(compiler, js)?;
            Some((handoff, missing_globals, missing_list, extra_decisions))
        });
        match (handoff, *HANDOFF_MODE) {
            (Some((handoff, missing_globals, missing_list, extra_decisions)), HandoffMode::On) => {
                Self::consider_handed_off(
                    compiler,
                    &handoff,
                    !handoff.global_hoisted_jump_from_externs,
                );
                for (name_node, declared, inferred) in extra_decisions {
                    if declared {
                        name_node.set_declared_constant_var(compiler, true);
                    }
                    if inferred {
                        name_node.set_inferred_constant_var(compiler, true);
                    }
                }
                if !missing_list.is_empty() {
                    self.collect_and_consider_globals(compiler, js, missing_globals, &missing_list);
                }
            }
            (
                Some((handoff, missing_globals, missing_list, extra_decisions)),
                HandoffMode::Verify,
            ) => {
                let before = Self::constant_flags(compiler, js);
                let mut expected = before.clone();
                for (name_node, declared, inferred) in handoff
                    .decisions(compiler, !handoff.global_hoisted_jump_from_externs)
                    .into_iter()
                    .chain(extra_decisions)
                {
                    let entry = expected.entry(name_node).or_insert((false, false));
                    entry.0 |= declared;
                    entry.1 |= inferred;
                }
                if !missing_list.is_empty() {
                    for (name_node, declared, inferred) in Self::collect_global_decisions_for_verify(
                        compiler,
                        js,
                        missing_globals,
                        &missing_list,
                    ) {
                        let entry = expected.entry(name_node).or_insert((false, false));
                        entry.0 |= declared;
                        entry.1 |= inferred;
                    }
                }
                self.collect_and_consider(compiler, js);
                let after = Self::constant_flags(compiler, js);
                if after != expected {
                    let nodes: IndexSet<NodeId> =
                        after.keys().chain(expected.keys()).copied().collect();
                    let mut differences = Vec::new();
                    for n in nodes {
                        let collected = after.get(&n).copied().unwrap_or_default();
                        let handed_off = expected.get(&n).copied().unwrap_or_default();
                        if collected != handed_off {
                            differences.push(format!(
                                "{} (declared, inferred): before {:?}, collected {:?}, handed off {:?}",
                                n.to_string(compiler),
                                before.get(&n).copied().unwrap_or_default(),
                                collected,
                                handed_off
                            ));
                        }
                    }
                    panic!(
                        "CLOSURE_RS_INFER_CONSTS_HANDOFF=verify: constant flags differ:\n{}",
                        differences.join("\n")
                    );
                }
            }
            _ => self.collect_and_consider(compiler, js),
        }

        let global_externs_scope =
            SyntacticScopeCreator::new().create_scope(compiler, externs, None);
        for v in global_externs_scope.get_all_symbols(compiler) {
            self.consider_var(compiler, v, None);
        }
    }
}
