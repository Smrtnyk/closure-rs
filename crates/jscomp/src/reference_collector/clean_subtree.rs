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

//! Rust-only (performance divergence): clean function subtrees, which a behavior that opts in
//! (`Behavior::clean_subtree_cache`: InlineVariables, CrossChunkReferenceCollector) does not
//! traverse again while they are unchanged.
//!
//! While a function is traversed, the collector keeps a frame for it from the entry of its function
//! scope to that scope's exit. Every reference to a variable declared outside the function (a free
//! reference) is noted in the frame with its basic block, in the order the traversal makes them,
//! also when the filter rejects it; so are the names that resolve to no variable and the change
//! stamps of the nested functions (taken when each is left or skipped). The behavior reports after
//! each scope exit whether it changed the tree and the depth of the outermost scope declaring a
//! variable it looked up by name (`Behavior::take_scope_exit_report`); the frames of the functions
//! around that scope exit are dirty when it changed the tree, and those of the functions not
//! containing the variable looked up. A function that leaves its frame clean is kept with its own
//! and nested stamps, whether it is a declaration, an expression and an arrow function, whether a
//! jump to a hoisted function declared in it happened, and its free references ([`FreeSites`]).
//!
//! A kept function whose stamps and kind are unchanged is then skipped, as long as each spelling of
//! its free references resolves from the scope around it (no scope in the function declares one)
//! and each absent name still resolves to nothing. The behavior's scope exits inside it would
//! change nothing and read only what lies in the subtree, so they are left out; what the function
//! contributes to the scopes around it are its free references, which are added again in the same
//! order: each gets a basic block made from the kept block structure below the block the traversal
//! is in, the filter is applied, and a reference to a hoisted function the traversal has not
//! collected yet jumps to it, as the traversal would. The references get one scope, an empty child
//! of the scope around the function rooted at the function, instead of the scope of each
//! reference inside the function: the behavior must read the scope of a free reference only
//! through what this scope answers as the real one does (its variables come from the scopes
//! around the function, it is a hoist scope inside the function, and its parents are those of
//! the function's scope).
//!
//! A jump to a hoisted function from inside a frame hides the frames of the functions that do not
//! contain the jumped-to function while it is traversed: its references belong to the functions
//! around its declaration.

use super::tree_screen::Kid;
use crate::abstract_compiler::AbstractCompiler;
use crate::basic_block::BasicBlock;
use crate::node_util::NodeUtil;
use crate::syntactic_scope_cache::{ChangeMark, DeepFunctionStamp, SyntacticScopeCache};
use closure_rhino::fast_hash::{IndexMap, LookupMap};
use closure_rhino::js_string::JsString;
use closure_rhino::node::{Ast, NodeId};
use std::rc::Rc;
use std::sync::{Arc, LazyLock};

/// `CLOSURE_RS_CLEAN_SUBTREES`: `off` neither keeps nor skips clean function subtrees; `verify`
/// keeps them and traverses a kept function anyway, checking that it is clean again with the same
/// free references.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Off,
    On,
    Verify,
}

pub(crate) static MODE: LazyLock<Mode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_CLEAN_SUBTREES").as_deref() {
            Ok("off") => Mode::Off,
            Ok("verify") => Mode::Verify,
            _ => Mode::On,
        },
    );

/// `CLOSURE_RS_RC_DIRTY_FRAME_SKIP`: `off` keeps recording references and absent names into dirty
/// frames and materializing blocks while any frame is open; `verify` skips dirty frames and
/// asserts that `visible_clean_frames` matches a live scan of `frames` and that finished dirty
/// frames hold no retained references or absent names.
pub(crate) static DIRTY_FRAME_SKIP_MODE: LazyLock<Mode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_RC_DIRTY_FRAME_SKIP").as_deref() {
            Ok("off") => Mode::Off,
            Ok("verify") => Mode::Verify,
            _ => Mode::On,
        },
    );

/// No parent in the kept block structure: the block the traversal is in at the function.
pub(super) const BASE: u32 = u32::MAX;

/// Rust-only (performance divergence): high bit packed into the `slot` field of `FreeSites::sites`
/// when the reference node is an lvalue (`Reference::is_lvalue_node`), avoiding repeated AST
/// walks in `try_skip_clean_subtree`.
pub(super) const FREE_SITE_LVALUE_BIT: u32 = 1 << 31;

/// The free references of a kept function, in the order they were added.
#[derive(PartialEq, Eq, Debug, Default)]
pub(crate) struct FreeSites {
    /// The first NAME of each spelling, in the order of the first references.
    pub(super) first_names: Box<[NodeId]>,
    /// The basic blocks inside the function that hold a free reference or such a block, each with
    /// the root node and the index of its parent (`BASE`: the block the traversal is in).
    pub(super) blocks: Box<[(NodeId, u32)]>,
    /// Each free reference: its NAME, the index of its spelling (with `FREE_SITE_LVALUE_BIT` set
    /// when `Reference::is_lvalue_node` is true) and of its block.
    pub(super) sites: Box<[(NodeId, u32, u32)]>,
    /// The first NAME of each spelling in the function that resolved to no variable: a scope
    /// around the function would make it resolve if it declared it.
    pub(super) absent_names: Box<[NodeId]>,
    /// Rust-only (performance divergence): bitmask of free-spelling slots that have at least one
    /// lvalue site (`slot < 63` sets bit `slot`, `slot >= 63` sets bit `63`), so
    /// `try_skip_clean_subtree` skips read-only sites for read-saturated outer variables in O(1).
    pub(super) lvalue_slot_mask: u64,
}

impl FreeSites {
    #[inline]
    pub(super) fn slot_has_lvalue(&self, slot: usize) -> bool {
        (self.lvalue_slot_mask & (1u64 << slot.min(63))) != 0
    }

