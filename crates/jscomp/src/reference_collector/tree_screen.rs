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

//! Rust-only (performance divergence): clean functions that hold functions, found without a
//! traversal, bottom-up from the clean functions in them (`leaf_screen` for the leaves).
//!
//! A function `F` whose nested functions are all screened (or kept as clean and unchanged) is
//! screened from the sites of its own body and the free references of the nested functions
//! ([`FreeSites`]), which are what the traversal of a nested function adds to the scopes around it.
//! `Walk` puts the two together in the order in which the traversal adds them:
//!
//! - an own reference, at its site;
//! - at the site of a nested function (`SiteKind::Delegate`), the name of a function declaration,
//!   then the free references of the function, their basic blocks below the block of the site;
//! - for a collector that collects hoisted functions in reference order, at the first reference to
//!   a function declared in the body of `F`, wherever it is, the jump to it: its name and its free
//!   references, below the body's block (`CollectorCallback::maybe_jump_to_hoisted_function`). The
//!   declaration is then passed over at its own site.
//!
//! Each reference is bound by its spelling: to a parameter, to a declaration of `F`, or to nothing
//! in `F` (a free reference of `F` too). A `let` or `const` of a block in `F` is visible to a
//! nested function only inside that block, so any other place gives up. The variables `F` declares
//! must then be refused by InlineVariables for their references alone, as those of a leaf are
//! (`leaf_screen::is_refused`: a reference in a nested function is in a basic block of its own),
//! and the free references left are those the frame of `F` would note. A class, a catch clause, a
//! destructuring pattern or a default value in `F`, or a nested function that is not clean, leaves
//! `F` to the traversal.
//!
//! `CLOSURE_RS_CLEAN_TREES=off` screens leaf functions alone;
//! `CLOSURE_RS_CLEAN_SUBTREES=verify` traverses every screened function and compares.

use super::clean_subtree::{BASE, CleanSubtreeCache, FREE_SITE_LVALUE_BIT, FreeSites, Peek};
use super::function_body::{FunctionBodySites, FunctionReferenceCache, SiteKind};
use super::leaf_screen::{self, LeafScreen, NESTED, ScreenEnv, is_decl_constant, may_screen};
use crate::abstract_scope::ImplicitVar;
use crate::basic_block::BasicBlock;
use crate::node_util::NodeUtil;
use crate::reference::Reference;
use crate::syntactic_scope_cache::{DeepFunctionStamp, SyntacticScopeCache};
use closure_rhino::fast_hash::LookupMap;
use closure_rhino::js_string::JsString;
use closure_rhino::node::{Ast, NodeId};
use closure_rhino::token::Token;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, OnceLock};

/// `CLOSURE_RS_CLEAN_TREES=off`: only leaf functions are screened.
static TREES: LazyLock<bool> =
    LazyLock::new(|| std::env::var("CLOSURE_RS_CLEAN_TREES").as_deref() != Ok("off"));

const NONE: u32 = u32::MAX;

/// A function found clean without a traversal.
pub(super) struct Screened {
    /// The function's full-subtree change stamp when it was screened.
    pub(super) stamp: DeepFunctionStamp,
    /// Its free references, with every free spelling taken to resolve around the function, and
    /// (`absent_names`) those a kept nested function found to resolve to nothing.
    pub(super) free: FreeSites,
    /// The declared variables in the subtree with their constant-var flags.
    pub(super) decls: Box<[(NodeId, bool)]>,
    /// Whether there are too many of them to keep (`decls` is empty then).
    pub(super) flag_sensitive: bool,
    /// Whether no jump to a function declared in the subtree is among the references.
    pub(super) jump_free: bool,
}

/// A clean function nested in the one being screened.
#[derive(Clone, Copy)]
pub(super) struct Kid<'a> {
    pub(super) free: &'a FreeSites,
    pub(super) decls: &'a [(NodeId, bool)],
    pub(super) flag_sensitive: bool,
    pub(super) jump_free: bool,
}

impl<'a> From<&'a Screened> for Kid<'a> {
    fn from(screened: &'a Screened) -> Self {
        Self {
            free: &screened.free,
            decls: &screened.decls,
            flag_sensitive: screened.flag_sensitive,
            jump_free: screened.jump_free,
        }
    }
}

/// A function to screen.
pub(super) struct Item {
    fn_node: NodeId,
    /// The index of the item of the enclosing function, or `NONE`.
    parent: u32,
    /// How many items have this one as parent.
    kids: u32,
    /// In a post-order list, how many items the function and those nested in it take up.
    size: u32,
    /// Whether to screen the function, not only to collect the sites of its body.
    screen: bool,
}

/// The functions to screen.
#[derive(Default)]
pub(super) struct Items {
    items: Vec<Item>,
    /// The index of each function, unless the list is in post-order with all functions nested in
    /// one of it.
    index: Option<LookupMap<NodeId, u32>>,
}

impl Items {
    /// The functions of `functions`: all of a part of the tree in post-order, each with the number
    /// of functions directly nested in it.
    pub(super) fn of_post_order(functions: &[(NodeId, u32)], sites_only: &[NodeId]) -> Self {
        let mut items: Vec<Item> = Vec::with_capacity(functions.len() + sites_only.len());
        for (i, &(fn_node, kids)) in functions.iter().enumerate() {
            let mut size = 1u32;
            for _ in 0..kids {
                let kid = &mut items[i - size as usize];
                kid.parent = i as u32;
                size += kid.size;
            }
            items.push(Item {
                fn_node,
                parent: NONE,
                kids,
                size,
                screen: true,
            });
        }
        items.extend(sites_only.iter().map(|&fn_node| Item {
            fn_node,
            parent: NONE,
            kids: 0,
            size: 1,
            screen: false,
        }));
        Self { items, index: None }
    }

