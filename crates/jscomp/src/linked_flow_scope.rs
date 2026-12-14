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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit ab8910a:
//   src/com/google/javascript/jscomp/LinkedFlowScope.java.

//! A flow scope that tries to store as little symbol information as possible, instead delegating to
//! its parents. Optimized for low memory use.
//!
//! Java's `inputProvider` field is the compiler (DESIGN §6: never stored; every method that used it
//! takes the compiler). Flow scopes are shared immutable objects (`Arc`), compared by identity.
use crate::{
    abstract_compiler::AbstractCompiler,
    flow_scope::{FlowScope, FlowSlot},
    graph::{annotation::Annotation, lattice_element::LatticeElement},
    node_util::NodeUtil,
    typed_scope::TypedScope,
    typed_var::TypedVar,
};
use closure_jstype::{TypeId, prelude::JSType};
use closure_rhino::{
    check_not_null, hamt_pmap::HamtPMap, js_string::JsString, jsdoc_info::JSDocInfo, node::NodeId,
};
use std::{
    any::Any,
    sync::{Arc, LazyLock},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CowFlowScopeMode {
    On,
    Off,
    Verify,
}

/// Rust-only (performance divergence): gates copy-on-write `LinkedFlowScope` and `HamtPMap`
/// in-place updates (`CLOSURE_RS_COW_FLOW_SCOPE=off|verify`, default on).
static COW_FLOW_SCOPE_MODE: LazyLock<CowFlowScopeMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_COW_FLOW_SCOPE").as_deref() {
            Ok("off") => CowFlowScopeMode::Off,
            Ok("verify") => CowFlowScopeMode::Verify,
            _ => CowFlowScopeMode::On,
        },
    );

#[inline]
pub(crate) fn cow_flow_scope_mode() -> CowFlowScopeMode {
    *COW_FLOW_SCOPE_MODE
}

#[inline]
const fn root_mask_for_units(units: &[u16]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    let mut i = 0;
    while i < units.len() {
        h = (h ^ (units[i] as u64)).wrapping_mul(0x100000001b3);
        i += 1;
    }
    1u64 << ((h ^ (h >> 32)) & 63)
}

const THIS_ROOT_MASK: u64 =
    root_mask_for_units(&[b't' as u16, b'h' as u16, b'i' as u16, b's' as u16]);

#[inline]
fn qualified_root_mask(symbol: &JsString) -> u64 {
    let units = symbol.as_units();
    match units.iter().position(|&u| u == u16::from(b'.')) {
        Some(dot) => root_mask_for_units(&units[..dot]),
        None => 0,
    }
}

/// Rust-only (performance divergence): overlay slot map for one syntactic scope, storing
/// `Option<TypeId>` directly by value (instead of `Arc<OverlaySlot>`) inside `HamtPMap` and
/// stored by value in `LinkedFlowScope::scopes` (instead of `Arc<OverlayScope>`), eliminating two
/// heap allocations and atomic reference-count pairs per inferred slot update.
type SlotMap = HamtPMap<JsString, Option<TypeId>>;

#[derive(Debug)]
pub struct LinkedFlowScope {
    // Map from TypedScope to its overlay slots.
    scopes: HamtPMap<TypedScope, SlotMap>,
    function_scope: TypedScope,
    // The TypedScope for the block that this flow scope is defined for.
    syntactic_scope: TypedScope,
    /// Rust-only (performance divergence): conservative 64-bit Bloom mask of root prefixes
    /// (before the first `.`) of qualified slot names present in `scopes`. `0` means no qualified
    /// overlay slots exist.
    qualified_overlay_roots: u64,
}

impl LinkedFlowScope {
    // port: LinkedFlowScope#LinkedFlowScope
    /// Creates a flow scope without a direct parent. This can happen in three cases: (1) the
    /// "bottom" scope for a CFG root, (2) a direct child of a parent at the maximum depth, or (3) a
    /// joined scope with more than one direct parent. The parent is non-null only in the second
    /// case.
    fn new(
        scopes: HamtPMap<TypedScope, SlotMap>,
        syntactic_scope: TypedScope,
        function_scope: TypedScope,
        qualified_overlay_roots: u64,
    ) -> Self {
        let qualified_overlay_roots = if scopes.is_empty() {
            0
        } else {
            qualified_overlay_roots
        };
        Self {
            scopes,
            syntactic_scope,
            function_scope,
            qualified_overlay_roots,
        }
    }