    /// These free references when the spellings at the slots `absent` marks resolve to nothing:
    /// their references go, with the blocks that hold no other, and their names are absent ones.
    pub(super) fn without(&self, absent: &[bool]) -> Self {
        let mut first_names = Vec::with_capacity(self.first_names.len());
        let mut absent_names = self.absent_names.to_vec();
        let mut slots = Vec::with_capacity(absent.len());
        for (&name, &absent) in self.first_names.iter().zip(absent) {
            if absent {
                slots.push(u32::MAX);
                absent_names.push(name);
            } else {
                slots.push(first_names.len() as u32);
                first_names.push(name);
            }
        }
        let mut kept_blocks = vec![u32::MAX; self.blocks.len()];
        let mut blocks = Vec::new();
        let mut path = Vec::new();
        let mut sites = Vec::with_capacity(self.sites.len());
        let mut lvalue_slot_mask = 0u64;
        for &(name, packed, block) in &self.sites {
            let slot = slots[(packed & !FREE_SITE_LVALUE_BIT) as usize];
            if slot == u32::MAX {
                continue;
            }
            // The blocks around it, parents first.
            let mut current = block;
            while current != BASE && kept_blocks[current as usize] == u32::MAX {
                path.push(current);
                current = self.blocks[current as usize].1;
            }
            while let Some(b) = path.pop() {
                let (root, parent) = self.blocks[b as usize];
                kept_blocks[b as usize] = blocks.len() as u32;
                let parent = if parent == BASE {
                    BASE
                } else {
                    kept_blocks[parent as usize]
                };
                blocks.push((root, parent));
            }
            let lvalue = packed & FREE_SITE_LVALUE_BIT;
            if lvalue != 0 {
                lvalue_slot_mask |= 1u64 << (slot as usize).min(63);
            }
            sites.push((name, slot | lvalue, kept_blocks[block as usize]));
        }
        Self {
            first_names: first_names.into_boxed_slice(),
            blocks: blocks.into_boxed_slice(),
            sites: sites.into_boxed_slice(),
            absent_names: absent_names.into_boxed_slice(),
            lvalue_slot_mask,
        }
    }

    /// Whether `other` stands for the same references. The absent names are only looked up, so
    /// their order and which NAME of a spelling is listed do not matter: a jump in the middle of a
    /// body changes both.
    fn same(&self, other: &Self, ast: &Ast) -> bool {
        fn spellings<'a>(ast: &'a Ast, names: &[NodeId]) -> Vec<&'a JsString> {
            let mut all: Vec<_> = names.iter().map(|n| n.get_string_ref(ast)).collect();
            all.sort_unstable();
            all.dedup();
            all
        }
        self.first_names == other.first_names
            && self.blocks == other.blocks
            && self.sites == other.sites
            && self.lvalue_slot_mask == other.lvalue_slot_mask
            && spellings(ast, &self.absent_names) == spellings(ast, &other.absent_names)
    }
}

/// A clean function (or a negative `leaf_screen` result), kept by its node.
struct CleanSubtree {
    /// The function's full-subtree change stamp (covering nested functions in O(1)).
    stamp: DeepFunctionStamp,
    /// `Some(free)` for a clean subtree; `None` (`screened_kind == 3`) for a cached negative
    /// `leaf_screen` result (same 8-byte size via `Arc` niche).
    free: Option<Arc<FreeSites>>,
    is_declaration: bool,
    is_expression: bool,
    is_arrow: bool,
    /// Whether no jump to a hoisted function declared in the function happened while it was
    /// traversed: its free references are then in the order of a traversal without jumps too.
    jump_free: bool,
    /// Rust-only (performance divergence): `0` = recorded by full traversal and flag-sensitive
    /// (e.g. consulted `canMoveModerately`, saw `@noinline`, or exceeded `MAX_TRACKED_DECLS`),
    /// `1` = clean with zero checked local decls and flag-insensitive (survives flag-only passes
    /// and side-effect-env updates unconditionally), `2` = clean and flag-insensitive with checked
    /// local `(decl, is_const)` pairs stored out-of-line in `CleanSubtreeCache::screened_decls` so
    /// `CleanSubtree` stays 24 bytes, `3` = screened negative by `leaf_screen` for a leaf at this
    /// exact `stamp`, `4` = screened negative for a structurally unscreenable/non-leaf function
    /// (survives flag-only passes while `structural_eq`).
    screened_kind: u8,
}

/// Rust-only (performance divergence): shared singleton `Arc<FreeSites>` for clean functions
/// with zero free names and zero absent names, eliminating ~15K+ heap allocations on large bundles.
static EMPTY_FREE_SITES: LazyLock<Arc<FreeSites>> =
    LazyLock::new(|| Arc::new(FreeSites::default()));

#[inline]
pub(super) fn empty_free_sites() -> Arc<FreeSites> {
    Arc::clone(&EMPTY_FREE_SITES)
}

/// Rust-only (performance divergence): outcome of probing `CleanSubtreeCache` for a function.
pub(super) enum CacheLookup {
    Clean(Arc<FreeSites>, u8),
    /// Clean entry with zero `first_names` and zero `absent_names`, avoiding `Arc::clone`/`drop`.
    CleanEmpty(u8, bool),
    ScreenedNegative,
    Miss,
}

/// What is kept of a function (`CleanSubtreeCache::peek`).
pub(super) enum Peek<'a> {
    Clean(Kid<'a>),
    Negative,
    Unknown,
}

/// How a behavior's kept clean functions are found in the compiler.
pub type CacheOf = fn(&mut AbstractCompiler) -> &mut CleanSubtreeCache;

/// Tracked `(declaration_node, is_constant)` pairs for flag-only cache survival.
pub(crate) type CheckedDecls = Box<[(NodeId, bool)]>;