    /// Adds `fn_node`, and gives it as parent to the item `kid`; returns its index and whether it
    /// was there before.
    pub(super) fn add_around(&mut self, fn_node: NodeId, kid: Option<u32>) -> (u32, bool) {
        let next = self.items.len() as u32;
        let index = self.index.get_or_insert_default();
        let mut seen = true;
        let i = *index.entry(fn_node).or_insert_with(|| {
            seen = false;
            next
        });
        if !seen {
            self.items.push(Item {
                fn_node,
                parent: NONE,
                kids: 0,
                size: 1,
                screen: true,
            });
        }
        if let Some(kid) = kid {
            debug_assert_eq!(self.items[kid as usize].parent, NONE);
            self.items[kid as usize].parent = i;
            self.items[i as usize].kids += 1;
        }
        (i, seen)
    }

    pub(super) fn with_capacity(cap: usize) -> Self {
        Self {
            items: Vec::with_capacity(cap),
            index: Some(LookupMap::with_capacity(cap)),
        }
    }

    pub(super) fn len(&self) -> usize {
        self.items.len()
    }

    /// Rust-only (performance divergence): total source character length of top-level items
    /// (`parent == NONE`), avoiding double-counting nested functions, to gate parallel spawn
    /// thresholds on actual work volume.
    pub(super) fn top_level_chars(&self, ast: &Ast) -> usize {
        self.items
            .iter()
            .filter(|item| item.parent == NONE)
            .map(|item| item.fn_node.get_length(ast).max(0) as usize)
            .sum()
    }
}

/// Freshly collected `FunctionBodySites` for a large body pre-scheduled before DAG leaves.
type PrecollectedSites = (NodeId, u32, Option<Arc<FunctionBodySites>>);

/// What screening one item gave.
#[derive(Default)]
struct Done {
    /// The sites of the body when they had to be collected, with the body and its stamp.
    sites: Option<(NodeId, u32, Option<Arc<FunctionBodySites>>)>,
    screened: Option<Screened>,
    /// Functions nested in one that was not found clean, which are no items.
    nested: Vec<(NodeId, Option<Screened>)>,
}

/// The results of [`TreeScreener::run`].
#[derive(Default)]
pub(super) struct Outcome {
    /// The collected sites of bodies.
    pub(super) sites: Vec<(NodeId, u32, Option<Arc<FunctionBodySites>>)>,
    /// The outermost functions found clean, and those found not to be.
    pub(super) screened: Vec<(NodeId, Option<Screened>)>,
}

/// What is known of a nested function.
enum KidState<'a> {
    Clean(Kid<'a>),
    NotClean,
    Unknown,
}

/// Screens functions on the `Ast` and the kept analyses alone, so on any thread.
pub(super) struct TreeScreener<'a> {
    pub(super) ast: &'a Ast,
    pub(super) stamps: &'a SyntacticScopeCache,
    pub(super) bodies: &'a FunctionReferenceCache,
    pub(super) kept: &'a CleanSubtreeCache,
    pub(super) env: ScreenEnv<'a>,
    /// Whether the collector collects hoisted functions in reference order.
    pub(super) jumps: bool,
    /// Whether nested classes, functions and so on are sites (`SiteKind::Delegate`).
    pub(super) delegating: bool,
}