    // port: LinkedFlowScope#trimScopes
    /// Returns the scope map, trimmed to the common ancestor between this FlowScope's
    /// syntacticScope and the given scope. Any inferred types on variables in deeper scopes cannot
    /// be propagated past this point (since they're no longer in scope), and trimming them eagerly
    /// allows us to ignore these irrelevant types when checking equality and joining.
    fn trim_scopes(
        &self,
        compiler: &AbstractCompiler,
        scope: TypedScope,
    ) -> HamtPMap<TypedScope, SlotMap> {
        if self.scopes.is_empty() || self.syntactic_scope == scope {
            return self.scopes.clone();
        }
        let mut this_scope = Some(self.syntactic_scope);
        let mut that_scope = Some(scope);
        let mut this_depth = self.syntactic_scope.get_depth(compiler);
        let mut that_depth = scope.get_depth(compiler);
        let mut result = self.scopes.clone();
        while that_depth > this_depth {
            that_scope = check_not_null!(that_scope).get_parent(compiler);
            that_depth -= 1;
        }
        while this_depth > that_depth {
            result = result.minus(&check_not_null!(this_scope));
            this_scope = check_not_null!(this_scope).get_parent(compiler);
            this_depth -= 1;
        }
        while this_scope != that_scope && this_scope.is_some() && that_scope.is_some() {
            result = result.minus(&this_scope.unwrap());
            this_scope = this_scope.unwrap().get_parent(compiler);
            that_scope = that_scope.unwrap().get_parent(compiler);
        }
        result
    }

    fn deep_clone(&self) -> Self {
        let scopes = self
            .scopes
            .deep_clone_with(&mut |slots| slots.deep_clone_with(&mut |t| *t));
        Self {
            scopes,
            function_scope: self.function_scope,
            syntactic_scope: self.syntactic_scope,
            qualified_overlay_roots: self.qualified_overlay_roots,
        }
    }

    fn assert_cow_matches(&self, expected: &Self, op: &str) {
        assert_eq!(
            self.syntactic_scope, expected.syntactic_scope,
            "CLOSURE_RS_COW_FLOW_SCOPE=verify ({op}): syntactic_scope mismatch"
        );
        assert_eq!(
            self.function_scope, expected.function_scope,
            "CLOSURE_RS_COW_FLOW_SCOPE=verify ({op}): function_scope mismatch"
        );
        assert_eq!(
            self.qualified_overlay_roots, expected.qualified_overlay_roots,
            "CLOSURE_RS_COW_FLOW_SCOPE=verify ({op}): qualified_overlay_roots mismatch"
        );
        self.scopes.assert_invariants();
        assert!(
            self.scopes.equivalent(&expected.scopes, |a, b| {
                a.assert_invariants();
                a.equivalent(b, |x, y| x == y)
            }),
            "CLOSURE_RS_COW_FLOW_SCOPE=verify ({op}): scopes mismatch"
        );
    }

    // port: LinkedFlowScope#flowsFromBottom
    /// Whether this flows from a bottom scope.
    fn flows_from_bottom(&self, compiler: &AbstractCompiler) -> bool {
        self.function_scope.is_bottom(compiler)
    }

    // port: LinkedFlowScope#createEntryLattice
    /// Creates an entry lattice for the flow.
    pub fn create_entry_lattice(scope: TypedScope) -> Arc<LinkedFlowScope> {
        Arc::new(Self::new(HamtPMap::empty(), scope, scope, 0))
    }

    // port: LinkedFlowScope#getOverlayScopeForName
    /// The syntactic scope whose overlay scope `getOverlayScopeForName` returns (Rust-only split,
    /// so that callers can borrow the overlay instead of cloning it).
    fn get_scope_for_name(&self, compiler: &mut AbstractCompiler, name: &JsString) -> TypedScope {
        let root_var = self.syntactic_scope.get_var_of_root(compiler, name);
        let scope = root_var.map(|root_var| root_var.get_scope(compiler));
        scope.unwrap_or(self.function_scope)
    }

    fn infer_slot_type_in_persistent(
        self: Arc<Self>,
        scope: TypedScope,
        symbol: &JsString,
        type_: Option<TypeId>,
    ) -> Arc<Self> {
        let new_slots = match self.scopes.get(&scope) {
            Some(slots) => {
                let updated = slots.plus_ref(symbol, type_);
                if updated.ptr_eq(slots) {
                    return self;
                }
                updated
            }
            None => HamtPMap::empty().plus(symbol.clone(), type_),
        };
        // Aggressively remove empty scopes to maintain a reasonable equivalence.
        let new_scopes = if !new_slots.is_empty() {
            self.scopes.plus(scope, new_slots)
        } else {
            self.scopes.minus(&scope)
        };
        if !new_scopes.ptr_eq(&self.scopes) {
            let qualified_roots = self.qualified_overlay_roots | qualified_root_mask(symbol);
            Arc::new(LinkedFlowScope::new(
                new_scopes,
                self.syntactic_scope,
                self.function_scope,
                qualified_roots,
            ))
        } else {
            self
        }
    }