/// The kept clean functions of one behavior.
#[derive(Default)]
pub struct CleanSubtreeCache {
    entries: LookupMap<NodeId, CleanSubtree>,
    /// Rust-only (performance divergence): 1-bit membership filter indexed by `NodeId::arena_index`
    /// (~128 KB for a 1M-node AST, L2-resident) so cache misses in `current_if` return in one bit
    /// test without draining stamps, reading function kind, or probing `entries`.
    present: Vec<u64>,
    /// Rust-only (performance divergence): for entries produced by `leaf_screen`, the declared
    /// locals and their recorded constant-var flags. `leaf_screen` depends only on AST structure,
    /// function kind, and these constant flags — never on `SIDE_EFFECT_FLAGS`, `JSDOC_INFO`, or
    /// `Color` — so flag-only passes like `markPureFunctions` do not evict unchanged screened
    /// leaves when these flags still match.
    screened_decls: LookupMap<NodeId, Box<[(NodeId, bool)]>>,
    /// Rust-only (performance divergence): change mark recorded by the last `PrecomputePlan::LeafScreen`
    /// pass on this cache so subsequent runs query `SyntacticScopeCache::nodes_changed_since` directly
    /// without losing changed functions to intervening `SitesOnly` passes (e.g. `collapseObjectLiterals`).
    last_screen_mark: Option<ChangeMark>,
    /// Rust-only (performance divergence): `ast.node_count()` recorded alongside `last_screen_mark`
    /// so incremental `PrecomputePlan::LeafScreen` scans only newly-allocated arena slots
    /// (`prev..now`) for cloned/inserted functions instead of walking entire changed `SCRIPT` ASTs.
    last_screen_node_count: usize,
    /// Rust-only (performance divergence): `screened_kind == 0` functions evicted by
    /// `evict_flag_sensitive` since `last_screen_mark`, so the next `PrecomputePlan::LeafScreen`
    /// re-screens only those evicted functions (plus structurally changed nodes) instead of all
    /// 50K+ functions in the program.
    evicted_since_mark: Vec<NodeId>,
}

#[inline]
fn fn_kind_fast(ast: &Ast, fn_node: NodeId) -> (bool, bool, bool) {
    let is_decl = NodeUtil::is_function_declaration(ast, fn_node);
    let is_expr = !is_decl && !NodeUtil::is_method_declaration(ast, fn_node);
    let is_arrow = fn_node.is_arrow_function(ast);
    (is_decl, is_expr, is_arrow)
}

impl CleanSubtreeCache {
    #[inline]
    pub(super) fn has_entry(&self, fn_node: NodeId) -> bool {
        let idx = fn_node.arena_index();
        self.present
            .get(idx >> 6)
            .is_some_and(|&w| (w & (1u64 << (idx & 63))) != 0)
    }

    #[inline]
    fn set_present(&mut self, fn_node: NodeId) {
        let idx = fn_node.arena_index();
        let word = idx >> 6;
        if self.present.len() <= word {
            self.present.resize(word + 1, 0);
        }
        self.present[word] |= 1u64 << (idx & 63);
    }

    #[inline]
    fn clear_present(&mut self, fn_node: NodeId) {
        let idx = fn_node.arena_index();
        if let Some(w) = self.present.get_mut(idx >> 6) {
            *w &= !(1u64 << (idx & 63));
        }
    }

    #[inline]
    pub(super) fn last_screen_mark(&self) -> Option<ChangeMark> {
        self.last_screen_mark
    }

    #[inline]
    pub(super) fn last_screen_node_count(&self) -> usize {
        self.last_screen_node_count
    }

    #[inline]
    pub(super) fn set_last_screen_mark(&mut self, mark: ChangeMark, node_count: usize) {
        self.last_screen_mark = Some(mark);
        self.last_screen_node_count = node_count;
    }

    #[inline]
    pub(super) fn take_evicted_since_mark(&mut self) -> Vec<NodeId> {
        std::mem::take(&mut self.evicted_since_mark)
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.present.clear();
        self.screened_decls.clear();
        self.last_screen_mark = None;
        self.last_screen_node_count = 0;
        self.evicted_since_mark.clear();
    }

    /// Rust-only (performance divergence): drops only flag-/side-effect-sensitive entries
    /// (`screened_kind == 0`) while retaining flag-insensitive clean entries (`1`, `2`) and
    /// negative screen markers (`3`, `4`) when only side-effect analyzer settings changed (e.g.
    /// `accessor_summary` or `has_reg_exp_global_references`). Records evicted nodes into
    /// `evicted_since_mark` instead of clearing `last_screen_mark` so the next incremental
    /// `PrecomputePlan::LeafScreen` does not re-screen the entire AST.
    pub(crate) fn evict_flag_sensitive(&mut self) {
        let present = &mut self.present;
        let track_evicted = self.last_screen_mark.is_some();
        let evicted = &mut self.evicted_since_mark;
        self.entries.retain(|&fn_node, entry| {
            if entry.screened_kind == 0 {
                let idx = fn_node.arena_index();
                if let Some(w) = present.get_mut(idx >> 6) {
                    *w &= !(1u64 << (idx & 63));
                }
                if track_evicted {
                    evicted.push(fn_node);
                }
                false
            } else {
                true
            }
        });
    }

    #[inline]
    pub(super) fn checked_decls(&self, fn_node: NodeId) -> Option<&[(NodeId, bool)]> {
        self.screened_decls.get(&fn_node).map(|b| &**b)
    }

    /// The free references and nested stamps of `fn_node` when it is kept and neither it nor any
    /// function nested in it has changed, nor its kind; a stale entry is dropped.
    pub(super) fn lookup(
        compiler: &mut AbstractCompiler,
        cache: CacheOf,
        fn_node: NodeId,
    ) -> CacheLookup {
        Self::lookup_if(compiler, cache, fn_node, false)
    }

    /// `lookup`, for a traversal without jumps to hoisted functions, from the clean functions of
    /// a behavior whose traversal makes those jumps: of those recorded without a jump inside.
    pub(super) fn current_jump_free(
        compiler: &mut AbstractCompiler,
        cache: CacheOf,
        fn_node: NodeId,
    ) -> Option<(Arc<FreeSites>, u8)> {
        match Self::lookup_if(compiler, cache, fn_node, true) {
            CacheLookup::Clean(free, kind) => Some((free, kind)),
            CacheLookup::CleanEmpty(kind, _) => Some((Arc::clone(&EMPTY_FREE_SITES), kind)),
            CacheLookup::ScreenedNegative | CacheLookup::Miss => None,
        }
    }