impl<'a> TreeScreener<'a> {
    /// Screens `list` on `threads` threads: first the functions without a function in the list
    /// below them, then each function as soon as those are done, on the thread that did the last.
    pub(super) fn run(&self, list: &Items, threads: usize) -> Outcome {
        let items = &list.items;
        if items.is_empty() {
            return Outcome::default();
        }
        if threads < 2 {
            // Rust-only (performance divergence): fast serial path with zero atomics and zero
            // `OnceLock` overhead. Walk from leaves upward using a plain `u32` waiting array.
            let mut waiting: Vec<u32> = items.iter().map(|item| item.kids).collect();
            let mut done: Vec<Option<Done>> = (0..items.len()).map(|_| None).collect();
            for leaf in 0..items.len() as u32 {
                if items[leaf as usize].kids != 0 {
                    continue;
                }
                let mut i = leaf;
                loop {
                    let result = self.screen_item_serial(list, &done, i);
                    done[i as usize] = Some(result);
                    i = items[i as usize].parent;
                    if i == NONE {
                        break;
                    }
                    waiting[i as usize] -= 1;
                    if waiting[i as usize] != 0 {
                        break;
                    }
                }
            }
            let done: Vec<Done> = done
                .into_iter()
                .map(|d| d.expect("every item is screened"))
                .collect();
            let clean: Vec<bool> = done.iter().map(|d| d.screened.is_some()).collect();
            let mut outcome = Outcome::default();
            for (item, done) in items.iter().zip(done) {
                outcome.sites.extend(done.sites);
                if item.parent == NONE || !clean[item.parent as usize] {
                    outcome.screened.push((item.fn_node, done.screened));
                    outcome.screened.extend(done.nested);
                }
            }
            return outcome;
        }
        let leaves: Vec<u32> = (0..items.len() as u32)
            .filter(|&i| items[i as usize].kids == 0)
            .collect();
        let waiting: Vec<AtomicU32> = items.iter().map(|item| AtomicU32::new(item.kids)).collect();
        let done: Vec<OnceLock<Done>> = items.iter().map(|_| OnceLock::new()).collect();
        // Rust-only (performance divergence): pre-collect missing `FunctionBodySites` for large
        // non-leaf bodies (e.g. giant top-level IIFEs) in the same parallel wave as the leaves,
        // queued LPT-first so they never form a serial tail after the DAG converges on the root.
        let mut large_bodies: Vec<(u32, NodeId, u32, usize)> = Vec::new();
        for (i, item) in items.iter().enumerate() {
            if item.kids > 0
                && let Some(body) = item.fn_node.get_last_child(self.ast)
                && body.is_block(self.ast)
                && body.has_children(self.ast)
            {
                let len = body.get_length(self.ast).max(0) as usize;
                if len >= 32_000 {
                    let (stamp, kept) = self.kept_sites(body);
                    if kept.is_none() {
                        large_bodies.push((i as u32, body, stamp, len));
                    }
                }
            }
        }
        large_bodies.sort_unstable_by_key(|a| std::cmp::Reverse(a.3));
        let precollected: Vec<OnceLock<PrecollectedSites>> = if large_bodies.is_empty() {
            Vec::new()
        } else {
            items.iter().map(|_| OnceLock::new()).collect()
        };
        // Rust-only (performance divergence): chunk consecutive leaves so sibling functions stay
        // on the same core, avoiding atomic `next.fetch_add(1)` contention and `waiting`/`done`
        // cache-line bouncing across workers.
        enum WorkUnit<'w> {
            LargeBody(u32, NodeId, u32),
            LeafChunk(&'w [u32]),
        }
        let chunk_size = (leaves.len() / (threads * 8)).clamp(16, 64);
        let mut units: Vec<WorkUnit<'_>> =
            Vec::with_capacity(large_bodies.len() + leaves.len().div_ceil(chunk_size));
        for &(item_idx, body, stamp, _) in &large_bodies {
            units.push(WorkUnit::LargeBody(item_idx, body, stamp));
        }
        for slice in leaves.chunks(chunk_size) {
            units.push(WorkUnit::LeafChunk(slice));
        }
        let work = |_: usize, unit: &WorkUnit<'_>| -> Option<()> {
            match *unit {
                WorkUnit::LargeBody(item_idx, body, stamp) => {
                    let fresh = self.collect_sites(body);
                    let _ = precollected[item_idx as usize].set((body, stamp, fresh));
                }
                WorkUnit::LeafChunk(slice) => {
                    for &leaf in slice {
                        let mut i = leaf;
                        loop {
                            let result = self.screen_item(list, &done, &precollected, i);
                            let _ = done[i as usize].set(result);
                            i = items[i as usize].parent;
                            if i == NONE || waiting[i as usize].fetch_sub(1, Ordering::AcqRel) != 1
                            {
                                break;
                            }
                        }
                    }
                }
            }
            None
        };
        crate::parallel_parse::run_scoped_indexed("closure-leafscreen", threads, &units, work);

