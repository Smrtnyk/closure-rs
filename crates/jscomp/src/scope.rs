/*
 * Copyright 2004 The Closure Compiler Authors.
 * Copyright 2018 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/AbstractScope.java,
//   src/com/google/javascript/jscomp/AbstractVar.java, src/com/google/javascript/jscomp/Scope.java.

use crate::chunked_vec::ChunkedVec;
use crate::{
    abstract_compiler::AbstractCompiler,
    abstract_scope::{AbstractScope, AbstractScopeData, ImplicitVar},
    abstract_var::AbstractVarData,
    compiler_input::CompilerInput,
    var::VarId,
};
use closure_jstype::{
    JSTypeRegistry, TypeId, static_typed_ref::StaticTypedRef, static_typed_scope::StaticTypedScope,
    static_typed_slot::StaticTypedSlot,
};
use closure_rhino::{check_argument, check_state, js_string::JsString, node::NodeId};
use closure_rhino::{jsdoc_info::JSDocInfo, node::Ast, static_source_file::StaticSourceFile};
use std::{
    num::NonZeroU32,
    sync::{Arc, OnceLock, PoisonError, RwLock, Weak},
};

/// Rust-only (performance divergence): a variable-name argument that scope lookups read by
/// reference. A `&JsString` is passed through without the clone (two atomic reference-count
/// operations) that `impl Into<JsString>` costs; `&str` and `String` are converted as before.
pub trait NameArg {
    fn with_name<R>(self, f: impl FnOnce(&JsString) -> R) -> R;
}
impl NameArg for &JsString {
    fn with_name<R>(self, f: impl FnOnce(&JsString) -> R) -> R {
        f(self)
    }
}
impl NameArg for &&JsString {
    fn with_name<R>(self, f: impl FnOnce(&JsString) -> R) -> R {
        f(self)
    }
}
impl NameArg for JsString {
    fn with_name<R>(self, f: impl FnOnce(&JsString) -> R) -> R {
        f(&self)
    }
}
impl NameArg for &str {
    fn with_name<R>(self, f: impl FnOnce(&JsString) -> R) -> R {
        f(&JsString::from(self))
    }
}
impl NameArg for String {
    fn with_name<R>(self, f: impl FnOnce(&JsString) -> R) -> R {
        f(&JsString::from(self))
    }
}
impl NameArg for &String {
    fn with_name<R>(self, f: impl FnOnce(&JsString) -> R) -> R {
        f(&JsString::from(self.as_str()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ScopeId(pub(crate) NonZeroU32);

pub type Scope = ScopeId;

#[derive(Debug)]
pub(crate) struct ScopeData {
    pub(crate) abstract_scope: AbstractScopeData<VarId>,
    pub(crate) parent: Option<ScopeId>,
    /// Rust-only: the canonical closure-jstype view (Java passes the Scope itself as a
    /// StaticScope), created on first use; see `ScopeView`.
    pub(crate) view: OnceLock<&'static Arc<ScopeView>>,
}

/// Rust-only owner for Java scope and variable object identities; slots are never removed.
/// The compiler owns it (`Compiler::scope_arena`) and reads it without a lock. The canonical
/// closure-jstype views read it only while `with_static_scope` lends it to them through
/// `Compiler::scope_arena_loan` (performance divergence, see `ScopeArenaLoan`).
#[derive(Debug, Default)]
pub struct ScopeArena {
    pub(crate) scopes: ChunkedVec<ScopeData>,
    pub(crate) vars: ChunkedVec<AbstractVarData<ScopeId>>,
    /// Rust-only: the canonical view of each var (parallel to `vars`); see `VarView`.
    pub(crate) var_views: ChunkedVec<OnceLock<&'static VarView>>,
}

/// Rust-only, not in Java (performance divergence): the fields of scopes that never change after
/// construction (Java `final` fields: `getRootNode`, `getParent`, `getDepth`) in a dense array,
/// with the scope cache's `kept` mark and the declared-name bits. Index-aligned with
/// `ScopeArena::scopes`.
#[derive(Debug, Default)]
pub(crate) struct ScopeMirror {
    pub(crate) scopes: Vec<ScopeMeta>,
}

/// Rust-only (performance divergence): the slot through which the compiler lends its
/// `ScopeArena` to the closure-jstype views (`ScopeView`, `VarView`) for the duration of one
/// registry call (`with_static_scope`); empty otherwise. Java's registry reads the Scope object
/// itself. The compiler keeps the arena in a plain field, so the scope and var lookups of every pass
/// take no lock; only the views, which closure-jstype calls without the compiler, go through this
/// lock.
pub(crate) type ScopeArenaLoan = Arc<RwLock<Option<ScopeArena>>>;

enum LookupName<'a> {
    Node(NodeId),
    Spelling(&'a JsString),
}

/// Recent ordinary name resolutions. Each slot checks the first scope that could declare
/// the name and its full spelling, including when the cached result is an absent binding.
///
/// Rust-only (performance divergence): hit entries are stored in a compact 16-byte `Copy` table
/// (2048 slots = 32 KB, L1-resident) with zero `JsString` cloning or refcount traffic — verifying
/// the spelling directly against `ScopeArena::vars[var].name` — while unresolved (`None`) lookups
/// use a 128-slot side table allocated lazily with a `u32` hash guard. Entries are invalidated
/// only when a mutated or reparented scope was actually visited in the current generation
/// (`ScopeMeta::lookup_gen`), so reparenting unvisited reused scopes in
/// `SyntacticScopeCache::reuse` preserves cached hits.
const SCOPE_LOOKUP_CACHE_SIZE: usize = 2048;
const SCOPE_MISS_CACHE_SIZE: usize = 128;

const fn java_hash_ascii(bytes: &[u8]) -> u32 {
    let mut h = 0u32;
    let mut i = 0;
    while i < bytes.len() {
        h = h.wrapping_mul(31).wrapping_add(bytes[i] as u32);
        i += 1;
    }
    h
}

const HASH_ARGUMENTS: u32 = java_hash_ascii(b"arguments");
const HASH_THIS: u32 = java_hash_ascii(b"this");
const HASH_SUPER: u32 = java_hash_ascii(b"super");
const HASH_EXPORTS: u32 = java_hash_ascii(b"exports");

#[derive(Debug)]
pub(crate) struct ScopeLookupCache {
    hits: Vec<CachedHit>,
    misses: Vec<Option<CachedMiss>>,
    generation: u16,
}

#[derive(Debug, Clone, Copy, Default)]
struct CachedHit {
    scope: Option<ScopeId>,
    var: Option<VarId>,
    hash: u32,
    generation: u16,
}

#[derive(Debug)]
struct CachedMiss {
    scope: ScopeId,
    name: JsString,
    hash: u32,
    generation: u16,
}

impl Default for ScopeLookupCache {
    fn default() -> Self {
        Self {
            hits: Vec::new(),
            misses: Vec::new(),
            generation: 1,
        }
    }
}

impl ScopeLookupCache {
    #[inline]
    pub(crate) fn generation(&self) -> u16 {
        self.generation
    }

    #[inline]
    fn invalidate_scope(compiler: &mut AbstractCompiler, scope: ScopeId) {
        let generation = compiler.scope_lookups.generation;
        if compiler.scope_mirror.scopes[scope.index()].lookup_gen == generation {
            Self::bump_generation(compiler);
        }
    }

    #[cold]
    #[inline(never)]
    fn bump_generation(compiler: &mut AbstractCompiler) {
        let next = compiler.scope_lookups.generation.wrapping_add(1);
        if next == 0 {
            compiler.scope_lookups.generation = 1;
            compiler.scope_lookups.hits.fill(CachedHit::default());
            compiler.scope_lookups.misses.fill_with(|| None);
            for meta in &mut compiler.scope_mirror.scopes {
                meta.lookup_gen = 0;
            }
        } else {
            compiler.scope_lookups.generation = next;
        }
    }
}

/// Rust-only (performance divergence): a var of a global scope as a scan now makes it, for
/// `ScopeId::rebuild_vars_as_rescanned`.
pub(crate) enum RescannedVar {
    /// The var at this position of the scope now.
    Kept(usize),
    /// A new var for this name node, with the input of its script.
    New {
        name_node: NodeId,
        input: Option<CompilerInput>,
    },
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ScopeMeta {
    pub(crate) root_node: NodeId,
    pub(crate) parent: Option<ScopeId>,
    pub(crate) depth: i32,
    /// Rust-only: kept for reuse by the `SyntacticScopeCache`.
    pub(crate) kept: bool,
    /// Rust-only (performance divergence): last `ScopeLookupCache::generation` in which a cached
    /// lookup walked through this scope; 0 means none. Fits in the existing padding after `kept`.
    pub(crate) lookup_gen: u16,
    /// Each explicit declaration sets the bit selected by its Java string hash. A clear
    /// bit rules out the spelling. Unrestricted mutable access sets every bit.
    pub(crate) name_bits: u64,
}

impl ScopeArena {
    /// Rust-only: the compiler's (empty) loan slot.
    pub(crate) fn new_loan() -> ScopeArenaLoan {
        Arc::new(RwLock::new(None))
    }

    #[inline]
    pub(crate) fn read(compiler: &AbstractCompiler) -> &ScopeArena {
        &compiler.scope_arena
    }

    #[inline]
    pub(crate) fn write(compiler: &mut AbstractCompiler) -> &mut ScopeArena {
        &mut compiler.scope_arena
    }
}

impl ScopeId {
    // port: Scope#createGlobalScope
    pub fn create_global_scope(compiler: &mut AbstractCompiler, root_node: NodeId) -> Self {
        Self::new(compiler, root_node)
    }

    // port: Scope#createChildScope
    pub fn create_child_scope(
        compiler: &mut AbstractCompiler,
        parent: Self,
        root_node: NodeId,
    ) -> Self {
        Self::new_with_parent(compiler, parent, root_node)
    }

    // port: Scope#Scope(Scope, Node)
    fn new_with_parent(compiler: &mut AbstractCompiler, parent: Self, root_node: NodeId) -> Self {
        // Rust-only: the parent and depth are stored with the new slot (one lock); Java assigns
        // the fields after checkChildScope, which only reads the root nodes.
        let depth = parent.get_depth(compiler).wrapping_add(1);
        let scope = Self::allocate(compiler, root_node, Some(parent), depth);
        scope.check_child_scope(compiler, parent);
        scope
    }

    // port: Scope#Scope(Node)
    fn new(compiler: &mut AbstractCompiler, root_node: NodeId) -> Self {
        let scope = Self::allocate(compiler, root_node, None, 0);
        scope.check_root_scope(compiler);
        scope
    }

    /// Rust-only (performance divergence): 2-bit Bloom mask derived from the cached string key,
    /// cutting false-positive `VarMap::get` probes on small local scopes with zero extra memory.
    #[inline(always)]
    pub(crate) fn name_mask_for_hash(hash: u32) -> u64 {
        let b1 = 1u64 << (hash & 63);
        let b2 = 1u64 << ((hash.wrapping_mul(0x9e37_79b1) >> 26) & 63);
        b1 | b2
    }

    #[inline(always)]
    fn name_bit(name: &JsString) -> u64 {
        Self::name_mask_for_hash(name.hash_bits_u32())
    }

    /// Rust-only (performance divergence): fast explicit-declaration presence check for
    /// non-implicit names via the 2-bit Bloom mask in `ScopeMirror`.
    #[inline(always)]
    pub(crate) fn may_declare_explicit_hash(self, compiler: &AbstractCompiler, hash: u32) -> bool {
        let mask = Self::name_mask_for_hash(hash);
        (compiler.scope_mirror.scopes[self.index()].name_bits & mask) == mask
    }

    /// Resolve a NAME or IMPORT_STAR node in this scope. Repeated ordinary lookups
    /// reuse their result. Implicit names consult the current AST and can create a slot.
    pub fn get_var_of_node(self, compiler: &mut AbstractCompiler, n: NodeId) -> Option<VarId> {
        self.resolve_name(compiler, LookupName::Node(n))
    }

    fn resolve_name(
        self,
        compiler: &mut AbstractCompiler,
        source: LookupName<'_>,
    ) -> Option<VarId> {
        let name = match source {
            LookupName::Node(node) => node.get_string_ref(&compiler.ast),
            LookupName::Spelling(name) => name,
        };
        let hash = name.hash_bits_u32();
        if matches!(hash, HASH_ARGUMENTS | HASH_THIS | HASH_SUPER | HASH_EXPORTS)
            && ImplicitVar::of(name).is_some()
        {
            let name = name.clone();
            return crate::abstract_scope::abstract_scope_get_var(self, compiler, &name);
        }
        let mask = Self::name_mask_for_hash(hash);
        // Sibling scopes that cannot declare this spelling share the same lookup.
        let mut start = self;
        let mirror = compiler.scope_mirror.scopes.as_slice();
        loop {
            let meta = &mirror[start.index()];
            if (meta.name_bits & mask) == mask {
                break;
            }
            start = meta.parent?;
        }
        let generation = compiler.scope_lookups.generation;
        let mix =
            (hash as usize).wrapping_mul(0x9e37_79b1) ^ start.index().wrapping_mul(0x045d_9f3b);
        let hit_index = mix & (SCOPE_LOOKUP_CACHE_SIZE - 1);
        if let Some(entry) = compiler.scope_lookups.hits.get(hit_index)
            && entry.generation == generation
            && entry.scope == Some(start)
            && entry.hash == hash
            && let Some(var) = entry.var
            && compiler.scope_arena.vars[var.index()].name == *name
        {
            return Some(var);
        }
        let miss_index = mix & (SCOPE_MISS_CACHE_SIZE - 1);
        if let Some(entry) = compiler
            .scope_lookups
            .misses
            .get(miss_index)
            .and_then(Option::as_ref)
            && entry.generation == generation
            && entry.hash == hash
            && entry.scope == start
            && entry.name == *name
        {
            return None;
        }
        // Walk from `start` up the parent chain with disjoint borrows (zero `JsString` cloning),
        // marking each visited scope with `generation` so any subsequent mutation or reparenting
        // of a scope that contributed to this cached answer invalidates `scope_lookups`.
        let arena = &compiler.scope_arena;
        let mirror = compiler.scope_mirror.scopes.as_mut_slice();
        let mut current = start;
        let var = loop {
            let idx = current.index();
            let meta = &mut mirror[idx];
            if meta.lookup_gen != generation {
                meta.lookup_gen = generation;
            }
            if (meta.name_bits & mask) == mask
                && let Some(&var) = arena.scopes[idx].abstract_scope.vars.get(name)
            {
                break Some(var);
            }
            let Some(parent) = meta.parent else {
                break None;
            };
            current = parent;
        };
        let cache = &mut compiler.scope_lookups;
        if let Some(var) = var {
            if cache.hits.is_empty() {
                cache
                    .hits
                    .resize(SCOPE_LOOKUP_CACHE_SIZE, CachedHit::default());
            }
            cache.hits[hit_index] = CachedHit {
                scope: Some(start),
                var: Some(var),
                hash,
                generation,
            };
        } else {
            if cache.misses.is_empty() {
                cache.misses.resize_with(SCOPE_MISS_CACHE_SIZE, || None);
            }
            cache.misses[miss_index] = Some(CachedMiss {
                scope: start,
                name: name.clone(),
                hash,
                generation,
            });
        }
        var
    }

    // port: Scope#untyped
    #[inline]
    pub fn untyped(self, _compiler: &AbstractCompiler) -> Self {
        self
    }

    // port: Scope#getDepth
    #[inline]
    pub fn get_depth(self, compiler: &AbstractCompiler) -> i32 {
        compiler.scope_mirror.scopes[self.index()].depth
    }

    // port: Scope#getParent
    #[inline]
    pub fn get_parent(self, compiler: &AbstractCompiler) -> Option<Self> {
        compiler.scope_mirror.scopes[self.index()].parent
    }

    /// Rust-only (performance divergence): fast declaration entry point for
    /// `SyntacticScopeCreator::ScopeScanner::declare_var` when `name` is non-empty, not an
    /// implicit var, absent from `self`, and shadowing has already been verified.
    #[inline]
    pub(crate) fn declare_from_scanner(
        self,
        compiler: &mut AbstractCompiler,
        name: JsString,
        name_hash: u32,
        name_node: NodeId,
        input: Option<CompilerInput>,
    ) -> VarId {
        check_argument!(!name.is_empty());
        let idx = self.index();
        let meta = compiler.scope_mirror.scopes[idx];
        if meta.kept || meta.lookup_gen == compiler.scope_lookups.generation {
            self.note_mutation(compiler);
        }
        compiler.scope_mirror.scopes[idx].name_bits |= Self::name_mask_for_hash(name_hash);
        VarId::check_name_node(compiler, Some(name_node));
        let index = i32::try_from(
            ScopeArena::read(compiler).scopes[idx]
                .abstract_scope
                .vars
                .len(),
        )
        .unwrap();
        let data = crate::abstract_var::AbstractVarData::new(
            compiler,
            name.clone(),
            Some(name_node),
            Some(self),
            index,
            input,
            None,
        );
        let arena = ScopeArena::write(compiler);
        let var = VarId::push(arena, data);
        arena.scopes[idx].abstract_scope.vars.insert(name, var);
        var
    }

    // port: Scope#declare
    pub fn declare(
        self,
        compiler: &mut AbstractCompiler,
        name: impl Into<JsString>,
        name_node: impl Into<Option<NodeId>>,
        input: Option<CompilerInput>,
    ) -> VarId {
        let name = name.into();
        check_argument!(!name.is_empty());
        self.note_mutation(compiler);
        compiler.scope_mirror.scopes[self.index()].name_bits |= Self::name_bit(&name);
        if ImplicitVar::of(&name).is_none() {
            // Rust-only fast path (performance divergence): with no implicit slot for `name`,
            // getOwnSlot, hasOwnSlot and canDeclare only read declared vars, so the checks, the new
            // Var and its declaration read the arena directly.
            let name_node = name_node.into();
            VarId::check_name_node(compiler, name_node);
            let parent = self
                .is_function_block_scope(compiler)
                .then(|| self.get_parent(compiler))
                .flatten();
            let arena = ScopeArena::read(compiler);
            let vars = &arena.scopes[self.index()].abstract_scope.vars;
            check_state!(!vars.contains_key(&name));
            let index = i32::try_from(vars.len()).unwrap();
            // canDeclare: only a function block scope can refuse, when its parent has the name.
            let parent_declares = parent.is_some_and(|parent| {
                arena.scopes[parent.index()]
                    .abstract_scope
                    .vars
                    .contains_key(&name)
            });
            let data = crate::abstract_var::AbstractVarData::new(
                compiler,
                name.clone(),
                name_node,
                Some(self),
                index,
                input,
                None,
            );
            let arena = ScopeArena::write(compiler);
            let var = VarId::push(arena, data);
            if parent_declares {
                self.declare_internal(compiler, name, var);
            } else {
                arena.scopes[self.index()]
                    .abstract_scope
                    .vars
                    .insert(name, var);
            }
            return var;
        }
        check_state!(self.get_own_slot(compiler, &name).is_none());
        let index = self.get_var_count(compiler);
        let var = VarId::new(compiler, &name, name_node.into(), self, index, input, None);
        self.declare_internal(compiler, name, var);
        var
    }

    // port: Scope#declareImplicitGoogNamespaceIfAbsent
    pub fn declare_implicit_goog_namespace_if_absent(
        self,
        compiler: &mut AbstractCompiler,
        name: impl Into<JsString>,
        definition: NodeId,
    ) -> VarId {
        let name = name.into();
        check_argument!(!name.is_empty());
        self.note_mutation(compiler);
        check_state!(
            self.is_global(compiler),
            "Cannot declare implicit goog namespace in local scope %s",
            self.to_string(compiler)
        );
        match self.get_own_slot(compiler, &name) {
            None => {
                let var = VarId::create_implicit_goog_namespace(compiler, &name, self, definition);
                self.declare_internal(compiler, name, var);
                var
            }
            Some(var) => {
                if var.is_implicit_goog_namespace(compiler) {
                    var.add_implicit_goog_namespace_definition(compiler, definition);
                }
                var
            }
        }
    }

    // port: Scope#makeImplicitVar
    pub fn make_implicit_var(self, compiler: &mut AbstractCompiler, var: ImplicitVar) -> VarId {
        VarId::new(compiler, var.js_name(), None, self, -1, None, None)
    }

    // Rust-only allocation separates arena identity from the common Java constructor data.
    fn allocate(
        compiler: &mut AbstractCompiler,
        root_node: NodeId,
        parent: Option<ScopeId>,
        depth: i32,
    ) -> Self {
        let arena = ScopeArena::write(compiler);
        let scope = Self(NonZeroU32::new(u32::try_from(arena.scopes.len() + 1).unwrap()).unwrap());
        arena.scopes.push(ScopeData {
            abstract_scope: AbstractScopeData::new(root_node),
            parent,
            view: OnceLock::new(),
        });
        compiler.scope_mirror.scopes.push(ScopeMeta {
            root_node,
            parent,
            depth,
            kept: false,
            lookup_gen: 0,
            name_bits: 0,
        });
        scope
    }

    pub(crate) fn index(self) -> usize {
        self.0.get() as usize - 1
    }

    /// Rust-only (performance divergence): moves a scope that the `SyntacticScopeCache` hands out
    /// again under a new parent (the parent's scope was scanned anew or lies at another depth),
    /// at the depth below it.
    pub(crate) fn set_parent(self, compiler: &mut AbstractCompiler, parent: ScopeId) {
        ScopeLookupCache::invalidate_scope(compiler, self);
        let depth = parent.get_depth(compiler).wrapping_add(1);
        ScopeArena::write(compiler).scopes[self.index()].parent = Some(parent);
        let meta = &mut compiler.scope_mirror.scopes[self.index()];
        meta.parent = Some(parent);
        meta.depth = depth;
    }

    /// Rust-only (performance divergence): puts a scope that the `SyntacticScopeCache` hands out
    /// again at the depth below its parent, which was moved to another depth. Name lookups do not
    /// read depths, so their cache stays valid.
    pub(crate) fn set_depth_below_parent(self, compiler: &mut AbstractCompiler) {
        let parent = self.get_parent(compiler).unwrap();
        let depth = parent.get_depth(compiler).wrapping_add(1);
        compiler.scope_mirror.scopes[self.index()].depth = depth;
    }

    /// Rust-only (performance divergence): removes `removed` from this kept global scope, as a
    /// scan of the code without their declarations would not make them, and numbers the vars
    /// after them as that scan would (`SyntacticScopeCache::reuse_global_after_removals`). The
    /// scope stays kept: this is not a pass declaring or undeclaring a name.
    pub(crate) fn remove_vars_as_rescanned(
        self,
        compiler: &mut AbstractCompiler,
        removed: &closure_rhino::fast_hash::IndexSet<VarId>,
    ) {
        ScopeLookupCache::invalidate_scope(compiler, self);
        let arena = ScopeArena::write(compiler);
        let vars = &mut arena.scopes[self.index()].abstract_scope.vars;
        vars.retain(|_, var| !removed.contains(var));
        let kept: Vec<VarId> = vars.values().copied().collect();
        for (index, var) in kept.into_iter().enumerate() {
            arena.vars[var.index()].index = i32::try_from(index).unwrap();
        }
    }

    /// Rust-only (performance divergence): gives this kept global scope the vars `order` lists, in
    /// that order and numbered by it, as a scan of its code now makes them
    /// (`SyntacticScopeCache::reuse_global_merged`): a var of the scope (by its position now), or a
    /// new var for a name node with the input of its script. The name bits of the new names are
    /// added. The scope stays kept: this is not a pass declaring or undeclaring a name.
    pub(crate) fn rebuild_vars_as_rescanned(
        self,
        compiler: &mut AbstractCompiler,
        order: &[RescannedVar],
    ) {
        /// The most new vars put in place one by one (each moves the vars after it).
        const MAX_INSERTS: usize = 32;
        ScopeLookupCache::invalidate_scope(compiler, self);
        let old_len = self.get_var_count(compiler) as usize;
        let mut kept_in_order = true;
        let mut previous = None;
        let mut new_vars = 0;
        // The first position whose var is not the var at that position now.
        let mut first_moved = order.len();
        for (position, var) in order.iter().enumerate() {
            match *var {
                RescannedVar::Kept(index) => {
                    if previous.is_some_and(|previous| previous >= index) {
                        kept_in_order = false;
                    }
                    previous = Some(index);
                    if index != position {
                        first_moved = first_moved.min(position);
                    }
                }
                RescannedVar::New { .. } => {
                    new_vars += 1;
                    first_moved = first_moved.min(position);
                }
            }
        }
        if order.len() != old_len {
            first_moved = first_moved.min(order.len().min(old_len));
        }
        let mut name_bits = 0u64;
        let mut new_var = |compiler: &mut AbstractCompiler,
                           position: usize,
                           name_node: NodeId,
                           input: &Option<CompilerInput>| {
            VarId::check_name_node(compiler, Some(name_node));
            let name = name_node.get_string(compiler);
            name_bits |= Self::name_bit(&name);
            let data = crate::abstract_var::AbstractVarData::new(
                compiler,
                name.clone(),
                Some(name_node),
                Some(self),
                i32::try_from(position).unwrap(),
                input.clone(),
                None,
            );
            (name, VarId::push(ScopeArena::write(compiler), data))
        };
        if kept_in_order && new_vars <= MAX_INSERTS {
            // The vars left keep their order: drop the others, put the new ones in place and
            // number the vars from the first one that moved.
            if order.len() - new_vars != old_len {
                let mut keep = vec![false; old_len];
                for var in order {
                    if let RescannedVar::Kept(index) = *var {
                        keep[index] = true;
                    }
                }
                let vars = &mut ScopeArena::write(compiler).scopes[self.index()]
                    .abstract_scope
                    .vars;
                let mut position = 0;
                vars.retain(|_, _| {
                    position += 1;
                    keep[position - 1]
                });
            }
            for (position, var) in order.iter().enumerate().skip(first_moved) {
                if let RescannedVar::New { name_node, input } = var {
                    let (name, var) = new_var(compiler, position, *name_node, input);
                    ScopeArena::write(compiler).scopes[self.index()]
                        .abstract_scope
                        .vars
                        .shift_insert(position, name, var);
                }
            }
            let arena = ScopeArena::write(compiler);
            let vars: Vec<VarId> = arena.scopes[self.index()]
                .abstract_scope
                .vars
                .values()
                .skip(first_moved)
                .copied()
                .collect();
            for (offset, var) in vars.into_iter().enumerate() {
                arena.vars[var.index()].index = i32::try_from(first_moved + offset).unwrap();
            }
            compiler.scope_mirror.scopes[self.index()].name_bits |= name_bits;
            return;
        }
        let mut entries: Vec<(JsString, VarId)> = Vec::with_capacity(order.len());
        for (position, var) in order.iter().enumerate() {
            match var {
                RescannedVar::Kept(old) => {
                    let arena = ScopeArena::write(compiler);
                    let (name, var) = arena.scopes[self.index()]
                        .abstract_scope
                        .vars
                        .get_index(*old)
                        .map(|(name, var)| (name.clone(), *var))
                        .unwrap();
                    arena.vars[var.index()].index = i32::try_from(position).unwrap();
                    entries.push((name, var));
                }
                RescannedVar::New { name_node, input } => {
                    entries.push(new_var(compiler, position, *name_node, input));
                }
            }
        }
        compiler.scope_mirror.scopes[self.index()].name_bits |= name_bits;
        ScopeArena::write(compiler).scopes[self.index()]
            .abstract_scope
            .vars = crate::var_map::VarMap::from_ordered(entries);
    }

    /// Rust-only (performance divergence): whether every name declared here is still the name of
    /// its declaring NAME node, and that node is still in the tree. The name of a function belongs
    /// to the function's change scope, not to the scope that declares it, so the
    /// `SyntacticScopeCache` checks it before handing out again a scope that declares a function.
    pub(crate) fn declared_names_unchanged(self, compiler: &AbstractCompiler) -> bool {
        self.declared_names_unchanged_except(compiler, &Default::default())
    }

    /// `declared_names_unchanged` for the vars not in `except`.
    pub(crate) fn declared_names_unchanged_except(
        self,
        compiler: &AbstractCompiler,
        except: &closure_rhino::fast_hash::IndexSet<VarId>,
    ) -> bool {
        let arena = ScopeArena::read(compiler);
        arena.scopes[self.index()]
            .abstract_scope
            .vars
            .iter()
            .filter(|(_, var)| !except.contains(*var))
            .all(|(name, var)| match arena.vars[var.index()].name_node {
                Some(node) if node.is_name(compiler) || node.is_import_star(compiler) => {
                    node.get_parent(compiler).is_some() && node.get_string_ref(compiler) == name
                }
                _ => true,
            })
    }

    /// Rust-only (performance divergence): how many of the first vars of this scope have a name
    /// node for which `holds`, which is true for no var after one for which it is false.
    pub(crate) fn count_first_vars(
        self,
        compiler: &AbstractCompiler,
        holds: impl Fn(Option<NodeId>) -> bool,
    ) -> usize {
        let arena = ScopeArena::read(compiler);
        let vars = &arena.scopes[self.index()].abstract_scope.vars;
        let (mut from, mut to) = (0, vars.len());
        while from < to {
            let middle = from.midpoint(to);
            let (_, var) = vars.get_index(middle).unwrap();
            if holds(arena.vars[var.index()].name_node) {
                from = middle + 1;
            } else {
                to = middle;
            }
        }
        from
    }

    /// Rust-only (performance divergence): a new global scope for `root_node` with copies of the
    /// first `count` vars of this global scope, as a new scan of the code that declares them makes
    /// it (`SyntacticScopeCache::copy_handed_out_global`, `copy_first_scripts_of_parent`).
    pub(crate) fn copy_as_rescanned(
        self,
        compiler: &mut AbstractCompiler,
        root_node: NodeId,
        count: usize,
    ) -> Self {
        let copy = Self::create_global_scope(compiler, root_node);
        compiler.scope_mirror.scopes[copy.index()].name_bits =
            compiler.scope_mirror.scopes[self.index()].name_bits;
        let arena = ScopeArena::write(compiler);
        let all = &arena.scopes[self.index()].abstract_scope.vars;
        let mut vars = if count == all.len() {
            all.clone()
        } else {
            crate::var_map::VarMap::from_ordered(
                all.iter()
                    .take(count)
                    .map(|(name, var)| (name.clone(), *var))
                    .collect(),
            )
        };
        vars.for_each_value_mut(|var| {
            let of = &arena.vars[var.index()];
            let data = crate::abstract_var::AbstractVarData {
                name: of.name.clone(),
                name_node: of.name_node,
                implicit_goog_namespace_strength: of.implicit_goog_namespace_strength,
                input: of.input.clone(),
                index: of.index,
                scope: Some(copy),
            };
            *var = VarId::push(arena, data);
        });
        arena.scopes[copy.index()].abstract_scope.vars = vars;
        copy
    }

    /// Rust-only (performance divergence): marks whether the `SyntacticScopeCache` keeps this
    /// scope.
    pub(crate) fn set_kept(self, compiler: &mut AbstractCompiler, kept: bool) {
        compiler.scope_mirror.scopes[self.index()].kept = kept;
    }

    /// Rust-only (performance divergence): copies all declared global variable names (and any
    /// weak implicit `goog` namespace names) for read-only parallel `VarCheck` validity scans.
    pub(crate) fn collect_global_var_names(
        self,
        compiler: &AbstractCompiler,
    ) -> (
        closure_rhino::fast_hash::IndexSet<JsString>,
        closure_rhino::fast_hash::IndexSet<JsString>,
    ) {
        use closure_rhino::static_source_file::SourceKind;
        let entries: Vec<(JsString, VarId)> = {
            let arena = ScopeArena::read(compiler);
            let vars = &arena.scopes[self.index()].abstract_scope.vars;
            vars.iter()
                .map(|(name, &var)| (name.clone(), var))
                .collect()
        };
        let mut names = closure_rhino::fast_hash::IndexSet::default();
        names.reserve(entries.len());
        let mut weak_implicit_goog = closure_rhino::fast_hash::IndexSet::default();
        for (name, var) in entries {
            if var.is_implicit_goog_namespace(compiler)
                && var.get_implicit_goog_namespace_strength(compiler) == SourceKind::WEAK
            {
                weak_implicit_goog.insert(name.clone());
            }
            names.insert(name);
        }
        (names, weak_implicit_goog)
    }

    /// Rust-only (performance divergence): collects names of all hoisted function declarations
    /// declared directly in this scope (used by `ReferenceCollector`'s global function skip path).
    pub(crate) fn collect_hoisted_function_names(
        self,
        compiler: &AbstractCompiler,
    ) -> closure_rhino::fast_hash::IndexSet<JsString> {
        let arena = ScopeArena::read(compiler);
        let vars = &arena.scopes[self.index()].abstract_scope.vars;
        let mut names = closure_rhino::fast_hash::IndexSet::default();
        for (name, &var) in vars.iter() {
            if let Some(parent) = arena.vars[var.index()]
                .name_node
                .and_then(|node| node.get_parent(compiler))
                && crate::node_util::NodeUtil::is_hoisted_function_declaration(compiler, parent)
            {
                names.insert(name.clone());
            }
        }
        names
    }
}

impl AbstractScope for ScopeId {
    type Var = VarId;

    type DataRef<'a> = &'a AbstractScopeData<VarId>;
    type DataMut<'a> = &'a mut AbstractScopeData<VarId>;

    #[inline]
    fn scope_data(self, compiler: &AbstractCompiler) -> Self::DataRef<'_> {
        &ScopeArena::read(compiler).scopes[self.index()].abstract_scope
    }

    fn scope_data_mut(self, compiler: &mut AbstractCompiler) -> Self::DataMut<'_> {
        ScopeLookupCache::invalidate_scope(compiler, self);
        compiler.scope_mirror.scopes[self.index()].name_bits = u64::MAX;
        &mut ScopeArena::write(compiler).scopes[self.index()].abstract_scope
    }

    // port: AbstractScope#getRootNode
    #[inline]
    fn get_root_node(self, compiler: &AbstractCompiler) -> NodeId {
        compiler.scope_mirror.scopes[self.index()].root_node
    }

    // port: AbstractScope#contains
    // Rust-only (performance divergence): walks the compact `scope_mirror` with early depth cutoff.
    fn contains(self, compiler: &AbstractCompiler, other: Self) -> bool {
        if self == other {
            return true;
        }
        let scopes = &compiler.scope_mirror.scopes;
        let self_depth = scopes[self.index()].depth;
        let mut s = Some(other);
        while let Some(current) = s {
            if current == self {
                return true;
            }
            let meta = scopes[current.index()];
            if meta.depth <= self_depth {
                return false;
            }
            s = meta.parent;
        }
        false
    }

    // port: AbstractScope#getVar
    fn get_var(self, compiler: &mut AbstractCompiler, name: &JsString) -> Option<VarId> {
        self.resolve_name(compiler, LookupName::Spelling(name))
    }

    #[inline]
    fn get_depth(self, compiler: &AbstractCompiler) -> i32 {
        ScopeId::get_depth(self, compiler)
    }
    #[inline]
    fn get_parent(self, compiler: &AbstractCompiler) -> Option<Self> {
        ScopeId::get_parent(self, compiler)
    }
    #[inline]
    fn untyped(self, compiler: &AbstractCompiler) -> Self {
        ScopeId::untyped(self, compiler)
    }
    fn make_implicit_var(self, compiler: &mut AbstractCompiler, var: ImplicitVar) -> Option<VarId> {
        Some(ScopeId::make_implicit_var(self, compiler, var))
    }

    /// Rust-only (performance divergence): a pass declaring or undeclaring a name in a scope that
    /// the `SyntacticScopeCache` keeps makes it unfit for reuse.
    fn note_mutation(self, compiler: &mut AbstractCompiler) {
        ScopeLookupCache::invalidate_scope(compiler, self);
        let meta = compiler.scope_mirror.scopes[self.index()];
        if meta.kept {
            crate::syntactic_scope_cache::SyntacticScopeCache::evict(
                compiler,
                meta.root_node,
                self,
            );
        }
    }
}

// Rust-only inherent forwarding keeps arena-handle methods usable without importing the trait;
// every common Java body occurs once in AbstractScope.
macro_rules! scope_reader {
    ($name:ident, $result:ty) => {
        #[inline]
        pub fn $name(self, compiler: &AbstractCompiler) -> $result {
            <Self as AbstractScope>::$name(self, compiler)
        }
    };
}
macro_rules! scope_name_reader {
    ($name:ident, $result:ty) => {
        pub fn $name(self, compiler: &AbstractCompiler, name: impl NameArg) -> $result {
            name.with_name(|name| <Self as AbstractScope>::$name(self, compiler, name))
        }
    };
}
macro_rules! scope_name_mutator {
    ($name:ident, $result:ty) => {
        pub fn $name(self, compiler: &mut AbstractCompiler, name: impl NameArg) -> $result {
            name.with_name(|name| <Self as AbstractScope>::$name(self, compiler, name))
        }
    };
}

impl ScopeId {
    scope_reader!(to_string, String);
    scope_reader!(typed, crate::typed_scope::TypedScope);
    pub fn contains(self, compiler: &AbstractCompiler, other: ScopeId) -> bool {
        <Self as AbstractScope>::contains(self, compiler, other)
    }
    scope_reader!(get_root_node, NodeId);
    scope_reader!(get_global_scope, ScopeId);
    scope_reader!(get_parent_scope, Option<ScopeId>);
    pub fn undeclare(self, compiler: &mut AbstractCompiler, var: VarId) {
        <Self as AbstractScope>::undeclare(self, compiler, var);
    }
    pub fn declare_internal(
        self,
        compiler: &mut AbstractCompiler,
        name: impl Into<JsString>,
        var: VarId,
    ) {
        <Self as AbstractScope>::declare_internal(self, compiler, name.into(), var);
    }
    pub fn has_own_implicit_slot(
        self,
        compiler: &AbstractCompiler,
        name: Option<ImplicitVar>,
    ) -> bool {
        <Self as AbstractScope>::has_own_implicit_slot(self, compiler, name)
    }
    scope_name_reader!(has_own_slot, bool);
    scope_name_reader!(has_slot, bool);
    pub fn get_own_implicit_slot(
        self,
        compiler: &mut AbstractCompiler,
        name: Option<ImplicitVar>,
    ) -> Option<VarId> {
        <Self as AbstractScope>::get_own_implicit_slot(self, compiler, name)
    }
    scope_name_mutator!(get_own_slot, Option<VarId>);
    scope_name_mutator!(get_slot, Option<VarId>);
    scope_name_mutator!(get_var, Option<VarId>);
    pub fn get_arguments_var(self, compiler: &mut AbstractCompiler) -> Option<VarId> {
        <Self as AbstractScope>::get_arguments_var(self, compiler)
    }
    scope_name_mutator!(can_declare, bool);
    scope_name_mutator!(is_bleeding_function_name, bool);
    scope_reader!(get_var_iterable, Vec<VarId>);

    /// Fill a reusable snapshot with the same declarations and order as get_var_iterable.
    pub(crate) fn collect_declared_vars(
        self,
        compiler: &AbstractCompiler,
        result: &mut Vec<VarId>,
    ) {
        result.clear();
        if compiler.scope_mirror.scopes[self.index()].name_bits != 0 {
            result.extend(self.scope_data(compiler).vars.values().copied());
        }
    }
    scope_reader!(get_all_accessible_variables, Vec<VarId>);
    scope_reader!(get_all_symbols, Vec<VarId>);
    scope_reader!(get_var_count, i32);
    scope_reader!(is_global, bool);
    scope_reader!(is_local, bool);
    scope_reader!(is_block_scope, bool);
    scope_reader!(is_static_block_scope, bool);
    scope_reader!(is_function_block_scope, bool);
    scope_reader!(is_function_scope, bool);
    scope_reader!(is_module_scope, bool);
    scope_reader!(is_member_field_def_scope, bool);
    scope_reader!(is_computed_field_def_rhs_scope, bool);
    scope_reader!(is_catch_scope, bool);
    scope_reader!(is_cfg_root_scope, bool);
    scope_reader!(is_hoist_scope, bool);
    scope_reader!(get_closest_hoist_scope, Option<ScopeId>);
    scope_reader!(get_closest_cfg_root_scope, ScopeId);
    scope_reader!(get_closest_container_scope, ScopeId);
    pub fn check_child_scope(self, compiler: &AbstractCompiler, parent: ScopeId) {
        <Self as AbstractScope>::check_child_scope(self, compiler, parent);
    }
    pub fn check_root_scope(self, compiler: &AbstractCompiler) {
        <Self as AbstractScope>::check_root_scope(self, compiler);
    }
    pub fn get_common_parent(self, compiler: &AbstractCompiler, other: ScopeId) -> ScopeId {
        <Self as AbstractScope>::get_common_parent(self, compiler, other)
    }
    pub fn has_same_container_scope(self, compiler: &AbstractCompiler, other: ScopeId) -> bool {
        <Self as AbstractScope>::has_same_container_scope(self, compiler, other)
    }
    scope_reader!(get_scope_of_this, ScopeId);
}

/// Rust-only: Java's syntactic Scope object as closure-jstype sees it (a `StaticScope`, which
/// closure-jstype's registry takes as `&dyn StaticTypedScope`). One canonical view per scope,
/// created on first use, cached in its arena entry and leaked, exactly like `TypedScopeView`
/// (PORT_NOTES, "TypedScope and TypedVar views"). The view reads the arena that
/// `with_static_scope` lends it (the compiler's loan slot); an implicit var the compiler side has
/// not materialised yet is absent. Typed queries answer what Java's untyped Scope has: no type.
#[derive(Debug)]
pub struct ScopeView {
    arena: Weak<RwLock<Option<ScopeArena>>>,
    scope: ScopeId,
}

/// Rust-only: Java's syntactic Var as closure-jstype sees it (a `StaticSlot` and `StaticRef`);
/// one canonical, leaked view per var, like `ScopeView`.
#[derive(Debug)]
pub struct VarView {
    arena: Weak<RwLock<Option<ScopeArena>>>,
    var: VarId,
}

impl ScopeArena {
    /// Rust-only: the canonical view of `scope`, created on first use.
    fn scope_view(
        &self,
        this: &Weak<RwLock<Option<ScopeArena>>>,
        scope: ScopeId,
    ) -> &'static Arc<ScopeView> {
        self.scopes[scope.index()].view.get_or_init(|| {
            Box::leak(Box::new(Arc::new(ScopeView {
                arena: this.clone(),
                scope,
            })))
        })
    }

    /// Rust-only: the canonical view of `var`, created on first use.
    fn var_view(&self, this: &Weak<RwLock<Option<ScopeArena>>>, var: VarId) -> &'static VarView {
        self.var_views[var.index()].get_or_init(|| {
            Box::leak(Box::new(VarView {
                arena: this.clone(),
                var,
            }))
        })
    }

    // port: AbstractScope#getOwnSlot
    /// Rust-only read-only twin (see `ScopeView`): implicit vars only once materialised.
    fn view_get_own_slot(&self, scope: ScopeId, name: &JsString) -> Option<VarId> {
        let data = &self.scopes[scope.index()].abstract_scope;
        if let Some(var) = data.vars.get(name) {
            return Some(*var);
        }
        ImplicitVar::of(name).and_then(|implicit| data.implicit_vars.get(&implicit).copied())
    }

    // port: AbstractScope#getVar
    /// Rust-only read-only twin (see `ScopeView`).
    fn view_get_var(&self, scope: ScopeId, name: &JsString) -> Option<VarId> {
        let mut scope = Some(scope);
        while let Some(s) = scope {
            let var = self.view_get_own_slot(s, name);
            if var.is_some() {
                return var;
            }
            scope = self.scopes[s.index()].parent;
        }
        None
    }
}

/// Rust-only: calls `f` with the type registry, the AST and the canonical closure-jstype view of
/// the syntactic scope `scope` (Java passes the Scope itself as a StaticScope, e.g. to
/// JSTypeRegistry#identifyNonNullableName). The view's address is the same for every call on the
/// same scope (Java identity).
///
/// Rust-only (performance divergence): the compiler keeps its `ScopeArena` in a plain field and
/// reads it without a lock; for the duration of `f` it lends the arena to the views through its
/// loan slot (`ScopeArenaLoan`), the only place the views read it, and takes it back afterwards,
/// also when `f` unwinds. Java's views are the scope objects themselves, so this changes no lookup.
pub fn with_static_scope<R>(
    compiler: &mut AbstractCompiler,
    scope: ScopeId,
    f: impl FnOnce(&mut JSTypeRegistry, &Ast, &dyn StaticTypedScope) -> R,
) -> R {
    let loan = Arc::clone(&compiler.scope_arena_loan);
    let view: &'static Arc<ScopeView> = compiler
        .scope_arena
        .scope_view(&Arc::downgrade(&loan), scope);
    *loan.write().unwrap_or_else(PoisonError::into_inner) =
        Some(std::mem::take(&mut compiler.scope_arena));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let (reg, ast) = compiler.get_type_registry_and_ast();
        f(reg, ast, &**view)
    }));
    compiler.scope_arena = loan
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
        .expect("the lent scope arena");
    result.unwrap_or_else(|payload| std::panic::resume_unwind(payload))
}

impl ScopeView {
    fn read<R>(&self, f: impl FnOnce(&Weak<RwLock<Option<ScopeArena>>>, &ScopeArena) -> R) -> R {
        let arena = self
            .arena
            .upgrade()
            .expect("a Scope view outlived its compiler");
        let guard = arena.read().unwrap_or_else(PoisonError::into_inner);
        f(
            &self.arena,
            guard
                .as_ref()
                .expect("a Scope view is used only within with_static_scope"),
        )
    }
}

impl ScopeView {
    // port: AbstractScope#getOwnSlot
    /// Rust-only: the implicit-var side effect of Java's `getOwnSlot` on `scope`
    /// (AbstractScope#getOwnImplicitSlot calling Scope#makeImplicitVar, which never returns
    /// null). Returns whether `scope` has an own slot for `name` afterwards.
    fn create_own_implicit_slot(&self, ast: &Ast, scope: ScopeId, name: &JsString) -> bool {
        let implicit = ImplicitVar::of(name);
        let missing = self.read(|_, arena| {
            let data = &arena.scopes[scope.index()].abstract_scope;
            if data.vars.contains_key(name) {
                return Some(false);
            }
            // AbstractScope#hasOwnImplicitSlot
            let implicit = implicit.filter(|implicit| {
                crate::abstract_scope::view_is_made_by_scope(ast, data.root_node, *implicit)
            })?;
            Some(!data.implicit_vars.contains_key(&implicit))
        });
        match missing {
            None => false,
            Some(false) => true,
            Some(true) => {
                let implicit = implicit.unwrap();
                let arena = self
                    .arena
                    .upgrade()
                    .expect("a Scope view outlived its compiler");
                let mut arena = arena.write().unwrap_or_else(PoisonError::into_inner);
                let arena = arena
                    .as_mut()
                    .expect("a Scope view is used only within with_static_scope");
                // port: Scope#makeImplicitVar
                let data = AbstractVarData {
                    name: implicit.js_name(),
                    name_node: None,
                    implicit_goog_namespace_strength: None,
                    input: None,
                    index: -1,
                    scope: Some(scope),
                };
                let var = VarId::push(arena, data);
                arena.scopes[scope.index()]
                    .abstract_scope
                    .implicit_vars
                    .insert(implicit, var);
                true
            }
        }
    }
}

impl StaticTypedScope for ScopeView {
    // port: AbstractScope#getRootNode
    fn get_root_node(&self) -> Option<NodeId> {
        self.read(|_, arena| Some(arena.scopes[self.scope.index()].abstract_scope.root_node))
    }

    // port: AbstractScope#getParentScope
    fn get_parent_scope(&self) -> Option<&dyn StaticTypedScope> {
        self.read(|this, arena| {
            arena.scopes[self.scope.index()]
                .parent
                .map(|parent| &**arena.scope_view(this, parent) as &dyn StaticTypedScope)
        })
    }

    // port: AbstractScope#getSlot
    fn get_slot(&self, _reg: &JSTypeRegistry, name: &JsString) -> Option<&dyn StaticTypedSlot> {
        self.read(|this, arena| {
            arena
                .view_get_var(self.scope, name)
                .map(|var| arena.var_view(this, var) as &dyn StaticTypedSlot)
        })
    }

    // port: AbstractScope#getOwnSlot
    fn get_own_slot(&self, _reg: &JSTypeRegistry, name: &JsString) -> Option<&dyn StaticTypedSlot> {
        self.read(|this, arena| {
            arena
                .view_get_own_slot(self.scope, name)
                .map(|var| arena.var_view(this, var) as &dyn StaticTypedSlot)
        })
    }

    // port: AbstractScope#getSlot
    /// Rust-only twin of `get_slot` that creates implicit vars like Java (see
    /// `StaticTypedScope::get_slot_creating_implicit_vars`): AbstractScope#getVar walks the
    /// scopes with getOwnSlot, which creates the implicit var in the first scope that makes it.
    fn get_slot_creating_implicit_vars(
        &self,
        reg: &mut JSTypeRegistry,
        ast: &Ast,
        name: &JsString,
    ) -> Option<&dyn StaticTypedSlot> {
        let mut scope = Some(self.scope);
        while let Some(s) = scope {
            if self.create_own_implicit_slot(ast, s, name) {
                break;
            }
            scope = self.read(|_, arena| arena.scopes[s.index()].parent);
        }
        self.get_slot(reg, name)
    }

    // port: AbstractScope#getOwnSlot
    /// Rust-only twin of `get_own_slot` that creates implicit vars like Java (see
    /// `StaticTypedScope::get_own_slot_creating_implicit_vars`).
    fn get_own_slot_creating_implicit_vars(
        &self,
        reg: &mut JSTypeRegistry,
        ast: &Ast,
        name: &JsString,
    ) -> Option<&dyn StaticTypedSlot> {
        self.create_own_implicit_slot(ast, self.scope, name);
        self.get_own_slot(reg, name)
    }

    /// Rust-only: Java's syntactic Scope is no StaticTypedScope and has no type of `this`.
    fn get_type_of_this(&self, _reg: &JSTypeRegistry, _ast: &Ast) -> Option<TypeId> {
        None
    }
}

impl VarView {
    fn read<R>(
        &self,
        f: impl FnOnce(&Weak<RwLock<Option<ScopeArena>>>, &AbstractVarData<ScopeId>, &ScopeArena) -> R,
    ) -> R {
        let arena = self
            .arena
            .upgrade()
            .expect("a Var view outlived its compiler");
        let guard = arena.read().unwrap_or_else(PoisonError::into_inner);
        let arena = guard
            .as_ref()
            .expect("a Var view is used only within with_static_scope");
        f(&self.arena, &arena.vars[self.var.index()], arena)
    }
}

impl StaticTypedSlot for VarView {
    // port: AbstractVar#getName
    fn get_name(&self, _reg: &JSTypeRegistry) -> JsString {
        self.read(|_, data, _| data.name.clone())
    }

    /// Rust-only: Java's syntactic Var is no StaticTypedSlot and has no type.
    fn get_type(&self, _reg: &JSTypeRegistry) -> Option<TypeId> {
        None
    }

    /// Rust-only: Java's syntactic Var is no StaticTypedSlot (no type, so none inferred).
    fn is_type_inferred(&self, _reg: &JSTypeRegistry) -> bool {
        false
    }

    // port: AbstractVar#getDeclaration
    fn get_declaration(&self, _reg: &JSTypeRegistry) -> Option<&dyn StaticTypedRef> {
        self.read(|_, data, _| data.name_node)
            .map(|_| self as &dyn StaticTypedRef)
    }

    // port: AbstractVar#getJSDocInfo
    /// Java reads `NodeUtil.getBestJSDocInfo(nameNode)`, which needs the AST that
    /// closure-jstype's slot method does not pass; closure-jstype never asks a scope slot for it.
    fn get_jsdoc_info(&self, _reg: &JSTypeRegistry) -> Option<Arc<JSDocInfo>> {
        unreachable!("Var#getJSDocInfo needs the AST: call VarId::get_jsdoc_info(compiler)")
    }

    // port: AbstractVar#getScope
    fn get_scope(&self, _reg: &JSTypeRegistry) -> Option<&dyn StaticTypedScope> {
        self.read(|this, data, arena| {
            data.scope
                .map(|scope| &**arena.scope_view(this, scope) as &dyn StaticTypedScope)
        })
    }
}

impl StaticTypedRef for VarView {
    // port: AbstractVar#getSymbol
    fn get_symbol(&self, _reg: &JSTypeRegistry) -> &dyn StaticTypedSlot {
        self
    }

    // port: AbstractVar#getNode
    fn get_node(&self, _reg: &JSTypeRegistry) -> Option<NodeId> {
        self.read(|_, data, _| data.name_node)
    }

    // port: AbstractVar#getSourceFile
    fn get_source_file(
        &self,
        _reg: &JSTypeRegistry,
        ast: &Ast,
    ) -> Option<Arc<dyn StaticSourceFile>> {
        self.read(|_, data, arena| {
            data.name_node
                .unwrap_or_else(|| {
                    let scope = closure_rhino::check_not_null!(data.scope);
                    arena.scopes[scope.index()].abstract_scope.root_node
                })
                .get_static_source_file(ast)
        })
    }
}

#[cfg(test)]
mod lookup_tests {
    use super::*;
    use closure_rhino::token::Token;

    #[test]
    fn lookups_follow_shadowing_reparenting_and_raw_scope_mutations() {
        let mut compiler = AbstractCompiler::new();
        let root = compiler.ast.new_node(Token::ROOT);
        let global = ScopeId::create_global_scope(&mut compiler, root);
        let function = compiler.ast.new_node(Token::FUNCTION);
        let local = ScopeId::create_child_scope(&mut compiler, global, function);
        let name = compiler.ast.new_string_with_token(Token::NAME, "Aa");
        assert_eq!(local.get_var_of_node(&mut compiler, name), None);
        let outer = global.declare(&mut compiler, "Aa", None, None);
        assert_eq!(local.get_var_of_node(&mut compiler, name), Some(outer));
        let inner = local.declare(&mut compiler, "Aa", None, None);
        assert_eq!(local.get_var_of_node(&mut compiler, name), Some(inner));
        local.undeclare(&mut compiler, inner);
        assert_eq!(local.get_var_of_node(&mut compiler, name), Some(outer));

        // The new parent was allocated after the scope that initiates the lookup.
        let other_root = compiler.ast.new_node(Token::ROOT);
        let other = ScopeId::create_global_scope(&mut compiler, other_root);
        local.set_parent(&mut compiler, other);
        assert_eq!(local.get_var_of_node(&mut compiler, name), None);
        other
            .scope_data_mut(&mut compiler)
            .vars
            .insert("Aa".into(), inner);
        assert_eq!(local.get_var_of_node(&mut compiler, name), Some(inner));

        // Java String.hashCode is identical for these spellings.
        name.set_string(&mut compiler.ast, "BB");
        assert_eq!(local.get_var_of_node(&mut compiler, name), None);
        let colliding = other.declare(&mut compiler, "BB", None, None);
        assert_eq!(local.get_var_of_node(&mut compiler, name), Some(colliding));
        name.set_string(&mut compiler.ast, "Aa");
        assert_eq!(local.get_var_of_node(&mut compiler, name), Some(inner));
        other.scope_data_mut(&mut compiler).vars.clear();
        assert_eq!(local.get_var_of_node(&mut compiler, name), None);
    }

    #[test]
    fn spelling_and_node_lookups_share_only_possible_declarations() {
        let mut compiler = AbstractCompiler::new();
        let root = compiler.ast.new_node(Token::ROOT);
        let global = ScopeId::create_global_scope(&mut compiler, root);
        let first = compiler.ast.new_node(Token::FUNCTION);
        let left = ScopeId::create_child_scope(&mut compiler, global, first);
        let second = compiler.ast.new_node(Token::FUNCTION);
        let right = ScopeId::create_child_scope(&mut compiler, global, second);
        let name = compiler.ast.new_string_with_token(Token::NAME, "Aa");
        let outer = global.declare(&mut compiler, "Aa", None, None);
        left.declare(&mut compiler, "x", None, None);
        // Same Java hash as Aa. The declaration table still checks the spelling.
        right.declare(&mut compiler, "BB", None, None);
        assert_eq!(left.get_var(&mut compiler, "Aa"), Some(outer));
        assert_eq!(right.get_var_of_node(&mut compiler, name), Some(outer));
        let inner = left.declare(&mut compiler, "Aa", None, None);
        assert_eq!(left.get_var_of_node(&mut compiler, name), Some(inner));
        assert_eq!(right.get_var(&mut compiler, "Aa"), Some(outer));
        left.undeclare(&mut compiler, inner);
        assert_eq!(left.get_var(&mut compiler, "Aa"), Some(outer));
    }

    #[test]
    fn arguments_lookup_observes_the_current_arrow_function_flag() {
        let mut compiler = AbstractCompiler::new();
        let root = compiler.ast.new_node(Token::ROOT);
        let global = ScopeId::create_global_scope(&mut compiler, root);
        let first = compiler.ast.new_node(Token::FUNCTION);
        let outer = ScopeId::create_child_scope(&mut compiler, global, first);
        let second = compiler.ast.new_node(Token::FUNCTION);
        let inner = ScopeId::create_child_scope(&mut compiler, outer, second);
        let name = compiler.ast.new_string_with_token(Token::NAME, "arguments");
        let outer_var = outer.get_var_of_node(&mut compiler, name).unwrap();
        let inner_var = inner.get_var_of_node(&mut compiler, name).unwrap();
        assert_ne!(outer_var, inner_var);
        second.set_is_arrow_function(&mut compiler.ast, true);
        assert_eq!(inner.get_var_of_node(&mut compiler, name), Some(outer_var));
        second.set_is_arrow_function(&mut compiler.ast, false);
        assert_eq!(inner.get_var_of_node(&mut compiler, name), Some(inner_var));
    }

    #[test]
    fn implicit_var_hash_constants_match_js_string() {
        assert_eq!(HASH_ARGUMENTS, JsString::from("arguments").hash_bits_u32());
        assert_eq!(HASH_THIS, JsString::from("this").hash_bits_u32());
        assert_eq!(HASH_SUPER, JsString::from("super").hash_bits_u32());
        assert_eq!(HASH_EXPORTS, JsString::from("exports").hash_bits_u32());
    }

    #[test]
    fn reparenting_unvisited_scope_preserves_generation_and_wraparound_works() {
        let mut compiler = AbstractCompiler::new();
        let root = compiler.ast.new_node(Token::ROOT);
        let global = ScopeId::create_global_scope(&mut compiler, root);
        let f1 = compiler.ast.new_node(Token::FUNCTION);
        let s1 = ScopeId::create_child_scope(&mut compiler, global, f1);
        let f2 = compiler.ast.new_node(Token::FUNCTION);
        let s2 = ScopeId::create_child_scope(&mut compiler, global, f2);
        let g = global.declare(&mut compiler, "g", None, None);
        assert_eq!(s1.get_var(&mut compiler, "g"), Some(g));
        let gen_before = compiler.scope_lookups.generation;
        // Reparenting an unvisited sibling does not invalidate cached global lookups.
        let other_root = compiler.ast.new_node(Token::ROOT);
        let other = ScopeId::create_global_scope(&mut compiler, other_root);
        s2.set_parent(&mut compiler, other);
        assert_eq!(compiler.scope_lookups.generation, gen_before);
        assert_eq!(s1.get_var(&mut compiler, "g"), Some(g));
        assert_eq!(s2.get_var(&mut compiler, "g"), None);

        // Generation wraparound from u16::MAX resets cleanly without returning stale hits.
        compiler.scope_lookups.generation = u16::MAX;
        compiler.scope_mirror.scopes[global.index()].lookup_gen = u16::MAX;
        global.undeclare(&mut compiler, g);
        assert_eq!(compiler.scope_lookups.generation, 1);
        assert_eq!(s1.get_var(&mut compiler, "g"), None);
    }
}