    /// Rust-only (performance divergence): borrows `(first_names, absent_names)` of a cached
    /// clean function whose AST structure and kind still match `stamps` (ignoring flag-only
    /// changes such as `SIDE_EFFECT_FLAGS` or `CONSTANT_VAR_FLAGS`). Used by
    /// `InlineObjectLiterals` to skip non-candidate nested functions and accelerate global-hoisted
    /// reachability scans across arbitrary nesting depth in O(free_names).
    #[inline]
    pub(crate) fn free_names_if_structurally_current(
        &self,
        ast: &Ast,
        stamps: &SyntacticScopeCache,
        fn_node: NodeId,
    ) -> Option<(&[NodeId], &[NodeId])> {
        if !self.has_entry(fn_node) {
            return None;
        }
        let entry = self.entries.get(&fn_node)?;
        let free = entry.free.as_deref()?;
        let now = stamps.recorded_deep_stamp(fn_node);
        if !now.structural_eq(entry.stamp)
            || (entry.is_declaration, entry.is_expression, entry.is_arrow)
                != fn_kind_fast(ast, fn_node)
        {
            return None;
        }
        Some((&free.first_names, &free.absent_names))
    }

    /// Rust-only (performance divergence): whether `fn_node` currently has a valid `Clean` entry
    /// in this cache (without cloning `Arc<FreeSites>` or mutating the cache; caller has drained
    /// pending AST changes).
    #[inline]
    pub(crate) fn is_clean_peek(
        &self,
        ast: &Ast,
        stamps: &SyntacticScopeCache,
        fn_node: NodeId,
    ) -> bool {
        matches!(self.peek(ast, stamps, fn_node), Peek::Clean(_))
    }

    /// Rust-only (performance divergence): returns `(flag_sensitive, checked_decls)` for a cached
    /// clean function without draining stamps, used by `InlineVariables::after_visit_node` when a
    /// top-level function in `Mode::LOCALS_ONLY` was skipped via `try_skip_clean_subtree`.
    #[inline]
    pub(crate) fn peek_flag_meta(&self, fn_node: NodeId) -> Option<(bool, CheckedDecls)> {
        let entry = self.entries.get(&fn_node)?;
        if entry.screened_kind >= 3 {
            return None;
        }
        match entry.screened_kind {
            0 => Some((true, Box::new([]))),
            1 => Some((false, Box::new([]))),
            2 => self
                .screened_decls
                .get(&fn_node)
                .map(|d| (false, d.clone())),
            _ => None,
        }
    }

    /// Rust-only (performance divergence): O(1) lookup of a currently valid `Clean` entry for a
    /// global-scope function in `Mode::LOCALS_ONLY` (`order_free_global_functions`), verifying any
    /// `absent_names` (usually empty) without cloning `Arc<FreeSites>` or resolving
    /// `free.first_names`.
    pub(super) fn lookup_clean_for_locals_only(
        compiler: &mut AbstractCompiler,
        cache: CacheOf,
        fn_node: NodeId,
        enclosing_scope: crate::scope::ScopeId,
    ) -> Option<(u8, CheckedDecls)> {
        if !cache(compiler).has_entry(fn_node) {
            return None;
        }
        let now_stamp = SyntacticScopeCache::deep_function_stamp(compiler, fn_node);
        let now_kind = fn_kind_fast(&compiler.ast, fn_node);
        let (screened_kind, need_decl_check, free_for_absent) = {
            let entry = cache(compiler).entries.get(&fn_node)?;
            if entry.screened_kind >= 3 {
                return None;
            }
            if (entry.is_declaration, entry.is_expression, entry.is_arrow) != now_kind
                || !now_stamp.structural_eq(entry.stamp)
            {
                return None;
            }
            let exact = entry.stamp == now_stamp || entry.screened_kind == 1;
            if !exact && entry.screened_kind != 2 {
                return None;
            }
            let free = entry.free.as_ref().expect("clean entry has free sites");
            let absent_arc = (!free.absent_names.is_empty()).then(|| Arc::clone(free));
            (entry.screened_kind, !exact, absent_arc)
        };
        if let Some(free) = free_for_absent {
            for &name in &free.absent_names {
                if enclosing_scope.get_var_of_node(compiler, name).is_some() {
                    return None;
                }
            }
        }
        let decls: Box<[(NodeId, bool)]> = if screened_kind == 2 {
            let decls = cache(compiler).screened_decls.get(&fn_node)?.clone();
            if need_decl_check {
                if !decls.iter().all(|&(decl, was_const)| {
                    super::leaf_screen::is_decl_constant(&compiler.ast, decl) == was_const
                }) {
                    return None;
                }
                if let Some(entry) = cache(compiler).entries.get_mut(&fn_node) {
                    entry.stamp = now_stamp;
                }
            }
            decls
        } else {
            Box::new([])
        };
        Some((screened_kind, decls))
    }

    #[inline]
    pub(super) fn reserve_entries(&mut self, additional: usize) {
        self.entries.reserve(additional);
    }

    /// Rust-only (performance divergence): fast-path lookup when `PrecomputePlan::LeafScreen`
    /// already validated and evicted every changed entry since `last_screen_mark` for this pass
    /// (and `scope_exits_change_only_their_scopes` guarantees no unvisited function was mutated
    /// during this pass). Checks only `has_entry`, `entries`, and O(1) `fn_kind_fast` with zero
    /// `drain_changes`, `deep_function_stamp`, or `screened_decls` work.
    #[inline]
    pub(super) fn lookup_validated(
        compiler: &mut AbstractCompiler,
        cache: CacheOf,
        fn_node: NodeId,
        jump_free: bool,
    ) -> CacheLookup {
        let c = cache(compiler);
        if !c.has_entry(fn_node) {
            return CacheLookup::Miss;
        }
        let Some(entry) = c.entries.get(&fn_node) else {
            return CacheLookup::Miss;
        };
        let entry_kind = (entry.is_declaration, entry.is_expression, entry.is_arrow);
        let screened_kind = entry.screened_kind;
        let entry_jump_free = entry.jump_free;
        if fn_kind_fast(&compiler.ast, fn_node) != entry_kind {
            return CacheLookup::Miss;
        }
        if screened_kind >= 3 {
            return CacheLookup::ScreenedNegative;
        }
        if jump_free && !entry_jump_free {
            return CacheLookup::Miss;
        }
        let free = cache(compiler)
            .entries
            .get(&fn_node)
            .and_then(|e| e.free.as_ref())
            .expect("clean entry has free sites");
        if free.first_names.is_empty() && free.absent_names.is_empty() {
            return CacheLookup::CleanEmpty(screened_kind, entry_jump_free);
        }
        CacheLookup::Clean(Arc::clone(free), screened_kind)
    }

