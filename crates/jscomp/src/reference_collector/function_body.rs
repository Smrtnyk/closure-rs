/*
 * Copyright 2026 The closure-rs Authors.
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

//! Rust-only (performance divergence): the ordered NAME sites and basic-block boundaries in a
//! block whose descendants use NodeTraversal's plain child loop. The block itself still
//! runs through NodeTraversal, including scope creation and its mutating exit callback.

use super::is_non_local_module_specifier_name;
use crate::abstract_compiler::AbstractCompiler;
use crate::basic_block::BasicBlock;
use crate::evaluation_order::EvaluationOrder;
use crate::node_traversal::has_traversal_handler;
use crate::node_util::NodeUtil;
use crate::syntactic_scope_cache::SyntacticScopeCache;
use closure_rhino::fast_hash::{IndexMap, IndexSet, LookupMap};
use closure_rhino::js_string::JsString;
use closure_rhino::node::{Ast, NodeId};
use closure_rhino::token::Token;
use std::sync::Arc;

const TAG_SHIFT: u32 = 29;
const TAG_REFERENCE: u32 = 0 << TAG_SHIFT;
const TAG_ENTER_BLOCK: u32 = 1 << TAG_SHIFT;
const TAG_EXIT_BLOCK: u32 = 2 << TAG_SHIFT;
const TAG_ENTER_EMPTY_SCOPE: u32 = 3 << TAG_SHIFT;
const TAG_EXIT_EMPTY_SCOPE: u32 = 4 << TAG_SHIFT;
const TAG_ENTER_SCOPE: u32 = 5 << TAG_SHIFT;
const TAG_EXIT_SCOPE: u32 = 6 << TAG_SHIFT;
const TAG_DELEGATE: u32 = 7 << TAG_SHIFT;
const PAYLOAD_MASK: u32 = (1 << TAG_SHIFT) - 1;

/// `CLOSURE_RS_DELEGATING_SITES=verify`: every use of kept delegating sites collects them again
/// and checks that they are the same.
fn verifying_delegating_sites() -> bool {
    static VERIFY: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        std::env::var("CLOSURE_RS_DELEGATING_SITES").as_deref() == Ok("verify")
    });
    *VERIFY
}

/// Compact 8-byte site record for cached reference-collection replay.
#[derive(Clone, Copy)]
pub(crate) struct Site(NodeId, u32);

pub(super) enum SiteKind {
    Reference(NodeId, u32),
    EnterBlock(NodeId),
    ExitBlock(NodeId),
    EnterEmptyScope(NodeId),
    ExitEmptyScope,
    /// A nested scope that declares `let`/`const` bindings.
    EnterScope(NodeId),
    ExitScope,
    /// A node the replay hands back to the traversal (`FunctionBodySites::collect_delegating`).
    Delegate(NodeId),
}

impl Site {
    #[inline]
    fn reference(node: NodeId, slot: u32) -> Option<Self> {
        (slot <= PAYLOAD_MASK).then_some(Self(node, TAG_REFERENCE | slot))
    }

    #[inline]
    fn enter_block(node: NodeId) -> Self {
        Self(node, TAG_ENTER_BLOCK)
    }

    #[inline]
    fn exit_block(node: NodeId) -> Self {
        Self(node, TAG_EXIT_BLOCK)
    }

    #[inline]
    fn enter_empty_scope(node: NodeId) -> Self {
        Self(node, TAG_ENTER_EMPTY_SCOPE)
    }

    #[inline]
    fn exit_empty_scope(node: NodeId) -> Self {
        Self(node, TAG_EXIT_EMPTY_SCOPE)
    }

    #[inline]
    fn enter_scope(node: NodeId) -> Self {
        Self(node, TAG_ENTER_SCOPE)
    }

    #[inline]
    fn exit_scope(node: NodeId) -> Self {
        Self(node, TAG_EXIT_SCOPE)
    }

    #[inline]
    fn delegate(node: NodeId) -> Self {
        Self(node, TAG_DELEGATE)
    }

    #[inline]
    pub(super) fn decode(self) -> SiteKind {
        match self.1 & !PAYLOAD_MASK {
            TAG_REFERENCE => SiteKind::Reference(self.0, self.1 & PAYLOAD_MASK),
            TAG_ENTER_BLOCK => SiteKind::EnterBlock(self.0),
            TAG_EXIT_BLOCK => SiteKind::ExitBlock(self.0),
            TAG_ENTER_EMPTY_SCOPE => SiteKind::EnterEmptyScope(self.0),
            TAG_EXIT_EMPTY_SCOPE => SiteKind::ExitEmptyScope,
            TAG_ENTER_SCOPE => SiteKind::EnterScope(self.0),
            TAG_EXIT_SCOPE => SiteKind::ExitScope,
            _ => SiteKind::Delegate(self.0),
        }
    }
}

pub(crate) struct FunctionBodySites {
    /// First occurrence of each spelling in the order in which the collector visits it.
    pub(crate) first_names: Box<[NodeId]>,
    pub(super) sites: Box<[Site]>,
    /// Whether a scope nested in the body declares `let`/`const` bindings (`SiteKind::EnterScope`).
    /// The names of such a body resolve in more than one scope, and the scopes that declare
    /// bindings have exits a behavior acts on: only `collect_body_from_sites` handles that.
    pub(crate) declares_in_nested_scopes: bool,
    /// Whether a spelling that a `let` or `const` of a nested scope declares also has a site
    /// outside that scope: the replay, which binds a spelling once (`replay_scoped_body_sites`),
    /// then cannot be used, and neither can the spellings of the sites tell the names declared in
    /// the body from the free ones. In a normalized tree every declared name is unique, but an
    /// undeclared name keeps its spelling.
    pub(crate) nested_names_escape: bool,
    /// Rust-only (performance divergence): whether the sites hand nodes back to the traversal
    /// (`SiteKind::Delegate`, `collect_delegating`); only `replay_scoped_body_sites` replays
    /// them, and such sites are kept apart from the others (`FunctionReferenceCache`).
    pub(crate) has_delegates: bool,
}

/// The innermost scope around a node of a function body.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Nested {
    /// The scope of the body itself.
    No,
    /// A nested scope without bindings.
    Empty,
    /// A nested scope that declares `let`/`const` bindings.
    Declaring,
}

/// Rust-only (performance divergence): reusable per-thread spelling->slot table for
/// `FunctionBodySites::collect_sites`. Functions with at most `INLINE_NAMES` distinct spellings
/// scan a small Vec directly without hashing or clearing a hash table; larger functions spill into
/// a reused `LookupMap` (single-indirection `hashbrown`, capped in capacity on return).
#[derive(Default)]
struct NameTable {
    inline_names: Vec<JsString>,
    first_nodes: Vec<NodeId>,
    spilled: LookupMap<JsString, u32>,
    is_spilled: bool,
}

impl NameTable {
    const INLINE_NAMES: usize = 8;

    #[inline]
    fn clear(&mut self) {
        self.inline_names.clear();
        self.first_nodes.clear();
        if self.is_spilled {
            if self.spilled.capacity() > 256 {
                self.spilled = LookupMap::with_capacity(64);
            } else {
                self.spilled.clear();
            }
            self.is_spilled = false;
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.first_nodes.len()
    }

    #[inline]
    fn intern(&mut self, spelling: &JsString, node: NodeId) -> Option<u32> {
        if !self.is_spilled {
            for (i, existing) in self.inline_names.iter().enumerate() {
                if existing == spelling {
                    return Some(i as u32);
                }
            }
            let slot = self.first_nodes.len() as u32;
            if self.inline_names.len() < Self::INLINE_NAMES {
                self.inline_names.push(spelling.clone());
                self.first_nodes.push(node);
                return Some(slot);
            }
            self.is_spilled = true;
            for (i, existing) in self.inline_names.drain(..).enumerate() {
                self.spilled.insert(existing, i as u32);
            }
            self.spilled.insert(spelling.clone(), slot);
            self.first_nodes.push(node);
            return Some(slot);
        }
        if let Some(&slot) = self.spilled.get(spelling) {
            return Some(slot);
        }
        let slot = u32::try_from(self.first_nodes.len()).ok()?;
        self.spilled.insert(spelling.clone(), slot);
        self.first_nodes.push(node);
        Some(slot)
    }
}

impl FunctionBodySites {
    fn collect(ast: &Ast, body: NodeId) -> Option<Self> {
        Self::collect_in_mode(ast, body, false)
    }

    /// Rust-only (performance divergence): the sites of a block that also holds functions,
    /// classes, catch clauses, default values or destructuring targets. Each such node is a
    /// `SiteKind::Delegate`, which the replay hands back to the traversal at its place (with
    /// the scopes and basic blocks around it entered), so that its subtree is traversed as
    /// before; the sites cover the rest of the block. A function or class declared in a nested
    /// scope makes that scope one that declares bindings.
    fn collect_delegating(ast: &Ast, body: NodeId) -> Option<Self> {
        Self::collect_in_mode(ast, body, true)
    }

    fn collect_in_mode(ast: &Ast, body: NodeId, delegate: bool) -> Option<Self> {
        thread_local! {
            /// Rust-only (performance divergence): the buffers the sites and spellings of a body
            /// are collected in, kept between bodies so that they do not grow by doubling for
            /// each one; the outputs are copied out at their exact size.
            static SCRATCH: std::cell::Cell<Option<(Vec<Site>, NameTable)>> =
                const { std::cell::Cell::new(None) };
        }
        let (mut sites, mut names) = SCRATCH.take().unwrap_or_default();
        sites.clear();
        names.clear();
        let collected = Self::collect_sites(ast, body, delegate, &mut names, &mut sites);
        names.clear();
        SCRATCH.set(Some((sites, names)));
        collected
    }

    fn collect_sites(
        ast: &Ast,
        body: NodeId,
        delegate: bool,
        names: &mut NameTable,
        sites: &mut Vec<Site>,
    ) -> Option<Self> {
        let mut child = body.get_first_child(ast);
        while let Some(n) = child {
            if !Self::collect_node(ast, n, body, Nested::No, delegate, names, sites) {
                return None;
            }
            child = n.get_next(ast);
        }
        let declares_in_nested_scopes = sites
            .iter()
            .any(|site| matches!(site.decode(), SiteKind::EnterScope(_)));
        let nested_names_escape =
            declares_in_nested_scopes && Self::nested_declaration_escapes(ast, sites, names.len());
        let has_delegates = delegate
            && sites
                .iter()
                .any(|site| matches!(site.decode(), SiteKind::Delegate(_)));
        Some(Self {
            first_names: names.first_nodes.as_slice().into(),
            sites: sites.as_slice().into(),
            declares_in_nested_scopes,
            nested_names_escape,
            has_delegates,
        })
    }

    /// Whether a spelling that a `let` or `const` of a nested scope declares has a site outside
    /// that scope. A scope covers the sites between its entry and its exit.
    fn nested_declaration_escapes(ast: &Ast, sites: &[Site], spellings: usize) -> bool {
        // Per spelling: its first and last site, and the entry and exit of the nested scope that
        // declares it, once found (the exit is filled in when the scope is left).
        let mut range: Vec<(u32, u32)> = vec![(u32::MAX, 0); spellings];
        let mut declared_in: Vec<Option<usize>> = vec![None; spellings];
        // The entries and exits of the declaring scopes, and the open ones.
        let mut scopes: Vec<(u32, u32)> = Vec::new();
        let mut open: Vec<usize> = Vec::new();
        for (index, site) in sites.iter().enumerate() {
            let index = index as u32;
            match site.decode() {
                SiteKind::Reference(name, slot) => {
                    let slot = slot as usize;
                    let (first, last) = &mut range[slot];
                    *first = (*first).min(index);
                    *last = index;
                    if let Some(&scope) = open.last()
                        && declared_in[slot].is_none()
                        && name
                            .get_parent(ast)
                            .is_some_and(|p| p.is_let(ast) || p.is_const(ast))
                    {
                        declared_in[slot] = Some(scope);
                    }
                }
                SiteKind::EnterScope(_) => {
                    open.push(scopes.len());
                    scopes.push((index, u32::MAX));
                }
                SiteKind::ExitScope => {
                    let scope = open.pop().expect("balanced scopes");
                    scopes[scope].1 = index;
                }
                _ => {}
            }
        }
        declared_in
            .iter()
            .zip(&range)
            .any(|(scope, &(first, last))| {
                scope.is_some_and(|scope| {
                    let (entry, exit) = scopes[scope];
                    first < entry || last > exit
                })
            })
    }

    /// Whether a site of spelling `slot` declares it (a `let` or `const`, the only declarations
    /// a body with sites holds outside its own scope).
    pub(crate) fn declares_slot(&self, ast: &Ast, slot: usize) -> bool {
        self.sites.iter().any(|site| {
            matches!(site.decode(), SiteKind::Reference(node, s)
                if s as usize == slot && crate::reference::Reference::is_declaration_node(ast, node))
        })
    }

    /// Whether `a` and `b` hold the same sites (for `CLOSURE_RS_DELEGATING_SITES=verify`).
    fn same(a: Option<&Self>, b: Option<&Self>) -> bool {
        match (a, b) {
            (None, None) => true,
            (Some(a), Some(b)) => {
                a.first_names == b.first_names
                    && a.declares_in_nested_scopes == b.declares_in_nested_scopes
                    && a.nested_names_escape == b.nested_names_escape
                    && a.has_delegates == b.has_delegates
                    && a.sites.len() == b.sites.len()
                    && a.sites
                        .iter()
                        .zip(b.sites.iter())
                        .all(|(x, y)| x.0 == y.0 && x.1 == y.1)
            }
            _ => false,
        }
    }

    /// Whether a delegating collection hands `n` (with token `token`) back to the traversal.
    fn is_delegated(token: Token) -> bool {
        matches!(
            token,
            Token::FUNCTION
                | Token::CLASS
                | Token::CATCH
                | Token::DEFAULT_VALUE
                | Token::DESTRUCTURING_LHS
        )
    }

    /// Whether the scope rooted at `n` declares `let` or `const` bindings: as statements of a
    /// block, in the head of a loop, or as statements of the cases of a switch. Classes and
    /// function declarations end the collection of a body, so they need not be looked for.
    fn declares_lexical_bindings(ast: &Ast, n: NodeId, token: Token) -> bool {
        fn any_lexical(ast: &Ast, parent: NodeId) -> bool {
            let mut child = parent.get_first_child(ast);
            while let Some(c) = child {
                // A function or class declaration, or a catch clause (whose parameter and the
                // `let`/`const` of whose block this scope holds), ends a collection that does not
                // delegate it.
                if matches!(
                    c.get_token(ast),
                    Token::LET | Token::CONST | Token::FUNCTION | Token::CLASS | Token::CATCH
                ) {
                    return true;
                }
                child = c.get_next(ast);
            }
            false
        }
        match token {
            Token::BLOCK => any_lexical(ast, n),
            Token::FOR | Token::FOR_IN | Token::FOR_OF | Token::FOR_AWAIT_OF => n
                .get_first_child(ast)
                .is_some_and(|c| matches!(c.get_token(ast), Token::LET | Token::CONST)),
            Token::SWITCH_BODY => {
                let mut case = n.get_first_child(ast);
                while let Some(c) = case {
                    if c.get_last_child(ast)
                        .is_some_and(|block| block.is_block(ast) && any_lexical(ast, block))
                    {
                        return true;
                    }
                    case = c.get_next(ast);
                }
                false
            }
            _ => false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_node(
        ast: &Ast,
        n: NodeId,
        parent: NodeId,
        nested: Nested,
        delegate: bool,
        names: &mut NameTable,
        sites: &mut Vec<Site>,
    ) -> bool {
        let token = n.get_token(ast);
        if delegate && Self::is_delegated(token) {
            // A declaration in a nested scope that was not found to declare bindings.
            if nested == Nested::Empty
                && (NodeUtil::is_function_declaration(ast, n)
                    || NodeUtil::is_class_declaration(ast, n))
            {
                return false;
            }
            sites.push(Site::delegate(n));
            return true;
        }
        // An ASSIGN is the one handled token whose handler (taken by the reference collector's
        // traversal for a destructuring target) only changes the order of the children, which the
        // child loop below follows.
        if (has_traversal_handler(token) && token != Token::ASSIGN) || token == Token::CATCH {
            return false;
        }
        if nested != Nested::No && matches!(token, Token::IMPORT | Token::EXPORT) {
            return false;
        }
        // A `let`/`const` in a nested scope belongs to the innermost scope, which was found to
        // declare bindings when it was entered; anywhere else it is not understood here.
        if nested == Nested::Empty && matches!(token, Token::LET | Token::CONST) {
            return false;
        }
        // Rust-only (performance divergence): nested BLOCK/FOR/SWITCH_BODY subtrees that declare
        // no lexical bindings resolve every NAME identically to `body`'s scope and have no-op
        // empty scope exits, while `EnterEmptyScope`/`ExitEmptyScope` reconstruct each Reference's
        // exact ScopeId lazily.
        let creates_scope = match token {
            Token::BLOCK => {
                if n.is_synthetic_block(ast) {
                    return false;
                }
                !NodeUtil::is_switch_case(ast, parent) && !parent.is_catch(ast)
            }
            Token::FOR
            | Token::FOR_IN
            | Token::FOR_OF
            | Token::FOR_AWAIT_OF
            | Token::SWITCH_BODY => true,
            _ => false,
        };
        let declares = creates_scope && Self::declares_lexical_bindings(ast, n, token);
        let boundary = BasicBlock::is_block_boundary(ast, n, Some(parent));
        let start = sites.len();
        if boundary {
            sites.push(Site::enter_block(n));
        }
        if declares {
            sites.push(Site::enter_scope(n));
        } else if creates_scope {
            sites.push(Site::enter_empty_scope(n));
        }
        let content_start = sites.len();
        let child_nested = if declares {
            Nested::Declaring
        } else if creates_scope {
            Nested::Empty
        } else {
            nested
        };
        if token == Token::ASSIGN && EvaluationOrder::evaluates_last_child_first(ast, n) {
            // `[x] = rhs`: the reference collector's traversal obeys the evaluation order and
            // visits `rhs` before the pattern (NodeTraversal#handleDestructuringOrDefaultValue).
            let first = n.get_first_child(ast).unwrap();
            let second = n.get_last_child(ast).unwrap();
            if !Self::collect_node(ast, second, n, child_nested, delegate, names, sites)
                || !Self::collect_node(ast, first, n, child_nested, delegate, names, sites)
            {
                return false;
            }
        } else {
            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                if !Self::collect_node(ast, c, n, child_nested, delegate, names, sites) {
                    return false;
                }
                child = c.get_next(ast);
            }
        }
        if (token == Token::NAME || token == Token::IMPORT_STAR)
            && !is_non_local_module_specifier_name(ast, n, parent)
        {
            let Some(spelling) = n.string_payload(ast) else {
                // The ordinary walk validates malformed public NAME nodes at their visit.
                return false;
            };
            let Some(site) = names
                .intern(spelling, n)
                .and_then(|s| Site::reference(n, s))
            else {
                return false;
            };
            sites.push(site);
        }
        if sites.len() == content_start {
            sites.truncate(start);
        } else {
            if declares {
                sites.push(Site::exit_scope(n));
            } else if creates_scope {
                sites.push(Site::exit_empty_scope(n));
            }
            if boundary {
                sites.push(Site::exit_block(n));
            }
        }
        true
    }

    /// Rust-only (performance divergence): builds a compact replay stream containing only
    /// references whose slot is in `keep_slots` (remapped to `0..keep_slots.len()`), dropping any
    /// nested block or empty-scope frames that contain no kept references. Reuses caller scratch
    /// buffers to avoid per-function temporary allocations.
    pub(crate) fn prune_to_slots(
        &self,
        keep_slots: &[u32],
        remap: &mut Vec<u32>,
        frames: &mut Vec<usize>,
        out: &mut Vec<Site>,
    ) -> Box<[Site]> {
        if keep_slots.is_empty() {
            return Box::new([]);
        }
        remap.clear();
        remap.resize(self.first_names.len(), u32::MAX);
        for (new_slot, &old_slot) in keep_slots.iter().enumerate() {
            remap[old_slot as usize] = new_slot as u32;
        }
        out.clear();
        frames.clear();
        for &site in &self.sites {
            match site.decode() {
                SiteKind::Reference(node, old_slot) => {
                    let new_slot = remap[old_slot as usize];
                    if new_slot != u32::MAX {
                        out.push(Site::reference(node, new_slot).expect("remapped slot fits"));
                    }
                }
                SiteKind::EnterBlock(_)
                | SiteKind::EnterEmptyScope(_)
                | SiteKind::EnterScope(_) => {
                    frames.push(out.len());
                    out.push(site);
                }
                SiteKind::ExitBlock(_) | SiteKind::ExitEmptyScope | SiteKind::ExitScope => {
                    let start = frames.pop().expect("balanced enter/exit frame");
                    if out.len() == start + 1 {
                        out.truncate(start);
                    } else {
                        out.push(site);
                    }
                }
                SiteKind::Delegate(_) => unreachable!("sites of a leaf body delegate nothing"),
            }
        }
        debug_assert!(frames.is_empty());
        out.as_slice().into()
    }
}

#[derive(Default)]
pub(crate) struct FunctionReferenceCache {
    /// Rust-only (performance divergence): the clean function subtrees of
    /// `CrossChunkReferenceCollector` (`super::clean_subtree`).
    pub(crate) cross_chunk_subtrees: super::clean_subtree::CleanSubtreeCache,
    bodies: IndexMap<NodeId, (u32, Option<Arc<FunctionBodySites>>)>,
    /// Rust-only (performance divergence): the delegating sites (`collect_delegating`) of
    /// blocks without sites of their own, by the same stamp.
    delegating: IndexMap<NodeId, (u32, Option<Arc<FunctionBodySites>>)>,
}

impl FunctionReferenceCache {
    pub(crate) fn has_cached_sites(&self, body: NodeId) -> bool {
        self.bodies
            .get(&body)
            .is_some_and(|(_, sites)| sites.is_some())
    }

    /// Whether `body` has cached sites in which a spelling names one variable or none
    /// (`FunctionBodySites::nested_names_escape`).
    pub(crate) fn has_cached_sites_naming_one_variable_each(&self, body: NodeId) -> bool {
        self.bodies.get(&body).is_some_and(|(_, sites)| {
            sites
                .as_ref()
                .is_some_and(|sites| !sites.nested_names_escape)
        })
    }

    /// Whether `body` has cached sites and all its names resolve in the scope of the body itself.
    pub(crate) fn has_single_scope_sites(&self, body: NodeId) -> bool {
        self.bodies.get(&body).is_some_and(|(_, sites)| {
            sites
                .as_ref()
                .is_some_and(|sites| !sites.declares_in_nested_scopes)
        })
    }

    pub(crate) fn cached_sites_with_stamp(
        &self,
        body: NodeId,
        stamp: u32,
    ) -> Option<Arc<FunctionBodySites>> {
        self.bodies
            .get(&body)
            .and_then(|(old_stamp, sites)| (*old_stamp == stamp).then(|| sites.clone()).flatten())
    }

    pub(crate) fn sites(
        compiler: &mut AbstractCompiler,
        body: NodeId,
    ) -> Option<Arc<FunctionBodySites>> {
        let stamp = SyntacticScopeCache::subtree_stamp(compiler, body);
        if let Some((old_stamp, sites)) = compiler.function_reference_sites.bodies.get(&body)
            && *old_stamp == stamp
        {
            return sites.clone();
        }
        let sites = FunctionBodySites::collect(compiler, body).map(Arc::new);
        compiler
            .function_reference_sites
            .bodies
            .insert(body, (stamp, sites.clone()));
        sites
    }

    /// Rust-only (performance divergence): the delegating sites of `body` (`collect_delegating`).
    /// The stamp of the block covers the place of every delegated node (a nested function is a
    /// change scope of its own, but moving or removing it changes its parent), and the sites
    /// cover nothing inside a delegated node.
    pub(crate) fn delegating_sites(
        compiler: &mut AbstractCompiler,
        body: NodeId,
    ) -> Option<Arc<FunctionBodySites>> {
        let stamp = SyntacticScopeCache::subtree_stamp(compiler, body);
        if let Some((old_stamp, sites)) = compiler.function_reference_sites.delegating.get(&body)
            && *old_stamp == stamp
        {
            if verifying_delegating_sites() {
                Self::verify_delegating_sites(compiler, body, sites.as_deref());
            }
            return sites.clone();
        }
        let sites = FunctionBodySites::collect_delegating(compiler, body).map(Arc::new);
        compiler
            .function_reference_sites
            .delegating
            .insert(body, (stamp, sites.clone()));
        sites
    }

    #[cold]
    #[inline(never)]
    fn verify_delegating_sites(
        compiler: &AbstractCompiler,
        body: NodeId,
        kept: Option<&FunctionBodySites>,
    ) {
        let fresh = FunctionBodySites::collect_delegating(compiler, body);
        assert!(
            FunctionBodySites::same(kept, fresh.as_ref()),
            "delegating sites of an unchanged block differ from a new collection"
        );
    }

    /// Rust-only (performance divergence): finds uncached or stale non-empty function bodies under
    /// `root` and computes their `FunctionBodySites` in parallel on `&Ast` before traversal begins.
    pub(crate) fn precompute_parallel(compiler: &mut AbstractCompiler, root: NodeId) {
        fn collect_dirty(compiler: &mut AbstractCompiler, n: NodeId, out: &mut Vec<(NodeId, u32)>) {
            if n.is_function(compiler)
                && let Some(body) = n.get_last_child(compiler)
                && body.is_block(compiler)
                && body.has_children(compiler)
            {
                let stamp = SyntacticScopeCache::subtree_stamp(compiler, body);
                let up_to_date = compiler
                    .function_reference_sites
                    .bodies
                    .get(&body)
                    .is_some_and(|(old_stamp, _)| *old_stamp == stamp);
                if !up_to_date {
                    out.push((body, stamp));
                }
            }
            let mut child = n.get_first_child(compiler);
            while let Some(c) = child {
                collect_dirty(compiler, c, out);
                child = c.get_next(compiler);
            }
        }

        // Without a second thread every body is collected when the traversal reaches it.
        if crate::parallel_parse::parallel_thread_count(usize::MAX, 64, 8) < 2 {
            return;
        }
        let mut dirty = Vec::new();
        match SyntacticScopeCache::take_changed_functions(compiler) {
            // Only a body in a changed function can be stale. A function made since the last call
            // may be missing from the list; the traversal collects its body.
            Some(changed) => {
                let mut seen = IndexSet::<NodeId>::default();
                for function in changed {
                    if seen.insert(function)
                        && let Some(body) = function.get_last_child(compiler)
                        && body.is_block(compiler)
                        && body.has_children(compiler)
                    {
                        let stamp = SyntacticScopeCache::subtree_stamp(compiler, body);
                        let up_to_date = compiler
                            .function_reference_sites
                            .bodies
                            .get(&body)
                            .is_some_and(|(old_stamp, _)| *old_stamp == stamp);
                        if !up_to_date {
                            dirty.push((body, stamp));
                        }
                    }
                }
            }
            None => collect_dirty(compiler, root, &mut dirty),
        }
        let threads = crate::parallel_parse::parallel_thread_count(dirty.len(), 64, 8);
        if threads < 2 {
            return;
        }
        let ast = &compiler.ast;
        let batches = crate::parallel_parse::run_scoped_indexed(
            "closure-refsites",
            threads,
            &dirty,
            |_idx, &(body, stamp)| {
                let sites = FunctionBodySites::collect(ast, body).map(Arc::new);
                Some((body, stamp, sites))
            },
        );
        for batch in batches {
            for (_idx, (body, stamp, sites)) in batch {
                compiler
                    .function_reference_sites
                    .bodies
                    .insert(body, (stamp, sites));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use closure_rhino::token::Token;

    fn block(ast: &mut Ast, left: &str, right: &str) -> (NodeId, NodeId) {
        let a = ast.new_string_with_token(Token::NAME, left);
        let b = ast.new_string_with_token(Token::NAME, right);
        (ast.new_node_with_children2(Token::BLOCK, a, b), b)
    }

    #[test]
    fn replay_tracks_public_payload_changes_missed_drains_and_arena_replacement() {
        let mut compiler = AbstractCompiler::new();
        let (root, b) = block(&mut compiler.ast, "x", "x");
        let count = |c: &mut AbstractCompiler| {
            FunctionReferenceCache::sites(c, root)
                .unwrap()
                .first_names
                .len()
        };
        assert_eq!(count(&mut compiler), 1);

        let number = compiler.ast.new_number(1.0);
        number.set_double(&mut compiler.ast, 2.0);
        let mut changes = Vec::new();
        compiler.ast.take_changed_nodes(&mut changes);
        assert!(changes.is_empty());

        let mut other = Ast::new();
        for _ in 0..compiler.ast.node_count() {
            other.new_node(Token::EMPTY);
        }
        let new = other.new_string_with_token(Token::NAME, "y");
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                compiler
                    .ast
                    .swap_node_payload_for_testing(new, &mut other, new);
            }))
            .is_err()
        );
        assert_eq!(count(&mut compiler), 1);
        compiler
            .ast
            .swap_node_payload_for_testing(b, &mut other, new);
        assert_eq!(count(&mut compiler), 2);
        b.set_string(&mut compiler.ast, "x");
        compiler.ast.take_changed_nodes(&mut changes);
        assert!(!changes.is_empty());
        assert_eq!(count(&mut compiler), 1);

        let mut replacement = Ast::new();
        let (same_id, _) = block(&mut replacement, "a", "b");
        assert_eq!(same_id, root);
        std::mem::swap(&mut compiler.ast, &mut replacement);
        assert_eq!(count(&mut compiler), 2);
        let malformed = other.new_node(Token::EMPTY);
        compiler
            .ast
            .swap_node_payload_for_testing(b, &mut other, malformed);
        assert!(FunctionReferenceCache::sites(&mut compiler, root).is_none());
    }
}