    fn infer_slot_type_in_cow(
        mut self: Arc<Self>,
        scope: TypedScope,
        symbol: &JsString,
        type_: Option<TypeId>,
    ) -> Arc<Self> {
        if let Some(fs) = Arc::get_mut(&mut self) {
            let changed = fs.scopes.upsert_in_place(scope, |existing| {
                let mut slots = existing.unwrap_or_else(HamtPMap::empty);
                let slot_changed = slots.plus_ref_in_place(symbol, type_);
                (slots, slot_changed)
            });
            if changed {
                fs.qualified_overlay_roots |= qualified_root_mask(symbol);
            }
            return self;
        }
        self.infer_slot_type_in_persistent(scope, symbol, type_)
    }

    /// Concrete owned `inferSlotType` once the overlay scope of `symbol` is known.
    pub(crate) fn infer_slot_type_in_owned(
        self: Arc<Self>,
        scope: TypedScope,
        symbol: &JsString,
        type_: Option<TypeId>,
    ) -> Arc<Self> {
        match *COW_FLOW_SCOPE_MODE {
            CowFlowScopeMode::On => self.infer_slot_type_in_cow(scope, symbol, type_),
            CowFlowScopeMode::Off => self.infer_slot_type_in_persistent(scope, symbol, type_),
            CowFlowScopeMode::Verify => {
                let expected =
                    Arc::new(self.deep_clone()).infer_slot_type_in_persistent(scope, symbol, type_);
                let actual = self.infer_slot_type_in_cow(scope, symbol, type_);
                actual.assert_cow_matches(&expected, "infer_slot_type_in");
                actual
            }
        }
    }

    pub(crate) fn infer_slot_type_owned(
        self: Arc<Self>,
        compiler: &mut AbstractCompiler,
        symbol: &JsString,
        type_: Option<TypeId>,
    ) -> Arc<Self> {
        let scope = self.get_scope_for_name(compiler, symbol);
        self.infer_slot_type_in_owned(scope, symbol, type_)
    }

    pub(crate) fn infer_simple_slot_type_owned(
        self: Arc<Self>,
        compiler: &mut AbstractCompiler,
        symbol: &JsString,
        declared: Option<TypedVar>,
        type_: Option<TypeId>,
    ) -> Arc<Self> {
        // Rust-only (performance divergence): getOverlayScopeForName looks up the root of the
        // name in the syntactic scope, which is the declaration scope the caller looked the
        // (simple) name up in.
        debug_assert!(!symbol.as_units().contains(&u16::from(b'.')));
        let scope = declared.map_or(self.function_scope, |var| var.get_scope(compiler));
        self.infer_slot_type_in_owned(scope, symbol, type_)
    }

    pub(crate) fn infer_qualified_slot_owned(
        self: Arc<Self>,
        compiler: &mut AbstractCompiler,
        node: NodeId,
        symbol: &JsString,
        bottom_type: Option<TypeId>,
        inferred_type: TypeId,
        declared: bool,
    ) -> Arc<Self> {
        if self.function_scope.is_global(compiler) {
            // Do not infer qualified names on the global scope.  Ideally these would be
            // added to the scope by TypedScopeCreator, but if they are not, adding them
            // here causes scaling problems (large projects can have tens of thousands of
            // undeclared qualified names in the global scope) with no real benefit.
            return self;
        }
        let mut known_overlay_scope: Option<TypedScope> = None;
        let mut v = self.syntactic_scope.get_var(compiler, symbol);
        if v.is_none() && !self.function_scope.is_bottom(compiler) {
            // NOTE(sdh): Qualified names are declared on scopes lazily via this method.
            // The difficulty is that it's not always clear which scope they need to be
            // defined on.  In particular, syntacticScope is wrong because it is often a
            // nested block scope that is ignored when branches are joined; functionScope
            // is also wrong because it could lead to ambiguity if the same root name is
            // declared in multiple different blocks.  Instead, the qualified name is declared
            // on the scope that owns the root, when possible. When the root is undeclared, the
            // qualified name is declared in the global scope, as only global variables can be
            // undeclared.
            let root_var = self.syntactic_scope.get_var_of_root(compiler, symbol);
            let root_scope = match root_var {
                Some(root_var) => {
                    let s = root_var.get_scope(compiler);
                    known_overlay_scope = Some(s);
                    s
                }
                None => {
                    known_overlay_scope = Some(self.function_scope);
                    self.syntactic_scope.get_global_scope(compiler)
                }
            };
            let input = NodeUtil::get_input_id(compiler, node)
                .and_then(|input_id| compiler.get_input(&input_id).cloned());
            v = Some(root_scope.declare(
                compiler,
                symbol.clone(),
                Some(node),
                bottom_type,
                input,
                !declared,
            ));
        }

        let declared_type = v.and_then(|v| v.get_type(compiler));
        if let Some(v) = v {
            if known_overlay_scope.is_none() {
                let s = v.get_scope(compiler);
                if !s.is_global(compiler) {
                    known_overlay_scope = Some(s);
                }
            }
            if !v.is_type_inferred(compiler) {
                // Use the inferred type over the declared type only if the
                // inferred type is a strict subtype of the declared type.
                let (reg, ast) = compiler.get_type_registry_and_ast();
                if declared_type.is_none()
                    || !inferred_type.is_subtype_of(reg, ast, declared_type.unwrap())
                    || declared_type
                        .unwrap()
                        .is_subtype_of(reg, ast, inferred_type)
                    || inferred_type.equals(reg, ast, declared_type)
                {
                    return self;
                }
            } else if let Some(declared_type) = declared_type {
                let (reg, ast) = compiler.get_type_registry_and_ast();
                if !inferred_type.is_subtype_of(reg, ast, declared_type) {
                    // If this inferred type is incompatible with another type previously
                    // inferred and stored on the scope, then update the scope.
                    let joined = declared_type.get_least_supertype(reg, ast, inferred_type);
                    v.set_type(compiler, Some(joined));
                }
            }
        }
        let overlay_scope =
            known_overlay_scope.unwrap_or_else(|| self.get_scope_for_name(compiler, symbol));
        self.infer_slot_type_in_owned(overlay_scope, symbol, Some(inferred_type))
    }