    /// Rust-only (performance divergence): checks whether `fn_node` is missing or stale at the
    /// already-drained stamps in `stamps`, refreshing `entry.stamp` in place on flag-only hits
    /// (`screened_kind == 1 | 2 | 4`) and evicting stale entries immediately (clearing `present`
    /// with zero `drain_changes` and zero `Arc::clone`). Returns `(is_miss, was_clean_entry)`.
    pub(super) fn is_miss_or_evict_with_clean(
        &mut self,
        ast: &Ast,
        stamps: &SyntacticScopeCache,
        fn_node: NodeId,
    ) -> (bool, bool) {
        if !self.has_entry(fn_node) {
            return (true, false);
        }
        let now = stamps.recorded_deep_stamp(fn_node);
        let now_kind = fn_kind_fast(ast, fn_node);
        let Some(entry) = self.entries.get_mut(&fn_node) else {
            return (true, false);
        };
        let kind_ok = (entry.is_declaration, entry.is_expression, entry.is_arrow) == now_kind;
        if kind_ok && entry.stamp == now {
            return (false, false);
        }
        if kind_ok && now.structural_eq(entry.stamp) {
            match entry.screened_kind {
                1 | 4 => {
                    entry.stamp = now;
                    return (false, false);
                }
                2 => {
                    let decls_ok = self.screened_decls.get(&fn_node).is_some_and(|decls| {
                        decls
                            .iter()
                            .all(|&(d, was)| super::leaf_screen::is_decl_constant(ast, d) == was)
                    });
                    if decls_ok {
                        entry.stamp = now;
                        return (false, false);
                    }
                }
                _ => {}
            }
        }
        let kind = entry.screened_kind;
        let was_clean = kind < 3;
        self.entries.remove(&fn_node);
        self.clear_present(fn_node);
        if kind == 2 {
            self.screened_decls.remove(&fn_node);
        }
        (true, was_clean)
    }

    /// `lookup` without dropping a stale entry, from the change stamps as of the last
    /// `SyntacticScopeCache::drain_changes`.
    pub(super) fn peek(
        &self,
        ast: &Ast,
        stamps: &SyntacticScopeCache,
        fn_node: NodeId,
    ) -> Peek<'_> {
        if !self.has_entry(fn_node) {
            return Peek::Unknown;
        }
        let Some(entry) = self.entries.get(&fn_node) else {
            return Peek::Unknown;
        };
        let now = stamps.recorded_deep_stamp(fn_node);
        if (entry.is_declaration, entry.is_expression, entry.is_arrow) != fn_kind_fast(ast, fn_node)
            || !now.structural_eq(entry.stamp)
        {
            return Peek::Unknown;
        }
        let decls = self.checked_decls(fn_node);
        let current = entry.stamp == now
            || match entry.screened_kind {
                1 | 4 => true,
                2 => decls.is_some_and(|decls| {
                    decls
                        .iter()
                        .all(|&(d, was)| super::leaf_screen::is_decl_constant(ast, d) == was)
                }),
                _ => false,
            };
        match &entry.free {
            _ if !current => Peek::Unknown,
            None => Peek::Negative,
            Some(free) => Peek::Clean(Kid {
                free,
                decls: match entry.screened_kind {
                    2 => decls.unwrap_or_default(),
                    _ => &[],
                },
                flag_sensitive: entry.screened_kind == 0
                    || (entry.screened_kind == 2 && decls.is_none()),
                jump_free: entry.jump_free,
            }),
        }
    }

    /// Whether the kept function `fn_node` was traversed without a jump to a function in it.
    pub(super) fn is_jump_free(&self, fn_node: NodeId) -> bool {
        self.entries.get(&fn_node).is_some_and(|e| e.jump_free)
    }

    fn lookup_if(
        compiler: &mut AbstractCompiler,
        cache: CacheOf,
        fn_node: NodeId,
        jump_free: bool,
    ) -> CacheLookup {
        if !cache(compiler).has_entry(fn_node) {
            return CacheLookup::Miss;
        }
        // Drain pending changes and read the current stamp/kind once before probing `entries`,
        // turning the common hit path into a single hash lookup instead of two.
        let now_stamp = SyntacticScopeCache::deep_function_stamp(compiler, fn_node);
        let now_kind = fn_kind_fast(&compiler.ast, fn_node);
        let (screened_kind, structural_eq_and_kind_ok) = {
            let Some(entry) = cache(compiler).entries.get(&fn_node) else {
                return CacheLookup::Miss;
            };
            if entry.screened_kind >= 3 {
                let kind_ok =
                    (entry.is_declaration, entry.is_expression, entry.is_arrow) == now_kind;
                if kind_ok
                    && (entry.stamp == now_stamp
                        || (entry.screened_kind == 4 && now_stamp.structural_eq(entry.stamp)))
                {
                    return CacheLookup::ScreenedNegative;
                }
                (entry.screened_kind, false)
            } else {
                if jump_free && !entry.jump_free {
                    return CacheLookup::Miss;
                }
                let kind_ok =
                    (entry.is_declaration, entry.is_expression, entry.is_arrow) == now_kind;
                if kind_ok
                    && (entry.stamp == now_stamp
                        || (entry.screened_kind == 1 && now_stamp.structural_eq(entry.stamp)))
                {
                    return CacheLookup::Clean(
                        Arc::clone(entry.free.as_ref().expect("clean entry has free sites")),
                        entry.screened_kind,
                    );
                }
                (
                    entry.screened_kind,
                    kind_ok && entry.screened_kind == 2 && now_stamp.structural_eq(entry.stamp),
                )
            }
        };
        if structural_eq_and_kind_ok {
            // Rust-only (performance divergence): verify `screened_decls` in place using a small
            // stack buffer instead of removing and re-inserting the `LookupMap` entry.
            let mut stack_decls = [(fn_node, false); 16];
            let mut stack_len = 0usize;
            let mut heap_decls: Option<Vec<(NodeId, bool)>> = None;
            let has_decls = if let Some(decls) = cache(compiler).screened_decls.get(&fn_node) {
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
                let decls_ok = decls_slice.iter().all(|&(decl, was_const)| {
                    super::leaf_screen::is_decl_constant(&compiler.ast, decl) == was_const
                });
                let c = cache(compiler);
                if decls_ok {
                    let Some(entry) = c.entries.get_mut(&fn_node) else {
                        return CacheLookup::Miss;
                    };
                    entry.stamp = now_stamp;
                    return CacheLookup::Clean(
                        Arc::clone(entry.free.as_ref().expect("clean entry has free sites")),
                        2,
                    );
                }
                c.entries.remove(&fn_node);
                c.clear_present(fn_node);
                c.screened_decls.remove(&fn_node);
                return CacheLookup::Miss;
            }
        }
        let c = cache(compiler);
        c.entries.remove(&fn_node);
        c.clear_present(fn_node);
        if screened_kind == 2 {
            c.screened_decls.remove(&fn_node);
        }
        CacheLookup::Miss
    }
}