        let done: Vec<Done> = done
            .into_iter()
            .map(|d| d.into_inner().expect("every item is screened"))
            .collect();
        let clean: Vec<bool> = done.iter().map(|d| d.screened.is_some()).collect();
        let mut outcome = Outcome::default();
        for (item, done) in items.iter().zip(done) {
            outcome.sites.extend(done.sites);
            // A function in a clean one is skipped with it.
            if item.parent == NONE || !clean[item.parent as usize] {
                outcome.screened.push((item.fn_node, done.screened));
                outcome.screened.extend(done.nested);
            }
        }
        outcome
    }

    fn screen_item_serial(&self, list: &Items, done: &[Option<Done>], i: u32) -> Done {
        self.screen_item_with(list, i, None, |idx| done[idx].as_ref())
    }

    fn screen_item(
        &self,
        list: &Items,
        done: &[OnceLock<Done>],
        precollected: &[OnceLock<PrecollectedSites>],
        i: u32,
    ) -> Done {
        let pre = precollected.get(i as usize).and_then(OnceLock::get);
        self.screen_item_with(list, i, pre, |idx| done[idx].get())
    }

    fn screen_item_with<'b>(
        &self,
        list: &Items,
        i: u32,
        precollected: Option<&PrecollectedSites>,
        get_done: impl Fn(usize) -> Option<&'b Done>,
    ) -> Done {
        let item = &list.items[i as usize];
        let ast = self.ast;
        let mut result = Done::default();
        let Some(body) = item.fn_node.get_last_child(ast) else {
            return result;
        };
        if !body.is_block(ast) {
            return result;
        }
        let mut sites = None;
        if body.has_children(ast) {
            if let Some((pre_body, stamp, fresh)) = precollected {
                result.sites = Some((*pre_body, *stamp, fresh.clone()));
                sites = fresh.clone();
            } else {
                let (stamp, kept) = self.kept_sites(body);
                sites = kept.unwrap_or_else(|| {
                    let fresh = self.collect_sites(body);
                    result.sites = Some((body, stamp, fresh.clone()));
                    fresh
                });
            }
        }
        if !item.screen {
            return result;
        }
        // The functions directly nested in one of a post-order list, last one first.
        let mut last = i as usize;
        let mut kids: Vec<(NodeId, usize)> = Vec::new();
        if list.index.is_none() {
            kids.reserve_exact(item.kids as usize);
            for _ in 0..item.kids {
                let kid = last - 1;
                kids.push((list.items[kid].fn_node, kid));
                last = kid + 1 - list.items[kid].size as usize;
            }
        }
        let mut expected = kids.len();
        let mut state = |n: NodeId| {
            let index = match &list.index {
                Some(index) => index.get(&n).map(|&i| i as usize),
                None => {
                    expected = expected.wrapping_sub(1);
                    match kids.get(expected) {
                        Some(&(kid, index)) if kid == n => Some(index),
                        _ => kids.iter().find(|kid| kid.0 == n).map(|kid| kid.1),
                    }
                }
            };
            match index.and_then(&get_done) {
                Some(done) => done
                    .screened
                    .as_ref()
                    .map_or(KidState::NotClean, |s| KidState::Clean(s.into())),
                None => self.kept_state(n),
            }
        };
        result.screened = self.screen(
            item.fn_node,
            body,
            sites.as_deref(),
            &mut state,
            &mut result.nested,
        );
        result
    }

    /// The stamp of `body` and its kept sites, if they are current.
    fn kept_sites(&self, body: NodeId) -> (u32, Option<Option<Arc<FunctionBodySites>>>) {
        let stamp = self.stamps.recorded_subtree_stamp(body);
        (stamp, self.bodies.sites_with_stamp(body, stamp))
    }

    fn collect_sites(&self, body: NodeId) -> Option<Arc<FunctionBodySites>> {
        FunctionBodySites::collect_for(self.ast, body, self.delegating).map(Arc::new)
    }

    fn kept_state(&self, n: NodeId) -> KidState<'_> {
        match self.kept.peek(self.ast, self.stamps, n) {
            Peek::Clean(kid) => KidState::Clean(kid),
            Peek::Negative => KidState::NotClean,
            Peek::Unknown => KidState::Unknown,
        }
    }

    /// Screens a function that is no item: one nested in a function that was kept, which has changed
    /// around it.
    fn screen_nested(
        &self,
        fn_node: NodeId,
        nested: &mut Vec<(NodeId, Option<Screened>)>,
    ) -> Option<Screened> {
        let body = fn_node.get_last_child(self.ast)?;
        if !body.is_block(self.ast) {
            return None;
        }
        let sites = if body.has_children(self.ast) {
            self.kept_sites(body)
                .1
                .unwrap_or_else(|| self.collect_sites(body))
        } else {
            None
        };
        self.screen(
            fn_node,
            body,
            sites.as_deref(),
            &mut |n| self.kept_state(n),
            nested,
        )
    }

    /// Screens `fn_node`, whose body has the sites `sites` (none when it is empty or they cannot be
    /// collected). `state` is asked for the functions in it in the order of the sites. When the
    /// function is not found clean, adds what was found of the `Unknown` ones to `nested`.
    fn screen<'k>(
        &self,
        fn_node: NodeId,
        body: NodeId,
        sites: Option<&FunctionBodySites>,
        state: &mut dyn FnMut(NodeId) -> KidState<'k>,
        nested: &mut Vec<(NodeId, Option<Screened>)>,
    ) -> Option<Screened> {
        let ast = self.ast;
        if !may_screen(ast, fn_node) {
            return None;
        }
        let stamp = self.stamps.recorded_deep_stamp(fn_node);
        if !body.has_children(ast) {
            return Some(Screened {
                stamp,
                free: FreeSites::default(),
                decls: Box::default(),
                flag_sensitive: false,
                jump_free: true,
            });
        }
        let sites = sites?;
        if !sites.has_delegates {
            let (free, decls, flag_sensitive) =
                leaf_screen::screen_leaf(ast, fn_node, sites, self.env)?;
            return Some(Screened {
                stamp,
                free,
                decls,
                flag_sensitive,
                jump_free: true,
            });
        }
        if !*TREES {
            return None;
        }
        let mut any_not_clean =
            sites.declares_in_nested_scopes && (sites.nested_names_escape || !self.env.normalized);
        enum Found<'k> {
            Kid(Kid<'k>),
            /// The index in the list of the functions screened here.
            Nested(usize),
        }
        // First what costs nothing: check every direct child delegate. Even when one child is
        // already `NotClean`, keep collecting any `Unknown` sibling functions (previously hidden
        // inside a clean parent) so the worker screens them into `nested` in parallel instead of
        // leaving them for serial `screen_and_keep` on the compiler thread.
        let mut functions: Vec<(NodeId, Option<Found<'_>>)> = Vec::new();
        for site in &sites.sites {
            if let SiteKind::Delegate(n) = site.decode() {
                if !n.is_function(ast) {
                    any_not_clean = true;
                    continue;
                }
                let found = match state(n) {
                    KidState::Clean(kid) => Some(Found::Kid(kid)),
                    KidState::NotClean => {
                        any_not_clean = true;
                        continue;
                    }
                    KidState::Unknown => None,
                };
                functions.push((n, found));
            }
        }
        let mut own: Vec<(NodeId, Option<Screened>)> = Vec::new();
        let mut all_clean = !any_not_clean;
        for (n, found) in &mut functions {
            if found.is_none() {
                let screened = self.screen_nested(*n, nested);
                if screened.is_none() {
                    all_clean = false;
                }
                *found = Some(Found::Nested(own.len()));
                own.push((*n, screened));
            }
        }
        let screened = all_clean
            .then(|| {
                let kids: Vec<(NodeId, Kid<'_>)> = functions
                    .iter()
                    .map(|(n, found)| {
                        let kid = match found {
                            Some(Found::Kid(kid)) => *kid,
                            Some(Found::Nested(i)) => {
                                own[*i].1.as_ref().expect("a clean function").into()
                            }
                            None => unreachable!("every function is found clean"),
                        };
                        (*n, kid)
                    })
                    .collect();
                Walk::screen(ast, fn_node, body, sites, &kids, self.env, self.jumps)
            })
            .flatten();
        match screened {
            Some((free, decls, flag_sensitive, jump_free)) => Some(Screened {
                stamp,
                free,
                decls,
                flag_sensitive,
                jump_free,
            }),
            None => {
                nested.append(&mut own);
                None
            }
        }
    }
}

/// What a spelling is bound to in the function being screened.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Binding {
    /// A parameter, or `arguments`.
    Param,
    /// A declared variable: its index in `Walk::refs`, and the index in `Walk::kids` of the
    /// function it declares, or `NONE`.
    Declared(u32, u32),
    /// Not declared in the function.
    Free,
}

