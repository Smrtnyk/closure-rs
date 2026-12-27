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

use super::clean_subtree::{CacheOf, CleanSubtreeCache};
use super::leaf_screen::{self, LeafScreen, ScreenEnv};
use super::tree_screen::{Items, Screened, TreeScreener};
use crate::abstract_compiler::AbstractCompiler;
use crate::basic_block::BasicBlock;
use crate::diagnostic_type::DiagnosticType;
use crate::inline_variables::InliningBehavior;
use crate::js_error::JSError;
use crate::node_util::NodeUtil;
use crate::parallel_parse::ParallelAnalysisMode;
use crate::reference::Reference;
use crate::syntactic_scope_cache::SyntacticScopeCache;
use crate::variable_reference_check::{
    BLOCKLESS_DECLARATION_FORBIDDEN_STATEMENTS, DECLARATION_NOT_DIRECTLY_IN_BLOCK, EARLY_REFERENCE,
    EARLY_REFERENCE_ERROR, REASSIGNED_CONSTANT, REDECLARED_VARIABLE, REDECLARED_VARIABLE_ERROR,
};
use closure_rhino::fast_hash::{LookupMap, LookupSet};
use closure_rhino::js_string::JsString;
use closure_rhino::node::{Ast, NodeId};
use closure_rhino::token::Token;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, OnceLock};

/// Rust-only (performance divergence): `CLOSURE_RS_VRC_PARALLEL_LEAF=off` disables parallel
/// `&Ast` leaf-function analysis for `VariableReferenceCheck` and `InferConsts`; `=verify` runs
/// the full serial traversal and asserts every precomputed leaf matches.
pub(crate) static VRC_PARALLEL_LEAF_MODE: LazyLock<ParallelAnalysisMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_VRC_PARALLEL_LEAF").as_deref() {
            Ok("off") => ParallelAnalysisMode::Off,
            Ok("verify") => ParallelAnalysisMode::Verify,
            _ => ParallelAnalysisMode::On,
        },
    );

/// Rust-only (performance divergence): a diagnostic or suppression-checked redeclaration emitted
/// by a worker during parallel leaf/non-leaf `VariableReferenceCheck`.
#[derive(Clone, Debug, PartialEq)]
pub enum VrcLeafDiag {
    Error(JSError),
    Redeclaration {
        ref_node: NodeId,
        orig_decl: NodeId,
        diagnostic_type: &'static DiagnosticType,
        name: String,
    },
}

/// Rust-only (performance divergence): high bit packed into the `u32` slot index of
/// `PrecomputedVrcLeaf::free_refs` / `PrecomputedInferConstLeaf::free_refs` when the reference
/// node is an lvalue (`Reference::is_lvalue_node`), avoiding re-checking on the compiler thread.
pub(super) const FREE_REF_LVALUE_BIT: u32 = 1 << 31;

/// Rust-only (performance divergence): precomputed `VariableReferenceCheck` result for a single
/// leaf or bottom-up non-leaf function, produced on `&Ast` workers before traversal begins.
pub(crate) struct PrecomputedVrcLeaf {
    pub(crate) diags: Box<[VrcLeafDiag]>,
    pub(crate) infer_consts_decisions: Box<[(NodeId, bool, bool)]>,
    pub(crate) free_first_names: Box<[NodeId]>,
    pub(crate) free_refs: Box<[(NodeId, u32)]>,
    pub(crate) has_free_lvalues: bool,
    /// True when all diagnostics and `infer_consts_decisions` are emitted at function/body exit
    /// (i.e. none exist, or the function has neither nested functions nor nested lexical scopes),
    /// so an inner hoisted-function jump triggered by `free_refs` keeps exact output order.
    pub(crate) all_outputs_at_exit: bool,
}

/// Rust-only (performance divergence): precomputed `InferConsts` result for a single leaf or
/// bottom-up non-leaf function, produced on `&Ast` workers before traversal begins.
pub(crate) struct PrecomputedInferConstLeaf {
    pub(crate) flag_updates: Box<[(NodeId, bool, bool)]>,
    pub(crate) free_first_names: Box<[NodeId]>,
    pub(crate) free_refs: Box<[(NodeId, u32)]>,
    pub(crate) has_free_lvalues: bool,
}

/// Rust-only (performance divergence): what `FunctionReferenceCache::precompute_parallel` should
/// compute on `&Ast` workers alongside dirty `FunctionBodySites`.
pub(super) enum PrecomputePlan {
    SitesOnly,
    LeafScreen {
        kind: LeafScreen,
        cache: CacheOf,
        seed_all: bool,
        /// Whether the collector collects hoisted functions in reference order.
        jumps: bool,
    },
    InferConstsLeaf {
        verify_force_small: bool,
    },
    VrcLeaf {
        want_handoff: bool,
    },
}