impl CleanSubtreeCache {
    /// Rust-only (performance divergence): records that `leaf_screen` rejected `fn_node` at its
    /// current full-subtree stamp (non-leaf, uncollectible, or unclean leaf) so subsequent passes
    /// in the same environment skip re-screening it until its subtree or flags change.
    pub(super) fn keep_screened_negative(
        compiler: &mut AbstractCompiler,
        cache: CacheOf,
        fn_node: NodeId,
    ) {
        Self::keep_screened_negative_kind(compiler, cache, fn_node, 3);
    }

    /// Rust-only (performance divergence): records a structural non-leaf / unscreenable negative
    /// marker (`screened_kind == 4`) that survives flag-only passes while structurally unchanged.
    pub(super) fn keep_screened_negative_non_leaf(
        compiler: &mut AbstractCompiler,
        cache: CacheOf,
        fn_node: NodeId,
    ) {
        Self::keep_screened_negative_kind(compiler, cache, fn_node, 4);
    }

    fn keep_screened_negative_kind(
        compiler: &mut AbstractCompiler,
        cache: CacheOf,
        fn_node: NodeId,
        screened_kind: u8,
    ) {
        if *MODE == Mode::Off {
            return;
        }
        let stamp = SyntacticScopeCache::deep_function_stamp(compiler, fn_node);
        let (is_declaration, is_expression, is_arrow) = fn_kind_fast(&compiler.ast, fn_node);
        let entry = CleanSubtree {
            stamp,
            free: None,
            is_declaration,
            is_expression,
            is_arrow,
            jump_free: false,
            screened_kind,
        };
        let c = cache(compiler);
        c.set_present(fn_node);
        if let Some(prev) = c.entries.insert(fn_node, entry)
            && prev.screened_kind == 2
        {
            c.screened_decls.remove(&fn_node);
        }
    }

    /// Keeps the leaf function `fn_node`, which `leaf_screen::screen` found clean with the free
    /// references `free`, as `finish_frame` keeps a clean leaf a traversal left, and returns the
    /// stored `Arc<FreeSites>` directly so callers need not re-probe the cache.
    pub(super) fn keep_screened(
        compiler: &mut AbstractCompiler,
        cache: CacheOf,
        fn_node: NodeId,
        free: FreeSites,
        screened_decls: Box<[(NodeId, bool)]>,
    ) -> Arc<FreeSites> {
        let stamp = SyntacticScopeCache::deep_function_stamp(compiler, fn_node);
        let screened_kind = Self::screened_kind(false, &screened_decls);
        Self::keep_screened_with_stamp(
            compiler,
            cache,
            fn_node,
            stamp,
            free,
            screened_decls,
            screened_kind,
            // No function is declared in a leaf.
            true,
        )
    }