    fn with_syntactic_scope_persistent(
        self: Arc<Self>,
        compiler: &AbstractCompiler,
        scope: TypedScope,
    ) -> Arc<Self> {
        if scope != self.syntactic_scope {
            Arc::new(LinkedFlowScope::new(
                self.trim_scopes(compiler, scope),
                scope,
                self.function_scope,
                self.qualified_overlay_roots,
            ))
        } else {
            self
        }
    }

    fn with_syntactic_scope_cow(
        mut self: Arc<Self>,
        compiler: &AbstractCompiler,
        scope: TypedScope,
    ) -> Arc<Self> {
        if scope == self.syntactic_scope {
            return self;
        }
        if let Some(fs) = Arc::get_mut(&mut self) {
            if !fs.scopes.is_empty() {
                let mut this_scope = Some(fs.syntactic_scope);
                let mut that_scope = Some(scope);
                let mut this_depth = fs.syntactic_scope.get_depth(compiler);
                let mut that_depth = scope.get_depth(compiler);
                while that_depth > this_depth {
                    that_scope = check_not_null!(that_scope).get_parent(compiler);
                    that_depth -= 1;
                }
                while this_depth > that_depth {
                    fs.scopes.minus_in_place(&check_not_null!(this_scope));
                    this_scope = check_not_null!(this_scope).get_parent(compiler);
                    this_depth -= 1;
                }
                while this_scope != that_scope && this_scope.is_some() && that_scope.is_some() {
                    fs.scopes.minus_in_place(&this_scope.unwrap());
                    this_scope = this_scope.unwrap().get_parent(compiler);
                    that_scope = that_scope.unwrap().get_parent(compiler);
                }
                if fs.scopes.is_empty() {
                    fs.qualified_overlay_roots = 0;
                }
            }
            fs.syntactic_scope = scope;
            return self;
        }
        self.with_syntactic_scope_persistent(compiler, scope)
    }

    pub(crate) fn with_syntactic_scope_owned(
        self: Arc<Self>,
        compiler: &AbstractCompiler,
        scope: TypedScope,
    ) -> Arc<Self> {
        if scope == self.syntactic_scope {
            return self;
        }
        match *COW_FLOW_SCOPE_MODE {
            CowFlowScopeMode::On => self.with_syntactic_scope_cow(compiler, scope),
            CowFlowScopeMode::Off => self.with_syntactic_scope_persistent(compiler, scope),
            CowFlowScopeMode::Verify => {
                let expected =
                    Arc::new(self.deep_clone()).with_syntactic_scope_persistent(compiler, scope);
                let actual = self.with_syntactic_scope_cow(compiler, scope);
                actual.assert_cow_matches(&expected, "with_syntactic_scope");
                actual
            }
        }
    }

    #[inline]
    pub(crate) fn get_declaration_scope_linked(&self) -> TypedScope {
        self.syntactic_scope
    }

    #[inline]
    pub(crate) fn get_type_of_this_linked(
        &self,
        compiler: &mut AbstractCompiler,
    ) -> Option<TypeId> {
        self.syntactic_scope.get_type_of_this(compiler)
    }