/// Rust-only (performance divergence): worker outputs consumed by `CollectorCallback` during a
/// single `ReferenceCollector` pass.
#[derive(Default)]
pub(super) struct PrecomputeOutput {
    pub(super) screened: LookupMap<NodeId, Option<Screened>>,
    pub(super) clean_cache_validated: bool,
    pub(super) infer_leaves: LookupMap<NodeId, PrecomputedInferConstLeaf>,
    pub(super) infer_leaves_precomputed: bool,
    pub(super) vrc_leaves: LookupMap<NodeId, PrecomputedVrcLeaf>,
}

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
    /// An empty nested block scope (`needs_push = true` when it encloses a `Delegate` or declaring
    /// `EnterScope` and therefore must be pushed onto `NodeTraversal`'s scope stack).
    EnterEmptyScope(NodeId, bool),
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
    fn enter_empty_scope(node: NodeId, needs_push: bool) -> Self {
        Self(node, TAG_ENTER_EMPTY_SCOPE | u32::from(needs_push))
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
            TAG_ENTER_EMPTY_SCOPE => SiteKind::EnterEmptyScope(self.0, (self.1 & 1) != 0),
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
    /// Whether a spelling that a nested scope declares also has a site outside that scope or is
    /// also declared with `var`: the replay, which binds a spelling once (`replay_scoped_body_sites`),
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
#[repr(u8)]
enum Nested {
    /// The scope of the body itself.
    No = 0,
    /// A nested scope without bindings.
    Empty = 1,
    /// A nested scope that declares `let`/`const` bindings.
    Declaring = 2,
}

/// Rust-only (performance divergence): single-byte token classification table for
/// `FunctionBodySites::collect_node`, collapsing traversal-handler checks, scope creation,
/// delegation, `ASSIGN`/`LET`/`CONST`/`IMPORT`/`EXPORT`/`NAME` checks, and parent-driven
/// `BasicBlock::is_block_boundary` classification into one L1 table lookup per AST node.
const TC_NAME: u8 = 1 << 0;
const TC_DELEGATED: u8 = 1 << 1;
const TC_STOP: u8 = 1 << 2;
const TC_SCOPE: u8 = 1 << 3;
const TC_ASSIGN: u8 = 1 << 4;
const TC_NESTED_CHECK: u8 = 1 << 5;
const TC_CB_ALL: u8 = 1 << 6;
const TC_CB_NON_FIRST: u8 = 2 << 6;
const TC_CB_MASK: u8 = 3 << 6;

const SITE_TOKEN_CLASS: [u8; 256] = {
    let mut t = [0u8; 256];
    t[Token::NAME as usize] |= TC_NAME;
    t[Token::IMPORT_STAR as usize] |= TC_NAME;

    t[Token::FUNCTION as usize] |= TC_DELEGATED;
    t[Token::CLASS as usize] |= TC_DELEGATED | TC_CB_ALL;
    t[Token::CATCH as usize] |= TC_DELEGATED;
    t[Token::DEFAULT_VALUE as usize] |= TC_DELEGATED | TC_CB_NON_FIRST;
    t[Token::DESTRUCTURING_LHS as usize] |= TC_DELEGATED;

    t[Token::SCRIPT as usize] |= TC_STOP;
    t[Token::MODULE_BODY as usize] |= TC_STOP;
    t[Token::CLASS_MEMBERS as usize] |= TC_STOP;

    t[Token::BLOCK as usize] |= TC_SCOPE;
    t[Token::FOR as usize] |= TC_SCOPE | TC_CB_ALL;
    t[Token::FOR_IN as usize] |= TC_SCOPE | TC_CB_ALL;
    t[Token::FOR_OF as usize] |= TC_SCOPE | TC_CB_ALL;
    t[Token::FOR_AWAIT_OF as usize] |= TC_SCOPE | TC_CB_ALL;
    t[Token::SWITCH_BODY as usize] |= TC_SCOPE | TC_CB_ALL;

    t[Token::ASSIGN as usize] |= TC_ASSIGN;

    t[Token::LET as usize] |= TC_NESTED_CHECK;
    t[Token::CONST as usize] |= TC_NESTED_CHECK;
    t[Token::IMPORT as usize] |= TC_NESTED_CHECK;
    t[Token::EXPORT as usize] |= TC_NESTED_CHECK;

    t[Token::DO as usize] |= TC_CB_ALL;
    t[Token::TRY as usize] |= TC_CB_ALL;
    t[Token::WHILE as usize] |= TC_CB_ALL;
    t[Token::WITH as usize] |= TC_CB_ALL;

    t[Token::IF as usize] |= TC_CB_NON_FIRST;
    t[Token::LABEL as usize] |= TC_CB_NON_FIRST;
    t[Token::CASE as usize] |= TC_CB_NON_FIRST;
    t[Token::AND as usize] |= TC_CB_NON_FIRST;
    t[Token::OR as usize] |= TC_CB_NON_FIRST;
    t[Token::COALESCE as usize] |= TC_CB_NON_FIRST;
    t[Token::ASSIGN_AND as usize] |= TC_CB_NON_FIRST;
    t[Token::ASSIGN_OR as usize] |= TC_CB_NON_FIRST;
    t[Token::ASSIGN_COALESCE as usize] |= TC_CB_NON_FIRST;
    t[Token::HOOK as usize] |= TC_CB_NON_FIRST;
    t[Token::OPTCHAIN_GETPROP as usize] |= TC_CB_NON_FIRST;
    t[Token::OPTCHAIN_GETELEM as usize] |= TC_CB_NON_FIRST;
    t[Token::OPTCHAIN_CALL as usize] |= TC_CB_NON_FIRST;
    t
};

#[inline(always)]
fn site_token_class(token: Token) -> u8 {
    SITE_TOKEN_CLASS
        .get(token as usize)
        .copied()
        .unwrap_or(TC_STOP)
}

#[inline(always)]
fn is_non_local_module_specifier_fast(
    ast: &Ast,
    n: NodeId,
    parent: NodeId,
    parent_token: Token,
) -> bool {
    (parent_token == Token::IMPORT_SPEC && Some(n) != parent.get_last_child(ast))
        || (parent_token == Token::EXPORT_SPEC && Some(n) != parent.get_first_child(ast))
}

/// Rust-only (performance divergence): zero-clone, zero-drop reusable per-thread spelling->slot
/// table for `FunctionBodySites::collect_sites`. Functions with at most `INLINE_NAMES` distinct
/// spellings scan compact cached hash keys directly (comparing against `first_nodes[i]` in the
/// AST only on hash match); larger functions spill into a reusable open-addressed `(hash, slot+1)`
/// table with no `JsString` clones or atomic reference-count traffic.
#[derive(Default)]
struct NameTable {
    inline_hashes: [u32; Self::INLINE_NAMES],
    inline_len: usize,
    first_nodes: Vec<NodeId>,
    table: Vec<(u32, u32)>,
    mask: usize,
}

impl NameTable {
    const INLINE_NAMES: usize = 12;
    const INITIAL_TABLE_LEN: usize = 64;

    #[inline(always)]
    fn mix(hash: u32, mask: usize) -> usize {
        let h = hash.wrapping_mul(0x9e37_79b1);
        ((h ^ (h >> 16)) as usize) & mask
    }

    #[inline]
    fn clear(&mut self) {
        self.inline_len = 0;
        self.first_nodes.clear();
        if self.mask != 0 {
            if self.table.len() > 1024 {
                self.table.clear();
                self.table.shrink_to(256);
            } else {
                self.table.fill((0, 0));
            }
            self.mask = 0;
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.first_nodes.len()
    }

    #[cold]
    #[inline(never)]
    fn spill_and_insert(&mut self, hash: u32, node: NodeId) -> Option<u32> {
        let slot = u32::try_from(self.first_nodes.len()).ok()?;
        if slot > PAYLOAD_MASK {
            return None;
        }
        if self.table.len() < Self::INITIAL_TABLE_LEN {
            self.table.resize(Self::INITIAL_TABLE_LEN, (0, 0));
        }
        let mask = self.table.len() - 1;
        self.mask = mask;
        for (i, &h) in self.inline_hashes[..self.inline_len].iter().enumerate() {
            let mut idx = Self::mix(h, mask);
            while self.table[idx].1 != 0 {
                idx = (idx + 1) & mask;
            }
            self.table[idx] = (h, (i as u32) + 1);
        }
        let mut idx = Self::mix(hash, mask);
        while self.table[idx].1 != 0 {
            idx = (idx + 1) & mask;
        }
        self.table[idx] = (hash, slot + 1);
        self.first_nodes.push(node);
        Some(slot)
    }

    #[cold]
    #[inline(never)]
    fn grow_table(&mut self) {
        let new_len = (self.table.len() * 2).max(Self::INITIAL_TABLE_LEN);
        let new_mask = new_len - 1;
        let old = std::mem::replace(&mut self.table, vec![(0, 0); new_len]);
        for (h, slot_p1) in old {
            if slot_p1 != 0 {
                let mut idx = Self::mix(h, new_mask);
                while self.table[idx].1 != 0 {
                    idx = (idx + 1) & new_mask;
                }
                self.table[idx] = (h, slot_p1);
            }
        }
        self.mask = new_mask;
    }

    /// The slot of the spelling of the name node `name`, if it has one.
    fn find(&self, ast: &Ast, name: NodeId) -> Option<usize> {
        let spelling = name.string_payload(ast)?;
        let hash = spelling.hash_bits_u32();
        let is_spelling =
            |slot: usize| self.first_nodes[slot].string_payload(ast) == Some(spelling);
        if self.mask == 0 {
            return (0..self.inline_len)
                .find(|&slot| self.inline_hashes[slot] == hash && is_spelling(slot));
        }
        let mut idx = Self::mix(hash, self.mask);
        loop {
            let (entry_hash, slot_p1) = self.table[idx];
            if slot_p1 == 0 {
                return None;
            }
            let slot = (slot_p1 - 1) as usize;
            if entry_hash == hash && is_spelling(slot) {
                return Some(slot);
            }
            idx = (idx + 1) & self.mask;
        }
    }

    #[inline]
    fn intern(&mut self, ast: &Ast, spelling: &JsString, node: NodeId) -> Option<u32> {
        let hash = spelling.hash_bits_u32();
        if self.mask == 0 {
            for (i, &existing_hash) in self.inline_hashes[..self.inline_len].iter().enumerate() {
                if existing_hash == hash
                    && self.first_nodes[i].string_payload(ast) == Some(spelling)
                {
                    return Some(i as u32);
                }
            }
            let slot = self.inline_len;
            if slot < Self::INLINE_NAMES {
                self.inline_hashes[slot] = hash;
                self.inline_len = slot + 1;
                self.first_nodes.push(node);
                return Some(slot as u32);
            }
            return self.spill_and_insert(hash, node);
        }
        let mask = self.mask;
        let mut idx = Self::mix(hash, mask);
        loop {
            let (entry_hash, slot_p1) = self.table[idx];
            if slot_p1 == 0 {
                break;
            }
            if entry_hash == hash
                && self.first_nodes[(slot_p1 - 1) as usize].string_payload(ast) == Some(spelling)
            {
                return Some(slot_p1 - 1);
            }
            idx = (idx + 1) & mask;
        }
        let slot = u32::try_from(self.first_nodes.len()).ok()?;
        if slot > PAYLOAD_MASK {
            return None;
        }
        if (self.first_nodes.len() + 1) * 2 > self.table.len() {
            self.grow_table();
            let mask = self.mask;
            idx = Self::mix(hash, mask);
            while self.table[idx].1 != 0 {
                idx = (idx + 1) & mask;
            }
        }
        self.table[idx] = (hash, slot + 1);
        self.first_nodes.push(node);
        Some(slot)
    }
}

/// Rust-only (performance divergence): mutable collection buffers passed as a single pointer
/// argument into recursive `collect_node` calls so all parameters stay in CPU registers.
#[derive(Default)]
struct CollectState {
    sites: Vec<Site>,
    names: NameTable,
    declares_in_nested_scopes: bool,
    has_delegates: bool,
    /// Whether the current `EnterEmptyScope` encloses a declaring `EnterScope` or `Delegate`.
    has_pushed_descendant: bool,
}

impl CollectState {
    #[inline]
    fn reset(&mut self) {
        self.sites.clear();
        self.names.clear();
        self.declares_in_nested_scopes = false;
        self.has_delegates = false;
        self.has_pushed_descendant = false;
    }
}

impl FunctionBodySites {
    fn collect(ast: &Ast, body: NodeId) -> Option<Self> {
        Self::collect_in_mode::<false>(ast, body)
    }

    /// Rust-only (performance divergence): the sites of a block that also holds functions,
    /// classes, catch clauses, default values or destructuring targets. Each such node is a
    /// `SiteKind::Delegate`, which the replay hands back to the traversal at its place (with
    /// the scopes and basic blocks around it entered), so that its subtree is traversed as
    /// before; the sites cover the rest of the block. A function or class declared in a nested
    /// scope makes that scope one that declares bindings.
    fn collect_delegating(ast: &Ast, body: NodeId) -> Option<Self> {
        Self::collect_in_mode::<true>(ast, body)
    }

    pub(super) fn collect_for(ast: &Ast, body: NodeId, delegating: bool) -> Option<Self> {
        if delegating {
            Self::collect_delegating(ast, body)
        } else {
            Self::collect(ast, body)
        }
    }

    fn collect_in_mode<const DELEGATE: bool>(ast: &Ast, body: NodeId) -> Option<Self> {
        thread_local! {
            /// Rust-only (performance divergence): the buffers the sites and spellings of a body
            /// are collected in, kept between bodies so that they do not grow by doubling for
            /// each one. Take and return a single pointer, leaving the inline name table
            /// in place. The outputs are copied out at their exact size.
            static SCRATCH: std::cell::Cell<Option<Box<CollectState>>> =
                const { std::cell::Cell::new(None) };
        }
        let mut state = SCRATCH.take().unwrap_or_default();
        let collected = Self::collect_sites::<DELEGATE>(ast, body, &mut state);
        state.reset();
        SCRATCH.set(Some(state));
        collected
    }

    fn collect_sites<const DELEGATE: bool>(
        ast: &Ast,
        body: NodeId,
        state: &mut CollectState,
    ) -> Option<Self> {
        let body_token = body.get_token(ast);
        let child_cb = site_token_class(body_token) & TC_CB_MASK;
        if let Some(first) = body.get_first_child(ast) {
            if child_cb == 0 {
                if !Self::collect_plain_children::<DELEGATE>(ast, body, body_token, first, 0, state)
                {
                    return None;
                }
            } else if child_cb == TC_CB_ALL {
                let mut child = Some(first);
                while let Some(n) = child {
                    let token = n.get_token(ast);
                    let cls = site_token_class(token);
                    if !Self::collect_node_general::<DELEGATE>(
                        ast, n, body, body_token, token, cls, 1, state,
                    ) {
                        return None;
                    }
                    child = n.get_next(ast);
                }
            } else {
                if !Self::collect_single_plain::<DELEGATE>(ast, first, body, body_token, 0, state) {
                    return None;
                }
                let mut child = first.get_next(ast);
                while let Some(n) = child {
                    let token = n.get_token(ast);
                    let cls = site_token_class(token);
                    if !Self::collect_node_general::<DELEGATE>(
                        ast, n, body, body_token, token, cls, 1, state,
                    ) {
                        return None;
                    }
                    child = n.get_next(ast);
                }
            }
        }
        let declares_in_nested_scopes = state.declares_in_nested_scopes;
        let nested_names_escape = declares_in_nested_scopes
            && Self::nested_declaration_escapes(ast, &state.sites, &state.names);
        let has_delegates = DELEGATE && state.has_delegates;
        Some(Self {
            first_names: state.names.first_nodes.as_slice().into(),
            sites: state.sites.as_slice().into(),
            declares_in_nested_scopes,
            nested_names_escape,
            has_delegates,
        })
    }

    /// Whether a spelling that a nested scope declares (with `let`, `const`, a function or a
    /// class) has a site outside that scope, or is also declared with `var` in it: Java accepts
    /// `{ function f() {} var f; }`, where `var f` belongs to the function around the block. A
    /// scope covers the sites between its entry and its exit.
    fn nested_declaration_escapes(ast: &Ast, sites: &[Site], names: &NameTable) -> bool {
        let spellings = names.len();
        // Per spelling: its first and last site, and the entry and exit of the nested scope that
        // declares it, once found (the exit is filled in when the scope is left).
        let mut range: Vec<(u32, u32)> = vec![(u32::MAX, 0); spellings];
        let mut declared_in: Vec<Option<usize>> = vec![None; spellings];
        let mut var_in_nested_scope: Vec<bool> = vec![false; spellings];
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
                        && let Some(parent) = name.get_parent(ast)
                    {
                        if parent.is_var(ast) {
                            var_in_nested_scope[slot] = true;
                        } else if declared_in[slot].is_none()
                            && (parent.is_let(ast) || parent.is_const(ast))
                        {
                            declared_in[slot] = Some(scope);
                        }
                    }
                }
                SiteKind::Delegate(n) => {
                    if let Some(&scope) = open.last()
                        && (NodeUtil::is_function_declaration(ast, n)
                            || NodeUtil::is_class_declaration(ast, n))
                        && let Some(name) = n.get_first_child(ast)
                        && let Some(slot) = names.find(ast, name)
                        && declared_in[slot].is_none()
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
            .zip(&var_in_nested_scope)
            .any(|((scope, &(first, last)), &also_var)| {
                scope.is_some_and(|scope| {
                    let (entry, exit) = scopes[scope];
                    also_var || first < entry || last > exit
                })
            })
    }

    /// Rust-only (performance divergence): iterates over delegated child nodes (`SiteKind::Delegate`)
    /// in this cached body without exposing `SiteKind`.
    #[inline]
    pub(crate) fn for_each_delegate(&self, mut f: impl FnMut(NodeId)) {
        if !self.has_delegates {
            return;
        }
        for site in &self.sites {
            if let SiteKind::Delegate(n) = site.decode() {
                f(n);
            }
        }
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

    /// Rust-only (performance divergence): walks a non-boundary sibling chain (`flags & 1 == 0`)
    /// with inline handling for childless expression leaves (`NUMBER`, `STRING`, `THIS`, etc.)
    /// and `NAME` references plus last-child tail-looping, eliminating recursive stack frames for
    /// ~75% of AST nodes while preserving exact visit order.
    fn collect_plain_children<const DELEGATE: bool>(
        ast: &Ast,
        mut parent: NodeId,
        mut parent_token: Token,
        mut child: NodeId,
        flags: u8,
        state: &mut CollectState,
    ) -> bool {
        loop {
            let next = child.get_next(ast);
            let c_token = child.get_token(ast);
            let c_cls = site_token_class(c_token);
            if c_cls == 0 {
                if let Some(gc) = child.get_first_child(ast) {
                    if let Some(sibling) = next {
                        if !Self::collect_plain_children::<DELEGATE>(
                            ast, child, c_token, gc, flags, state,
                        ) {
                            return false;
                        }
                        child = sibling;
                        continue;
                    }
                    // Tail-loop into the only/last child with zero stack frame.
                    parent = child;
                    parent_token = c_token;
                    child = gc;
                    continue;
                }
            } else if c_cls == TC_NAME {
                if let Some(gc) = child.get_first_child(ast)
                    && !Self::collect_plain_children::<DELEGATE>(
                        ast, child, c_token, gc, flags, state,
                    )
                {
                    return false;
                }
                if (parent_token != Token::IMPORT_SPEC && parent_token != Token::EXPORT_SPEC)
                    || !is_non_local_module_specifier_fast(ast, child, parent, parent_token)
                {
                    let Some(spelling) = child.string_payload(ast) else {
                        // The ordinary walk validates malformed public NAME nodes at their visit.
                        return false;
                    };
                    let Some(site) = state
                        .names
                        .intern(ast, spelling, child)
                        .and_then(|s| Site::reference(child, s))
                    else {
                        return false;
                    };
                    state.sites.push(site);
                }
            } else if !Self::collect_node_general::<DELEGATE>(
                ast,
                child,
                parent,
                parent_token,
                c_token,
                c_cls,
                flags,
                state,
            ) {
                return false;
            }
            let Some(sibling) = next else {
                return true;
            };
            child = sibling;
        }
    }

    #[inline(always)]
    fn collect_single_plain<const DELEGATE: bool>(
        ast: &Ast,
        n: NodeId,
        parent: NodeId,
        parent_token: Token,
        flags: u8,
        state: &mut CollectState,
    ) -> bool {
        let token = n.get_token(ast);
        let cls = site_token_class(token);
        if cls == 0 {
            if let Some(gc) = n.get_first_child(ast) {
                return Self::collect_plain_children::<DELEGATE>(ast, n, token, gc, flags, state);
            }
            return true;
        }
        if cls == TC_NAME {
            if let Some(gc) = n.get_first_child(ast)
                && !Self::collect_plain_children::<DELEGATE>(ast, n, token, gc, flags, state)
            {
                return false;
            }
            if (parent_token != Token::IMPORT_SPEC && parent_token != Token::EXPORT_SPEC)
                || !is_non_local_module_specifier_fast(ast, n, parent, parent_token)
            {
                let Some(spelling) = n.string_payload(ast) else {
                    return false;
                };
                let Some(site) = state
                    .names
                    .intern(ast, spelling, n)
                    .and_then(|s| Site::reference(n, s))
                else {
                    return false;
                };
                state.sites.push(site);
            }
            return true;
        }
        Self::collect_node_general::<DELEGATE>(
            ast,
            n,
            parent,
            parent_token,
            token,
            cls,
            flags,
            state,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_node_general<const DELEGATE: bool>(
        ast: &Ast,
        n: NodeId,
        parent: NodeId,
        parent_token: Token,
        token: Token,
        cls: u8,
        flags: u8,
        state: &mut CollectState,
    ) -> bool {
        debug_assert_eq!(
            crate::node_traversal::has_traversal_handler(token),
            ((cls & (TC_DELEGATED | TC_STOP | TC_ASSIGN)) != 0) && token != Token::CATCH
        );
        let nested_bits = flags >> 1;
        if (cls & TC_DELEGATED) != 0 {
            if DELEGATE {
                // A declaration in a nested scope that was not found to declare bindings.
                if nested_bits == Nested::Empty as u8
                    && (NodeUtil::is_function_declaration(ast, n)
                        || NodeUtil::is_class_declaration(ast, n))
                {
                    return false;
                }
                state.has_delegates = true;
                state.has_pushed_descendant = true;
                state.sites.push(Site::delegate(n));
                return true;
            }
            return false;
        }
        if (cls & TC_STOP) != 0 {
            return false;
        }
        if (cls & TC_NESTED_CHECK) != 0 {
            if nested_bits != Nested::No as u8 && matches!(token, Token::IMPORT | Token::EXPORT) {
                return false;
            }
            // A `let`/`const` in a nested scope belongs to the innermost scope, which was found to
            // declare bindings when it was entered; anywhere else it is not understood here.
            if nested_bits == Nested::Empty as u8 && matches!(token, Token::LET | Token::CONST) {
                return false;
            }
        }
        // Rust-only (performance divergence): nested BLOCK/FOR/SWITCH_BODY subtrees that declare
        // no lexical bindings resolve every NAME identically to `body`'s scope and have no-op
        // empty scope exits, while `EnterEmptyScope`/`ExitEmptyScope` reconstruct each Reference's
        // exact ScopeId lazily.
        let creates_scope = if (cls & TC_SCOPE) != 0 {
            if token == Token::BLOCK {
                if n.is_synthetic_block(ast) {
                    return false;
                }
                !matches!(
                    parent_token,
                    Token::CASE | Token::DEFAULT_CASE | Token::CATCH
                )
            } else {
                true
            }
        } else {
            false
        };
        let declares = creates_scope && Self::declares_lexical_bindings(ast, n, token);
        let boundary = ((flags & 1) != 0) || token == Token::CASE;
        let has_frame = boundary || creates_scope;
        let start = state.sites.len();
        if boundary {
            state.sites.push(Site::enter_block(n));
        }
        let saved_pushed_desc = state.has_pushed_descendant;
        let empty_scope_idx = state.sites.len();
        if declares {
            state.sites.push(Site::enter_scope(n));
        } else if creates_scope {
            state.has_pushed_descendant = false;
            state.sites.push(Site::enter_empty_scope(n, false));
        }
        let content_start = state.sites.len();
        let child_nested_bits = if declares {
            Nested::Declaring as u8
        } else if creates_scope {
            Nested::Empty as u8
        } else {
            nested_bits
        };
        let child_nested_shifted = child_nested_bits << 1;
        if (cls & TC_ASSIGN) != 0
            && n.get_first_child(ast)
                .is_some_and(|first| first.is_destructuring_pattern(ast))
        {
            // `[x] = rhs`: the reference collector's traversal obeys the evaluation order and
            // visits `rhs` before the pattern (NodeTraversal#handleDestructuringOrDefaultValue).
            let first = n.get_first_child(ast).unwrap();
            let second = n.get_last_child(ast).unwrap();
            if !Self::collect_single_plain::<DELEGATE>(
                ast,
                second,
                n,
                token,
                child_nested_shifted,
                state,
            ) || !Self::collect_single_plain::<DELEGATE>(
                ast,
                first,
                n,
                token,
                child_nested_shifted,
                state,
            ) {
                return false;
            }
        } else if let Some(first) = n.get_first_child(ast) {
            let child_cb = cls & TC_CB_MASK;
            if child_cb == 0 {
                if !Self::collect_plain_children::<DELEGATE>(
                    ast,
                    n,
                    token,
                    first,
                    child_nested_shifted,
                    state,
                ) {
                    return false;
                }
            } else if child_cb == TC_CB_ALL {
                let cf = child_nested_shifted | 1;
                let mut child = Some(first);
                while let Some(c) = child {
                    let c_token = c.get_token(ast);
                    let c_cls = site_token_class(c_token);
                    if !Self::collect_node_general::<DELEGATE>(
                        ast, c, n, token, c_token, c_cls, cf, state,
                    ) {
                        return false;
                    }
                    child = c.get_next(ast);
                }
            } else {
                if !Self::collect_single_plain::<DELEGATE>(
                    ast,
                    first,
                    n,
                    token,
                    child_nested_shifted,
                    state,
                ) {
                    return false;
                }
                let cf = child_nested_shifted | 1;
                let mut child = first.get_next(ast);
                while let Some(c) = child {
                    let c_token = c.get_token(ast);
                    let c_cls = site_token_class(c_token);
                    if !Self::collect_node_general::<DELEGATE>(
                        ast, c, n, token, c_token, c_cls, cf, state,
                    ) {
                        return false;
                    }
                    child = c.get_next(ast);
                }
            }
        }
        if (cls & TC_NAME) != 0 && !is_non_local_module_specifier_fast(ast, n, parent, parent_token)
        {
            let Some(spelling) = n.string_payload(ast) else {
                // The ordinary walk validates malformed public NAME nodes at their visit.
                return false;
            };
            let Some(site) = state
                .names
                .intern(ast, spelling, n)
                .and_then(|s| Site::reference(n, s))
            else {
                return false;
            };
            state.sites.push(site);
        }
        if has_frame {
            if state.sites.len() == content_start {
                state.sites.truncate(start);
                if creates_scope && !declares {
                    state.has_pushed_descendant = saved_pushed_desc;
                }
            } else {
                if declares {
                    state.declares_in_nested_scopes = true;
                    state.has_pushed_descendant = true;
                    state.sites.push(Site::exit_scope(n));
                } else if creates_scope {
                    let needs_push = state.has_pushed_descendant;
                    if needs_push {
                        state.sites[empty_scope_idx] = Site::enter_empty_scope(n, true);
                    }
                    state.has_pushed_descendant = saved_pushed_desc || needs_push;
                    state.sites.push(Site::exit_empty_scope(n));
                }
                if boundary {
                    state.sites.push(Site::exit_block(n));
                }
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
                | SiteKind::EnterEmptyScope(_, _)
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
    /// Rust-only (performance divergence): unified cache of `FunctionBodySites` per block. When
    /// delegating sites are enabled (default), each entry stores `collect_delegating(body)`:
    /// entries with `!has_delegates` are exact non-delegating body sites and entries with
    /// `has_delegates` are delegating sites, eliminating the double walk of failing `collect`
    /// followed by `collect_delegating`.
    bodies: LookupMap<NodeId, (u32, Option<Arc<FunctionBodySites>>)>,
}

impl FunctionReferenceCache {
    /// Whether `body` has cached sites in which a spelling names one variable or none
    /// (`FunctionBodySites::nested_names_escape`).
    pub(crate) fn has_cached_sites_naming_one_variable_each(&self, body: NodeId) -> bool {
        self.bodies.get(&body).is_some_and(|(_, sites)| {
            sites
                .as_ref()
                .is_some_and(|sites| !sites.has_delegates && !sites.nested_names_escape)
        })
    }

    /// Whether `body` has cached sites and all its names resolve in the scope of the body itself.
    pub(crate) fn has_single_scope_sites(&self, body: NodeId) -> bool {
        self.bodies.get(&body).is_some_and(|(_, sites)| {
            sites
                .as_ref()
                .is_some_and(|sites| !sites.has_delegates && !sites.declares_in_nested_scopes)
        })
    }

    /// The kept answer for `body`, with its sites if it has any (delegating ones too), when it was
    /// made at `stamp`.
    #[allow(clippy::option_option)]
    pub(super) fn sites_with_stamp(
        &self,
        body: NodeId,
        stamp: u32,
    ) -> Option<Option<Arc<FunctionBodySites>>> {
        self.bodies
            .get(&body)
            .and_then(|(kept, sites)| (*kept == stamp).then(|| sites.clone()))
    }

    /// Rust-only (performance divergence): calls `f` with a NAME of every spelling a NAME in the
    /// subtree of `n` has (maybe more than one of a spelling). A block with current sites is not
    /// walked: they list its spellings, and the nodes that hold the others (`SiteKind::Delegate`).
    /// The caller has drained the pending changes.
    pub(super) fn for_each_spelling(
        compiler: &AbstractCompiler,
        n: NodeId,
        f: &mut impl FnMut(NodeId),
    ) {
        if n.is_name(compiler) {
            f(n);
        } else if n.is_block(compiler)
            && let Some((stamp, Some(sites))) = compiler.function_reference_sites.bodies.get(&n)
            && *stamp == SyntacticScopeCache::cached_subtree_stamp(compiler, n)
        {
            for &name in &sites.first_names {
                f(name);
            }
            if sites.has_delegates {
                for site in &sites.sites {
                    if let SiteKind::Delegate(delegate) = site.decode() {
                        Self::for_each_spelling(compiler, delegate, f);
                    }
                }
            }
            return;
        }
        let mut child = n.get_first_child(compiler);
        while let Some(c) = child {
            Self::for_each_spelling(compiler, c, f);
            child = c.get_next(compiler);
        }
    }

    /// Rust-only (performance divergence): borrows the cached `FunctionBodySites` (leaf or
    /// delegating) of `body` matching `stamp` without cloning `Arc`, for read-only scans such as
    /// `InlineObjectLiterals::compute_non_deferrable_global_hoisted`.
    #[inline]
    pub(crate) fn cached_sites_with_stamp(
        &self,
        body: NodeId,
        stamp: u32,
    ) -> Option<&FunctionBodySites> {
        self.bodies.get(&body).and_then(|(old_stamp, sites)| {
            (*old_stamp == stamp).then_some(sites.as_deref()).flatten()
        })
    }

    /// Rust-only (performance divergence): borrows the deduplicated `first_names` of a cached
    /// non-delegating (leaf) function body matching `stamp` without cloning `Arc`, for read-only
    /// parallel AST scans such as `MissingGlobalsBehavior::new`.
    #[inline]
    pub(crate) fn cached_leaf_first_names(&self, body: NodeId, stamp: u32) -> Option<&[NodeId]> {
        self.bodies.get(&body).and_then(|(old_stamp, sites)| {
            (*old_stamp == stamp)
                .then(|| {
                    sites
                        .as_deref()
                        .filter(|s| !s.has_delegates)
                        .map(|s| &s.first_names[..])
                })
                .flatten()
        })
    }

    pub(crate) fn sites(
        compiler: &mut AbstractCompiler,
        body: NodeId,
    ) -> Option<Arc<FunctionBodySites>> {
        let stamp = SyntacticScopeCache::subtree_stamp(compiler, body);
        if let Some((old_stamp, sites)) = compiler.function_reference_sites.bodies.get(&body)
            && *old_stamp == stamp
        {
            return sites.as_ref().filter(|s| !s.has_delegates).cloned();
        }
        let collected = if *super::DELEGATING_SITES {
            FunctionBodySites::collect_delegating(compiler, body)
        } else {
            FunctionBodySites::collect(compiler, body)
        };
        let sites = collected.map(Arc::new);
        compiler
            .function_reference_sites
            .bodies
            .insert(body, (stamp, sites.clone()));
        sites.filter(|s| !s.has_delegates)
    }

    /// Rust-only (performance divergence): returns the cached sites of `body`, whether plain
    /// (`!has_delegates`) or delegating (`has_delegates`), with a single cache probe and at most
    /// a single AST walk. The stamp of the block covers the place of every delegated node (a
    /// nested function is a change scope of its own, but moving or removing it changes its parent),
    /// and the sites cover nothing inside a delegated node.
    pub(crate) fn sites_or_delegating(
        compiler: &mut AbstractCompiler,
        body: NodeId,
    ) -> Option<Arc<FunctionBodySites>> {
        let stamp = SyntacticScopeCache::subtree_stamp(compiler, body);
        if let Some((old_stamp, sites)) = compiler.function_reference_sites.bodies.get(&body)
            && *old_stamp == stamp
        {
            if verifying_delegating_sites() && sites.as_ref().is_some_and(|s| s.has_delegates) {
                Self::verify_delegating_sites(compiler, body, sites.as_deref());
            }
            return sites.clone();
        }
        let sites = FunctionBodySites::collect_delegating(compiler, body).map(Arc::new);
        compiler
            .function_reference_sites
            .bodies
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

    /// Rust-only (performance divergence): finds uncached or stale function bodies under `root`
    /// and computes `FunctionBodySites` (plus optional `leaf_screen`, `InferConsts` leaf/non-leaf,
    /// or `VariableReferenceCheck` leaf/non-leaf summaries) in parallel on `&Ast` before traversal
    /// begins.
    pub(super) fn precompute_parallel(
        compiler: &mut AbstractCompiler,
        root: NodeId,
        plan: PrecomputePlan,
    ) -> PrecomputeOutput {
        const IIFE_SPLIT_CHARS: usize = 16_000;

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

        type SplitIifeSpan = (NodeId, NodeId, usize, usize);

        fn split_units_with_iifes(
            ast: &Ast,
            root: NodeId,
            skip_externs: bool,
        ) -> (Vec<NodeId>, Vec<SplitIifeSpan>) {
            let top_units = crate::parallel_parse::statement_units(ast, root);
            let mut units = Vec::with_capacity(top_units.len());
            let mut split_iifes = Vec::new();
            for stmt in top_units {
                if skip_externs && stmt.is_from_externs(ast) {
                    continue;
                }
                if let Some((call_node, fn_node, body, assign_lhs)) =
                    unwrap_splittable_iife(ast, stmt)
                {
                    if let Some(lhs) = assign_lhs {
                        units.push(lhs);
                    }
                    if let Some(callee) = call_node.get_first_child(ast) {
                        let mut arg = callee.get_next(ast);
                        while let Some(a) = arg {
                            units.push(a);
                            arg = a.get_next(ast);
                        }
                    }
                    let start = units.len();
                    if let Some(params) = fn_node.get_second_child(ast)
                        && params.has_children(ast)
                    {
                        units.push(params);
                    }
                    let mut c = body.get_first_child(ast);
                    while let Some(child) = c {
                        units.push(child);
                        c = child.get_next(ast);
                    }
                    let end = units.len();
                    split_iifes.push((fn_node, body, start, end));
                } else {
                    units.push(stmt);
                }
            }
            (units, split_iifes)
        }

        fn collect_leaf_functions_in(
            ast: &Ast,
            mut n: NodeId,
            include_empty: bool,
            skip_externs: bool,
            out: &mut Vec<(NodeId, NodeId)>,
        ) -> bool {
            let mut has_nested_fn = false;
            loop {
                if !n.subtree_tokens(ast).may_have_function_or_class() {
                    return has_nested_fn;
                }
                let token = n.get_token(ast);
                if token == Token::FUNCTION {
                    if skip_externs && n.is_from_externs(ast) {
                        return has_nested_fn;
                    }
                    let mut fn_has_nested = false;
                    let mut child = n.get_first_child(ast);
                    while let Some(c) = child {
                        if c.get_first_child(ast).is_some() || c.is_function(ast) {
                            fn_has_nested |=
                                collect_leaf_functions_in(ast, c, include_empty, skip_externs, out);
                        }
                        child = c.get_next(ast);
                    }
                    if !fn_has_nested
                        && let Some(body) = n.get_last_child(ast)
                        && body.is_block(ast)
                        && (include_empty || body.has_children(ast))
                    {
                        out.push((n, body));
                    }
                    return true;
                }
                if skip_externs && token == Token::SCRIPT && n.is_from_externs(ast) {
                    return has_nested_fn;
                }
                let mut child = n.get_first_child(ast);
                let mut tail = None;
                while let Some(c) = child {
                    let next = c.get_next(ast);
                    if c.get_first_child(ast).is_some() || c.is_function(ast) {
                        if next.is_none() {
                            tail = Some(c);
                            break;
                        }
                        has_nested_fn |=
                            collect_leaf_functions_in(ast, c, include_empty, skip_externs, out);
                    }
                    child = next;
                }
                match tail {
                    Some(c) => n = c,
                    None => return has_nested_fn,
                }
            }
        }

        fn collect_all_leaf_functions(
            ast: &Ast,
            root: NodeId,
            include_empty: bool,
            skip_externs: bool,
        ) -> Vec<(NodeId, NodeId)> {
            let root_chars = crate::parallel_parse::root_source_chars(ast, root);
            if *crate::parallel_parse::PARALLEL_ANALYSIS != ParallelAnalysisMode::Off
                && root_chars >= 1_000_000
                && crate::parallel_parse::parallel_thread_count(usize::MAX, 2, 8) > 1
            {
                let (units, _) = split_units_with_iifes(ast, root, skip_externs);
                let threads = crate::parallel_parse::parallel_thread_count_for_chars(
                    units.len(),
                    2,
                    root_chars,
                    500_000,
                    8,
                );
                if threads > 1
                    && let Some(fns) = crate::parallel_parse::collect_in_unit_order(
                        "closure-reffns",
                        threads,
                        &units,
                        |unit, out| {
                            collect_leaf_functions_in(ast, unit, include_empty, skip_externs, out);
                        },
                    )
                {
                    return fns;
                }
            }
            let mut out = Vec::new();
            collect_leaf_functions_in(ast, root, include_empty, skip_externs, &mut out);
            out
        }

        /// Adds the functions in the subtree of `n` in post-order, each with the number of
        /// functions directly nested in it, and returns the number of those not nested in another.
        fn collect_functions_in_post_order(
            ast: &Ast,
            mut n: NodeId,
            skip_externs: bool,
            out: &mut Vec<(NodeId, u32)>,
        ) -> u32 {
            let mut count = 0u32;
            loop {
                if !n.subtree_tokens(ast).may_have_function_or_class() {
                    return count;
                }
                let token = n.get_token(ast);
                if skip_externs
                    && (token == Token::FUNCTION || token == Token::SCRIPT)
                    && n.is_from_externs(ast)
                {
                    return count;
                }
                let is_function = token == Token::FUNCTION;
                let mut inner = 0u32;
                let mut child = n.get_first_child(ast);
                let mut tail = None;
                while let Some(c) = child {
                    let next = c.get_next(ast);
                    if c.get_first_child(ast).is_some() || c.is_function(ast) {
                        if next.is_none() && !is_function {
                            tail = Some(c);
                            break;
                        }
                        inner += collect_functions_in_post_order(ast, c, skip_externs, out);
                    }
                    child = next;
                }
                if is_function {
                    out.push((n, inner));
                    return count + 1;
                }
                count += inner;
                match tail {
                    Some(c) => n = c,
                    None => return count,
                }
            }
        }

        /// All functions under `root` but those it returns second (the large functions called
        /// where they are defined that `split_units_with_iifes` finds).
        fn collect_all_functions_in_post_order(
            ast: &Ast,
            root: NodeId,
        ) -> (Vec<(NodeId, u32)>, Vec<NodeId>) {
            let root_chars = crate::parallel_parse::root_source_chars(ast, root);
            if *crate::parallel_parse::PARALLEL_ANALYSIS != ParallelAnalysisMode::Off
                && root_chars >= 1_000_000
                && crate::parallel_parse::parallel_thread_count(usize::MAX, 2, 8) > 1
            {
                let (units, split_iifes) = split_units_with_iifes(ast, root, false);
                let threads = crate::parallel_parse::parallel_thread_count_for_chars(
                    units.len(),
                    2,
                    root_chars,
                    500_000,
                    8,
                );
                if threads > 1
                    && let Some(fns) = crate::parallel_parse::collect_in_unit_order(
                        "closure-reffns-all",
                        threads,
                        &units,
                        |unit, out| {
                            collect_functions_in_post_order(ast, unit, false, out);
                        },
                    )
                {
                    let split = split_iifes.into_iter().map(|(fn_node, ..)| fn_node);
                    return (fns, split.collect());
                }
            }
            let mut out = Vec::new();
            collect_functions_in_post_order(ast, root, false, &mut out);
            (out, Vec::new())
        }

        /// Rust-only (performance divergence): collects every `FUNCTION` under `root` in a single
        /// exact post-order list `(fn_node, direct_child_fn_count)`, including split giant IIFEs
        /// immediately after their contiguous child unit spans so arbitrary-height bottom-up DAG
        /// analysis covers the entire program in one parallel wave.
        fn collect_all_functions_in_post_order_with_iifes(
            ast: &Ast,
            root: NodeId,
            skip_externs: bool,
        ) -> Vec<(NodeId, u32)> {
            let root_chars = crate::parallel_parse::root_source_chars(ast, root);
            if *crate::parallel_parse::PARALLEL_ANALYSIS != ParallelAnalysisMode::Off
                && root_chars >= 1_500_000
                && crate::parallel_parse::parallel_thread_count(usize::MAX, 2, 8) > 1
            {
                let (units, split_iifes) = split_units_with_iifes(ast, root, skip_externs);
                let threads = crate::parallel_parse::parallel_thread_count_for_chars(
                    units.len(),
                    4,
                    root_chars,
                    750_000,
                    8,
                );
                if threads > 1 {
                    let chunk_size = (units.len() / (threads * 8)).clamp(16, 128);
                    let unit_chunks: Vec<(usize, &[NodeId])> = units
                        .chunks(chunk_size)
                        .enumerate()
                        .map(|(ci, ch)| (ci * chunk_size, ch))
                        .collect();
                    let batches = crate::parallel_parse::run_scoped_indexed(
                        "closure-reffns-dag",
                        threads,
                        &unit_chunks,
                        |_ci, &(base, slice)| {
                            let mut out = Vec::new();
                            for (off, &unit) in slice.iter().enumerate() {
                                let mut fns = Vec::new();
                                let top = collect_functions_in_post_order(
                                    ast,
                                    unit,
                                    skip_externs,
                                    &mut fns,
                                );
                                if !fns.is_empty() {
                                    out.push((base + off, top, fns));
                                }
                            }
                            (!out.is_empty()).then_some(out)
                        },
                    );
                    let mut unit_tops: Vec<u32> = vec![0; units.len()];
                    let mut unit_fns: Vec<Vec<(NodeId, u32)>> = vec![Vec::new(); units.len()];
                    let mut total_fns = split_iifes.len();
                    for batch in batches {
                        for (_ci, items) in batch {
                            for (idx, top, fns) in items {
                                total_fns += fns.len();
                                unit_tops[idx] = top;
                                unit_fns[idx] = fns;
                            }
                        }
                    }
                    let mut all_fns = Vec::with_capacity(total_fns);
                    let mut iife_idx = 0usize;
                    for (u, mut fns) in unit_fns.into_iter().enumerate() {
                        all_fns.append(&mut fns);
                        if iife_idx < split_iifes.len() && u + 1 == split_iifes[iife_idx].3 {
                            let (fn_node, _body, start, end) = split_iifes[iife_idx];
                            let kids: u32 = unit_tops[start..end].iter().copied().sum();
                            all_fns.push((fn_node, kids));
                            iife_idx += 1;
                        }
                    }
                    debug_assert_eq!(iife_idx, split_iifes.len());
                    return all_fns;
                }
            }
            let mut out = Vec::new();
            collect_functions_in_post_order(ast, root, skip_externs, &mut out);
            out
        }

        /// The functions among `changed` that `cache` does not know as they are now, and those
        /// around them: what a function is depends on all functions in it.
        ///
        /// Rust-only (performance divergence): deduplicates changed roots using dense bitsets on
        /// large batches, refreshes flag-only hits and evicts stale entries in place via
        /// `is_miss_or_evict_with_clean` with zero `drain_changes` or `Arc::clone` traffic.
        /// Previously-hidden children of evicted clean functions are screened lazily in parallel
        /// inside `TreeScreener::screen` only when their parent is not clean.
        fn changed_functions_and_those_around(
            ast: &Ast,
            stamps: &SyntacticScopeCache,
            kept: &mut CleanSubtreeCache,
            changed: Vec<NodeId>,
        ) -> Items {
            let node_count = ast.node_count() as usize;
            let use_bitset = changed.len() >= 1024;
            let mut seen_bits = if use_bitset {
                vec![0u64; (node_count >> 6) + 1]
            } else {
                Vec::new()
            };
            let mut clean_bits = if use_bitset {
                vec![0u64; (node_count >> 6) + 1]
            } else {
                Vec::new()
            };
            let mut seen_set: LookupSet<NodeId> = LookupSet::default();
            let mut clean_set: LookupSet<NodeId> = LookupSet::default();
            let mut items = Items::with_capacity(changed.len().min(32_768));
            for node in changed {
                if !node.is_function(ast) {
                    continue;
                }
                let newly_seen = if use_bitset {
                    let idx = node.arena_index();
                    let w = idx >> 6;
                    let mask = 1u64 << (idx & 63);
                    if (seen_bits[w] & mask) != 0 {
                        false
                    } else {
                        seen_bits[w] |= mask;
                        true
                    }
                } else {
                    seen_set.insert(node)
                };
                if !newly_seen {
                    continue;
                }
                let mut kid = None;
                let mut n = node;
                // A function that is itself the root of a detached tree is none to screen.
                while let Some(parent) = n.get_parent(ast) {
                    if n.is_function(ast) {
                        let (is_miss, _was_clean) =
                            kept.is_miss_or_evict_with_clean(ast, stamps, n);
                        if is_miss {
                            let (index, seen) = items.add_around(n, kid);
                            if seen {
                                break;
                            }
                            kid = Some(index);
                        } else {
                            if kid.is_none() {
                                let newly_clean = if use_bitset {
                                    let idx = n.arena_index();
                                    let w = idx >> 6;
                                    let mask = 1u64 << (idx & 63);
                                    if (clean_bits[w] & mask) != 0 {
                                        false
                                    } else {
                                        clean_bits[w] |= mask;
                                        true
                                    }
                                } else {
                                    clean_set.insert(n)
                                };
                                if !newly_clean {
                                    break;
                                }
                            }
                            kid = None;
                        }
                    }
                    n = parent;
                }
            }
            items
        }

        const DAG_NONE: u32 = u32::MAX;

        struct DagItem {
            fn_node: NodeId,
            parent: u32,
            kids: u32,
            size: u32,
        }

        struct DagDone<L> {
            fresh_sites: Option<(NodeId, u32, Option<Arc<FunctionBodySites>>)>,
            leaf: Option<L>,
        }

        fn build_dag(post_order: &[(NodeId, u32)]) -> (Vec<DagItem>, Vec<u32>) {
            let mut items: Vec<DagItem> = Vec::with_capacity(post_order.len());
            let mut leaves: Vec<u32> = Vec::with_capacity(post_order.len());
            for (i, &(fn_node, kids)) in post_order.iter().enumerate() {
                let mut size = 1u32;
                for _ in 0..kids {
                    let kid = &mut items[i - size as usize];
                    kid.parent = i as u32;
                    size += kid.size;
                }
                items.push(DagItem {
                    fn_node,
                    parent: DAG_NONE,
                    kids,
                    size,
                });
                if kids == 0 {
                    leaves.push(i as u32);
                }
            }
            (items, leaves)
        }

        fn run_bottom_up_dag<L: Send + Sync>(
            compiler: &mut AbstractCompiler,
            post_order: &[(NodeId, u32)],
            threads: usize,
            thread_name: &'static str,
            compute_fn: impl Fn(&Ast, NodeId, Option<&FunctionBodySites>, &[&L]) -> Option<L> + Sync,
            can_guarantee_skip: impl Fn(&Ast, NodeId, &L) -> bool,
            out_map: &mut LookupMap<NodeId, L>,
        ) {
            if post_order.is_empty() {
                return;
            }
            let (items, leaves) = build_dag(post_order);
            SyntacticScopeCache::drain_changes(compiler);
            let ast = &compiler.ast;
            let stamps = &compiler.syntactic_scope_cache;
            let bodies = &compiler.function_reference_sites;
            let allow_delegating = *super::DELEGATING_SITES;

            enum DoneStore<'a, L> {
                Serial(&'a [DagDone<L>]),
                Parallel(&'a [OnceLock<DagDone<L>>]),
            }
            impl<'a, L> DoneStore<'a, L> {
                #[inline]
                fn get(&self, idx: usize) -> Option<&'a DagDone<L>> {
                    match self {
                        DoneStore::Serial(slice) => slice.get(idx),
                        DoneStore::Parallel(cells) => cells.get(idx).and_then(OnceLock::get),
                    }
                }
            }
            let eval_one = |i: u32, store: DoneStore<'_, L>| -> DagDone<L> {
                let item = &items[i as usize];
                let fn_node = item.fn_node;
                let Some(body) = fn_node.get_last_child(ast) else {
                    return DagDone {
                        fresh_sites: None,
                        leaf: None,
                    };
                };
                if !body.is_block(ast) {
                    return DagDone {
                        fresh_sites: None,
                        leaf: None,
                    };
                }
                let non_empty = body.has_children(ast);
                let (fresh_sites, sites) = if !non_empty {
                    (None, None)
                } else {
                    let stamp = stamps.recorded_subtree_stamp(body);
                    match bodies.sites_with_stamp(body, stamp) {
                        Some(existing) => (None, existing),
                        None => {
                            let collected = FunctionBodySites::collect_for(
                                ast,
                                body,
                                item.kids > 0 || allow_delegating,
                            )
                            .map(Arc::new);
                            (Some((body, stamp, collected.clone())), collected)
                        }
                    }
                };
                if non_empty && sites.is_none() {
                    return DagDone {
                        fresh_sites,
                        leaf: None,
                    };
                }
                let leaf = if let Some(s) = sites.as_deref()
                    && s.has_delegates
                {
                    // Resolve direct child leaves once in exact AST order using the post-order
                    // subtree layout (O(1) cursor match with zero hashing).
                    let mut kids_rev: Vec<(NodeId, usize)> = Vec::with_capacity(item.kids as usize);
                    let mut last = i as usize;
                    for _ in 0..item.kids {
                        let kid = last - 1;
                        kids_rev.push((items[kid].fn_node, kid));
                        last = kid + 1 - items[kid].size as usize;
                    }
                    let mut expected = kids_rev.len();
                    let mut delegate_leaves: Vec<&L> = Vec::with_capacity(kids_rev.len());
                    let mut all_ok = true;
                    for &site in &s.sites {
                        if let SiteKind::Delegate(d) = site.decode() {
                            if !d.is_function(ast) {
                                all_ok = false;
                                break;
                            }
                            expected = expected.wrapping_sub(1);
                            let kid_idx = match kids_rev.get(expected) {
                                Some(&(kf, idx)) if kf == d => Some(idx),
                                _ => kids_rev
                                    .iter()
                                    .find(|&&(kf, _)| kf == d)
                                    .map(|&(_, idx)| idx),
                            };
                            let Some(child_leaf) =
                                kid_idx.and_then(|idx| store.get(idx)?.leaf.as_ref())
                            else {
                                all_ok = false;
                                break;
                            };
                            delegate_leaves.push(child_leaf);
                        }
                    }
                    if all_ok {
                        compute_fn(ast, fn_node, Some(s), &delegate_leaves)
                    } else {
                        None
                    }
                } else {
                    compute_fn(ast, fn_node, sites.as_deref(), &[])
                };
                DagDone { fresh_sites, leaf }
            };

            let done: Vec<DagDone<L>> = if threads >= 2 {
                let waiting: Vec<AtomicU32> =
                    items.iter().map(|item| AtomicU32::new(item.kids)).collect();
                let done_cells: Vec<OnceLock<DagDone<L>>> =
                    items.iter().map(|_| OnceLock::new()).collect();
                let chunk_size = (leaves.len() / (threads * 8)).clamp(16, 64);
                let chunks: Vec<&[u32]> = leaves.chunks(chunk_size).collect();
                let work = |_: usize, slice: &&[u32]| -> Option<()> {
                    for &leaf in *slice {
                        let mut i = leaf;
                        loop {
                            let res = eval_one(i, DoneStore::Parallel(&done_cells));
                            let _ = done_cells[i as usize].set(res);
                            i = items[i as usize].parent;
                            if i == DAG_NONE
                                || waiting[i as usize].fetch_sub(1, Ordering::AcqRel) != 1
                            {
                                break;
                            }
                        }
                    }
                    None
                };
                crate::parallel_parse::run_scoped_indexed(thread_name, threads, &chunks, work);
                done_cells
                    .into_iter()
                    .map(|d| d.into_inner().expect("every DAG item is evaluated"))
                    .collect()
            } else {
                // `items` is already in bottom-up post-order: evaluate directly with zero atomics.
                let mut serial_done: Vec<DagDone<L>> = Vec::with_capacity(items.len());
                for i in 0..items.len() as u32 {
                    let res = eval_one(i, DoneStore::Serial(&serial_done));
                    serial_done.push(res);
                }
                serial_done
            };
            let mut skip_children = vec![false; items.len()];
            let mut keep_leaves = 0usize;
            for i in (0..items.len()).rev() {
                let parent = items[i].parent;
                let ancestor_skips = parent != DAG_NONE && skip_children[parent as usize];
                if ancestor_skips {
                    skip_children[i] = true;
                } else if let Some(ref leaf) = done[i].leaf {
                    keep_leaves += 1;
                    if can_guarantee_skip(&compiler.ast, items[i].fn_node, leaf) {
                        skip_children[i] = true;
                    }
                }
            }
            out_map.reserve(keep_leaves);
            let bodies_map = &mut compiler.function_reference_sites.bodies;
            for (i, (item, entry)) in items.iter().zip(done).enumerate() {
                if let Some((body, stamp, sites)) = entry.fresh_sites {
                    bodies_map.insert(body, (stamp, sites));
                }
                let parent = item.parent;
                let ancestor_skips = parent != DAG_NONE && skip_children[parent as usize];
                if !ancestor_skips && let Some(leaf) = entry.leaf {
                    out_map.insert(item.fn_node, leaf);
                }
                let _ = i;
            }
        }

        let root_chars = crate::parallel_parse::root_source_chars(&compiler.ast, root);
        match plan {
            PrecomputePlan::SitesOnly => {
                if root_chars < 1_000_000
                    || crate::parallel_parse::parallel_thread_count(usize::MAX, 64, 8) < 2
                {
                    return PrecomputeOutput::default();
                }
                let mut dirty = Vec::new();
                SyntacticScopeCache::drain_changes(compiler);
                match SyntacticScopeCache::take_changed_functions(compiler) {
                    Some(changed) => {
                        let mut seen = LookupSet::<NodeId>::default();
                        for function in changed {
                            if seen.insert(function)
                                && let Some(body) = function.get_last_child(compiler)
                                && body.is_block(compiler)
                                && body.has_children(compiler)
                            {
                                let stamp =
                                    SyntacticScopeCache::cached_subtree_stamp(compiler, body);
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
                    None => {
                        let fns = collect_all_leaf_functions(&compiler.ast, root, false, false);
                        for (_, body) in fns {
                            let stamp = SyntacticScopeCache::cached_subtree_stamp(compiler, body);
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
                let threads = crate::parallel_parse::parallel_thread_count(dirty.len(), 128, 8);
                if threads < 2 {
                    return PrecomputeOutput::default();
                }
                let ast = &compiler.ast;
                let allow_delegating = *super::DELEGATING_SITES;
                let chunks: Vec<&[(NodeId, u32)]> = dirty.chunks(32).collect();
                let batches = crate::parallel_parse::run_scoped_indexed(
                    "closure-refsites",
                    threads,
                    &chunks,
                    |_idx, slice| {
                        let mut out = Vec::with_capacity(slice.len());
                        for &(body, stamp) in *slice {
                            let sites = if allow_delegating {
                                FunctionBodySites::collect_delegating(ast, body)
                            } else {
                                FunctionBodySites::collect(ast, body)
                            }
                            .map(Arc::new);
                            out.push((body, stamp, sites));
                        }
                        Some(out)
                    },
                );
                for batch in batches {
                    for (_idx, chunk_out) in batch {
                        for (body, stamp, sites) in chunk_out {
                            compiler
                                .function_reference_sites
                                .bodies
                                .insert(body, (stamp, sites));
                        }
                    }
                }
                PrecomputeOutput::default()
            }
            PrecomputePlan::LeafScreen {
                kind,
                cache,
                seed_all,
                jumps,
            } => {
                if !leaf_screen::seeds_enabled() {
                    return Self::precompute_parallel(compiler, root, PrecomputePlan::SitesOnly);
                }
                // On the first run of an `InlineVariables` mode (`seed_all`), screen all functions
                // under `root`; on later runs, query `SyntacticScopeCache::nodes_changed_since`
                // from this cache's own `last_screen_mark`, so that intervening `SitesOnly` passes
                // (such as `collapseObjectLiterals`) never steal changed functions.
                let prev_mark = cache(compiler).last_screen_mark();
                let prev_node_count = cache(compiler).last_screen_node_count();
                let evicted_since_mark = cache(compiler).take_evicted_since_mark();
                let changed_nodes = if !seed_all {
                    prev_mark.and_then(|mark| {
                        let mut structural =
                            SyntacticScopeCache::nodes_changed_since(compiler, &mark, false)?;
                        let flags =
                            SyntacticScopeCache::nodes_changed_since(compiler, &mark, true)?;
                        structural.extend(flags);
                        structural.extend(evicted_since_mark);
                        let now_count = compiler.ast.node_count() as usize;
                        if prev_node_count > 0 && now_count > prev_node_count {
                            let ast = &compiler.ast;
                            for idx in prev_node_count..now_count {
                                let n = NodeId::from_arena_index(idx);
                                if n.is_function(ast)
                                    && n.get_parent(ast).is_some()
                                    && !n.is_from_externs(ast)
                                {
                                    structural.push(n);
                                }
                            }
                        }
                        Some(structural)
                    })
                } else {
                    None
                };
                let now_mark = SyntacticScopeCache::change_mark(compiler);
                let now_node_count = compiler.ast.node_count() as usize;
                cache(compiler).set_last_screen_mark(now_mark, now_node_count);
                SyntacticScopeCache::drain_changes(compiler);
                let mut kept = std::mem::take(cache(compiler));
                let incremental_validated = changed_nodes.is_some();
                let items = match changed_nodes {
                    Some(changed) => changed_functions_and_those_around(
                        &compiler.ast,
                        &compiler.syntactic_scope_cache,
                        &mut kept,
                        changed,
                    ),
                    None => {
                        let (functions, split) =
                            collect_all_functions_in_post_order(&compiler.ast, root);
                        Items::of_post_order(&functions, &split)
                    }
                };
                let mut out = PrecomputeOutput {
                    clean_cache_validated: incremental_validated,
                    ..PrecomputeOutput::default()
                };
                // Gate worker threads on actual source volume of the queued items so small ASTs
                // and tiny incremental batches stay serial with zero thread-spawn overhead.
                let threads = if root_chars < 1_500_000 || items.len() < 256 {
                    1
                } else {
                    let items_chars = items.top_level_chars(&compiler.ast);
                    crate::parallel_parse::parallel_thread_count_for_chars(
                        items.len(),
                        128,
                        items_chars,
                        500_000,
                        8,
                    )
                };
                let ast_analyzer = InliningBehavior::ast_analyzer_without_types(compiler);
                let outcome = TreeScreener {
                    ast: &compiler.ast,
                    stamps: &compiler.syntactic_scope_cache,
                    bodies: &compiler.function_reference_sites,
                    kept: &kept,
                    env: ScreenEnv {
                        kind,
                        normalized: compiler.get_life_cycle_stage().is_normalized(),
                        ast_analyzer: ast_analyzer.as_ref(),
                    },
                    jumps,
                    delegating: *super::DELEGATING_SITES,
                }
                .run(&items, threads);
                kept.reserve_entries(outcome.screened.len());
                *cache(compiler) = kept;
                let bodies = &mut compiler.function_reference_sites.bodies;
                bodies.reserve(outcome.sites.len());
                for (body, stamp, sites) in outcome.sites {
                    bodies.insert(body, (stamp, sites));
                }
                out.screened.reserve(outcome.screened.len());
                for (fn_node, screened) in outcome.screened {
                    out.screened.insert(fn_node, screened);
                }
                out
            }
            PrecomputePlan::InferConstsLeaf { verify_force_small } => {
                let mode = *VRC_PARALLEL_LEAF_MODE;
                if mode == ParallelAnalysisMode::Off && !verify_force_small {
                    return Self::precompute_parallel(compiler, root, PrecomputePlan::SitesOnly);
                }
                let _ = SyntacticScopeCache::take_changed_functions(compiler);
                let post_order =
                    collect_all_functions_in_post_order_with_iifes(&compiler.ast, root, false);
                let mut out = PrecomputeOutput::default();
                let precomputed = mode == ParallelAnalysisMode::On || verify_force_small;
                out.infer_leaves_precomputed = precomputed;
                let threads = if root_chars < 1_500_000 {
                    1
                } else {
                    crate::parallel_parse::parallel_thread_count_for_chars(
                        post_order.len(),
                        256,
                        root_chars,
                        750_000,
                        8,
                    )
                };
                let allow_guarantee_skip =
                    precomputed && *super::REPLAY_JUMPS && *super::REUSE_REFERENCE_SITES;
                run_bottom_up_dag(
                    compiler,
                    &post_order,
                    threads,
                    "closure-inferconst-dag",
                    |ast, fn_node, sites, delegates| {
                        compute_infer_const_fn(ast, fn_node, sites, delegates)
                    },
                    |ast, fn_node, _leaf| {
                        allow_guarantee_skip
                            && !fn_node.is_from_externs(ast)
                            && !NodeUtil::is_function_declaration(ast, fn_node)
                    },
                    &mut out.infer_leaves,
                );
                out
            }
            PrecomputePlan::VrcLeaf { want_handoff } => {
                let mode = *VRC_PARALLEL_LEAF_MODE;
                if mode == ParallelAnalysisMode::Off {
                    return Self::precompute_parallel(compiler, root, PrecomputePlan::SitesOnly);
                }
                let _ = SyntacticScopeCache::take_changed_functions(compiler);
                let post_order =
                    collect_all_functions_in_post_order_with_iifes(&compiler.ast, root, true);
                let mut out = PrecomputeOutput::default();
                let threads = if root_chars < 1_500_000 {
                    1
                } else {
                    crate::parallel_parse::parallel_thread_count_for_chars(
                        post_order.len(),
                        256,
                        root_chars,
                        750_000,
                        8,
                    )
                };
                let allow_guarantee_skip = mode == ParallelAnalysisMode::On
                    && *super::REPLAY_JUMPS
                    && *super::REUSE_REFERENCE_SITES;
                run_bottom_up_dag(
                    compiler,
                    &post_order,
                    threads,
                    "closure-vrc-dag",
                    |ast, fn_node, sites, delegates| {
                        compute_vrc_fn(ast, fn_node, sites, want_handoff, delegates)
                    },
                    |ast, fn_node, leaf| {
                        allow_guarantee_skip
                            && !fn_node.is_from_externs(ast)
                            && !NodeUtil::is_function_declaration(ast, fn_node)
                            && leaf.diags.is_empty()
                    },
                    &mut out.vrc_leaves,
                );
                out
            }
        }
    }
}

#[derive(Clone, Copy)]
struct LeafBlock {
    root: NodeId,
    parent: u32,
    in_loop: bool,
    is_loop_self: bool,
    is_case_body: bool,
}

/// Rust-only (performance divergence): matches `ReferenceCollection::is_assigned_once_in_lifetime`'s
/// loop walk stopping when `block.get_root() == scope_root`.
#[inline]
fn leaf_block_in_loop_for_scope(blocks: &[LeafBlock], mut b: u32, scope_root: NodeId) -> bool {
    while b != u32::MAX {
        let blk = blocks[b as usize];
        if blk.root == scope_root {
            return false;
        }
        if blk.is_loop_self {
            return true;
        }
        b = blk.parent;
    }
    false
}

#[inline]
fn block_provably_executes_before(blocks: &[LeafBlock], earlier: u32, later: u32) -> bool {
    let mut cur = later;
    loop {
        if cur == earlier {
            return true;
        }
        let b = blocks[cur as usize];
        if b.is_case_body && b.parent == earlier {
            return false;
        }
        if b.parent == u32::MAX {
            return false;
        }
        cur = b.parent;
    }
}

/// Rust-only (performance divergence): reusable per-thread scratch state for
/// `compute_infer_const_fn`, eliminating ~1M per-function temporary `Vec` allocations.
#[derive(Default)]
struct InferScratch {
    locals: Vec<InferLocal>,
    scope_roots: Vec<NodeId>,
    scope_decl_head: Vec<u32>,
    scope_decl_tail: Vec<u32>,
    scope_id_stack: Vec<u32>,
    hoisted_fns: Vec<(NodeId, u32, usize)>,
    hoisted_collected: Vec<bool>,
    delegate_to_hoisted: Vec<u32>,
    body_slot_map: Vec<u32>,
    slot_has_nested_decl: Vec<bool>,
    free_first_names: Vec<NodeId>,
    free_seen_read: Vec<bool>,
    free_refs: Vec<(NodeId, u32)>,
    flag_updates: Vec<(NodeId, bool, bool)>,
    blocks: Vec<LeafBlock>,
    block_stack: Vec<u32>,
    pass2_scope_stack: Vec<u32>,
    child_slot_stack: Vec<u32>,
}

struct InferLocal {
    decl_node: NodeId,
    decl_token: Token,
    decl_scope_root: NodeId,
    slot: u32,
    hoisted_idx: u32,
    next_in_scope: u32,
    assign_count: u8,
    assign_in_loop: bool,
    seen_first_ref: bool,
    first_is_init_decl: bool,
    init_block_id: u32,
    well_defined: bool,
}

impl InferScratch {
    #[inline]
    fn reset(&mut self) {
        self.locals.clear();
        self.scope_roots.clear();
        self.scope_decl_head.clear();
        self.scope_decl_tail.clear();
        self.scope_id_stack.clear();
        self.hoisted_fns.clear();
        self.hoisted_collected.clear();
        self.delegate_to_hoisted.clear();
        self.body_slot_map.clear();
        self.slot_has_nested_decl.clear();
        self.free_first_names.clear();
        self.free_seen_read.clear();
        self.free_refs.clear();
        self.flag_updates.clear();
        self.blocks.clear();
        self.block_stack.clear();
        self.pass2_scope_stack.clear();
        self.child_slot_stack.clear();
        if self.locals.capacity() > 4096 {
            self.locals.shrink_to(256);
        }
        if self.body_slot_map.capacity() > 4096 {
            self.body_slot_map.shrink_to(256);
        }
        if self.free_refs.capacity() > 4096 {
            self.free_refs.shrink_to(256);
        }
        if self.blocks.capacity() > 4096 {
            self.blocks.shrink_to(256);
        }
    }

    #[inline]
    fn link_local(&mut self, sid: u32, local_idx: u32) {
        let s = sid as usize;
        let tail = self.scope_decl_tail[s];
        if tail == u32::MAX {
            self.scope_decl_head[s] = local_idx;
            self.scope_decl_tail[s] = local_idx;
        } else {
            self.locals[tail as usize].next_in_scope = local_idx;
            self.scope_decl_tail[s] = local_idx;
        }
    }

    #[inline]
    fn find_slot_in_scope(&self, sid: u32, slot: u32) -> Option<u32> {
        let mut cur = self.scope_decl_head[sid as usize];
        while cur != u32::MAX {
            let l = &self.locals[cur as usize];
            if l.slot == slot {
                return Some(cur);
            }
            cur = l.next_in_scope;
        }
        None
    }

    #[inline]
    fn find_spelling_in_scope(&self, ast: &Ast, sid: u32, sp: &JsString) -> Option<u32> {
        let mut cur = self.scope_decl_head[sid as usize];
        while cur != u32::MAX {
            let l = &self.locals[cur as usize];
            if l.decl_node.get_string_ref(ast) == sp {
                return Some(cur);
            }
            cur = l.next_in_scope;
        }
        None
    }
}

/// Rust-only (performance divergence): pure `&Ast` leaf and arbitrary-height bottom-up non-leaf
/// function analysis for `InferConsts`, supporting nested `let`/`const` scopes, direct hoisted
/// function declarations with reference-order jumps, simple `ITER_REST`/`DEFAULT_VALUE` params,
/// and read-only `free_refs` deduplication.
fn compute_infer_const_fn(
    ast: &Ast,
    fn_node: NodeId,
    body_sites: Option<&FunctionBodySites>,
    delegate_leaves: &[&PrecomputedInferConstLeaf],
) -> Option<PrecomputedInferConstLeaf> {
    thread_local! {
        static INFER_SCRATCH: std::cell::Cell<Option<Box<InferScratch>>> =
            const { std::cell::Cell::new(None) };
    }
    let mut scratch = INFER_SCRATCH.take().unwrap_or_default();
    let result =
        compute_infer_const_fn_inner(ast, fn_node, body_sites, delegate_leaves, &mut scratch);
    scratch.reset();
    INFER_SCRATCH.set(Some(scratch));
    result
}

fn compute_infer_const_fn_inner(
    ast: &Ast,
    fn_node: NodeId,
    body_sites: Option<&FunctionBodySites>,
    delegate_leaves: &[&PrecomputedInferConstLeaf],
    s: &mut InferScratch,
) -> Option<PrecomputedInferConstLeaf> {
    const SLOT_UNASSIGNED: u32 = u32::MAX;
    const SLOT_LAZY_FREE: u32 = u32::MAX - 1;
    const SLOT_FREE_BIT: u32 = 1 << 31;

    let fn_name = fn_node.get_first_child(ast)?;
    let args = fn_name.get_next(ast)?;
    let body = args.get_next(ast)?;
    if !body.is_block(ast) {
        return None;
    }
    let is_fn_expr_named =
        !NodeUtil::is_function_declaration(ast, fn_node) && !fn_name.get_string_ref(ast).is_empty();
    if is_fn_expr_named
        && (!NodeUtil::is_function_expression(ast, fn_node)
            || fn_name.get_string_ref(ast) == "arguments")
    {
        return None;
    }

    let mut param = args.get_first_child(ast);
    while let Some(p) = param {
        let p_name = leaf_screen::param_name(ast, p)?;
        if p != p_name && p.get_jsdoc_info(ast).is_some() {
            return None;
        }
        let spelling = p_name.string_payload(ast)?;
        if spelling.is_empty() || spelling == "arguments" {
            return None;
        }
        if let Some(existing) = s
            .locals
            .iter_mut()
            .find(|l| l.decl_node.get_string_ref(ast) == spelling)
        {
            existing.assign_count = existing.assign_count.saturating_add(1);
        } else {
            s.locals.push(InferLocal {
                decl_node: p_name,
                decl_token: Token::PARAM_LIST,
                decl_scope_root: fn_node,
                slot: u32::MAX,
                hoisted_idx: u32::MAX,
                next_in_scope: u32::MAX,
                assign_count: 1,
                assign_in_loop: false,
                seen_first_ref: true,
                first_is_init_decl: true,
                init_block_id: 0,
                well_defined: true,
            });
        }
        param = p.get_next(ast);
    }
    if is_fn_expr_named {
        let spelling = fn_name.get_string_ref(ast);
        if let Some(existing) = s
            .locals
            .iter_mut()
            .find(|l| l.decl_node.get_string_ref(ast) == spelling)
        {
            existing.assign_count = existing.assign_count.saturating_add(1);
        } else {
            s.locals.push(InferLocal {
                decl_node: fn_name,
                decl_token: Token::FUNCTION,
                decl_scope_root: fn_node,
                slot: u32::MAX,
                hoisted_idx: u32::MAX,
                next_in_scope: u32::MAX,
                assign_count: 1,
                assign_in_loop: false,
                seen_first_ref: true,
                first_is_init_decl: true,
                init_block_id: 0,
                well_defined: true,
            });
        }
    }
    let fn_scope_local_count = s.locals.len();
    let mut has_free_lvalues = false;

    if let Some(sites) = body_sites {
        let num_slots = sites.first_names.len();
        s.body_slot_map.resize(num_slots, SLOT_UNASSIGNED);
        s.slot_has_nested_decl.resize(num_slots, false);
        s.scope_roots.push(body);
        s.scope_decl_head.push(u32::MAX);
        s.scope_decl_tail.push(u32::MAX);
        s.scope_id_stack.push(0);

        let spelling_to_slot: LookupMap<&JsString, u32> = if sites.has_delegates {
            let mut map = LookupMap::with_capacity(num_slots);
            for (slot, &first_name) in sites.first_names.iter().enumerate() {
                map.insert(first_name.get_string_ref(ast), slot as u32);
            }
            map
        } else {
            LookupMap::default()
        };

        let mut delegate_cursor = 0usize;
        for &site in &sites.sites {
            match site.decode() {
                SiteKind::EnterScope(root) => {
                    let sid = s.scope_roots.len() as u32;
                    s.scope_roots.push(root);
                    s.scope_decl_head.push(u32::MAX);
                    s.scope_decl_tail.push(u32::MAX);
                    s.scope_id_stack.push(sid);
                }
                SiteKind::ExitScope => {
                    s.scope_id_stack.pop();
                }
                SiteKind::Delegate(d) => {
                    let del_idx = delegate_cursor;
                    delegate_cursor += 1;
                    if NodeUtil::is_function_declaration(ast, d) {
                        if d.get_parent(ast) != Some(body)
                            || !NodeUtil::is_hoisted_function_declaration(ast, d)
                        {
                            return None;
                        }
                        let h_name = d.get_first_child(ast)?;
                        let spelling = h_name.string_payload(ast)?;
                        if spelling.is_empty() || spelling == "arguments" {
                            return None;
                        }
                        if s.locals[..fn_scope_local_count]
                            .iter()
                            .any(|l| l.decl_node.get_string_ref(ast) == spelling)
                            || s.hoisted_fns
                                .iter()
                                .any(|&(prev_name, _, _)| prev_name.get_string_ref(ast) == spelling)
                        {
                            return None;
                        }
                        let slot = spelling_to_slot.get(spelling).copied();
                        if let Some(sl) = slot
                            && s.body_slot_map[sl as usize] != SLOT_UNASSIGNED
                        {
                            return None;
                        }
                        let local_idx = s.locals.len() as u32;
                        let hoisted_idx = s.hoisted_fns.len() as u32;
                        s.locals.push(InferLocal {
                            decl_node: h_name,
                            decl_token: Token::FUNCTION,
                            decl_scope_root: body,
                            slot: slot.unwrap_or(u32::MAX),
                            hoisted_idx,
                            next_in_scope: u32::MAX,
                            assign_count: 0,
                            assign_in_loop: false,
                            seen_first_ref: false,
                            first_is_init_decl: false,
                            init_block_id: 0,
                            well_defined: true,
                        });
                        s.link_local(0, local_idx);
                        s.hoisted_fns.push((h_name, local_idx, del_idx));
                        s.hoisted_collected.push(false);
                        s.delegate_to_hoisted.push(hoisted_idx);
                        if let Some(sl) = slot {
                            s.body_slot_map[sl as usize] = local_idx;
                        }
                    } else {
                        s.delegate_to_hoisted.push(u32::MAX);
                    }
                }
                SiteKind::Reference(node, slot) => {
                    if node.is_import_star(ast) {
                        return None;
                    }
                    let p = node.get_parent(ast)?;
                    let pt = p.get_token(ast);
                    match pt {
                        Token::VAR | Token::LET | Token::CONST => {
                            let spelling = node.get_string_ref(ast);
                            if spelling.is_empty() || spelling == "arguments" {
                                return None;
                            }
                            let target_sid = if pt == Token::VAR {
                                0
                            } else {
                                *s.scope_id_stack.last().expect("scope id")
                            };
                            let target_scope_root = s.scope_roots[target_sid as usize];
                            if target_sid == 0 {
                                if s.body_slot_map[slot as usize] != SLOT_UNASSIGNED {
                                    let existing_idx = s.body_slot_map[slot as usize] as usize;
                                    let existing_tok = s.locals[existing_idx].decl_token;
                                    if existing_tok == Token::FUNCTION {
                                        return None;
                                    }
                                    if existing_idx < fn_scope_local_count {
                                        if pt != Token::VAR {
                                            return None;
                                        }
                                    } else if existing_tok != pt {
                                        return None;
                                    }
                                    continue;
                                }
                                if let Some((idx, existing)) = s.locals[..fn_scope_local_count]
                                    .iter()
                                    .enumerate()
                                    .find(|(_, l)| l.decl_node.get_string_ref(ast) == spelling)
                                {
                                    if pt == Token::VAR && existing.decl_token == Token::PARAM_LIST
                                    {
                                        s.body_slot_map[slot as usize] = idx as u32;
                                    } else {
                                        return None;
                                    }
                                } else {
                                    let idx = s.locals.len() as u32;
                                    s.locals.push(InferLocal {
                                        decl_node: node,
                                        decl_token: pt,
                                        decl_scope_root: target_scope_root,
                                        slot,
                                        hoisted_idx: u32::MAX,
                                        next_in_scope: u32::MAX,
                                        assign_count: 0,
                                        assign_in_loop: false,
                                        seen_first_ref: false,
                                        first_is_init_decl: false,
                                        init_block_id: 0,
                                        well_defined: true,
                                    });
                                    s.link_local(0, idx);
                                    s.body_slot_map[slot as usize] = idx;
                                }
                            } else {
                                s.slot_has_nested_decl[slot as usize] = true;
                                if let Some(existing_idx) = s.find_slot_in_scope(target_sid, slot) {
                                    if s.locals[existing_idx as usize].decl_token != pt {
                                        return None;
                                    }
                                    continue;
                                }
                                let idx = s.locals.len() as u32;
                                s.locals.push(InferLocal {
                                    decl_node: node,
                                    decl_token: pt,
                                    decl_scope_root: target_scope_root,
                                    slot,
                                    hoisted_idx: u32::MAX,
                                    next_in_scope: u32::MAX,
                                    assign_count: 0,
                                    assign_in_loop: false,
                                    seen_first_ref: false,
                                    first_is_init_decl: false,
                                    init_block_id: 0,
                                    well_defined: true,
                                });
                                s.link_local(target_sid, idx);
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
                            if Reference::is_declaration_node(ast, node) =>
                        {
                            return None;
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }

        let is_arrow = fn_node.is_arrow_function(ast);
        for (slot, &first_name) in sites.first_names.iter().enumerate() {
            if s.body_slot_map[slot] != SLOT_UNASSIGNED {
                continue;
            }
            let spelling = first_name.get_string_ref(ast);
            if spelling.is_empty() {
                return None;
            }
            if let Some(idx) = s.locals[..fn_scope_local_count]
                .iter()
                .position(|l| l.decl_node.get_string_ref(ast) == spelling)
            {
                s.body_slot_map[slot] = idx as u32;
                continue;
            }
            if !is_arrow && spelling == "arguments" {
                continue;
            }
            if s.slot_has_nested_decl[slot] {
                s.body_slot_map[slot] = SLOT_LAZY_FREE;
                continue;
            }
            let free_idx = s.free_first_names.len() as u32;
            s.free_first_names.push(first_name);
            s.free_seen_read.push(false);
            s.body_slot_map[slot] = SLOT_FREE_BIT | free_idx;
        }

        let mut name_to_body_or_fn: LookupMap<&JsString, u32> = if sites.has_delegates {
            let mut map = LookupMap::with_capacity(
                fn_scope_local_count + s.locals.len() + s.free_first_names.len(),
            );
            for (idx, l) in s.locals[..fn_scope_local_count].iter().enumerate() {
                map.insert(l.decl_node.get_string_ref(ast), idx as u32);
            }
            let mut cur = s.scope_decl_head[0];
            while cur != u32::MAX {
                let l = &s.locals[cur as usize];
                map.insert(l.decl_node.get_string_ref(ast), cur);
                cur = l.next_in_scope;
            }
            for (free_idx, &first_name) in s.free_first_names.iter().enumerate() {
                map.insert(
                    first_name.get_string_ref(ast),
                    SLOT_FREE_BIT | (free_idx as u32),
                );
            }
            map
        } else {
            LookupMap::default()
        };

        #[allow(clippy::too_many_arguments)]
        fn collect_hoisted_infer_child<'a>(
            ast: &'a Ast,
            is_arrow: bool,
            hoisted_idx: u32,
            delegate_leaves: &[&PrecomputedInferConstLeaf],
            name_to_body_or_fn: &mut LookupMap<&'a JsString, u32>,
            has_free_lvalues: &mut bool,
            s: &mut InferScratch,
        ) {
            let hi = hoisted_idx as usize;
            if s.hoisted_collected[hi] {
                return;
            }
            s.hoisted_collected[hi] = true;
            let (_, local_idx, del_idx) = s.hoisted_fns[hi];
            {
                let local = &mut s.locals[local_idx as usize];
                if !local.seen_first_ref {
                    local.seen_first_ref = true;
                    local.first_is_init_decl = true;
                    local.init_block_id = 0;
                } else if local.well_defined
                    && !block_provably_executes_before(&s.blocks, local.init_block_id, 0)
                {
                    local.well_defined = false;
                }
                local.assign_count = local.assign_count.saturating_add(1);
            }
            let child = delegate_leaves[del_idx];
            process_infer_child_refs(
                ast,
                is_arrow,
                child,
                0,
                0,
                delegate_leaves,
                name_to_body_or_fn,
                has_free_lvalues,
                s,
            );
            s.flag_updates.extend_from_slice(&child.flag_updates);
        }

        #[allow(clippy::too_many_arguments)]
        fn process_infer_child_refs<'a>(
            ast: &'a Ast,
            is_arrow: bool,
            child: &PrecomputedInferConstLeaf,
            cur_block: u32,
            open_nested_len: usize,
            delegate_leaves: &[&PrecomputedInferConstLeaf],
            name_to_body_or_fn: &mut LookupMap<&'a JsString, u32>,
            has_free_lvalues: &mut bool,
            s: &mut InferScratch,
        ) {
            let slot_base = s.child_slot_stack.len();
            s.child_slot_stack.reserve(child.free_first_names.len());
            for &first_name in &child.free_first_names {
                let spelling = first_name.get_string_ref(ast);
                let mut found = None;
                for &sid in s.pass2_scope_stack[1..1 + open_nested_len].iter().rev() {
                    if let Some(idx) = s.find_spelling_in_scope(ast, sid, spelling) {
                        found = Some(idx);
                        break;
                    }
                }
                let mapped = if let Some(idx) = found {
                    idx
                } else if let Some(&m) = name_to_body_or_fn.get(spelling) {
                    m
                } else if !is_arrow && spelling == "arguments" {
                    SLOT_UNASSIGNED
                } else {
                    let free_idx = s.free_first_names.len() as u32;
                    s.free_first_names.push(first_name);
                    s.free_seen_read.push(false);
                    let m = SLOT_FREE_BIT | free_idx;
                    name_to_body_or_fn.insert(spelling, m);
                    m
                };
                s.child_slot_stack.push(mapped);
            }
            for &(ref_node, raw_child_free_idx) in &child.free_refs {
                let child_free_idx = (raw_child_free_idx & !FREE_REF_LVALUE_BIT) as usize;
                let is_lvalue = (raw_child_free_idx & FREE_REF_LVALUE_BIT) != 0;
                let mapped = s.child_slot_stack[slot_base + child_free_idx];
                if mapped == SLOT_UNASSIGNED {
                    continue;
                }
                if mapped & SLOT_FREE_BIT != 0 {
                    let free_idx = mapped & !SLOT_FREE_BIT;
                    if is_lvalue || !s.free_seen_read[free_idx as usize] {
                        let packed = if is_lvalue {
                            *has_free_lvalues = true;
                            free_idx | FREE_REF_LVALUE_BIT
                        } else {
                            s.free_seen_read[free_idx as usize] = true;
                            free_idx
                        };
                        s.free_refs.push((ref_node, packed));
                    }
                } else {
                    let hoisted_idx = {
                        let local = &mut s.locals[mapped as usize];
                        if !local.seen_first_ref {
                            local.seen_first_ref = true;
                            local.first_is_init_decl = false;
                            local.init_block_id = cur_block;
                        } else if local.well_defined
                            && !block_provably_executes_before(
                                &s.blocks,
                                local.init_block_id,
                                cur_block,
                            )
                        {
                            local.well_defined = false;
                        }
                        if is_lvalue {
                            local.assign_count = local.assign_count.saturating_add(1);
                            // An assignment inside a nested function is never assigned once in
                            // lifetime (`ReferenceCollection::is_assigned_once_in_lifetime`).
                            local.assign_in_loop = true;
                        }
                        local.hoisted_idx
                    };
                    if hoisted_idx != u32::MAX && !s.hoisted_collected[hoisted_idx as usize] {
                        collect_hoisted_infer_child(
                            ast,
                            is_arrow,
                            hoisted_idx,
                            delegate_leaves,
                            name_to_body_or_fn,
                            has_free_lvalues,
                            s,
                        );
                    }
                }
            }
            s.child_slot_stack.truncate(slot_base);
        }

        s.blocks.push(LeafBlock {
            root: body,
            parent: u32::MAX,
            in_loop: false,
            is_loop_self: false,
            is_case_body: false,
        });
        s.block_stack.push(0);
        s.pass2_scope_stack.push(0);
        let mut next_pass2_sid = 1u32;
        let mut delegate_cursor = 0usize;

        for &site in &sites.sites {
            match site.decode() {
                SiteKind::Reference(node, slot) => {
                    let slot_u = slot as usize;
                    let mapped = if s.slot_has_nested_decl[slot_u] {
                        if s.pass2_scope_stack.len() > 1
                            && node.get_parent(ast).is_some_and(|p| p.is_var(ast))
                            && s.pass2_scope_stack[1..]
                                .iter()
                                .any(|&sid| s.find_slot_in_scope(sid, slot).is_some())
                        {
                            return None;
                        }
                        let mut found = None;
                        for &sid in s.pass2_scope_stack[1..].iter().rev() {
                            if let Some(idx) = s.find_slot_in_scope(sid, slot) {
                                found = Some(idx);
                                break;
                            }
                        }
                        match found {
                            Some(idx) => idx,
                            None => {
                                let m = s.body_slot_map[slot_u];
                                if m == SLOT_LAZY_FREE {
                                    let sp = node.get_string_ref(ast);
                                    let resolved = if sites.has_delegates
                                        && let Some(&existing) = name_to_body_or_fn.get(sp)
                                    {
                                        existing
                                    } else {
                                        let free_idx = s.free_first_names.len() as u32;
                                        s.free_first_names.push(node);
                                        s.free_seen_read.push(false);
                                        let m = SLOT_FREE_BIT | free_idx;
                                        if sites.has_delegates {
                                            name_to_body_or_fn.insert(sp, m);
                                        }
                                        m
                                    };
                                    s.body_slot_map[slot_u] = resolved;
                                    resolved
                                } else {
                                    m
                                }
                            }
                        }
                    } else {
                        s.body_slot_map[slot_u]
                    };
                    if mapped == SLOT_UNASSIGNED {
                        continue;
                    }
                    if mapped & SLOT_FREE_BIT != 0 {
                        let free_idx = mapped & !SLOT_FREE_BIT;
                        let is_lvalue = Reference::is_lvalue_node(ast, node);
                        if is_lvalue || !s.free_seen_read[free_idx as usize] {
                            let packed = if is_lvalue {
                                has_free_lvalues = true;
                                free_idx | FREE_REF_LVALUE_BIT
                            } else {
                                s.free_seen_read[free_idx as usize] = true;
                                free_idx
                            };
                            s.free_refs.push((node, packed));
                        }
                    } else {
                        let cur_block = *s.block_stack.last().expect("block");
                        let hoisted_idx = {
                            let local = &mut s.locals[mapped as usize];
                            let is_init_decl =
                                Reference::is_initializing_declaration_node(ast, node);
                            let is_assign = is_init_decl || Reference::is_lvalue_node(ast, node);
                            if !local.seen_first_ref {
                                local.seen_first_ref = true;
                                local.first_is_init_decl = is_init_decl;
                                local.init_block_id = cur_block;
                            } else if local.well_defined
                                && !block_provably_executes_before(
                                    &s.blocks,
                                    local.init_block_id,
                                    cur_block,
                                )
                            {
                                local.well_defined = false;
                            }
                            if is_assign {
                                local.assign_count = local.assign_count.saturating_add(1);
                                let in_loop = if local.decl_scope_root == body
                                    || local.decl_scope_root == fn_node
                                {
                                    s.blocks[cur_block as usize].in_loop
                                } else {
                                    leaf_block_in_loop_for_scope(
                                        &s.blocks,
                                        cur_block,
                                        local.decl_scope_root,
                                    )
                                };
                                if in_loop {
                                    local.assign_in_loop = true;
                                }
                            }
                            local.hoisted_idx
                        };
                        if hoisted_idx != u32::MAX && !s.hoisted_collected[hoisted_idx as usize] {
                            collect_hoisted_infer_child(
                                ast,
                                is_arrow,
                                hoisted_idx,
                                delegate_leaves,
                                &mut name_to_body_or_fn,
                                &mut has_free_lvalues,
                                s,
                            );
                        }
                    }
                }
                SiteKind::Delegate(child_fn) => {
                    let del_idx = delegate_cursor;
                    delegate_cursor += 1;
                    let hoisted_idx = s.delegate_to_hoisted[del_idx];
                    if hoisted_idx != u32::MAX {
                        collect_hoisted_infer_child(
                            ast,
                            is_arrow,
                            hoisted_idx,
                            delegate_leaves,
                            &mut name_to_body_or_fn,
                            &mut has_free_lvalues,
                            s,
                        );
                    } else {
                        let cur_block = *s.block_stack.last().expect("block");
                        let del_block = if BasicBlock::is_block_boundary(
                            ast,
                            child_fn,
                            child_fn.get_parent(ast),
                        ) {
                            let id = s.blocks.len() as u32;
                            s.blocks.push(LeafBlock {
                                root: child_fn,
                                parent: cur_block,
                                in_loop: s.blocks[cur_block as usize].in_loop,
                                is_loop_self: false,
                                is_case_body: false,
                            });
                            id
                        } else {
                            cur_block
                        };
                        let child = delegate_leaves[del_idx];
                        let open_nested_len = s.pass2_scope_stack.len() - 1;
                        process_infer_child_refs(
                            ast,
                            is_arrow,
                            child,
                            del_block,
                            open_nested_len,
                            delegate_leaves,
                            &mut name_to_body_or_fn,
                            &mut has_free_lvalues,
                            s,
                        );
                        s.flag_updates.extend_from_slice(&child.flag_updates);
                    }
                }
                SiteKind::EnterBlock(n) => {
                    let parent_id = *s.block_stack.last().expect("block");
                    let is_loop = BasicBlock::is_loop_root(ast, n);
                    let is_case_body = n
                        .get_parent(ast)
                        .is_some_and(|p| p.is_case(ast) && n.is_block(ast));
                    let id = s.blocks.len() as u32;
                    s.blocks.push(LeafBlock {
                        root: n,
                        parent: parent_id,
                        in_loop: s.blocks[parent_id as usize].in_loop || is_loop,
                        is_loop_self: is_loop,
                        is_case_body,
                    });
                    s.block_stack.push(id);
                }
                SiteKind::ExitBlock(_) => {
                    s.block_stack.pop();
                }
                SiteKind::EnterScope(_) => {
                    let sid = next_pass2_sid;
                    next_pass2_sid += 1;
                    s.pass2_scope_stack.push(sid);
                }
                SiteKind::ExitScope => {
                    s.pass2_scope_stack.pop();
                }
                SiteKind::EnterEmptyScope(_, _) | SiteKind::ExitEmptyScope => {}
            }
        }
    }

    for local in &s.locals {
        let name_node = local.decl_node;
        let declared = !name_node.is_declared_constant_var(ast)
            && (local.decl_token == Token::CONST
                || NodeUtil::get_best_jsdoc_info(ast, name_node).is_some_and(|d| d.is_constant()));
        let inferred = !name_node.is_inferred_constant_var(ast)
            && local.assign_count == 1
            && !local.assign_in_loop
            && match local.decl_token {
                Token::CONST | Token::PARAM_LIST | Token::FUNCTION => true,
                Token::LET => {
                    !name_node.get_parent(ast).unwrap().is_let(ast) || name_node.has_children(ast)
                }
                Token::VAR => local.first_is_init_decl && local.well_defined,
                _ => false,
            };
        if declared || inferred {
            s.flag_updates.push((name_node, declared, inferred));
        }
    }

    Some(PrecomputedInferConstLeaf {
        flag_updates: s.flag_updates.as_slice().into(),
        free_first_names: s.free_first_names.as_slice().into(),
        free_refs: s.free_refs.as_slice().into(),
        has_free_lvalues,
    })
}

/// Rust-only (performance divergence): reusable per-thread scratch state for `compute_vrc_fn`,
/// eliminating ~1M per-function temporary `Vec` allocations across 57K functions.
#[derive(Default)]
struct VrcScratch {
    fn_locals: Vec<(NodeId, Token)>,
    fn_local_assign_count: Vec<u8>,
    fn_local_assign_in_loop: Vec<bool>,
    body_locals: Vec<VrcLocal>,
    body_local_refs: Vec<Vec<(NodeId, u32, bool)>>,
    scope_roots: Vec<NodeId>,
    scope_decl_head: Vec<u32>,
    scope_decl_tail: Vec<u32>,
    scope_id_stack: Vec<u32>,
    hoisted_fns: Vec<(NodeId, u32, usize)>,
    hoisted_collected: Vec<bool>,
    delegate_to_hoisted: Vec<u32>,
    body_slot_map: Vec<u32>,
    slot_has_nested_decl: Vec<bool>,
    free_first_names: Vec<NodeId>,
    free_seen_read: Vec<bool>,
    free_refs: Vec<(NodeId, u32)>,
    blocks: Vec<LeafBlock>,
    block_stack: Vec<u32>,
    pass2_scope_stack: Vec<u32>,
    blocks_with_decl: Vec<u32>,
    child_slot_stack: Vec<u32>,
    diags: Vec<VrcLeafDiag>,
    infer_consts_decisions: Vec<(NodeId, bool, bool)>,
}

struct VrcLocal {
    decl_node: NodeId,
    decl_token: Token,
    slot: u32,
    hoisted_idx: u32,
    next_in_scope: u32,
}

impl VrcScratch {
    #[inline]
    fn reset(&mut self) {
        let used_refs = self.body_locals.len();
        for refs in &mut self.body_local_refs[..used_refs] {
            refs.clear();
            if refs.capacity() > 256 {
                refs.shrink_to(32);
            }
        }
        if self.body_local_refs.len() > 256 {
            self.body_local_refs.truncate(64);
            self.body_local_refs.shrink_to(64);
        }
        self.fn_locals.clear();
        self.fn_local_assign_count.clear();
        self.fn_local_assign_in_loop.clear();
        self.body_locals.clear();
        self.scope_roots.clear();
        self.scope_decl_head.clear();
        self.scope_decl_tail.clear();
        self.scope_id_stack.clear();
        self.hoisted_fns.clear();
        self.hoisted_collected.clear();
        self.delegate_to_hoisted.clear();
        self.body_slot_map.clear();
        self.slot_has_nested_decl.clear();
        self.free_first_names.clear();
        self.free_seen_read.clear();
        self.free_refs.clear();
        self.blocks.clear();
        self.block_stack.clear();
        self.pass2_scope_stack.clear();
        self.blocks_with_decl.clear();
        self.child_slot_stack.clear();
        self.diags.clear();
        self.infer_consts_decisions.clear();
        if self.body_locals.capacity() > 4096 {
            self.body_locals.shrink_to(256);
        }
        if self.body_slot_map.capacity() > 4096 {
            self.body_slot_map.shrink_to(256);
        }
        if self.free_refs.capacity() > 4096 {
            self.free_refs.shrink_to(256);
        }
        if self.blocks.capacity() > 4096 {
            self.blocks.shrink_to(256);
        }
    }

    #[inline]
    fn push_body_local(&mut self, sid: u32, local: VrcLocal) -> u32 {
        let idx = self.body_locals.len() as u32;
        self.body_locals.push(local);
        if self.body_local_refs.len() <= idx as usize {
            self.body_local_refs.push(Vec::new());
        } else {
            self.body_local_refs[idx as usize].clear();
        }
        let s = sid as usize;
        let tail = self.scope_decl_tail[s];
        if tail == u32::MAX {
            self.scope_decl_head[s] = idx;
            self.scope_decl_tail[s] = idx;
        } else {
            self.body_locals[tail as usize].next_in_scope = idx;
            self.scope_decl_tail[s] = idx;
        }
        idx
    }

    #[inline]
    fn find_slot_in_scope(&self, sid: u32, slot: u32) -> Option<u32> {
        let mut cur = self.scope_decl_head[sid as usize];
        while cur != u32::MAX {
            let l = &self.body_locals[cur as usize];
            if l.slot == slot {
                return Some(cur);
            }
            cur = l.next_in_scope;
        }
        None
    }

    #[inline]
    fn find_spelling_in_scope(&self, ast: &Ast, sid: u32, sp: &JsString) -> Option<u32> {
        let mut cur = self.scope_decl_head[sid as usize];
        while cur != u32::MAX {
            let l = &self.body_locals[cur as usize];
            if l.decl_node.get_string_ref(ast) == sp {
                return Some(cur);
            }
            cur = l.next_in_scope;
        }
        None
    }
}

/// Rust-only (performance divergence): pure `&Ast` leaf and arbitrary-height bottom-up non-leaf
/// function analysis for `VariableReferenceCheck` (and its `InferConstsHandoff` decisions),
/// supporting nested `let`/`const` scopes, direct hoisted function declarations with
/// reference-order jumps, simple `ITER_REST`/`DEFAULT_VALUE` params, and read-only `free_refs`
/// deduplication.
fn compute_vrc_fn(
    ast: &Ast,
    fn_node: NodeId,
    body_sites: Option<&FunctionBodySites>,
    want_handoff: bool,
    delegate_leaves: &[&PrecomputedVrcLeaf],
) -> Option<PrecomputedVrcLeaf> {
    thread_local! {
        static VRC_SCRATCH: std::cell::Cell<Option<Box<VrcScratch>>> =
            const { std::cell::Cell::new(None) };
    }
    let mut scratch = VRC_SCRATCH.take().unwrap_or_default();
    let result = compute_vrc_fn_inner(
        ast,
        fn_node,
        body_sites,
        want_handoff,
        delegate_leaves,
        &mut scratch,
    );
    scratch.reset();
    VRC_SCRATCH.set(Some(scratch));
    result
}

fn compute_vrc_fn_inner(
    ast: &Ast,
    fn_node: NodeId,
    body_sites: Option<&FunctionBodySites>,
    want_handoff: bool,
    delegate_leaves: &[&PrecomputedVrcLeaf],
    s: &mut VrcScratch,
) -> Option<PrecomputedVrcLeaf> {
    const SLOT_UNASSIGNED: u32 = u32::MAX;
    const SLOT_LAZY_FREE: u32 = u32::MAX - 1;
    const SLOT_FN_LOCAL_BIT: u32 = 1 << 30;
    const SLOT_FREE_BIT: u32 = 1 << 31;

    let fn_name = fn_node.get_first_child(ast)?;
    let args = fn_name.get_next(ast)?;
    let body = args.get_next(ast)?;
    if !body.is_block(ast) || fn_node.is_from_externs(ast) {
        return None;
    }
    let is_fn_expr_named =
        !NodeUtil::is_function_declaration(ast, fn_node) && !fn_name.get_string_ref(ast).is_empty();
    if is_fn_expr_named
        && (!NodeUtil::is_function_expression(ast, fn_node)
            || fn_name.get_string_ref(ast) == "arguments")
    {
        return None;
    }

    // Require simple NAME, ITER_REST, or name-free DEFAULT_VALUE parameters without duplicates.
    let mut param = args.get_first_child(ast);
    while let Some(p) = param {
        let p_name = leaf_screen::param_name(ast, p)?;
        if p != p_name && p.get_jsdoc_info(ast).is_some() {
            return None;
        }
        let spelling = p_name.string_payload(ast)?;
        if spelling.is_empty() || spelling == "arguments" {
            return None;
        }
        if s.fn_locals
            .iter()
            .any(|&(prev, _)| prev.get_string_ref(ast) == spelling)
        {
            return None;
        }
        s.fn_locals.push((p_name, Token::PARAM_LIST));
        param = p.get_next(ast);
    }
    if is_fn_expr_named {
        let spelling = fn_name.get_string_ref(ast);
        if s.fn_locals
            .iter()
            .any(|&(prev, _)| prev.get_string_ref(ast) == spelling)
        {
            return None;
        }
        s.fn_locals.push((fn_name, Token::FUNCTION));
    }
    s.fn_local_assign_count.resize(s.fn_locals.len(), 1);
    s.fn_local_assign_in_loop.resize(s.fn_locals.len(), false);

    let mut has_free_lvalues = false;

    #[allow(clippy::too_many_arguments)]
    fn check_vrc_local(
        ast: &Ast,
        body: NodeId,
        decl_node: NodeId,
        decl_token: Token,
        decl_scope_root: NodeId,
        refs: &[(NodeId, u32, bool)],
        blocks: &[LeafBlock],
        blocks_with_decl: &mut Vec<u32>,
        want_handoff: bool,
        diags: &mut Vec<VrcLeafDiag>,
        infer_consts_decisions: &mut Vec<(NodeId, bool, bool)>,
    ) -> Option<()> {
        if refs.is_empty() {
            return Some(());
        }
        // A unique direct hoisted `function h() {}` in `body_scope` has `has_seen_declaration =
        // true` before all references and emits no VRC diagnostics; compute only handoff flags.
        if decl_token == Token::FUNCTION {
            if !want_handoff {
                return Some(());
            }
            let mut assign_count: u8 = 0;
            let mut assign_in_loop = false;
            for &(ref_node, block_id, from_nested_fn) in refs {
                let is_init_decl =
                    !from_nested_fn && Reference::is_initializing_declaration_node(ast, ref_node);
                if is_init_decl || Reference::is_lvalue_node(ast, ref_node) {
                    assign_count = assign_count.saturating_add(1);
                    if from_nested_fn || blocks[block_id as usize].in_loop {
                        assign_in_loop = true;
                    }
                }
            }
            let declared = !decl_node.is_declared_constant_var(ast)
                && NodeUtil::get_best_jsdoc_info(ast, decl_node).is_some_and(|d| d.is_constant());
            let inferred =
                !decl_node.is_inferred_constant_var(ast) && assign_count == 1 && !assign_in_loop;
            if declared || inferred {
                infer_consts_decisions.push((decl_node, declared, inferred));
            }
            return Some(());
        }
        // Java reports each other reference in the head of a `for`-`in` or `for`-`of` too, which is
        // left to the ordinary path.
        if decl_scope_root != body && NodeUtil::is_enhanced_for(ast, decl_scope_root) {
            let in_head = |mut n: NodeId| {
                while let Some(parent) = n.get_parent(ast)
                    && parent != decl_scope_root
                {
                    n = parent;
                }
                Some(n) != decl_scope_root.get_last_child(ast)
            };
            if refs.iter().any(|&(n, _, from_nested_fn)| {
                (from_nested_fn || !Reference::is_declaration_node(ast, n)) && in_head(n)
            }) {
                return None;
            }
        }
        blocks_with_decl.clear();
        let name_ref = decl_node.get_string_ref(ast);
        let mut name_str: Option<String> = None;
        let mut has_seen_declaration = false;
        let mut has_errors = false;

        let mut assign_count: u8 = 0;
        let mut assign_in_loop = false;
        let first_is_init_decl =
            !refs[0].2 && Reference::is_initializing_declaration_node(ast, refs[0].0);
        let first_block = refs[0].1;
        let mut well_defined = true;

        for (i, &(ref_node, block_id, from_nested_fn)) in refs.iter().enumerate() {
            let is_declaration = !from_nested_fn && Reference::is_declaration_node(ast, ref_node);
            if is_declaration {
                has_seen_declaration = true;
                let p_tok = ref_node.get_parent(ast).unwrap().get_token(ast);
                if decl_token == Token::VAR && matches!(p_tok, Token::LET | Token::CONST) {
                    return None;
                }
                let is_redecl = blocks_with_decl
                    .iter()
                    .any(|&prev| block_provably_executes_before(blocks, prev, block_id));
                if is_redecl {
                    if decl_token == Token::CONST {
                        return None;
                    }
                    let diagnostic_type = if decl_token == Token::LET {
                        &REDECLARED_VARIABLE_ERROR
                    } else {
                        &REDECLARED_VARIABLE
                    };
                    let name = name_str.get_or_insert_with(|| name_ref.to_string()).clone();
                    diags.push(VrcLeafDiag::Redeclaration {
                        ref_node,
                        orig_decl: decl_node,
                        diagnostic_type,
                        name,
                    });
                } else {
                    has_errors = false;
                }
                if !blocks_with_decl.contains(&block_id) {
                    blocks_with_decl.push(block_id);
                }
                if p_tok != Token::VAR {
                    let gp = ref_node.get_grandparent(ast).unwrap();
                    if gp.is_added_block(ast)
                        && BLOCKLESS_DECLARATION_FORBIDDEN_STATEMENTS
                            .contains(&gp.get_parent(ast).unwrap().get_token(ast))
                    {
                        let name = name_str.get_or_insert_with(|| name_ref.to_string());
                        diags.push(VrcLeafDiag::Error(JSError::make(
                            ast,
                            ref_node,
                            &DECLARATION_NOT_DIRECTLY_IN_BLOCK,
                            &[name.as_str()],
                        )));
                    }
                }
            } else {
                if !has_seen_declaration {
                    if from_nested_fn {
                        has_errors = false;
                    } else {
                        let mut bypass = false;
                        if decl_token == Token::VAR {
                            let mut curr = ref_node.get_parent(ast).unwrap();
                            while curr.is_or(ast)
                                && curr.get_parent(ast).unwrap().get_first_child(ast) == Some(curr)
                            {
                                curr = curr.get_parent(ast).unwrap();
                            }
                            if curr.is_name(ast) && curr.get_string_ref(ast) == name_ref {
                                bypass = true;
                            }
                        }
                        if !bypass && name_ref != "goog" {
                            let diag = if matches!(decl_token, Token::LET | Token::CONST) {
                                &EARLY_REFERENCE_ERROR
                            } else {
                                &EARLY_REFERENCE
                            };
                            let name = name_str.get_or_insert_with(|| name_ref.to_string());
                            diags.push(VrcLeafDiag::Error(JSError::make(
                                ast,
                                ref_node,
                                diag,
                                &[name.as_str()],
                            )));
                            has_errors = true;
                        } else {
                            has_errors = false;
                        }
                    }
                }
                if !has_errors
                    && decl_token == Token::CONST
                    && Reference::is_lvalue_node(ast, ref_node)
                {
                    let name = name_str.get_or_insert_with(|| name_ref.to_string());
                    diags.push(VrcLeafDiag::Error(JSError::make(
                        ast,
                        ref_node,
                        &REASSIGNED_CONSTANT,
                        &[name.as_str()],
                    )));
                }
            }

            if want_handoff {
                let is_init_decl =
                    !from_nested_fn && Reference::is_initializing_declaration_node(ast, ref_node);
                if is_init_decl || Reference::is_lvalue_node(ast, ref_node) {
                    assign_count = assign_count.saturating_add(1);
                    let in_loop = from_nested_fn
                        || if decl_scope_root == body {
                            blocks[block_id as usize].in_loop
                        } else {
                            leaf_block_in_loop_for_scope(blocks, block_id, decl_scope_root)
                        };
                    if in_loop {
                        assign_in_loop = true;
                    }
                }
                if i > 0
                    && well_defined
                    && !block_provably_executes_before(blocks, first_block, block_id)
                {
                    well_defined = false;
                }
            }
        }

        if want_handoff {
            let declared = !decl_node.is_declared_constant_var(ast)
                && (decl_token == Token::CONST
                    || NodeUtil::get_best_jsdoc_info(ast, decl_node)
                        .is_some_and(|d| d.is_constant()));
            let inferred = !decl_node.is_inferred_constant_var(ast)
                && assign_count == 1
                && !assign_in_loop
                && match decl_token {
                    Token::CONST => true,
                    Token::LET => {
                        !decl_node.get_parent(ast).unwrap().is_let(ast)
                            || decl_node.has_children(ast)
                    }
                    Token::VAR => first_is_init_decl && well_defined,
                    _ => false,
                };
            if declared || inferred {
                infer_consts_decisions.push((decl_node, declared, inferred));
            }
        }
        Some(())
    }

    if let Some(sites) = body_sites {
        let num_slots = sites.first_names.len();
        s.body_slot_map.resize(num_slots, SLOT_UNASSIGNED);
        s.slot_has_nested_decl.resize(num_slots, false);
        s.scope_roots.push(body);
        s.scope_decl_head.push(u32::MAX);
        s.scope_decl_tail.push(u32::MAX);
        s.scope_id_stack.push(0);

        let spelling_to_slot: LookupMap<&JsString, u32> = if sites.has_delegates {
            let mut map = LookupMap::with_capacity(num_slots);
            for (slot, &first_name) in sites.first_names.iter().enumerate() {
                map.insert(first_name.get_string_ref(ast), slot as u32);
            }
            map
        } else {
            LookupMap::default()
        };

        let mut delegate_cursor = 0usize;
        for &site in &sites.sites {
            match site.decode() {
                SiteKind::EnterScope(root) => {
                    let sid = s.scope_roots.len() as u32;
                    s.scope_roots.push(root);
                    s.scope_decl_head.push(u32::MAX);
                    s.scope_decl_tail.push(u32::MAX);
                    s.scope_id_stack.push(sid);
                }
                SiteKind::ExitScope => {
                    s.scope_id_stack.pop();
                }
                SiteKind::Delegate(d) => {
                    let del_idx = delegate_cursor;
                    delegate_cursor += 1;
                    if NodeUtil::is_function_declaration(ast, d) {
                        if d.get_parent(ast) != Some(body)
                            || !NodeUtil::is_hoisted_function_declaration(ast, d)
                        {
                            return None;
                        }
                        let h_name = d.get_first_child(ast)?;
                        let spelling = h_name.string_payload(ast)?;
                        if spelling.is_empty() || spelling == "arguments" {
                            return None;
                        }
                        if s.fn_locals
                            .iter()
                            .any(|&(prev, _)| prev.get_string_ref(ast) == spelling)
                            || s.hoisted_fns
                                .iter()
                                .any(|&(prev_name, _, _)| prev_name.get_string_ref(ast) == spelling)
                        {
                            return None;
                        }
                        let slot = spelling_to_slot.get(spelling).copied();
                        if let Some(sl) = slot
                            && s.body_slot_map[sl as usize] != SLOT_UNASSIGNED
                        {
                            return None;
                        }
                        let hoisted_idx = s.hoisted_fns.len() as u32;
                        let local_idx = s.push_body_local(
                            0,
                            VrcLocal {
                                decl_node: h_name,
                                decl_token: Token::FUNCTION,
                                slot: slot.unwrap_or(u32::MAX),
                                hoisted_idx,
                                next_in_scope: u32::MAX,
                            },
                        );
                        s.hoisted_fns.push((h_name, local_idx, del_idx));
                        s.hoisted_collected.push(false);
                        s.delegate_to_hoisted.push(hoisted_idx);
                        if let Some(sl) = slot {
                            s.body_slot_map[sl as usize] = local_idx;
                        }
                    } else {
                        s.delegate_to_hoisted.push(u32::MAX);
                    }
                }
                SiteKind::Reference(node, slot) => {
                    if node.is_import_star(ast) {
                        return None;
                    }
                    let p = node.get_parent(ast)?;
                    let pt = p.get_token(ast);
                    match pt {
                        Token::VAR | Token::LET | Token::CONST => {
                            let spelling = node.get_string_ref(ast);
                            if spelling.is_empty() || spelling == "arguments" {
                                return None;
                            }
                            let target_sid = if pt == Token::VAR {
                                0
                            } else {
                                *s.scope_id_stack.last().expect("scope id")
                            };
                            if target_sid == 0 {
                                // Parameter shadowing (`check_shadow_param`) or shadowed fn expr
                                // name in `body_scope`: fall back.
                                if s.fn_locals
                                    .iter()
                                    .any(|&(prev, _)| prev.get_string_ref(ast) == spelling)
                                {
                                    return None;
                                }
                                if s.body_slot_map[slot as usize] != SLOT_UNASSIGNED {
                                    let existing_idx = s.body_slot_map[slot as usize] as usize;
                                    let existing_tok = s.body_locals[existing_idx].decl_token;
                                    if existing_tok == Token::FUNCTION || existing_tok != pt {
                                        return None;
                                    }
                                    continue;
                                }
                                let idx = s.push_body_local(
                                    0,
                                    VrcLocal {
                                        decl_node: node,
                                        decl_token: pt,
                                        slot,
                                        hoisted_idx: u32::MAX,
                                        next_in_scope: u32::MAX,
                                    },
                                );
                                s.body_slot_map[slot as usize] = idx;
                            } else {
                                s.slot_has_nested_decl[slot as usize] = true;
                                if let Some(existing_idx) = s.find_slot_in_scope(target_sid, slot) {
                                    if s.body_locals[existing_idx as usize].decl_token != pt {
                                        return None;
                                    }
                                    continue;
                                }
                                s.push_body_local(
                                    target_sid,
                                    VrcLocal {
                                        decl_node: node,
                                        decl_token: pt,
                                        slot,
                                        hoisted_idx: u32::MAX,
                                        next_in_scope: u32::MAX,
                                    },
                                );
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
                            if Reference::is_declaration_node(ast, node) =>
                        {
                            return None;
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }

        let is_arrow = fn_node.is_arrow_function(ast);
        for (slot, &first_name) in sites.first_names.iter().enumerate() {
            if s.body_slot_map[slot] != SLOT_UNASSIGNED {
                continue;
            }
            let spelling = first_name.get_string_ref(ast);
            if spelling.is_empty() {
                return None;
            }
            if let Some(idx) = s
                .fn_locals
                .iter()
                .position(|&(prev, _)| prev.get_string_ref(ast) == spelling)
            {
                s.body_slot_map[slot] = SLOT_FN_LOCAL_BIT | (idx as u32);
                continue;
            }
            if !is_arrow && spelling == "arguments" {
                continue;
            }
            if s.slot_has_nested_decl[slot] {
                s.body_slot_map[slot] = SLOT_LAZY_FREE;
                continue;
            }
            let free_idx = s.free_first_names.len() as u32;
            s.free_first_names.push(first_name);
            s.free_seen_read.push(false);
            s.body_slot_map[slot] = SLOT_FREE_BIT | free_idx;
        }

        let mut name_to_body_or_fn: LookupMap<&JsString, u32> = if sites.has_delegates {
            let mut map = LookupMap::with_capacity(
                s.fn_locals.len() + s.body_locals.len() + s.free_first_names.len(),
            );
            for (idx, &(decl_node, _)) in s.fn_locals.iter().enumerate() {
                map.insert(
                    decl_node.get_string_ref(ast),
                    SLOT_FN_LOCAL_BIT | (idx as u32),
                );
            }
            let mut cur = s.scope_decl_head[0];
            while cur != u32::MAX {
                let l = &s.body_locals[cur as usize];
                map.insert(l.decl_node.get_string_ref(ast), cur);
                cur = l.next_in_scope;
            }
            for (free_idx, &first_name) in s.free_first_names.iter().enumerate() {
                map.insert(
                    first_name.get_string_ref(ast),
                    SLOT_FREE_BIT | (free_idx as u32),
                );
            }
            map
        } else {
            LookupMap::default()
        };

        /// Returns `Some(emitted_any_output)` or `None` if an inner hoisted jump broke output order.
        #[allow(clippy::too_many_arguments)]
        fn collect_hoisted_vrc_child<'a>(
            ast: &'a Ast,
            is_arrow: bool,
            hoisted_idx: u32,
            delegate_leaves: &[&PrecomputedVrcLeaf],
            name_to_body_or_fn: &mut LookupMap<&'a JsString, u32>,
            has_free_lvalues: &mut bool,
            s: &mut VrcScratch,
        ) -> Option<bool> {
            let hi = hoisted_idx as usize;
            if s.hoisted_collected[hi] {
                return Some(false);
            }
            s.hoisted_collected[hi] = true;
            let (h_name, local_idx, del_idx) = s.hoisted_fns[hi];
            s.body_local_refs[local_idx as usize].push((h_name, 0, false));
            let child = delegate_leaves[del_idx];
            let nested_jump_output = process_vrc_child_refs(
                ast,
                is_arrow,
                child,
                0,
                0,
                delegate_leaves,
                name_to_body_or_fn,
                has_free_lvalues,
                s,
            )?;
            if nested_jump_output && !child.all_outputs_at_exit {
                return None;
            }
            let own_output = !child.diags.is_empty() || !child.infer_consts_decisions.is_empty();
            s.diags.extend(child.diags.iter().cloned());
            s.infer_consts_decisions
                .extend_from_slice(&child.infer_consts_decisions);
            Some(nested_jump_output || own_output)
        }

        /// Returns `Some(triggered_jump_with_output)` or `None` on output-order bailout.
        #[allow(clippy::too_many_arguments)]
        fn process_vrc_child_refs<'a>(
            ast: &'a Ast,
            is_arrow: bool,
            child: &PrecomputedVrcLeaf,
            cur_block: u32,
            open_nested_len: usize,
            delegate_leaves: &[&PrecomputedVrcLeaf],
            name_to_body_or_fn: &mut LookupMap<&'a JsString, u32>,
            has_free_lvalues: &mut bool,
            s: &mut VrcScratch,
        ) -> Option<bool> {
            let slot_base = s.child_slot_stack.len();
            s.child_slot_stack.reserve(child.free_first_names.len());
            for &first_name in &child.free_first_names {
                let spelling = first_name.get_string_ref(ast);
                let mut found = None;
                for &sid in s.pass2_scope_stack[1..1 + open_nested_len].iter().rev() {
                    if let Some(idx) = s.find_spelling_in_scope(ast, sid, spelling) {
                        found = Some(idx);
                        break;
                    }
                }
                let mapped = if let Some(idx) = found {
                    idx
                } else if let Some(&m) = name_to_body_or_fn.get(spelling) {
                    m
                } else if !is_arrow && spelling == "arguments" {
                    SLOT_UNASSIGNED
                } else {
                    let free_idx = s.free_first_names.len() as u32;
                    s.free_first_names.push(first_name);
                    s.free_seen_read.push(false);
                    let m = SLOT_FREE_BIT | free_idx;
                    name_to_body_or_fn.insert(spelling, m);
                    m
                };
                s.child_slot_stack.push(mapped);
            }
            let mut triggered_jump_with_output = false;
            for &(ref_node, raw_child_free_idx) in &child.free_refs {
                let child_free_idx = (raw_child_free_idx & !FREE_REF_LVALUE_BIT) as usize;
                let is_lvalue = (raw_child_free_idx & FREE_REF_LVALUE_BIT) != 0;
                let mapped = s.child_slot_stack[slot_base + child_free_idx];
                if mapped == SLOT_UNASSIGNED {
                    continue;
                }
                if mapped & SLOT_FREE_BIT != 0 {
                    let free_idx = mapped & !SLOT_FREE_BIT;
                    if is_lvalue || !s.free_seen_read[free_idx as usize] {
                        let packed = if is_lvalue {
                            *has_free_lvalues = true;
                            free_idx | FREE_REF_LVALUE_BIT
                        } else {
                            s.free_seen_read[free_idx as usize] = true;
                            free_idx
                        };
                        s.free_refs.push((ref_node, packed));
                    }
                } else if mapped & SLOT_FN_LOCAL_BIT != 0 {
                    let idx = (mapped & !SLOT_FN_LOCAL_BIT) as usize;
                    if is_lvalue {
                        s.fn_local_assign_count[idx] =
                            s.fn_local_assign_count[idx].saturating_add(1);
                        s.fn_local_assign_in_loop[idx] = true;
                    }
                } else {
                    s.body_local_refs[mapped as usize].push((ref_node, cur_block, true));
                    let hoisted_idx = s.body_locals[mapped as usize].hoisted_idx;
                    if hoisted_idx != u32::MAX && !s.hoisted_collected[hoisted_idx as usize] {
                        let jumped_out = collect_hoisted_vrc_child(
                            ast,
                            is_arrow,
                            hoisted_idx,
                            delegate_leaves,
                            name_to_body_or_fn,
                            has_free_lvalues,
                            s,
                        )?;
                        triggered_jump_with_output |= jumped_out;
                    }
                }
            }
            s.child_slot_stack.truncate(slot_base);
            Some(triggered_jump_with_output)
        }

        s.blocks.push(LeafBlock {
            root: body,
            parent: u32::MAX,
            in_loop: false,
            is_loop_self: false,
            is_case_body: false,
        });
        s.block_stack.push(0);
        s.pass2_scope_stack.push(0);
        let mut next_pass2_sid = 1u32;
        let mut delegate_cursor = 0usize;

        for &site in &sites.sites {
            match site.decode() {
                SiteKind::Reference(node, slot) => {
                    let slot_u = slot as usize;
                    let mapped = if s.slot_has_nested_decl[slot_u] {
                        if s.pass2_scope_stack.len() > 1
                            && node.get_parent(ast).is_some_and(|p| p.is_var(ast))
                            && s.pass2_scope_stack[1..]
                                .iter()
                                .any(|&sid| s.find_slot_in_scope(sid, slot).is_some())
                        {
                            return None;
                        }
                        let mut found = None;
                        for &sid in s.pass2_scope_stack[1..].iter().rev() {
                            if let Some(idx) = s.find_slot_in_scope(sid, slot) {
                                found = Some(idx);
                                break;
                            }
                        }
                        match found {
                            Some(idx) => idx,
                            None => {
                                let m = s.body_slot_map[slot_u];
                                if m == SLOT_LAZY_FREE {
                                    let sp = node.get_string_ref(ast);
                                    let resolved = if sites.has_delegates
                                        && let Some(&existing) = name_to_body_or_fn.get(sp)
                                    {
                                        existing
                                    } else {
                                        let free_idx = s.free_first_names.len() as u32;
                                        s.free_first_names.push(node);
                                        s.free_seen_read.push(false);
                                        let m = SLOT_FREE_BIT | free_idx;
                                        if sites.has_delegates {
                                            name_to_body_or_fn.insert(sp, m);
                                        }
                                        m
                                    };
                                    s.body_slot_map[slot_u] = resolved;
                                    resolved
                                } else {
                                    m
                                }
                            }
                        }
                    } else {
                        s.body_slot_map[slot_u]
                    };
                    if mapped == SLOT_UNASSIGNED {
                        continue;
                    }
                    let cur_block = *s.block_stack.last().expect("block");
                    if mapped & SLOT_FREE_BIT != 0 {
                        let free_idx = mapped & !SLOT_FREE_BIT;
                        let is_lvalue = Reference::is_lvalue_node(ast, node);
                        if is_lvalue || !s.free_seen_read[free_idx as usize] {
                            let packed = if is_lvalue {
                                has_free_lvalues = true;
                                free_idx | FREE_REF_LVALUE_BIT
                            } else {
                                s.free_seen_read[free_idx as usize] = true;
                                free_idx
                            };
                            s.free_refs.push((node, packed));
                        }
                    } else if mapped & SLOT_FN_LOCAL_BIT != 0 {
                        let idx = (mapped & !SLOT_FN_LOCAL_BIT) as usize;
                        if Reference::is_lvalue_node(ast, node)
                            || Reference::is_initializing_declaration_node(ast, node)
                        {
                            s.fn_local_assign_count[idx] =
                                s.fn_local_assign_count[idx].saturating_add(1);
                            if s.blocks[cur_block as usize].in_loop {
                                s.fn_local_assign_in_loop[idx] = true;
                            }
                        }
                    } else {
                        s.body_local_refs[mapped as usize].push((node, cur_block, false));
                        let hoisted_idx = s.body_locals[mapped as usize].hoisted_idx;
                        if hoisted_idx != u32::MAX && !s.hoisted_collected[hoisted_idx as usize] {
                            collect_hoisted_vrc_child(
                                ast,
                                is_arrow,
                                hoisted_idx,
                                delegate_leaves,
                                &mut name_to_body_or_fn,
                                &mut has_free_lvalues,
                                s,
                            )?;
                        }
                    }
                }
                SiteKind::Delegate(child_fn) => {
                    let del_idx = delegate_cursor;
                    delegate_cursor += 1;
                    let hoisted_idx = s.delegate_to_hoisted[del_idx];
                    if hoisted_idx != u32::MAX {
                        collect_hoisted_vrc_child(
                            ast,
                            is_arrow,
                            hoisted_idx,
                            delegate_leaves,
                            &mut name_to_body_or_fn,
                            &mut has_free_lvalues,
                            s,
                        )?;
                    } else {
                        let cur_block = *s.block_stack.last().expect("block");
                        let del_block = if BasicBlock::is_block_boundary(
                            ast,
                            child_fn,
                            child_fn.get_parent(ast),
                        ) {
                            let id = s.blocks.len() as u32;
                            s.blocks.push(LeafBlock {
                                root: child_fn,
                                parent: cur_block,
                                in_loop: s.blocks[cur_block as usize].in_loop,
                                is_loop_self: false,
                                is_case_body: false,
                            });
                            id
                        } else {
                            cur_block
                        };
                        let child = delegate_leaves[del_idx];
                        let open_nested_len = s.pass2_scope_stack.len() - 1;
                        let jumped_out = process_vrc_child_refs(
                            ast,
                            is_arrow,
                            child,
                            del_block,
                            open_nested_len,
                            delegate_leaves,
                            &mut name_to_body_or_fn,
                            &mut has_free_lvalues,
                            s,
                        )?;
                        if jumped_out && !child.all_outputs_at_exit {
                            return None;
                        }
                        s.diags.extend(child.diags.iter().cloned());
                        s.infer_consts_decisions
                            .extend_from_slice(&child.infer_consts_decisions);
                    }
                }
                SiteKind::EnterBlock(n) => {
                    let parent_id = *s.block_stack.last().expect("block");
                    let is_loop = BasicBlock::is_loop_root(ast, n);
                    let is_case_body = n
                        .get_parent(ast)
                        .is_some_and(|p| p.is_case(ast) && n.is_block(ast));
                    let id = s.blocks.len() as u32;
                    s.blocks.push(LeafBlock {
                        root: n,
                        parent: parent_id,
                        in_loop: s.blocks[parent_id as usize].in_loop || is_loop,
                        is_loop_self: is_loop,
                        is_case_body,
                    });
                    s.block_stack.push(id);
                }
                SiteKind::ExitBlock(_) => {
                    s.block_stack.pop();
                }
                SiteKind::EnterEmptyScope(_, _) | SiteKind::ExitEmptyScope => {}
                SiteKind::EnterScope(_) => {
                    let sid = next_pass2_sid;
                    next_pass2_sid += 1;
                    s.pass2_scope_stack.push(sid);
                }
                SiteKind::ExitScope => {
                    let exiting_sid = s.pass2_scope_stack.pop().expect("scope");
                    let exiting_root = s.scope_roots[exiting_sid as usize];
                    let mut cur = s.scope_decl_head[exiting_sid as usize];
                    while cur != u32::MAX {
                        let local = &s.body_locals[cur as usize];
                        let decl_node = local.decl_node;
                        let decl_token = local.decl_token;
                        let next = local.next_in_scope;
                        check_vrc_local(
                            ast,
                            body,
                            decl_node,
                            decl_token,
                            exiting_root,
                            &s.body_local_refs[cur as usize],
                            &s.blocks,
                            &mut s.blocks_with_decl,
                            want_handoff,
                            &mut s.diags,
                            &mut s.infer_consts_decisions,
                        )?;
                        cur = next;
                    }
                }
            }
        }
    }

    // 1. Check `body_scope` locals in exact declaration order (`after_exit_scope(body_scope)`).
    if !s.scope_decl_head.is_empty() {
        let mut cur = s.scope_decl_head[0];
        while cur != u32::MAX {
            let local = &s.body_locals[cur as usize];
            let decl_node = local.decl_node;
            let decl_token = local.decl_token;
            let next = local.next_in_scope;
            check_vrc_local(
                ast,
                body,
                decl_node,
                decl_token,
                body,
                &s.body_local_refs[cur as usize],
                &s.blocks,
                &mut s.blocks_with_decl,
                want_handoff,
                &mut s.diags,
                &mut s.infer_consts_decisions,
            )?;
            cur = next;
        }
    }

    // 2. `fn_scope` locals (params + bleeding fn expr name) emit no VRC diagnostics (eligibility
    // excluded duplicates and shadowing); record their `InferConstsHandoff` decisions in order.
    if want_handoff {
        for (idx, &(decl_node, _decl_token)) in s.fn_locals.iter().enumerate() {
            let declared = !decl_node.is_declared_constant_var(ast)
                && NodeUtil::get_best_jsdoc_info(ast, decl_node).is_some_and(|d| d.is_constant());
            let inferred = !decl_node.is_inferred_constant_var(ast)
                && s.fn_local_assign_count[idx] == 1
                && !s.fn_local_assign_in_loop[idx];
            if declared || inferred {
                s.infer_consts_decisions
                    .push((decl_node, declared, inferred));
            }
        }
    }

    let all_outputs_at_exit = (s.diags.is_empty() && s.infer_consts_decisions.is_empty())
        || body_sites.is_none_or(|sites| !sites.has_delegates && !sites.declares_in_nested_scopes);

    Some(PrecomputedVrcLeaf {
        diags: s.diags.as_slice().into(),
        infer_consts_decisions: s.infer_consts_decisions.as_slice().into(),
        free_first_names: s.free_first_names.as_slice().into(),
        free_refs: s.free_refs.as_slice().into(),
        has_free_lvalues,
        all_outputs_at_exit,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler_options::CompilerOptions;
    use crate::source_file::SourceFile;
    use closure_rhino::token::Token;

    fn block(ast: &mut Ast, left: &str, right: &str) -> (NodeId, NodeId) {
        let a = ast.new_string_with_token(Token::NAME, left);
        let b = ast.new_string_with_token(Token::NAME, right);
        (ast.new_node_with_children2(Token::BLOCK, a, b), b)
    }

    #[test]
    fn colliding_spelling_keys_remain_distinct_after_spill_and_reuse() {
        let mut ast = Ast::new();
        // These long identifiers differ between the sampled prefix and suffix.
        let prefix = "p".repeat(512);
        let names: Vec<_> = (0..40)
            .map(|i| ast.new_string_with_token(Token::NAME, format!("{prefix}{i:02}abcdefgh")))
            .collect();
        let mut table = NameTable::default();
        for _ in 0..2 {
            for (i, &node) in names.iter().enumerate() {
                let name = node.get_string_ref(&ast);
                assert_eq!(
                    name.hash_bits_u32(),
                    names[0].get_string_ref(&ast).hash_bits_u32()
                );
                assert_eq!(table.intern(&ast, name, node), Some(i as u32));
            }
            for (i, &node) in names.iter().enumerate().rev() {
                let spelling = JsString::from_slice(node.get_string_ref(&ast).as_units());
                assert_eq!(table.intern(&ast, &spelling, node), Some(i as u32));
            }
            table.clear();
        }
    }

    #[test]
    fn spellings_of_a_block_with_kept_sites_are_those_of_a_walk() {
        fn walk(ast: &Ast, n: NodeId, out: &mut Vec<String>) {
            if n.is_name(ast) {
                out.push(n.get_string_ref(ast).to_string_lossy());
            }
            for child in n.children(ast) {
                walk(ast, child, out);
            }
        }
        let mut compiler = AbstractCompiler::new();
        let file = SourceFile::from_code(
            "input.js",
            "function f(p) {
                a(p); { let b = c; b(b); }
                function g(q) { d(q); return function h() { e; }; }
                var [i, j = k] = l; class M extends n { o() { r; } }
                try { s; } catch (t) { u; }
            }",
        );
        compiler.init(&[], &[Arc::new(file)], CompilerOptions::new());
        compiler.parse_inputs();
        let script = compiler.get_script_node("input.js").unwrap();
        let function = script.get_first_child(&compiler).unwrap();
        let body = function.get_last_child(&compiler).unwrap();
        let nested = body
            .children(&compiler)
            .find(|n| n.is_function(&compiler))
            .and_then(|g| g.get_last_child(&compiler))
            .unwrap();
        let check = |compiler: &mut AbstractCompiler, name: &str| {
            SyntacticScopeCache::drain_changes(compiler);
            let mut expected = Vec::new();
            walk(compiler, function, &mut expected);
            let mut found = Vec::new();
            FunctionReferenceCache::for_each_spelling(compiler, function, &mut |n| {
                found.push(n.get_string_ref(compiler).to_string_lossy());
            });
            for names in [&mut expected, &mut found] {
                names.sort_unstable();
                names.dedup();
            }
            assert_eq!(found, expected);
            assert!(found.iter().any(|n| n == name));
        };
        // Without sites, with those of the outer body, and with those of the nested one too.
        check(&mut compiler, "e");
        assert!(FunctionReferenceCache::sites_or_delegating(&mut compiler, body).is_some());
        check(&mut compiler, "e");
        assert!(FunctionReferenceCache::sites_or_delegating(&mut compiler, nested).is_some());
        check(&mut compiler, "e");
        // A name added to the nested function: its sites are stale, those of the outer body not.
        let name = compiler.ast.new_string_with_token(Token::NAME, "fresh");
        let statement = compiler.ast.new_node_with_child(Token::EXPR_RESULT, name);
        nested.add_child_to_front(&mut compiler.ast, statement);
        check(&mut compiler, "fresh");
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