#[derive(Clone, Copy)]
struct Slot {
    binding: Binding,
    /// The root of the nested scope that declares the variable, if one does.
    scope: Option<NodeId>,
    /// The index in `Walk::names` of a free spelling with a reference so far, else `NONE`.
    free: u32,
    /// The NAME of a kept nested function that resolved to nothing.
    absent: Option<NodeId>,
}

const FREE_SLOT: Slot = Slot {
    binding: Binding::Free,
    scope: None,
    free: NONE,
    absent: None,
};

/// The block of the body, after that of the function.
const BODY: u32 = 1;

/// The references in a function in the order in which its traversal adds them (see the module
/// comment).
struct Walk<'a> {
    ast: &'a Ast,
    is_arrow: bool,
    jumps: bool,
    /// The nested functions, in the order of their sites.
    kids: &'a [(NodeId, Kid<'a>)],
    /// Whether each was collected so far.
    collected: Vec<bool>,
    slots: Vec<Slot>,
    by_spelling: LookupMap<&'a JsString, u32>,
    /// The references of each declared variable with their basic blocks.
    refs: Vec<Vec<(NodeId, u32)>>,
    /// The nested scopes the walk is in that declare variables.
    open_scopes: Vec<NodeId>,
    /// The basic blocks: root, parent and index in `free_blocks`, or `NONE`.
    blocks: Vec<(NodeId, u32, u32)>,
    /// The slots of the free spellings of the nested functions being added.
    remap: Vec<u32>,
    jumped: bool,
    names: Vec<NodeId>,
    free_blocks: Vec<(NodeId, u32)>,
    free_sites: Vec<(NodeId, u32, u32)>,
    lvalue_slot_mask: u64,
}

type WalkResult = (FreeSites, Box<[(NodeId, bool)]>, bool, bool);