    /// `CleanSubtree::screened_kind` of a clean function.
    pub(super) fn screened_kind(flag_sensitive: bool, decls: &[(NodeId, bool)]) -> u8 {
        if flag_sensitive {
            0
        } else if decls.is_empty() {
            1
        } else {
            2
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn keep_screened_with_stamp(
        compiler: &mut AbstractCompiler,
        cache: CacheOf,
        fn_node: NodeId,
        stamp: DeepFunctionStamp,
        free: FreeSites,
        screened_decls: Box<[(NodeId, bool)]>,
        screened_kind: u8,
        jump_free: bool,
    ) -> Arc<FreeSites> {
        let free = if free.first_names.is_empty() && free.absent_names.is_empty() {
            Arc::clone(&EMPTY_FREE_SITES)
        } else {
            Arc::new(free)
        };
        let (is_declaration, is_expression, is_arrow) = fn_kind_fast(&compiler.ast, fn_node);
        let entry = CleanSubtree {
            stamp,
            free: Some(Arc::clone(&free)),
            is_declaration,
            is_expression,
            is_arrow,
            jump_free,
            screened_kind,
        };
        let c = cache(compiler);
        c.set_present(fn_node);
        if let Some(prev) = c.entries.insert(fn_node, entry)
            && prev.screened_kind == 2
            && screened_kind != 2
        {
            c.screened_decls.remove(&fn_node);
        }
        if screened_kind == 2 {
            c.screened_decls.insert(fn_node, screened_decls);
        }
        free
    }
}

/// A frame of the collector's frame stack.
pub(super) enum Frame {
    /// A function being traversed, from the entry of its function scope to its exit.
    Function(FunctionFrame),
    /// A jump to a hoisted function declared in a scope at this depth: below it, only the frames
    /// of functions around that scope see references and scope exits.
    Jump(i32),
}

pub(super) struct FunctionFrame {
    pub(super) fn_node: NodeId,
    /// The depth of the function's scope: a variable is declared outside the function exactly
    /// when its scope is less deep (for the variables names in the function resolve to).
    pub(super) depth: i32,
    /// The block the traversal was in when the function scope was entered.
    pub(super) base: Rc<BasicBlock>,
    /// The free references so far.
    pub(super) refs: Vec<(NodeId, Rc<BasicBlock>)>,
    /// The names so far that resolved to no variable.
    pub(super) absent: Vec<NodeId>,
    /// Whether the traversal jumped to a hoisted function declared in the function.
    pub(super) jumped: bool,
    /// Why the frame is dirty, if it is (for `verify`).
    pub(super) dirty: Option<&'static str>,
    /// Rust-only (performance divergence): whether any scope exit inside this function consulted
    /// side-effect flags (`canMoveModerately`), observed `@noinline`, or exceeded
    /// `MAX_TRACKED_DECLS`. When false, this clean function survives flag-only passes (such as
    /// `markPureFunctions`) as long as every `(decl, was_const)` in `checked_decls` still matches.
    pub(super) flag_sensitive: bool,
    /// Rust-only (performance divergence): local variable declarations and their recorded
    /// constant-var flags observed while traversing this function (empty when `flag_sensitive`).
    pub(super) checked_decls: Vec<(NodeId, bool)>,
    /// With `CLOSURE_RS_CLEAN_SUBTREES=verify`: the free references kept for this function, which
    /// it must have again.
    pub(super) verify: Option<Arc<FreeSites>>,
}

/// Rust-only (performance divergence): maximum tracked local declarations per clean traversal
/// frame before marking it `flag_sensitive` to bound per-entry memory.
pub(super) const MAX_TRACKED_DECLS: usize = 64;

/// The frames that see what happens at the top of `frames`, innermost first.
pub(super) fn visible_frames(frames: &mut [Frame]) -> impl Iterator<Item = &mut FunctionFrame> {
    let mut limit = i32::MAX;
    frames
        .iter_mut()
        .rev()
        .filter_map(move |frame| match frame {
            Frame::Jump(depth) => {
                limit = limit.min(*depth);
                None
            }
            Frame::Function(f) if f.depth <= limit => Some(f),
            Frame::Function(_) => None,
        })
}

/// Counts the visible frames at the top of `frames` that are not dirty.
pub(super) fn count_visible_clean_frames(frames: &[Frame]) -> u32 {
    let mut limit = i32::MAX;
    let mut count = 0u32;
    for frame in frames.iter().rev() {
        match frame {
            Frame::Jump(depth) => {
                limit = limit.min(*depth);
            }
            Frame::Function(f) if f.depth <= limit => {
                if f.dirty.is_none() {
                    count += 1;
                }
            }
            Frame::Function(_) => {}
        }
    }
    count
}

/// Rust-only (performance divergence): maximum scope depth among visible frames that
/// `note_reference` can write to (`None` when no visible frame can record references). A variable
/// with `var_depth >= max_depth` is declared inside or at every such frame, so `note_reference`
/// is a no-op and callers need not materialize exact `BasicBlock`s for it.
pub(super) fn max_visible_note_frame_depth(frames: &[Frame]) -> Option<i32> {
    let skip_dirty = *DIRTY_FRAME_SKIP_MODE != Mode::Off;
    let mut limit = i32::MAX;
    for frame in frames.iter().rev() {
        match frame {
            Frame::Jump(depth) => {
                limit = limit.min(*depth);
            }
            Frame::Function(f) if f.depth <= limit => {
                if !skip_dirty || f.dirty.is_none() {
                    return Some(f.depth);
                }
            }
            Frame::Function(_) => {}
        }
    }
    None
}

/// Notes a reference to a variable declared at `var_depth` in every visible non-dirty frame of a
/// function that does not declare it.
pub(super) fn note_reference(
    frames: &mut [Frame],
    var_depth: i32,
    name: NodeId,
    block: &Rc<BasicBlock>,
) {
    let skip_dirty = *DIRTY_FRAME_SKIP_MODE != Mode::Off;
    for frame in visible_frames(frames) {
        // The visible frames are those of nested functions, innermost first.
        if var_depth >= frame.depth {
            break;
        }
        if skip_dirty && frame.dirty.is_some() {
            continue;
        }
        frame.refs.push((name, block.clone()));
    }
}

/// Notes a name that resolved to no variable in every visible non-dirty frame.
pub(super) fn note_absent(frames: &mut [Frame], name: NodeId) {
    let skip_dirty = *DIRTY_FRAME_SKIP_MODE != Mode::Off;
    for frame in visible_frames(frames) {
        if skip_dirty && frame.dirty.is_some() {
            continue;
        }
        frame.absent.push(name);
    }
}

/// Notes a jump to a hoisted function declared in a scope at `depth` in the visible frames of the
/// functions around that scope.
pub(super) fn note_jump(frames: &mut [Frame], depth: i32) {
    let skip_dirty = *DIRTY_FRAME_SKIP_MODE != Mode::Off;
    for frame in visible_frames(frames) {
        if frame.depth <= depth && (!skip_dirty || frame.dirty.is_none()) {
            frame.jumped = true;
        }
    }
}

/// Rust-only (performance divergence): marks all visible clean frames as flag-sensitive,
/// releasing any tracked declaration vectors immediately.
pub(super) fn note_flag_sensitive(frames: &mut [Frame]) {
    let skip_dirty = *DIRTY_FRAME_SKIP_MODE != Mode::Off;
    for frame in visible_frames(frames) {
        if skip_dirty && frame.dirty.is_some() {
            continue;
        }
        if !frame.flag_sensitive {
            frame.flag_sensitive = true;
            frame.checked_decls = Vec::new();
        }
    }
}

/// Rust-only (performance divergence): records checked local declarations into visible clean
/// non-flag-sensitive frames (marking a frame `flag_sensitive` if it exceeds `MAX_TRACKED_DECLS`).
pub(super) fn note_checked_decls(frames: &mut [Frame], decls: &[(NodeId, bool)]) {
    if decls.is_empty() {
        return;
    }
    let skip_dirty = *DIRTY_FRAME_SKIP_MODE != Mode::Off;
    for frame in visible_frames(frames) {
        if (skip_dirty && frame.dirty.is_some()) || frame.flag_sensitive {
            continue;
        }
        if frame.checked_decls.len() + decls.len() > MAX_TRACKED_DECLS {
            frame.flag_sensitive = true;
            frame.checked_decls = Vec::new();
        } else {
            frame.checked_decls.extend_from_slice(decls);
        }
    }
}

/// Marks dirty the visible frame of every function whose scope is deeper than `depth`, releasing
/// its accumulated `refs`/`absent` buffers immediately, and returns how many frames transitioned
/// from clean to dirty.
pub(super) fn mark_dirty_deeper_than(frames: &mut [Frame], depth: i32, why: &'static str) -> u32 {
    let skip_dirty = *DIRTY_FRAME_SKIP_MODE != Mode::Off;
    let mut newly_dirtied = 0u32;
    for frame in visible_frames(frames) {
        if frame.depth <= depth {
            break;
        }
        if frame.dirty.is_none() {
            frame.dirty = Some(why);
            newly_dirtied += 1;
            if skip_dirty {
                frame.refs = Vec::new();
                frame.absent = Vec::new();
                frame.checked_decls = Vec::new();
            }
        }
    }
    newly_dirtied
}

/// Builds the free references of a clean frame, or `None` when a block of one is not below the
/// frame's base block.
pub(super) fn free_sites(ast: &Ast, frame: &FunctionFrame) -> Option<FreeSites> {
    let mut names: IndexMap<&JsString, NodeId> = IndexMap::default();
    let mut blocks: IndexMap<*const BasicBlock, (NodeId, u32)> = IndexMap::default();
    let mut sites = Vec::with_capacity(frame.refs.len());
    let mut lvalue_slot_mask = 0u64;
    let mut path = Vec::new();
    let mut absent: IndexMap<&JsString, NodeId> = IndexMap::default();
    for &name in &frame.absent {
        let spelling = name.get_string_ref(ast);
        // Resolving an implicit name may make its variable.
        if crate::abstract_scope::ImplicitVar::of(spelling).is_some() {
            return None;
        }
        absent.entry(spelling).or_insert(name);
    }
    for (name, block) in &frame.refs {
        let entry = names.entry(name.get_string_ref(ast));
        let slot = u32::try_from(entry.index()).ok()?;
        if (slot & FREE_SITE_LVALUE_BIT) != 0 {
            return None;
        }
        entry.or_insert(*name);
        // The blocks from this one up to the base, which are indexed parents first.
        path.clear();
        let mut current = block;
        let index = loop {
            if Rc::ptr_eq(current, &frame.base) {
                break BASE;
            }
            if let Some(&index) = blocks.get_index_of(&Rc::as_ptr(current)).as_ref() {
                break u32::try_from(index).ok()?;
            }
            path.push(current);
            current = current.get_parent()?;
        };
        let mut parent = index;
        while let Some(b) = path.pop() {
            let (i, _) = blocks.insert_full(Rc::as_ptr(b), (b.get_root(), parent));
            parent = u32::try_from(i).ok()?;
        }
        let packed_slot = if crate::reference::Reference::is_lvalue_node(ast, *name) {
            lvalue_slot_mask |= 1u64 << (slot as usize).min(63);
            slot | FREE_SITE_LVALUE_BIT
        } else {
            slot
        };
        sites.push((*name, packed_slot, parent));
    }
    Some(FreeSites {
        first_names: names.into_values().collect(),
        blocks: blocks.into_values().collect(),
        sites: sites.into_boxed_slice(),
        absent_names: absent.into_values().collect(),
        lvalue_slot_mask,
    })
}

/// Keeps a finished frame's function when it is clean (else forgets it); with `verify`, panics
/// unless the frame is clean with the kept free references.
pub(super) fn finish_frame(compiler: &mut AbstractCompiler, cache: CacheOf, frame: FunctionFrame) {
    if *DIRTY_FRAME_SKIP_MODE == Mode::Verify && frame.dirty.is_some() {
        assert!(
            frame.refs.is_empty() && frame.absent.is_empty(),
            "CLOSURE_RS_RC_DIRTY_FRAME_SKIP=verify: dirty frame at {} retained {} refs and {} absents",
            frame.fn_node.get_location(compiler),
            frame.refs.len(),
            frame.absent.len()
        );
    }
    let free = if frame.dirty.is_some() {
        None
    } else {
        free_sites(compiler, &frame)
    };
    if let Some(expected) = &frame.verify {
        assert!(
            free.as_ref()
                .is_some_and(|free| free.same(expected, compiler)),
            "CLOSURE_RS_CLEAN_SUBTREES=verify: the kept clean function at {} is now {}; kept free \
             references: {:?}; now: {:?}",
            frame.fn_node.get_location(compiler),
            frame.dirty.unwrap_or("clean"),
            expected,
            free
        );
        assert!(
            !frame.jumped || !cache(compiler).is_jump_free(frame.fn_node),
            "CLOSURE_RS_CLEAN_SUBTREES=verify: jumps in the function at {} kept as without any",
            frame.fn_node.get_location(compiler)
        );
    }
    let stamp = SyntacticScopeCache::deep_function_stamp(compiler, frame.fn_node);
    match free {
        Some(free) => {
            let (is_declaration, is_expression, is_arrow) =
                fn_kind_fast(&compiler.ast, frame.fn_node);
            let screened_kind = if frame.flag_sensitive {
                0
            } else if frame.checked_decls.is_empty() {
                1
            } else {
                2
            };
            let entry = CleanSubtree {
                stamp,
                free: Some(Arc::new(free)),
                is_declaration,
                is_expression,
                is_arrow,
                jump_free: !frame.jumped,
                screened_kind,
            };
            let c = cache(compiler);
            c.set_present(frame.fn_node);
            if let Some(prev) = c.entries.insert(frame.fn_node, entry)
                && prev.screened_kind == 2
                && screened_kind != 2
            {
                c.screened_decls.remove(&frame.fn_node);
            }
            if screened_kind == 2 {
                c.screened_decls
                    .insert(frame.fn_node, frame.checked_decls.into_boxed_slice());
            }
        }
        None => {
            let c = cache(compiler);
            // Preserve a still-current `ScreenedNegative` marker when traversal made no edits
            // inside `frame.fn_node` so subsequent runs do not re-screen the same unclean fn.
            let keep_negative = c.entries.get(&frame.fn_node).is_some_and(|prev| {
                (prev.screened_kind == 3 && prev.stamp == stamp)
                    || (prev.screened_kind == 4 && prev.stamp.structural_eq(stamp))
            });
            if !keep_negative {
                c.clear_present(frame.fn_node);
                if let Some(prev) = c.entries.remove(&frame.fn_node)
                    && prev.screened_kind == 2
                {
                    c.screened_decls.remove(&frame.fn_node);
                }
            }
        }
    }
}
