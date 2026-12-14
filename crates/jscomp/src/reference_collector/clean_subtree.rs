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
const BASE: u32 = u32::MAX;

/// The free references of a kept function, in the order they were added.
#[derive(PartialEq, Eq, Debug, Default)]
pub(crate) struct FreeSites {
    /// The first NAME of each spelling, in the order of the first references.
    pub(super) first_names: Box<[NodeId]>,
    /// The basic blocks inside the function that hold a free reference or such a block, each with
    /// the root node and the index of its parent (`BASE`: the block the traversal is in).
    pub(super) blocks: Box<[(NodeId, u32)]>,
    /// Each free reference: its NAME, the index of its spelling and of its block.
    pub(super) sites: Box<[(NodeId, u32, u32)]>,
    /// The first NAME of each spelling in the function that resolved to no variable: a scope
    /// around the function would make it resolve if it declared it.
    pub(super) absent_names: Box<[NodeId]>,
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
    /// Rust-only (performance divergence): `0` = recorded by full traversal, `1` = screened by
    /// `leaf_screen` with zero declared locals (survives flag-only passes unconditionally),
    /// `2` = screened by `leaf_screen` with declared locals stored out-of-line in
    /// `CleanSubtreeCache::screened_decls` so `CleanSubtree` stays 24 bytes, `3` = screened
    /// negative by `leaf_screen` (non-leaf or unclean leaf at this exact `stamp`).
    screened_kind: u8,
}

/// Rust-only (performance divergence): outcome of probing `CleanSubtreeCache` for a function.
pub(super) enum CacheLookup {
    Clean(Arc<FreeSites>),
    ScreenedNegative,
    Miss,
}

/// How a behavior's kept clean functions are found in the compiler.
pub type CacheOf = fn(&mut AbstractCompiler) -> &mut CleanSubtreeCache;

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
    pub(super) fn set_last_screen_mark(&mut self, mark: ChangeMark) {
        self.last_screen_mark = Some(mark);
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.present.clear();
        self.screened_decls.clear();
        self.last_screen_mark = None;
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
    ) -> Option<Arc<FreeSites>> {
        match Self::lookup_if(compiler, cache, fn_node, true) {
            CacheLookup::Clean(free) => Some(free),
            CacheLookup::ScreenedNegative | CacheLookup::Miss => None,
        }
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
            if entry.screened_kind == 3 {
                let kind_ok =
                    (entry.is_declaration, entry.is_expression, entry.is_arrow) == now_kind;
                if entry.stamp == now_stamp && kind_ok {
                    return CacheLookup::ScreenedNegative;
                }
                (3, false)
            } else {
                if jump_free && !entry.jump_free {
                    return CacheLookup::Miss;
                }
                let kind_ok =
                    (entry.is_declaration, entry.is_expression, entry.is_arrow) == now_kind;
                if entry.stamp == now_stamp && kind_ok {
                    return CacheLookup::Clean(Arc::clone(
                        entry.free.as_ref().expect("clean entry has free sites"),
                    ));
                }
                (
                    entry.screened_kind,
                    kind_ok && entry.screened_kind != 0 && now_stamp.structural_eq(entry.stamp),
                )
            }
        };
        if structural_eq_and_kind_ok {
            if screened_kind == 1 {
                let Some(entry) = cache(compiler).entries.get_mut(&fn_node) else {
                    return CacheLookup::Miss;
                };
                entry.stamp = now_stamp;
                return CacheLookup::Clean(Arc::clone(
                    entry.free.as_ref().expect("clean entry has free sites"),
                ));
            }
            let decls = cache(compiler).screened_decls.remove(&fn_node);
            if let Some(decls) = decls {
                let decls_ok = decls.iter().all(|&(decl, was_const)| {
                    super::leaf_screen::is_decl_constant(&compiler.ast, decl) == was_const
                });
                let c = cache(compiler);
                if decls_ok {
                    c.screened_decls.insert(fn_node, decls);
                    let Some(entry) = c.entries.get_mut(&fn_node) else {
                        return CacheLookup::Miss;
                    };
                    entry.stamp = now_stamp;
                    return CacheLookup::Clean(Arc::clone(
                        entry.free.as_ref().expect("clean entry has free sites"),
                    ));
                }
                c.entries.remove(&fn_node);
                c.clear_present(fn_node);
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
            screened_kind: 3,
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
        Self::keep_screened_with_stamp(compiler, cache, fn_node, stamp, free, screened_decls)
    }

    pub(super) fn keep_screened_with_stamp(
        compiler: &mut AbstractCompiler,
        cache: CacheOf,
        fn_node: NodeId,
        stamp: DeepFunctionStamp,
        free: FreeSites,
        screened_decls: Box<[(NodeId, bool)]>,
    ) -> Arc<FreeSites> {
        let free = Arc::new(free);
        let screened_kind = if screened_decls.is_empty() { 1 } else { 2 };
        let (is_declaration, is_expression, is_arrow) = fn_kind_fast(&compiler.ast, fn_node);
        let entry = CleanSubtree {
            stamp,
            free: Some(Arc::clone(&free)),
            is_declaration,
            is_expression,
            is_arrow,
            // No function is declared in a leaf.
            jump_free: true,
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
    /// With `CLOSURE_RS_CLEAN_SUBTREES=verify`: the free references kept for this function, which
    /// it must have again.
    pub(super) verify: Option<Arc<FreeSites>>,
}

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
        sites.push((*name, slot, parent));
    }
    Some(FreeSites {
        first_names: names.into_values().collect(),
        blocks: blocks.into_values().collect(),
        sites: sites.into_boxed_slice(),
        absent_names: absent.into_values().collect(),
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
            free.as_ref() == Some(&**expected),
            "CLOSURE_RS_CLEAN_SUBTREES=verify: the kept clean function at {} is now {}; kept free \
             references: {:?}; now: {:?}",
            frame.fn_node.get_location(compiler),
            frame.dirty.unwrap_or("clean"),
            expected,
            free
        );
    }
    let stamp = SyntacticScopeCache::deep_function_stamp(compiler, frame.fn_node);
    match free {
        Some(free) => {
            let (is_declaration, is_expression, is_arrow) =
                fn_kind_fast(&compiler.ast, frame.fn_node);
            let entry = CleanSubtree {
                stamp,
                free: Some(Arc::new(free)),
                is_declaration,
                is_expression,
                is_arrow,
                jump_free: !frame.jumped,
                screened_kind: 0,
            };
            let c = cache(compiler);
            c.set_present(frame.fn_node);
            if let Some(prev) = c.entries.insert(frame.fn_node, entry)
                && prev.screened_kind == 2
            {
                c.screened_decls.remove(&frame.fn_node);
            }
        }
        None => {
            let c = cache(compiler);
            // Preserve a still-current `ScreenedNegative` marker when traversal made no edits
            // inside `frame.fn_node` so subsequent runs do not re-screen the same unclean fn.
            let keep_negative = c
                .entries
                .get(&frame.fn_node)
                .is_some_and(|prev| prev.screened_kind == 3 && prev.stamp == stamp);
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