impl<'a> Walk<'a> {
    /// The free references of `fn_node`, its declared variables (and those of the functions in it)
    /// with their constant-var flags, whether these are too many to keep, and whether no jump is
    /// among the references; `None` when the function is not found clean.
    fn screen(
        ast: &'a Ast,
        fn_node: NodeId,
        body: NodeId,
        sites: &FunctionBodySites,
        kids: &'a [(NodeId, Kid<'a>)],
        env: ScreenEnv<'_>,
        jumps: bool,
    ) -> Option<WalkResult> {
        let mut walk = Walk {
            ast,
            is_arrow: fn_node.is_arrow_function(ast),
            jumps,
            kids,
            collected: vec![false; kids.len()],
            slots: vec![FREE_SLOT; sites.first_names.len()],
            by_spelling: LookupMap::with_capacity(sites.first_names.len() + 8),
            refs: Vec::new(),
            open_scopes: Vec::new(),
            blocks: vec![(fn_node, BASE, NONE), (body, 0, NONE)],
            remap: Vec::new(),
            jumped: false,
            names: Vec::new(),
            free_blocks: Vec::new(),
            free_sites: Vec::new(),
            lvalue_slot_mask: 0,
        };
        let declared = walk.bind(fn_node, body, sites)?;
        walk.add_sites(sites)?;

        let mut decls: Vec<(NodeId, bool)> = Vec::new();
        let mut flag_sensitive = false;
        if !matches!(env.kind, LeafScreen::FreeReferencesOnly | LeafScreen::None) {
            for (&declaration, refs) in declared.iter().zip(&walk.refs) {
                let is_constant = is_decl_constant(ast, declaration);
                if !leaf_screen::is_refused_in(ast, env, is_constant, refs, &mut flag_sensitive) {
                    return None;
                }
                decls.push((declaration, is_constant));
            }
            let nested: usize = kids.iter().map(|(_, kid)| kid.decls.len()).sum();
            flag_sensitive = flag_sensitive
                || kids.iter().any(|(_, kid)| kid.flag_sensitive)
                || decls.len() + nested > super::clean_subtree::MAX_TRACKED_DECLS;
            if flag_sensitive {
                decls = Vec::new();
            } else {
                decls.reserve_exact(nested);
                for (_, kid) in kids {
                    decls.extend_from_slice(kid.decls);
                }
            }
        }
        let jump_free = !walk.jumped && kids.iter().all(|(_, kid)| kid.jump_free);
        let free = FreeSites {
            first_names: walk.names.into_boxed_slice(),
            blocks: walk.free_blocks.into_boxed_slice(),
            sites: walk.free_sites.into_boxed_slice(),
            absent_names: walk.slots.iter().filter_map(|slot| slot.absent).collect(),
            lvalue_slot_mask: walk.lvalue_slot_mask,
        };
        Some((free, decls.into_boxed_slice(), flag_sensitive, jump_free))
    }

    /// Binds the spellings of the function's own sites, its parameters and the functions declared
    /// in its body; returns the declaring NAME of each declared variable.
    fn bind(
        &mut self,
        fn_node: NodeId,
        body: NodeId,
        sites: &FunctionBodySites,
    ) -> Option<Vec<NodeId>> {
        let ast = self.ast;
        for (slot, name) in sites.first_names.iter().enumerate() {
            let spelling = name.get_string_ref(ast);
            if let Some(implicit) = ImplicitVar::of(spelling) {
                // As in `leaf_screen::screen`.
                if implicit != ImplicitVar::ARGUMENTS || self.is_arrow {
                    return None;
                }
                self.slots[slot].binding = Binding::Param;
            }
            self.by_spelling.insert(spelling, slot as u32);
        }
        let mut param = fn_node.get_second_child(ast)?.get_first_child(ast);
        while let Some(p) = param {
            let spelling = leaf_screen::param_name(ast, p)?.get_string_ref(ast);
            if ImplicitVar::of(spelling).is_some() {
                return None;
            }
            let slot = self.slot_of(spelling);
            if self.slots[slot as usize].binding != Binding::Free {
                return None;
            }
            self.slots[slot as usize].binding = Binding::Param;
            param = p.get_next(ast);
        }
        let mut declared = Vec::new();
        for (k, &(kid, _)) in self.kids.iter().enumerate() {
            if !NodeUtil::is_function_declaration(ast, kid) {
                continue;
            }
            // A function declared in a block is a variable of that block.
            if kid.get_parent(ast) != Some(body) {
                return None;
            }
            let name = kid.get_first_child(ast)?;
            let spelling = name.get_string_ref(ast);
            if ImplicitVar::of(spelling).is_some() {
                return None;
            }
            let slot = self.slot_of(spelling);
            if self.slots[slot as usize].binding != Binding::Free {
                return None;
            }
            self.slots[slot as usize].binding = Binding::Declared(declared.len() as u32, k as u32);
            declared.push(name);
        }
        // The other declarations, as in `leaf_screen::screen`.
        for site in &sites.sites {
            match site.decode() {
                SiteKind::Reference(name, slot) => {
                    let parent = name.get_parent(ast)?.get_token(ast);
                    if !matches!(parent, Token::VAR | Token::LET | Token::CONST) {
                        continue;
                    }
                    let slot = &mut self.slots[slot as usize];
                    match slot.binding {
                        Binding::Free => {
                            slot.binding = Binding::Declared(declared.len() as u32, NONE);
                            if parent != Token::VAR {
                                slot.scope = self.open_scopes.last().copied();
                            }
                            declared.push(name);
                        }
                        // One variable, which both declare.
                        Binding::Declared(_, function) if function != NONE => return None,
                        Binding::Param | Binding::Declared(..) => {}
                    }
                }
                SiteKind::EnterScope(n) => self.open_scopes.push(n),
                SiteKind::ExitScope => {
                    self.open_scopes.pop();
                }
                _ => {}
            }
        }
        debug_assert!(self.open_scopes.is_empty());
        self.refs.resize_with(declared.len(), Vec::new);
        Some(declared)
    }

    fn slot_of(&mut self, spelling: &'a JsString) -> u32 {
        let next = self.slots.len() as u32;
        let slot = *self.by_spelling.entry(spelling).or_insert(next);
        if slot == next {
            self.slots.push(FREE_SLOT);
        }
        slot
    }

    fn add_sites(&mut self, sites: &FunctionBodySites) -> Option<()> {
        let ast = self.ast;
        let mut current = vec![BODY];
        let mut next_kid = 0usize;
        for site in &sites.sites {
            let block = *current.last().expect("the body's block");
            match site.decode() {
                SiteKind::Reference(name, slot) => self.add(name, slot, None, block, true)?,
                SiteKind::EnterBlock(n) => {
                    current.push(self.blocks.len() as u32);
                    self.blocks.push((n, block, NONE));
                }
                SiteKind::ExitBlock(_) => {
                    current.pop();
                }
                SiteKind::EnterScope(n) => self.open_scopes.push(n),
                SiteKind::ExitScope => {
                    self.open_scopes.pop();
                }
                SiteKind::EnterEmptyScope(_, _) | SiteKind::ExitEmptyScope => {}
                SiteKind::Delegate(n) => {
                    let k = next_kid;
                    next_kid += 1;
                    debug_assert_eq!(self.kids[k].0, n);
                    if self.collected[k] {
                        continue;
                    }
                    self.collected[k] = true;
                    let mut block = block;
                    if BasicBlock::is_block_boundary(ast, n, n.get_parent(ast)) {
                        self.blocks.push((n, block, NONE));
                        block = self.blocks.len() as u32 - 1;
                    }
                    if NodeUtil::is_function_declaration(ast, n) {
                        let name = n.get_first_child(ast)?;
                        let slot = self.slot_of(name.get_string_ref(ast));
                        self.add(name, slot, None, block, true)?;
                    }
                    self.add_kid(k, block, true)?;
                }
            }
        }
        Some(())
    }

    /// Adds the free references of nested function `k`, entered in the block `base`: where it
    /// is, or by a jump from anywhere (then not `in_place`).
    fn add_kid(&mut self, k: usize, base: u32, in_place: bool) -> Option<()> {
        let ast = self.ast;
        let free = self.kids[k].1.free;
        for &name in &free.absent_names {
            // It named nothing in this function when the nested one was kept.
            let slot = self.slot_of(name.get_string_ref(ast)) as usize;
            if self.slots[slot].binding != Binding::Free {
                return None;
            }
            self.slots[slot].absent.get_or_insert(name);
        }
        let first_block = self.blocks.len() as u32;
        for &(root, parent) in &free.blocks {
            let parent = if parent == BASE {
                base
            } else {
                first_block + parent
            };
            self.blocks.push((root, parent, NONE));
        }
        let first_slot = self.remap.len();
        for &name in &free.first_names {
            let spelling = name.get_string_ref(ast);
            let slot = self.slot_of(spelling);
            // A traversal found this function clean: the `arguments` in an arrow function is that
            // of the function around it.
            if let Some(implicit) = ImplicitVar::of(spelling) {
                if implicit != ImplicitVar::ARGUMENTS || self.is_arrow {
                    return None;
                }
                self.slots[slot as usize].binding = Binding::Param;
            }
            self.remap.push(slot);
        }
        for &(name, packed, block) in &free.sites {
            let slot = self.remap[first_slot + (packed & !FREE_SITE_LVALUE_BIT) as usize];
            let is_lvalue = (packed & FREE_SITE_LVALUE_BIT) != 0;
            self.add(name, slot, Some(is_lvalue), first_block + block, in_place)?;
        }
        self.remap.truncate(first_slot);
        Some(())
    }

    /// Adds a reference in `block`, and what a jump from it adds. `in_place`: whether the nested
    /// scopes around it are those the walk is in.
    fn add(
        &mut self,
        name: NodeId,
        slot: u32,
        is_lvalue: Option<bool>,
        block: u32,
        in_place: bool,
    ) -> Option<()> {
        let ast = self.ast;
        let Slot {
            binding,
            scope,
            free,
            ..
        } = self.slots[slot as usize];
        match binding {
            Binding::Param => {}
            Binding::Declared(variable, function) => {
                if scope.is_some_and(|scope| !in_place || !self.open_scopes.contains(&scope)) {
                    // Outside the block that declares the variable, the name is another one's.
                    return None;
                }
                // Only a reference of a nested function comes with this known.
                let nested = if is_lvalue.is_some() { NESTED } else { 0 };
                self.refs[variable as usize].push((name, block | nested));
                if self.jumps && function != NONE && !self.collected[function as usize] {
                    self.collected[function as usize] = true;
                    self.jumped = true;
                    let k = function as usize;
                    let fn_name = self.kids[k].0.get_first_child(ast)?;
                    self.refs[variable as usize].push((fn_name, BODY));
                    self.add_kid(k, BODY, false)?;
                }
            }
            Binding::Free => {
                let index = if free == NONE {
                    let index = self.names.len() as u32;
                    if index & FREE_SITE_LVALUE_BIT != 0 {
                        return None;
                    }
                    self.names.push(name);
                    self.slots[slot as usize].free = index;
                    index
                } else {
                    free
                };
                let block = self.free_block(block);
                let packed = if is_lvalue.unwrap_or_else(|| Reference::is_lvalue_node(ast, name)) {
                    self.lvalue_slot_mask |= 1u64 << (index as usize).min(63);
                    index | FREE_SITE_LVALUE_BIT
                } else {
                    index
                };
                self.free_sites.push((name, packed, block));
            }
        }
        Some(())
    }

    /// The index in `free_blocks` of the block `block`, added with those around it if needed.
    fn free_block(&mut self, block: u32) -> u32 {
        let (root, parent, index) = self.blocks[block as usize];
        if index != NONE {
            return index;
        }
        let parent = if parent == BASE {
            BASE
        } else {
            self.free_block(parent)
        };
        let index = self.free_blocks.len() as u32;
        self.free_blocks.push((root, parent));
        self.blocks[block as usize].2 = index;
        index
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abstract_compiler::AbstractCompiler;
    use crate::compiler_options::CompilerOptions;
    use crate::inline_variables::InliningBehavior;
    use crate::source_file::SourceFile;

    /// Screens the function that `source` consists of, with the functions in it.
    fn screen(source: &str, jumps: bool) -> (AbstractCompiler, Option<Screened>) {
        fn post_order(ast: &Ast, n: NodeId, out: &mut Vec<(NodeId, u32)>) -> u32 {
            let inner = n.children(ast).map(|c| post_order(ast, c, out)).sum();
            if n.is_function(ast) {
                out.push((n, inner));
                return 1;
            }
            inner
        }
        let mut compiler = AbstractCompiler::new();
        let file = SourceFile::from_code("input.js", source);
        compiler.init(&[], &[Arc::new(file)], CompilerOptions::new());
        compiler.parse_inputs();
        let script = compiler.get_script_node("input.js").unwrap();
        let mut functions = Vec::new();
        assert_eq!(post_order(&compiler, script, &mut functions), 1);
        SyntacticScopeCache::drain_changes(&mut compiler);
        let ast_analyzer = InliningBehavior::ast_analyzer_without_types(&compiler);
        assert!(ast_analyzer.is_some());
        let mut screened = Vec::new();
        for threads in [1, 3] {
            let outcome = TreeScreener {
                ast: &compiler.ast,
                stamps: &compiler.syntactic_scope_cache,
                bodies: &compiler.function_reference_sites,
                kept: &CleanSubtreeCache::default(),
                env: ScreenEnv {
                    kind: LeafScreen::InlineVariables,
                    normalized: true,
                    ast_analyzer: ast_analyzer.as_ref(),
                },
                jumps,
                delegating: true,
            }
            .run(&Items::of_post_order(&functions, &[]), threads);
            // The sites of every body are collected.
            assert!(outcome.sites.len() <= functions.len());
            let outer = functions.last().unwrap().0;
            let found = outcome.screened.into_iter().find(|(n, _)| *n == outer);
            screened.push(found.expect("the outer function has a result").1);
        }
        let second = screened.pop().unwrap();
        let first = screened.pop().unwrap();
        assert_eq!(
            first.as_ref().map(|s| &s.free),
            second.as_ref().map(|s| &s.free)
        );
        drop(second);
        (compiler, first)
    }

    /// The spellings of the free references in order, a write marked by `=`.
    fn free(source: &str, jumps: bool) -> Option<(String, bool)> {
        let (compiler, screened) = screen(source, jumps);
        let screened = screened?;
        let names: Vec<String> = screened
            .free
            .sites
            .iter()
            .map(|&(name, slot, _)| {
                let spelling = name.get_string_ref(&compiler).to_string_lossy();
                let write = if slot & FREE_SITE_LVALUE_BIT != 0 {
                    "="
                } else {
                    ""
                };
                format!("{spelling}{write}")
            })
            .collect();
        Some((names.join(" "), screened.jump_free))
    }

    fn clean(source: &str) -> bool {
        screen(source, true).1.is_some()
    }

    #[test]
    fn references_of_nested_functions_come_where_the_traversal_adds_them() {
        let source = "function f(p) {
            a(p);
            return function(q) { b(q, p); c = 1; if (d) { e(); } }(g);
        }";
        assert_eq!(free(source, true), Some(("a b c= d e g".into(), true)));
        let (_, screened) = screen(source, true);
        // f, its body, the nested function, its body and the block of the `if`.
        assert_eq!(screened.unwrap().free.blocks.len(), 5);
    }

    #[test]
    fn a_reference_to_a_hoisted_function_jumps_to_it() {
        let source = "function f() {
            a(function() { return h; });
            b(h);
            function h() { c(h); }
        }";
        assert_eq!(free(source, true), Some(("a c b".into(), false)));
        assert_eq!(free(source, false), Some(("a b c".into(), true)));
        // Declared first, it is there when the references come.
        let source = "function f() { function h() { c(h); } a(h); b(h); }";
        assert_eq!(free(source, true), Some(("c a b".into(), true)));
    }

    #[test]
    fn names_are_bound_by_the_functions_between() {
        let source = "function f(p) {
            var x = a(), y = a();
            return [x, function() { return [x, y, p, arguments, z]; }, y];
        }";
        assert_eq!(free(source, true), Some(("a a z".into(), true)));
        // The `arguments` of an arrow function is that of the function around it.
        assert!(!clean(
            "function f(p) { return () => { return arguments; }; }"
        ));
    }

    #[test]
    fn a_block_variable_is_visible_only_in_its_block() {
        assert!(clean(
            "function f() { if (a) { let x = b(); c(() => { x; }, x); } }"
        ));
        // `x` in `h` is a global variable, wherever `h` is entered from.
        assert!(!clean(
            "function f() { function h() { x; } if (a) { let x = b(); c(() => { x; }, x); } h(h); }"
        ));
        assert!(!clean(
            "function f() { if (a) { let x = b(); c(() => { x; }, x, h, h); } function h() { x; } }"
        ));
    }

    #[test]
    fn what_the_walk_does_not_know_is_left_to_the_traversal() {
        for source in [
            "function f() { return [class {}, function() {}]; }",
            "function f() { try { a(); } catch (e) { b(() => {}); } }",
            "function f() { return function g() {}; }",
            "function f() { return function({x}) {}; }",
            "function f() { return function(x = a) {}; }",
            "function f() { if (a) { function g() {} g(g); } }",
            "function f(g) { function g() {} g(g); }",
            "function f() { var g; function g() {} g(g); }",
            // The nested function is not clean.
            "function f() { return function() { var x = 1; return x; }; }",
        ] {
            assert!(!clean(source), "{source}");
        }
        assert!(clean(
            "function f(a = 0, ...b) { return function(x = {}, y = -1) { x; y; a; }; }"
        ));
    }

    #[test]
    fn variables_inline_variables_may_inline_are_left_to_it() {
        // `this` of another function than the one that declares the variable.
        assert!(clean(
            "function f() { var self = this; return function() { return self.x; }; }"
        ));
        assert!(!clean(
            "function f() { var self = this; self.a = self.b; return function() {}; }"
        ));
        // A value read once.
        assert!(!clean("function f() { var x = function() {}; return x; }"));
        assert!(!clean(
            "function f() { var x = a.b; return x + g(() => {}); }"
        ));
        let (_, screened) = screen("function f() { var x = a.b; g(() => {}); return x; }", true);
        assert!(screened.unwrap().flag_sensitive);
        // An alias assigned twice is refused without looking up the aliased variable, even when
        // it names a variable declared outside the function.
        assert!(clean(
            "function f(p) { var x = p; x = a(x, p); return () => { return x; }; }"
        ));
        assert!(!clean(
            "function f(p) { var x = p; a(x, p); return () => { return x; }; }"
        ));
        assert!(clean(
            "function f(p) { var x = q; x = a(x, p); return () => { return x; }; }"
        ));
        assert!(!clean(
            "function f(p) { var x = q; a(x, p); return () => { return x; }; }"
        ));
        // Assigned twice (`x = y` and `x = a(...)`): refused immediately without looking up `y`.
        assert!(clean(
            "function f() { var x; if (a) { let y = b(); x = y; y.c = 1; } else { x = a(() => {}); } return x; }"
        ));
    }

    #[test]
    fn too_many_variables_are_not_kept_but_make_the_answer_depend_on_all_flags() {
        let many: String = (0..40)
            .map(|i| format!("var a{i} = b(), c{i} = b(a{i}, a{i}, c{i}); c{i};"))
            .collect();
        let (_, screened) = screen(&format!("function f() {{ {many} g(() => {{}}); }}"), true);
        let screened = screened.unwrap();
        assert!(screened.flag_sensitive);
        assert!(screened.decls.is_empty());
    }

    #[test]
    fn a_post_order_list_knows_what_is_nested_in_what() {
        let n = NodeId::from_arena_index;
        // 3 holds 0 and 2, which holds 1.
        let items = Items::of_post_order(&[(n(1), 0), (n(2), 0), (n(3), 1), (n(4), 2)], &[n(5)]);
        let parents: Vec<u32> = items.items.iter().map(|item| item.parent).collect();
        assert_eq!(parents, [3, 2, 3, NONE, NONE]);
        let mut items = Items::default();
        let (inner, seen) = items.add_around(n(1), None);
        assert!(!seen);
        let (outer, seen) = items.add_around(n(2), Some(inner));
        assert!(!seen);
        let (other, _) = items.add_around(n(3), None);
        assert_eq!(items.add_around(n(2), Some(other)), (outer, true));
        assert_eq!(items.items[outer as usize].kids, 2);
        assert_eq!(items.items[other as usize].parent, outer);
    }
}