    #[inline]
    pub(crate) fn is_empty_overlay(&self) -> bool {
        self.scopes.is_empty()
    }

    #[inline]
    pub(crate) fn has_qualified_overlay_linked(&self) -> bool {
        self.qualified_overlay_roots != 0
    }

    #[inline]
    pub(crate) fn may_have_qualified_overlay_for_root_linked(&self, root: &JsString) -> bool {
        self.qualified_overlay_roots != 0
            && (self.qualified_overlay_roots & root_mask_for_units(root.as_units())) != 0
    }

    #[inline]
    pub(crate) fn may_have_qualified_overlay_for_this_linked(&self) -> bool {
        self.qualified_overlay_roots != 0 && (self.qualified_overlay_roots & THIS_ROOT_MASK) != 0
    }

    #[inline]
    pub(crate) fn get_slot_linked(
        &self,
        compiler: &mut AbstractCompiler,
        name: &JsString,
    ) -> Option<FlowSlot> {
        self.get_slot_with_declaration_linked(compiler, name).0
    }

    pub(crate) fn get_slot_with_declaration_linked(
        &self,
        compiler: &mut AbstractCompiler,
        name: &JsString,
    ) -> (Option<FlowSlot>, Option<TypedVar>) {
        // Rust-only (performance divergence): reuse the live declaration that selected the
        // overlay. A lookup from a different owning scope still consults that scope.
        let var = self.syntactic_scope.get_var(compiler, name);
        if self.scopes.is_empty() {
            return (var.map(FlowSlot::Var), var);
        }
        if let Some(var) = var {
            let owner = var.get_scope(compiler);
            let slot = match self.scopes.get(&owner) {
                Some(slots) if owner == self.syntactic_scope => {
                    Some(slots.get(name).map_or(FlowSlot::Var(var), |&type_| {
                        FlowSlot::Overlay(OverlaySlot {
                            name: name.clone(),
                            type_,
                        })
                    }))
                }
                Some(slots) => match slots.get(name) {
                    Some(&type_) => Some(FlowSlot::Overlay(OverlaySlot {
                        name: name.clone(),
                        type_,
                    })),
                    None => owner.get_slot(compiler, name).map(FlowSlot::Var),
                },
                None => Some(FlowSlot::Var(var)),
            };
            (slot, Some(var))
        } else {
            let scope = self.get_scope_for_name(compiler, name);
            let slot = self
                .scopes
                .get(&scope)
                .and_then(|slots| match slots.get(name) {
                    Some(&type_) => Some(FlowSlot::Overlay(OverlaySlot {
                        name: name.clone(),
                        type_,
                    })),
                    None => scope.get_slot(compiler, name).map(FlowSlot::Var),
                });
            (slot, None)
        }
    }

    // port: LinkedFlowScope#getCommonParentDeclarationScope
    pub fn get_common_parent_declaration_scope(
        compiler: &AbstractCompiler,
        left: &LinkedFlowScope,
        right: &LinkedFlowScope,
    ) -> TypedScope {
        if left.flows_from_bottom(compiler) {
            return right.syntactic_scope;
        } else if right.flows_from_bottom(compiler) {
            return left.syntactic_scope;
        }
        left.syntactic_scope
            .get_common_parent(compiler, right.syntactic_scope)
    }

    // port: LinkedFlowScope#equals
    /// Concrete `equals` without dynamic dispatch or downcasting.
    pub(crate) fn equals_linked(
        &self,
        compiler: &mut AbstractCompiler,
        that: &LinkedFlowScope,
    ) -> bool {
        if std::ptr::eq(self, that) {
            return true;
        }
        // If two flow scopes are in the same function, then they could have
        // two possible function scopes: the real one and the BOTTOM scope.
        // If they have different function scopes, we *should* iterate through all
        // the variables in each scope and compare. However, 99.9% of the time,
        // they're not equal. And the other .1% of the time, we can pretend
        // they're equal--this just means that data flow analysis will have
        // to propagate the entry lattice a little bit further than it
        // really needs to. Everything will still come out ok.
        self.function_scope == that.function_scope
            && self.scopes.equivalent(&that.scopes, |left, right| {
                Self::equal_scopes(compiler, left, right)
            })
    }

    // port: LinkedFlowScope#equals
    /// Java's `equals` compares slot types with `differsFrom`, which needs the registry.
    pub fn equals(&self, compiler: &mut AbstractCompiler, other: &dyn FlowScope) -> bool {
        let Some(that) = other.as_any().downcast_ref::<LinkedFlowScope>() else {
            return false;
        };
        self.equals_linked(compiler, that)
    }

    // port: LinkedFlowScope#equalScopes
    fn equal_scopes(compiler: &mut AbstractCompiler, left: &SlotMap, right: &SlotMap) -> bool {
        if left.ptr_eq(right) {
            return true;
        }
        left.equivalent(right, |slot_a, slot_b| {
            Self::equal_slots(compiler, *slot_a, *slot_b)
        })
    }

    // port: LinkedFlowScope#equalSlots
    /// Determines whether two slots are meaningfully different for the purposes of data flow
    /// analysis.
    fn equal_slots(
        compiler: &mut AbstractCompiler,
        slot_a: Option<TypeId>,
        slot_b: Option<TypeId>,
    ) -> bool {
        if slot_a == slot_b {
            return true;
        }
        let (reg, ast) = compiler.get_type_registry_and_ast();
        !check_not_null!(slot_a).differs_from(reg, ast, check_not_null!(slot_b))
    }

    // port: LinkedFlowScope#join
    #[allow(clippy::unnecessary_unwrap)] // Java's `fnSlotType == null || ..` branch shape
    fn join(
        compiler: &mut AbstractCompiler,
        linked_a: &LinkedFlowScope,
        linked_b: &LinkedFlowScope,
        common_parent: TypedScope,
    ) -> HamtPMap<TypedScope, SlotMap> {
        let flows_from_bottom_a = linked_a.flows_from_bottom(compiler);
        let flows_from_bottom_b = linked_b.flows_from_bottom(compiler);
        let trimmed_a = linked_a.trim_scopes(compiler, common_parent);
        let trimmed_b = linked_b.trim_scopes(compiler, common_parent);
        trimmed_a.reconcile(
            &trimmed_b,
            &mut |&scope_key: &TypedScope, scope_a: Option<&SlotMap>, scope_b: Option<&SlotMap>| {
                let empty_slots = HamtPMap::empty();
                let slots_a = scope_a.unwrap_or(&empty_slots);
                let slots_b = scope_b.unwrap_or(&empty_slots);
                let typed_scope_a = (!flows_from_bottom_a).then_some(scope_key);
                let typed_scope_b = (!flows_from_bottom_b).then_some(scope_key);
                slots_a.reconcile(
                    slots_b,
                    &mut |name: &JsString,
                          slot_a: Option<&Option<TypeId>>,
                          slot_b: Option<&Option<TypeId>>| {
                        // There are 5 different join cases:
                        // 1) The type is present in joinedScopeA, not in joinedScopeB,
                        //    and not in functionScope. Just use the one in A.
                        // 2) The type is present in joinedScopeB, not in joinedScopeA,
                        //    and not in functionScope. Just use the one in B.
                        // 3) The type is present in functionScope and joinedScopeA, but
                        //    not in joinedScopeB. Join the two types.
                        // 4) The type is present in functionScope and joinedScopeB, but
                        //    not in joinedScopeA. Join the two types.
                        // 5) The type is present in joinedScopeA and joinedScopeB. Join
                        //    the two types.
                        let type_a = slot_a.copied().flatten();
                        let type_b = slot_b.copied().flatten();
                        if type_b.is_none() {
                            let fn_slot =
                                typed_scope_b.and_then(|scope| scope.get_slot(compiler, name));
                            let fn_slot_type =
                                fn_slot.and_then(|fn_slot| fn_slot.get_type(compiler));
                            if fn_slot_type.is_none() || fn_slot_type == type_a {
                                // Case #1
                                return type_a;
                            } else {
                                // Case #3
                                let (reg, ast) = compiler.get_type_registry_and_ast();
                                let joined_type = check_not_null!(type_a).get_least_supertype(
                                    reg,
                                    ast,
                                    fn_slot_type.unwrap(),
                                );
                                return Some(joined_type);
                            }
                        } else if type_a.is_none() {
                            let fn_slot =
                                typed_scope_a.and_then(|scope| scope.get_slot(compiler, name));
                            let fn_slot_type =
                                fn_slot.and_then(|fn_slot| fn_slot.get_type(compiler));
                            if fn_slot_type.is_none() || fn_slot_type == type_b {
                                // Case #2
                                return type_b;
                            } else {
                                // Case #4
                                let (reg, ast) = compiler.get_type_registry_and_ast();
                                let joined_type = check_not_null!(type_b).get_least_supertype(
                                    reg,
                                    ast,
                                    fn_slot_type.unwrap(),
                                );
                                return Some(joined_type);
                            }
                        }
                        // Case #5
                        if type_a == type_b {
                            return type_a;
                        }
                        let (reg, ast) = compiler.get_type_registry_and_ast();
                        let joined_type =
                            type_a
                                .unwrap()
                                .get_least_supertype(reg, ast, type_b.unwrap());
                        Some(joined_type)
                    },
                )
            },
        )
    }
}

impl FlowScope for LinkedFlowScope {
    // port: LinkedFlowScope#inferSlotType
    fn infer_slot_type(
        self: Arc<Self>,
        compiler: &mut AbstractCompiler,
        symbol: &JsString,
        type_: Option<TypeId>,
    ) -> Arc<dyn FlowScope> {
        self.infer_slot_type_owned(compiler, symbol, type_)
    }

    fn infer_simple_slot_type(
        self: Arc<Self>,
        compiler: &mut AbstractCompiler,
        symbol: &JsString,
        declared: Option<TypedVar>,
        type_: Option<TypeId>,
    ) -> Arc<dyn FlowScope> {
        self.infer_simple_slot_type_owned(compiler, symbol, declared, type_)
    }
    // port: LinkedFlowScope#inferQualifiedSlot
    fn infer_qualified_slot(
        self: Arc<Self>,
        compiler: &mut AbstractCompiler,
        node: NodeId,
        symbol: &JsString,
        bottom_type: Option<TypeId>,
        inferred_type: TypeId,
        declared: bool,
    ) -> Arc<dyn FlowScope> {
        self.infer_qualified_slot_owned(
            compiler,
            node,
            symbol,
            bottom_type,
            inferred_type,
            declared,
        )
    }

    // port: LinkedFlowScope#getTypeOfThis
    fn get_type_of_this(&self, compiler: &mut AbstractCompiler) -> Option<TypeId> {
        self.get_type_of_this_linked(compiler)
    }

    // port: LinkedFlowScope#getRootNode
    fn get_root_node(&self, compiler: &AbstractCompiler) -> NodeId {
        self.syntactic_scope.get_root_node(compiler)
    }

    // port: LinkedFlowScope#getParentScope
    fn get_parent_scope(&self, _compiler: &AbstractCompiler) -> Option<TypedScope> {
        panic!("UnsupportedOperationException")
    }

    // port: LinkedFlowScope#getSlot
    /// Get the slot for the given symbol.
    fn get_slot(&self, compiler: &mut AbstractCompiler, name: &JsString) -> Option<FlowSlot> {
        self.get_slot_linked(compiler, name)
    }

    fn get_slot_with_declaration(
        &self,
        compiler: &mut AbstractCompiler,
        name: &JsString,
    ) -> (Option<FlowSlot>, Option<TypedVar>) {
        self.get_slot_with_declaration_linked(compiler, name)
    }

    // port: LinkedFlowScope#getOwnSlot
    fn get_own_slot(&self, _compiler: &mut AbstractCompiler, _name: &JsString) -> Option<FlowSlot> {
        panic!("UnsupportedOperationException")
    }

    // port: LinkedFlowScope#withSyntacticScope
    fn with_syntactic_scope(
        self: Arc<Self>,
        compiler: &mut AbstractCompiler,
        scope: TypedScope,
    ) -> Arc<dyn FlowScope> {
        self.with_syntactic_scope_owned(compiler, scope)
    }

    // port: LinkedFlowScope#getDeclarationScope
    fn get_declaration_scope(&self, _compiler: &AbstractCompiler) -> TypedScope {
        self.get_declaration_scope_linked()
    }

    fn has_qualified_overlay(&self) -> bool {
        self.has_qualified_overlay_linked()
    }

    fn as_any_arc(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }
}

impl Annotation for LinkedFlowScope {
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
    // port: LinkedFlowScope#hashCode
    fn hash_code(&self) -> i32 {
        panic!("UnsupportedOperationException")
    }
    /// Java's Object#toString; the identity hash is JVM-dependent, so the port prints 0.
    fn to_string(&self) -> String {
        format!("com.google.javascript.jscomp.LinkedFlowScope@{:x}", 0)
    }
}
impl LatticeElement for LinkedFlowScope {}

/// Join the two FlowScopes.
#[derive(Default)]
pub struct FlowScopeJoinOp {
    result: Option<Arc<LinkedFlowScope>>,
}

impl FlowScopeJoinOp {
    // port: LinkedFlowScope.FlowScopeJoinOp#FlowScopeJoinOp
    pub fn new() -> Self {
        Self { result: None }
    }

    /// Concrete `joinFlow` without dynamic dispatch or downcasting.
    pub(crate) fn join_linked(
        &mut self,
        compiler: &mut AbstractCompiler,
        input: Arc<LinkedFlowScope>,
    ) {
        if self.result.is_none() {
            self.result = Some(input);
            return;
        }
        self.join_linked_ref(compiler, &input);
    }

    fn join_linked_ref(&mut self, compiler: &mut AbstractCompiler, linked_input: &LinkedFlowScope) {
        let result = self.result.as_ref().unwrap();
        if std::ptr::eq(result.as_ref(), linked_input)
            || (result.scopes.ptr_eq(&linked_input.scopes)
                && result.function_scope == linked_input.function_scope)
        {
            return;
        }
        // NOTE: it would be nice to put 'null' as the syntactic scope if they're not
        // equal, but this is not currently feasible.  For joins that occur within a
        // single CFG node's flow, it's irrelevant, but for joins between separate
        // CFG nodes, there is *one* place where the syntactic scope is actually used:
        // when joining more than two scopes, the first two scopes are joined, and
        // then the join result is joined with the third.  When joining, we look up
        // the types (and existence) of vars in one scope in the other; so when a var
        // from the third scope (say, a local) is missing from the join result, it
        // looks through the syntactic scope before realizing  this.  A quick fix
        // might be to just check that the scope is non-null before trying to join;
        // a better long-term fix would be to improve how we do joins to avoid
        // excessive map entry creation: find a common ancestor, etc.  One
        // interesting consequence of the current approach is that we may end up
        // adding irrelevant block-local variables to the joined scope unnecessarily.
        let common =
            LinkedFlowScope::get_common_parent_declaration_scope(compiler, result, linked_input);
        let function_scope = if result.flows_from_bottom(compiler) {
            linked_input.function_scope
        } else {
            result.function_scope
        };
        let qualified_roots = result.qualified_overlay_roots | linked_input.qualified_overlay_roots;
        let joined = LinkedFlowScope::join(compiler, result, linked_input, common);
        self.result = Some(Arc::new(LinkedFlowScope::new(
            joined,
            common,
            function_scope,
            qualified_roots,
        )));
    }

    /// Concrete `finish` returning `Arc<LinkedFlowScope>` without trait-object coercion.
    pub(crate) fn finish_linked(self) -> Option<Arc<LinkedFlowScope>> {
        self.result
    }

    // port: LinkedFlowScope.FlowScopeJoinOp#joinFlow
    // NOTE(sdh): When joining flow scopes with different syntactic scopes,
    // we do not attempt to recover the correct syntactic scope.  This is
    // okay because joins only occur in two situations: (1) performed by
    // the DataFlowAnalysis class automatically between CFG nodes, and (2)
    // requested manually while traversing a single expression within a CFG
    // node.  The syntactic scope is always set at the beginning of flowing
    // through a CFG node.  In the case of (1), the join result's syntactic
    // scope is immediately replaced with the correct one when we flow through
    // the next node.  In the case of (2), both inputs will always have the
    // same syntactic scope.  So simply propagating either input's scope is
    // perfectly fine.
    pub fn join_flow(&mut self, compiler: &mut AbstractCompiler, input: Arc<dyn FlowScope>) {
        if self.result.is_none() {
            let linked_input: Arc<LinkedFlowScope> = input
                .as_any_arc()
                .downcast::<LinkedFlowScope>()
                .unwrap_or_else(|_| panic!("ClassCastException"));
            self.result = Some(linked_input);
            return;
        }
        let linked_input = input
            .as_ref()
            .as_any()
            .downcast_ref::<LinkedFlowScope>()
            .unwrap_or_else(|| panic!("ClassCastException"));
        self.join_linked_ref(compiler, linked_input);
    }

    // port: LinkedFlowScope.FlowScopeJoinOp#finish
    pub fn finish(self) -> Option<Arc<dyn FlowScope>> {
        self.result.map(|result| result as Arc<dyn FlowScope>)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlaySlot {
    // TODO(sdh): add a final PMap<String, OverlaySlot> for properties
    name: JsString,
    type_: Option<TypeId>,
}

impl OverlaySlot {
    // port: LinkedFlowScope.OverlaySlot#getName
    pub fn get_name(&self) -> JsString {
        self.name.clone()
    }

    // port: LinkedFlowScope.OverlaySlot#getType
    pub fn get_type(&self) -> Option<TypeId> {
        self.type_
    }

    // port: LinkedFlowScope.OverlaySlot#isTypeInferred
    pub fn is_type_inferred(&self) -> bool {
        true
    }

    // port: LinkedFlowScope.OverlaySlot#getDeclaration
    pub fn get_declaration(&self) -> Option<crate::typed_var::TypedVar> {
        None
    }

    // port: LinkedFlowScope.OverlaySlot#getJSDocInfo
    pub fn get_jsdoc_info(&self) -> Option<Arc<JSDocInfo>> {
        None
    }

    // port: LinkedFlowScope.OverlaySlot#getScope
    pub fn get_scope(&self) -> TypedScope {
        panic!("UnsupportedOperationException")
    }
}
