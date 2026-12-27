/*
 *
 * ***** BEGIN LICENSE BLOCK *****
 * Version: MPL 1.1/GPL 2.0
 *
 * The contents of this file are subject to the Mozilla Public License Version
 * 1.1 (the "License"); you may not use this file except in compliance with
 * the License. You may obtain a copy of the License at
 * http://www.mozilla.org/MPL/
 *
 * Software distributed under the License is distributed on an "AS IS" basis,
 * WITHOUT WARRANTY OF ANY KIND, either express or implied. See the License
 * for the specific language governing rights and limitations under the
 * License.
 *
 * The Original Code is Rhino code, released
 * May 6, 1999.
 *
 * The Initial Developer of the Original Code is
 * Netscape Communications Corporation.
 * Portions created by the Initial Developer are Copyright (C) 1997-1999
 * the Initial Developer. All Rights Reserved.
 *
 * Contributor(s):
 *   Bob Jervis
 *   Google Inc.
 *
 * Alternatively, the contents of this file may be used under the terms of
 * the GNU General Public License Version 2 or later (the "GPL"), in which
 * case the provisions of the GPL are applicable instead of those above. If
 * you wish to allow use of your version of this file only under the terms of
 * the GPL and not to allow others to use your version of this file under the
 * MPL, indicate your decision by deleting the provisions above and replacing
 * them with the notice and other provisions required by the GPL. If you do
 * not delete the provisions above, a recipient may use your version of this
 * file under either the MPL or the GPL.
 *
 * ***** END LICENSE BLOCK ***** */
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 9e36fe5:
//   src/com/google/javascript/rhino/jstype/UnionType.java.

use crate::{
    JSTypeNative, JSTypeRegistry, TypeId,
    boolean_literal_set::BooleanLiteralSet,
    function_type::FunctionType,
    js_type::{HasPropertyKind, JSType, JSTypeKind, TypePair},
    js_type_iterations::JSTypeIterations,
    property::PropertyKey,
    proxy_object_type::ProxyObjectType,
    templatized_type::TemplatizedType,
    type_string_builder::TypeStringBuilder,
};
use closure_rhino::{
    check_state, error_reporter::ErrorReporter, fast_hash::LookupSet, jscomp_base::Tri, node::Ast,
    outcome::Outcome,
};
use std::sync::Arc;

const MAX_UNION_SIZE: usize = 30;
pub(crate) struct UnionTypeData {
    /// Rust-only (performance divergence): `UnionAlternates` stores up to 4 alternates inline
    /// directly inside `UnionTypeData` (zero heap allocation for 99%+ of JS unions) and spills
    /// larger unions to `Arc<[TypeId]>`.
    pub(crate) alternates: UnionAlternates,
    pub(crate) alternates_resolved_before_build: bool,
    pub(crate) resolved_alternates_at_last_build: i32,
}

/// Rust-only (performance divergence): stack-inlined storage for up to 4 union alternates in
/// `UnionTypeBuilder`, avoiding a `Vec<TypeId>` heap allocation on almost every union build.
enum BuilderAlternates {
    Inline { buf: [TypeId; 4], len: u8 },
    Heap(Vec<TypeId>),
}

impl BuilderAlternates {
    #[inline]
    fn new() -> Self {
        Self::Inline {
            buf: [TypeId(0); 4],
            len: 0,
        }
    }

    #[inline]
    fn as_slice(&self) -> &[TypeId] {
        match self {
            Self::Inline { buf, len } => &buf[..usize::from(*len)],
            Self::Heap(v) => v.as_slice(),
        }
    }

    #[inline]
    fn as_mut_slice(&mut self) -> &mut [TypeId] {
        match self {
            Self::Inline { buf, len } => &mut buf[..usize::from(*len)],
            Self::Heap(v) => v.as_mut_slice(),
        }
    }

    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::Inline { len, .. } => usize::from(*len),
            Self::Heap(v) => v.len(),
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    fn push(&mut self, value: TypeId) {
        match self {
            Self::Inline { buf, len } => {
                let n = usize::from(*len);
                if n < buf.len() {
                    buf[n] = value;
                    *len += 1;
                } else {
                    let mut v = Vec::with_capacity(8);
                    v.extend_from_slice(&buf[..n]);
                    v.push(value);
                    *self = Self::Heap(v);
                }
            }
            Self::Heap(v) => v.push(value),
        }
    }

    #[inline]
    fn remove(&mut self, index: usize) -> TypeId {
        match self {
            Self::Inline { buf, len } => {
                let n = usize::from(*len);
                let removed = buf[index];
                buf.copy_within(index + 1..n, index);
                *len -= 1;
                removed
            }
            Self::Heap(v) => v.remove(index),
        }
    }
}

pub struct UnionTypeBuilder {
    rebuild_target: Option<TypeId>,
    alternates: BuilderAlternates,
    /// The alternates by identity once there are `IDENTITY_SET_THRESHOLD` of them (Java: an
    /// `IdentityHashMap`; point lookups only, never iterated).
    alternate_identity_set: Option<LookupSet<TypeId>>,
    built: bool,
    contains_void_type: bool,
    is_all_type: bool,
    is_native_unknown_type: bool,
    are_all_unknowns_checked: bool,
    alternates_resolved_before_build: bool,
    function_type_position: i32,
}
pub type Builder = UnionTypeBuilder;
impl Default for UnionTypeBuilder {
    fn default() -> Self {
        Self::new()
    }
}
// port: UnionType#builder
pub fn builder() -> UnionTypeBuilder {
    UnionTypeBuilder::new()
}
impl UnionTypeBuilder {
    const IDENTITY_SET_THRESHOLD: usize = 8;

    // port: UnionType.Builder#Builder
    pub fn new() -> Self {
        Self {
            rebuild_target: None,
            alternates: BuilderAlternates::new(),
            alternate_identity_set: None,
            built: false,
            contains_void_type: false,
            is_all_type: false,
            is_native_unknown_type: false,
            are_all_unknowns_checked: true,
            alternates_resolved_before_build: true,
            function_type_position: -1,
        }
    }
    // port: UnionType.Builder#Builder
    pub fn for_rebuild(rebuild_target: TypeId) -> Self {
        Self {
            rebuild_target: Some(rebuild_target),
            ..Self::new()
        }
    }
    // port: UnionType.Builder#isSubtype
    fn is_subtype(
        reg: &mut JSTypeRegistry,
        ast: &Ast,
        right_type: TypeId,
        left_type: TypeId,
    ) -> bool {
        right_type.is_subtype_without_structural_typing(reg, ast, left_type)
    }
    // port: UnionType.Builder#addAlternates
    pub fn add_alternates(
        &mut self,
        reg: &mut JSTypeRegistry,
        ast: &Ast,
        list: &[TypeId],
    ) -> &mut Self {
        for &t in list {
            self.add_alternate(reg, ast, t);
        }
        self
    }
    // port: UnionType.Builder#addAlternate
    pub fn add_alternate(
        &mut self,
        reg: &mut JSTypeRegistry,
        ast: &Ast,
        mut alternate: TypeId,
    ) -> &mut Self {
        self.check_has_not_built();
        if let Some(union) = alternate.to_maybe_union_type(reg) {
            let alternates = get_alternates(union, reg, ast);
            self.add_alternates(reg, ast, &alternates);
            return self;
        }
        if self.alternates.len() > MAX_UNION_SIZE {
            return self;
        }
        if !alternate.is_resolved(reg) {
            self.alternates_resolved_before_build = false;
            if self.contains_identical_alternate(alternate) {
                return self;
            }
            self.append_alternate(alternate);
            return self;
        }
        if alternate.is_no_type(reg) {
            return self;
        }
        self.is_all_type |= alternate.is_all_type(reg);
        self.contains_void_type |= alternate.is_void_type(reg);
        let is_alternate_unknown = matches!(reg.data(alternate).kind, JSTypeKind::Unknown(_));
        self.is_native_unknown_type |= is_alternate_unknown;
        if is_alternate_unknown {
            self.are_all_unknowns_checked &= alternate.is_checked_unknown_type(reg);
        }
        if self.is_all_type || self.is_native_unknown_type {
            return self;
        }
        if self.contains_identical_alternate(alternate) {
            return self;
        }
        if alternate.is_function_type(reg) && self.function_type_position != -1 {
            let other = self.alternates.as_slice()[self.function_type_position as usize]
                .to_maybe_function_type(reg)
                .unwrap();
            let supremum = alternate
                .to_maybe_function_type(reg)
                .unwrap()
                .sup_and_inf_helper(reg, ast, other, true);
            self.replace_alternate(self.function_type_position as usize, other, supremum);
            return self;
        }
        let mut alt_is_unknown = alternate.is_unknown_type(reg, ast);
        let mut alt_has_template_types_computed = false;
        let mut alt_has_template_types = false;
        let mut alt_is_disjoint_value = Self::is_disjoint_value_type(reg, alternate);
        let mut alt_is_clean_object =
            Self::is_clean_concrete_object_for_disjoint_check(reg, ast, alternate);
        let mut index = 0;
        while index < self.alternates.len() {
            let mut remove_current = false;
            let current = self.alternates.as_slice()[index];
            if !current.is_resolved(reg) {
                index += 1;
                continue;
            }
            if Self::are_disjoint_fast(
                reg,
                ast,
                alt_is_disjoint_value,
                alt_is_clean_object,
                alternate,
                current,
            ) {
                index += 1;
                continue;
            }
            let cur_is_unknown = current.is_unknown_type(reg, ast);
            if !alt_is_unknown && !cur_is_unknown && !alt_has_template_types_computed {
                alt_has_template_types = alternate.has_any_template_types(reg, ast);
                alt_has_template_types_computed = true;
            }
            if alt_is_unknown
                || cur_is_unknown
                || alt_has_template_types
                || current.has_any_template_types(reg, ast)
            {
                if alternate.equals(reg, ast, current) {
                    return self;
                }
            } else if alternate.is_templatized_type(reg) || current.is_templatized_type(reg) {
                if !current.is_templatized_type(reg) {
                    if Self::is_subtype(reg, ast, alternate, current) {
                        return self;
                    }
                } else if !alternate.is_templatized_type(reg) {
                    if Self::is_subtype(reg, ast, current, alternate) {
                        remove_current = true;
                    }
                } else {
                    let ta = alternate.to_maybe_templatized_type(reg).unwrap();
                    let tc = current.to_maybe_templatized_type(reg).unwrap();
                    if tc.wraps_same_raw_type(reg, ast, ta) {
                        if current.equals(reg, ast, alternate) {
                            return self;
                        } else if !tc.get_referenced_type(reg).is_readonly_array_type(reg) {
                            let raw = tc.get_referenced_obj_type_internal(reg).unwrap();
                            alternate = reg.create_templatized_type(ast, raw, &[]);
                            alt_is_unknown = alternate.is_unknown_type(reg, ast);
                            alt_has_template_types_computed = false;
                            alt_has_template_types = false;
                            alt_is_disjoint_value = Self::is_disjoint_value_type(reg, alternate);
                            alt_is_clean_object = Self::is_clean_concrete_object_for_disjoint_check(
                                reg, ast, alternate,
                            );
                            remove_current = true;
                        }
                    }
                }
            } else if Self::is_subtype(reg, ast, alternate, current) {
                self.may_register_dropped_properties(reg, ast, alternate, current);
                return self;
            } else if Self::is_subtype(reg, ast, current, alternate) {
                self.may_register_dropped_properties(reg, ast, current, alternate);
                remove_current = true;
            }
            if remove_current {
                self.remove_alternate_at(index);
                if index as i32 == self.function_type_position {
                    self.function_type_position = -1;
                } else if (index as i32) < self.function_type_position {
                    self.function_type_position -= 1;
                }
            } else {
                index += 1;
            }
        }
        if alternate.is_function_type(reg) {
            check_state!(self.function_type_position == -1);
            self.function_type_position = self.alternates.len() as i32;
        }
        self.append_alternate(alternate);
        self
    }
    // port: UnionType.Builder#containsIdenticalAlternate
    fn contains_identical_alternate(&self, candidate: TypeId) -> bool {
        if let Some(set) = &self.alternate_identity_set {
            return set.contains(&candidate);
        }
        self.alternates.as_slice().contains(&candidate)
    }
    // port: UnionType.Builder#appendAlternate
    fn append_alternate(&mut self, alternate: TypeId) {
        if let Some(set) = &mut self.alternate_identity_set {
            set.insert(alternate);
        } else if self.alternates.len() >= Self::IDENTITY_SET_THRESHOLD {
            let mut set = LookupSet::with_capacity((self.alternates.len() + 2) * 2);
            for &existing in self.alternates.as_slice() {
                set.insert(existing);
            }
            set.insert(alternate);
            self.alternate_identity_set = Some(set);
        }
        self.alternates.push(alternate);
    }
    // port: UnionType.Builder#replaceAlternate
    fn replace_alternate(&mut self, index: usize, previous: TypeId, replacement: TypeId) {
        self.alternates.as_mut_slice()[index] = replacement;
        if let Some(set) = &mut self.alternate_identity_set
            && previous != replacement
        {
            set.remove(&previous);
            set.insert(replacement);
        }
    }
    // port: UnionType.Builder#removeAlternateAt
    fn remove_alternate_at(&mut self, index: usize) {
        let removed = self.alternates.remove(index);
        if let Some(set) = &mut self.alternate_identity_set {
            set.remove(&removed);
        }
    }
    // port: UnionType.Builder#isDisjointValueType
    fn is_disjoint_value_type(reg: &JSTypeRegistry, t: TypeId) -> bool {
        matches!(
            reg.data(t).kind,
            JSTypeKind::Boolean(_)
                | JSTypeKind::Number(_)
                | JSTypeKind::BigInt(_)
                | JSTypeKind::String(_)
                | JSTypeKind::Void(_)
                | JSTypeKind::Null(_)
                | JSTypeKind::Symbol(_)
        )
    }
    // port: UnionType.Builder#isCleanConcreteObjectForDisjointCheck
    fn is_clean_concrete_object_for_disjoint_check(
        reg: &mut JSTypeRegistry,
        ast: &Ast,
        t: TypeId,
    ) -> bool {
        matches!(reg.data(t).kind, JSTypeKind::InstanceObject(_))
            && !t.is_unknown_type(reg, ast)
            && !t.is_templatized_type(reg)
            && crate::js_type::template_type_map_ref(t, reg).is_empty()
            && !t.has_any_template_types(reg, ast)
    }
    /// Fast disjointness check for common resolved alternates that cannot be subtypes of or
    /// equal to each other: two distinct pure `ValueType` singletons (excluding
    /// `KnownSymbolType`, which is a subtype of `symbol`), or a pure `ValueType` paired with a
    /// concrete, non-templatized, non-unknown `InstanceObjectType`.
    // port: UnionType.Builder#areDisjointFast
    fn are_disjoint_fast(
        reg: &mut JSTypeRegistry,
        ast: &Ast,
        alt_is_disjoint_value: bool,
        alt_is_clean_object: bool,
        alternate: TypeId,
        current: TypeId,
    ) -> bool {
        if alt_is_disjoint_value && Self::is_disjoint_value_type(reg, current) {
            // Each pure ValueType is a distinct concrete subclass singleton in the registry, so
            // different classes are disjoint and identical instances return false.
            return std::mem::discriminant(&reg.data(alternate).kind)
                != std::mem::discriminant(&reg.data(current).kind);
        }
        if alt_is_disjoint_value
            && Self::is_clean_concrete_object_for_disjoint_check(reg, ast, current)
        {
            return true;
        }
        alt_is_clean_object && Self::is_disjoint_value_type(reg, current)
    }
    // port: UnionType.Builder#mayRegisterDroppedProperties
    fn may_register_dropped_properties(
        &self,
        reg: &mut JSTypeRegistry,
        ast: &Ast,
        subtype: TypeId,
        supertype: TypeId,
    ) {
        if let (Some(sub), Some(sup)) = (
            subtype.to_maybe_record_type(reg),
            supertype.to_maybe_record_type(reg),
        ) {
            reg.register_dropped_properties_in_union(ast, sub, sup);
        }
    }
    // port: UnionType.Builder#build
    pub fn build(&mut self, reg: &mut JSTypeRegistry, ast: &Ast) -> TypeId {
        self.check_has_not_built();
        self.built = true;
        // Rust-only (performance divergence): when the result collapses to a single type (and is
        // not rebuilding an existing union in place), return that `TypeId` directly with zero heap
        // allocation instead of allocating an `Arc` and immediately discarding it.
        let single_or_multi: Result<TypeId, UnionAlternates> =
            if let Some(wildcard) = self.get_native_wildcard_type(reg) {
                if self.contains_void_type {
                    Err(UnionAlternates::from_slice(&[
                        wildcard,
                        reg.get_native_type(JSTypeNative::VOID_TYPE),
                    ]))
                } else {
                    Ok(wildcard)
                }
            } else if self.alternates.is_empty() {
                Ok(reg.get_native_type(JSTypeNative::NO_TYPE))
            } else if self.alternates.len() > MAX_UNION_SIZE {
                Ok(reg.get_native_type(JSTypeNative::UNKNOWN_TYPE))
            } else if self.alternates.len() == 1 {
                Ok(self.alternates.as_slice()[0])
            } else {
                Err(UnionAlternates::from_slice(self.alternates.as_slice()))
            };
        match single_or_multi {
            Ok(single) => {
                if let Some(target) = self.rebuild_target {
                    fill_from_alternates(
                        target,
                        reg,
                        UnionAlternates::from_slice(&[single]),
                        self.alternates_resolved_before_build,
                    );
                }
                single
            }
            Err(alts) => {
                if let Some(target) = self.rebuild_target {
                    fill_from_alternates(target, reg, alts, self.alternates_resolved_before_build);
                    target
                } else {
                    new(reg, ast, alts, self.alternates_resolved_before_build)
                }
            }
        }
    }
    // port: UnionType.Builder#getNativeWildcardType
    fn get_native_wildcard_type(&self, reg: &JSTypeRegistry) -> Option<TypeId> {
        if self.is_all_type {
            Some(reg.get_native_type(JSTypeNative::ALL_TYPE))
        } else if self.is_native_unknown_type {
            Some(reg.get_native_type(if self.are_all_unknowns_checked {
                JSTypeNative::CHECKED_UNKNOWN_TYPE
            } else {
                JSTypeNative::UNKNOWN_TYPE
            }))
        } else {
            None
        }
    }
    // port: UnionType.Builder#checkHasNotBuilt
    fn check_has_not_built(&self) {
        check_state!(
            !self.built,
            "Cannot reuse a `UnionType.Builder` that has already built."
        );
    }
}
// port: UnionType#UnionType
fn new(
    reg: &mut JSTypeRegistry,
    ast: &Ast,
    alternates: UnionAlternates,
    alternates_resolved_before_build: bool,
) -> TypeId {
    check_state!(!alternates.is_empty());
    let t = reg.alloc(
        JSTypeKind::Union(UnionTypeData {
            alternates,
            alternates_resolved_before_build,
            resolved_alternates_at_last_build: -1,
        }),
        None,
    );
    reg.finish_construction(t, ast);
    t
}
pub(crate) fn data(t: TypeId, reg: &JSTypeRegistry) -> &UnionTypeData {
    match &reg.data(t).kind {
        JSTypeKind::Union(d) => d,
        _ => panic!("ClassCastException"),
    }
}
fn data_mut(t: TypeId, reg: &mut JSTypeRegistry) -> &mut UnionTypeData {
    match &mut reg.data_mut(t).kind {
        JSTypeKind::Union(d) => d,
        _ => panic!("ClassCastException"),
    }
}
// port: UnionType#fillFromBuilder
fn fill_from_alternates(
    t: TypeId,
    reg: &mut JSTypeRegistry,
    final_alternates: UnionAlternates,
    alternates_resolved_before_build: bool,
) {
    check_state!(!data(t, reg).alternates_resolved_before_build);
    check_state!(!final_alternates.is_empty());
    let d = data_mut(t, reg);
    d.alternates = final_alternates;
    d.alternates_resolved_before_build = alternates_resolved_before_build;
}
// port: UnionType#countResolvedAlternates
fn count_resolved_alternates(t: TypeId, reg: &JSTypeRegistry) -> i32 {
    data(t, reg)
        .alternates
        .iter()
        .filter(|t| t.is_resolved(reg))
        .count() as i32
}
/// Rust-only (performance divergence): inline snapshot of a `UnionType`'s alternates for unions
/// with up to 4 members (almost all JS unions, e.g. `T|null|undefined`), avoiding an atomic
/// `Arc::clone` + `Arc::drop` on every `get_alternates` call while still releasing `&mut reg`.
#[derive(Clone, Debug)]
pub enum UnionAlternates {
    Inline([TypeId; 4], u8),
    Heap(Arc<[TypeId]>),
}
impl UnionAlternates {
    #[inline]
    pub fn from_slice(slice: &[TypeId]) -> Self {
        let len = slice.len();
        if len <= 4 {
            let mut buf = [TypeId(0); 4];
            buf[..len].copy_from_slice(slice);
            Self::Inline(buf, len as u8)
        } else {
            Self::Heap(Arc::from(slice))
        }
    }

    #[inline]
    pub fn same_storage(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Inline(a, al), Self::Inline(b, bl)) => {
                al == bl && a[..usize::from(*al)] == b[..usize::from(*bl)]
            }
            (Self::Heap(a), Self::Heap(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}
impl std::ops::Deref for UnionAlternates {
    type Target = [TypeId];
    #[inline]
    fn deref(&self) -> &[TypeId] {
        match self {
            Self::Inline(buf, len) => &buf[..usize::from(*len)],
            Self::Heap(arc) => arc,
        }
    }
}
impl AsRef<UnionAlternates> for UnionAlternates {
    #[inline]
    fn as_ref(&self) -> &UnionAlternates {
        self
    }
}
impl PartialEq<[TypeId]> for UnionAlternates {
    fn eq(&self, other: &[TypeId]) -> bool {
        &**self == other
    }
}
impl PartialEq<Vec<TypeId>> for UnionAlternates {
    fn eq(&self, other: &Vec<TypeId>) -> bool {
        &**self == other.as_slice()
    }
}
impl PartialEq for UnionAlternates {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}
impl Eq for UnionAlternates {}

/// Rust-only (performance divergence): inline snapshot of `data(t, reg).alternates` without
/// triggering `rebuild_alternates_if_needed`.
#[inline]
fn alternates_snapshot(t: TypeId, reg: &JSTypeRegistry) -> UnionAlternates {
    data(t, reg).alternates.clone()
}

#[cold]
#[inline(never)]
fn rebuild_alternates_if_needed(t: TypeId, reg: &mut JSTypeRegistry, ast: &Ast) {
    let resolved = count_resolved_alternates(t, reg);
    if resolved != data(t, reg).resolved_alternates_at_last_build {
        data_mut(t, reg).resolved_alternates_at_last_build = resolved;
        let mut b = UnionTypeBuilder::for_rebuild(t);
        let alternates = alternates_snapshot(t, reg);
        for &alternate in alternates.iter() {
            // NamedType resolves in place by updating its referencedType; preserve the wrapper so
            // unresolved NamedTypes keep their original name and do not collapse unions to UNKNOWN.
            let next = if alternate.is_named_type(reg) {
                alternate
            } else {
                alternate.get_resolved_or_self(reg)
            };
            b.add_alternate(reg, ast, next);
        }
        if !t.is_resolved(reg) && !data(t, reg).alternates_resolved_before_build {
            b.build(reg, ast);
            let count = count_resolved_alternates(t, reg);
            data_mut(t, reg).resolved_alternates_at_last_build = count;
        }
    }
}
// port: UnionType#getAlternates
#[inline]
pub fn get_alternates(t: TypeId, reg: &mut JSTypeRegistry, ast: &Ast) -> UnionAlternates {
    if !t.is_resolved(reg) && !data(t, reg).alternates_resolved_before_build {
        rebuild_alternates_if_needed(t, reg, ast);
    }
    alternates_snapshot(t, reg)
}
/// Rust-only (performance divergence): alias of `get_alternates` for hot read-only loops.
#[inline]
pub fn get_alternates_inline(t: TypeId, reg: &mut JSTypeRegistry, ast: &Ast) -> UnionAlternates {
    get_alternates(t, reg, ast)
}
/// Rust-only (performance divergence): borrows resolved union alternates without mutable
/// registry access. Returns `None` if lazy alternate rebuilding is still required.
#[inline]
pub fn get_alternates_if_resolved(t: TypeId, reg: &JSTypeRegistry) -> Option<&[TypeId]> {
    let d = data(t, reg);
    if t.is_resolved(reg) || d.alternates_resolved_before_build {
        Some(&d.alternates)
    } else {
        None
    }
}
pub trait UnionType {
    fn get_alternates(self, reg: &mut JSTypeRegistry, ast: &Ast) -> UnionAlternates;
    fn contains(self, reg: &mut JSTypeRegistry, ast: &Ast, type_: TypeId) -> bool;
    fn get_restricted_union(self, reg: &mut JSTypeRegistry, ast: &Ast, type_: TypeId) -> TypeId;
}
impl UnionType for TypeId {
    // port: UnionType#getAlternates
    #[inline]
    fn get_alternates(self, reg: &mut JSTypeRegistry, ast: &Ast) -> UnionAlternates {
        get_alternates(self, reg, ast)
    }
    // port: UnionType#contains
    fn contains(self, reg: &mut JSTypeRegistry, ast: &Ast, type_: TypeId) -> bool {
        for t in get_alternates_inline(self, reg, ast).iter().copied() {
            if type_.equals(reg, ast, t) {
                return true;
            }
        }
        false
    }
    // port: UnionType#getRestrictedUnion
    fn get_restricted_union(self, reg: &mut JSTypeRegistry, ast: &Ast, type_: TypeId) -> TypeId {
        let alternates = alternates_snapshot(self, reg);
        let size = alternates.len();
        let mut restricted: Option<UnionTypeBuilder> = None;
        for i in 0..size {
            let t = alternates[i];
            // Keep all unknown/unresolved types.
            if t.is_unknown_type(reg, ast) || !t.is_subtype_of(reg, ast, type_) {
                if let Some(ref mut r) = restricted {
                    r.add_alternate(reg, ast, t);
                }
            } else if restricted.is_none() {
                let mut r = UnionTypeBuilder::new();
                for &prev in &alternates[..i] {
                    r.add_alternate(reg, ast, prev);
                }
                restricted = Some(r);
            }
        }
        if let Some(mut r) = restricted {
            r.build(reg, ast)
        } else if size == 1 {
            alternates[0]
        } else {
            self
        }
    }
}
// port: UnionType#getTypeClass
pub(crate) fn get_type_class(
    _t: TypeId,
    _reg: &JSTypeRegistry,
) -> crate::js_type_class::JSTypeClass {
    crate::js_type_class::JSTypeClass::UNION
}
// port: UnionType#findPropertyTypeWithoutConsideringTemplateTypes
pub(crate) fn find_property_type_without_considering_template_types(
    t: TypeId,
    reg: &mut JSTypeRegistry,
    ast: &Ast,
    name: PropertyKey,
) -> Option<TypeId> {
    let mut property_type: Option<TypeId> = None;
    for alternate in alternates_snapshot(t, reg).iter().copied() {
        if alternate.is_null_type(reg) || alternate.is_void_type(reg) {
            continue;
        }
        let Some(alt_property_type) = alternate.find_property_type(reg, ast, name.clone()) else {
            continue;
        };
        property_type = Some(if let Some(property_type) = property_type {
            property_type.get_least_supertype(reg, ast, alt_property_type)
        } else {
            alt_property_type
        });
    }
    property_type
}
// port: UnionType#testForEquality
pub(crate) fn test_for_equality(
    t: TypeId,
    reg: &mut JSTypeRegistry,
    ast: &Ast,
    that: TypeId,
) -> Option<Tri> {
    let mut result = None;
    for element in alternates_snapshot(t, reg).iter().copied() {
        let test = element.test_for_equality(reg, ast, that);
        if result.is_none() {
            result = test;
        } else if result != test {
            return Some(Tri::UNKNOWN);
        }
    }
    result
}
// port: UnionType#getLeastSupertype
pub(crate) fn get_least_supertype(
    t: TypeId,
    reg: &mut JSTypeRegistry,
    ast: &Ast,
    that: TypeId,
) -> TypeId {
    if !that.is_unknown_type(reg, ast) && !that.is_union_type(reg) {
        for alternate in alternates_snapshot(t, reg).iter().copied() {
            if !alternate.is_unknown_type(reg, ast) && that.is_subtype_of(reg, ast, alternate) {
                return t;
            }
        }
    }
    crate::js_type::get_least_supertype(t, reg, ast, that)
}
// port: UnionType#getGreatestSubtype
pub(crate) fn get_greatest_subtype(
    union: TypeId,
    reg: &mut JSTypeRegistry,
    ast: &Ast,
    that: TypeId,
) -> TypeId {
    let mut builder = UnionTypeBuilder::new();
    for alternate in alternates_snapshot(union, reg).iter().copied() {
        if alternate.is_subtype_of(reg, ast, that) {
            builder.add_alternate(reg, ast, alternate);
        }
    }
    if let Some(those) = that.to_maybe_union_type(reg) {
        for alternate in get_alternates_inline(those, reg, ast).iter().copied() {
            if alternate.is_subtype_of(reg, ast, union) {
                builder.add_alternate(reg, ast, alternate);
            }
        }
    } else if that.is_subtype_of(reg, ast, union) {
        builder.add_alternate(reg, ast, that);
    }
    let result = builder.build(reg, ast);
    if !result.is_no_type(reg) {
        result
    } else if union.is_object(reg, ast) && that.is_object(reg, ast) && !that.is_no_type(reg) {
        reg.get_native_type(JSTypeNative::NO_OBJECT_TYPE)
    } else {
        reg.get_native_type(JSTypeNative::NO_TYPE)
    }
}
// port: UnionType#getPropertyKind
pub(crate) fn get_property_kind(
    t: TypeId,
    reg: &mut JSTypeRegistry,
    ast: &Ast,
    name: PropertyKey,
    autobox: bool,
) -> HasPropertyKind {
    let mut found = false;
    let mut always = true;
    for alternate in alternates_snapshot(t, reg).iter().copied() {
        if alternate.is_null_type(reg) || alternate.is_void_type(reg) {
            continue;
        }
        match alternate.get_property_kind_with_autobox(reg, ast, name.clone(), autobox) {
            HasPropertyKind::KNOWN_PRESENT => found = true,
            HasPropertyKind::ABSENT => always = false,
            HasPropertyKind::MAYBE_PRESENT => {
                found = true;
                always = false;
            }
        }
        if found && !always {
            break;
        }
    }
    if found {
        if always {
            HasPropertyKind::KNOWN_PRESENT
        } else {
            HasPropertyKind::MAYBE_PRESENT
        }
    } else {
        HasPropertyKind::ABSENT
    }
}
// port: UnionType#recursionUnsafeHashCode
pub(crate) fn recursion_unsafe_hash_code(t: TypeId, reg: &JSTypeRegistry) -> i32 {
    let mut hash = data(t, reg).alternates.len() as i32;
    for &t in data(t, reg).alternates.iter() {
        hash = hash.wrapping_mul(t.hash_code(reg));
    }
    hash
}
// port: UnionType#toMaybeUnionType
pub(crate) fn to_maybe_union_type(t: TypeId, _reg: &JSTypeRegistry) -> Option<TypeId> {
    Some(t)
}
// port: UnionType#appendTo
pub(crate) fn append_to(
    t: TypeId,
    reg: &mut JSTypeRegistry,
    ast: &Ast,
    sb: &mut TypeStringBuilder,
) {
    sb.append("(");
    let mut names = Vec::new();
    for alt in alternates_snapshot(t, reg).iter().copied() {
        names.push(sb.clone_with_config().append_type(reg, ast, alt).build());
    }
    names.sort();
    sb.append_all(names, "|").append(")");
}
// port: UnionType#getPossibleToBooleanOutcomes
pub(crate) fn get_possible_to_boolean_outcomes(
    t: TypeId,
    reg: &JSTypeRegistry,
) -> BooleanLiteralSet {
    let mut literals = BooleanLiteralSet::EMPTY;
    for &element in data(t, reg).alternates.iter() {
        literals = literals.union(element.get_possible_to_boolean_outcomes(reg));
        if literals == BooleanLiteralSet::BOTH {
            break;
        }
    }
    literals
}
// port: UnionType#visit
pub(crate) fn visit<T>(
    t: TypeId,
    reg: &mut JSTypeRegistry,
    ast: &Ast,
    visitor: &mut impl crate::visitor::Visitor<T>,
) -> T {
    visitor.case_union_type(reg, ast, t)
}
// port: UnionType#visit
pub(crate) fn visit_relationship<T>(
    t: TypeId,
    reg: &mut JSTypeRegistry,
    ast: &Ast,
    visitor: &mut impl crate::relationship_visitor::RelationshipVisitor<T>,
    that: TypeId,
) -> T {
    visitor.case_union_type(reg, ast, t, that)
}
// port: UnionType#resolveInternal
pub(crate) fn resolve_internal(
    t: TypeId,
    reg: &mut JSTypeRegistry,
    ast: &Ast,
    reporter: &mut dyn ErrorReporter,
) -> TypeId {
    if data(t, reg).alternates_resolved_before_build {
        return t;
    }
    let current_alternates = alternates_snapshot(t, reg);
    let size = current_alternates.len();
    let mut resolved_alternates: Option<Vec<TypeId>> = None;
    for i in 0..size {
        let original = current_alternates[i];
        let resolved = original.resolve_with_reporter(reg, ast, reporter);
        // NamedType resolves in place by updating its referencedType; preserve the wrapper so
        // unresolved NamedTypes keep their original name and do not collapse unions to UNKNOWN.
        let replacement = if original.is_named_type(reg) {
            original
        } else {
            resolved
        };
        if resolved_alternates.is_none() && replacement != original {
            let mut v = Vec::with_capacity(size);
            v.extend_from_slice(&current_alternates[..i]);
            resolved_alternates = Some(v);
        }
        if let Some(ref mut v) = resolved_alternates {
            v.push(replacement);
        }
    }
    let mut builder = UnionTypeBuilder::for_rebuild(t);
    builder.add_alternates(
        reg,
        ast,
        resolved_alternates
            .as_deref()
            .unwrap_or(&current_alternates),
    );
    builder.build(reg, ast)
}
// port: UnionType#collapseUnion
pub(crate) fn collapse_union(t: TypeId, reg: &mut JSTypeRegistry, ast: &Ast) -> Option<TypeId> {
    let mut current_value = None;
    let mut current_common_super = None;
    for a in alternates_snapshot(t, reg).iter().copied() {
        if a.is_unknown_type(reg, ast) {
            return Some(reg.get_native_type(JSTypeNative::UNKNOWN_TYPE));
        }
        if let Some(obj) = a.to_object_type(reg) {
            if current_value.is_some() {
                return Some(reg.get_native_type(JSTypeNative::ALL_TYPE));
            }
            current_common_super = Some(if let Some(current) = current_common_super {
                reg.find_common_super_object(ast, current, obj)
            } else {
                obj
            });
        } else if current_value.is_none() && current_common_super.is_none() {
            current_value = Some(a);
        } else {
            return Some(reg.get_native_type(JSTypeNative::ALL_TYPE));
        }
    }
    current_common_super
}
// port: UnionType#matchConstraint
pub(crate) fn match_constraint(t: TypeId, reg: &mut JSTypeRegistry, ast: &Ast, constraint: TypeId) {
    for alternate in alternates_snapshot(t, reg).iter().copied() {
        alternate.match_constraint(reg, ast, constraint);
    }
}
// port: UnionType#matchesNumberContext
pub(crate) fn matches_number_context(t: TypeId, reg: &mut JSTypeRegistry, ast: &Ast) -> bool {
    for t in get_alternates_inline(t, reg, ast).iter().copied() {
        if t.matches_number_context(reg, ast) {
            return true;
        }
    }
    false
}
// port: UnionType#matchesStringContext
pub(crate) fn matches_string_context(t: TypeId, reg: &mut JSTypeRegistry, ast: &Ast) -> bool {
    for t in get_alternates_inline(t, reg, ast).iter().copied() {
        if t.matches_string_context(reg, ast) {
            return true;
        }
    }
    false
}
// port: UnionType#matchesSymbolContext
pub(crate) fn matches_symbol_context(t: TypeId, reg: &mut JSTypeRegistry, ast: &Ast) -> bool {
    for t in get_alternates_inline(t, reg, ast).iter().copied() {
        if t.matches_symbol_context(reg, ast) {
            return true;
        }
    }
    false
}
// port: UnionType#matchesObjectContext
pub(crate) fn matches_object_context(t: TypeId, reg: &mut JSTypeRegistry, ast: &Ast) -> bool {
    for t in get_alternates_inline(t, reg, ast).iter().copied() {
        if t.matches_object_context(reg, ast) {
            return true;
        }
    }
    false
}
// port: UnionType#canBeCalled
pub(crate) fn can_be_called(t: TypeId, reg: &mut JSTypeRegistry, ast: &Ast) -> bool {
    for t in get_alternates_inline(t, reg, ast).iter().copied() {
        if !t.can_be_called(reg, ast) {
            return false;
        }
    }
    true
}
// port: UnionType#isNullable
pub(crate) fn is_nullable(t: TypeId, reg: &mut JSTypeRegistry, ast: &Ast) -> bool {
    for t in get_alternates_inline(t, reg, ast).iter().copied() {
        if t.is_nullable(reg, ast) {
            return true;
        }
    }
    false
}
// port: UnionType#isVoidable
pub(crate) fn is_voidable(t: TypeId, reg: &mut JSTypeRegistry, ast: &Ast) -> bool {
    for t in get_alternates_inline(t, reg, ast).iter().copied() {
        if t.is_voidable(reg, ast) {
            return true;
        }
    }
    false
}
// port: UnionType#isExplicitlyVoidable
pub(crate) fn is_explicitly_voidable(t: TypeId, reg: &mut JSTypeRegistry, ast: &Ast) -> bool {
    for t in get_alternates_inline(t, reg, ast).iter().copied() {
        if t.is_explicitly_voidable(reg, ast) {
            return true;
        }
    }
    false
}
// port: UnionType#isUnknownType
pub(crate) fn is_unknown_type(t: TypeId, reg: &mut JSTypeRegistry, ast: &Ast) -> bool {
    // Rust-only (performance divergence): fast-scan resolved union alternates via cached
    // `JSTypeData::unknown_state` without cloning `UnionAlternates` when no alternate needs
    // lazy resolution. Stops immediately on `UNKNOWN_SLOW` so any side effect matches Java order.
    if t.is_resolved(reg) || data(t, reg).alternates_resolved_before_build {
        let mut needs_slow = false;
        for &alt in data(t, reg).alternates.iter() {
            let state = reg.data(alt).unknown_state;
            if state == crate::js_type::UNKNOWN_TRUE {
                return true;
            }
            if state == crate::js_type::UNKNOWN_SLOW {
                needs_slow = true;
                break;
            }
        }
        if !needs_slow {
            return false;
        }
    }
    for t in get_alternates_inline(t, reg, ast).iter().copied() {
        if t.is_unknown_type(reg, ast) {
            return true;
        }
    }
    false
}
// port: UnionType#isStruct
pub(crate) fn is_struct(t: TypeId, reg: &mut JSTypeRegistry, ast: &Ast) -> bool {
    for t in get_alternates_inline(t, reg, ast).iter().copied() {
        if t.is_struct(reg, ast) {
            return true;
        }
    }
    false
}
// port: UnionType#isDict
pub(crate) fn is_dict(t: TypeId, reg: &mut JSTypeRegistry, ast: &Ast) -> bool {
    for t in get_alternates_inline(t, reg, ast).iter().copied() {
        if t.is_dict(reg, ast) {
            return true;
        }
    }
    false
}
// port: UnionType#isObject
pub(crate) fn is_object(t: TypeId, reg: &mut JSTypeRegistry, ast: &Ast) -> bool {
    for t in get_alternates_inline(t, reg, ast).iter().copied() {
        if !t.is_object(reg, ast) {
            return false;
        }
    }
    true
}
// port: UnionType#hasAnyTemplateTypesInternal
pub(crate) fn has_any_template_types_internal(
    t: TypeId,
    reg: &mut JSTypeRegistry,
    ast: &Ast,
) -> bool {
    for t in get_alternates_inline(t, reg, ast).iter().copied() {
        if t.has_any_template_types(reg, ast) {
            return true;
        }
    }
    false
}
// port: UnionType#autobox
pub(crate) fn autobox(t: TypeId, reg: &mut JSTypeRegistry, ast: &Ast) -> TypeId {
    JSTypeIterations::map_types_union(reg, ast, |reg, alt| alt.autobox(reg, ast), t)
}
// port: UnionType#restrictByNotNullOrUndefined
pub(crate) fn restrict_by_not_null_or_undefined(
    t: TypeId,
    reg: &mut JSTypeRegistry,
    ast: &Ast,
) -> TypeId {
    JSTypeIterations::map_types_union(
        reg,
        ast,
        |reg, alt| alt.restrict_by_not_null_or_undefined(reg, ast),
        t,
    )
}
// port: UnionType#restrictByNotUndefined
pub(crate) fn restrict_by_not_undefined(t: TypeId, reg: &mut JSTypeRegistry, ast: &Ast) -> TypeId {
    JSTypeIterations::map_types_union(
        reg,
        ast,
        |reg, alt| alt.restrict_by_not_undefined(reg, ast),
        t,
    )
}
// port: UnionType#restrictByNotNull
pub(crate) fn restrict_by_not_null(t: TypeId, reg: &mut JSTypeRegistry, ast: &Ast) -> TypeId {
    JSTypeIterations::map_types_union(reg, ast, |reg, alt| alt.restrict_by_not_null(reg, ast), t)
}
// port: UnionType#getRestrictedTypeGivenOutcome
pub(crate) fn get_restricted_type_given_outcome(
    t: TypeId,
    reg: &mut JSTypeRegistry,
    ast: &Ast,
    outcome: Outcome,
) -> TypeId {
    JSTypeIterations::map_types_union(
        reg,
        ast,
        |reg, alt| alt.get_restricted_type_given_outcome(reg, ast, outcome),
        t,
    )
}
// port: UnionType#getTypesUnderEquality
pub(crate) fn get_types_under_equality(
    t: TypeId,
    reg: &mut JSTypeRegistry,
    ast: &Ast,
    that: TypeId,
) -> TypePair {
    get_types_under_comparison(t, reg, ast, that, |el, reg, ast, that| {
        el.get_types_under_equality(reg, ast, that)
    })
}
// port: UnionType#getTypesUnderInequality
pub(crate) fn get_types_under_inequality(
    t: TypeId,
    reg: &mut JSTypeRegistry,
    ast: &Ast,
    that: TypeId,
) -> TypePair {
    get_types_under_comparison(t, reg, ast, that, |el, reg, ast, that| {
        el.get_types_under_inequality(reg, ast, that)
    })
}
// port: UnionType#getTypesUnderShallowInequality
pub(crate) fn get_types_under_shallow_inequality(
    t: TypeId,
    reg: &mut JSTypeRegistry,
    ast: &Ast,
    that: TypeId,
) -> TypePair {
    get_types_under_comparison(t, reg, ast, that, |el, reg, ast, that| {
        el.get_types_under_shallow_inequality(reg, ast, that)
    })
}
// port: UnionType#getTypesUnderComparison
fn get_types_under_comparison(
    t: TypeId,
    reg: &mut JSTypeRegistry,
    ast: &Ast,
    that: TypeId,
    mut comparison: impl FnMut(TypeId, &mut JSTypeRegistry, &Ast, TypeId) -> TypePair,
) -> TypePair {
    let alternates = alternates_snapshot(t, reg);
    let size = alternates.len();
    let mut this_restricted: Option<UnionTypeBuilder> = None;
    let mut that_restricted: Option<UnionTypeBuilder> = None;
    let mut that_matched = false;
    for i in 0..size {
        let element = alternates[i];
        let p = comparison(element, reg, ast, that);
        if let Some(builder) = &mut this_restricted {
            if let Some(a) = p.type_a {
                builder.add_alternate(reg, ast, a);
            }
        } else if p.type_a != Some(element) {
            let mut b = UnionTypeBuilder::new();
            for &prev in &alternates[..i] {
                b.add_alternate(reg, ast, prev);
            }
            if let Some(a) = p.type_a {
                b.add_alternate(reg, ast, a);
            }
            this_restricted = Some(b);
        }
        // Every non-null p.typeB is NO_TYPE, `that`, or a subset of `that`'s alternates, so once any
        // alternate yields `that` itself, `that` subsumes all other alternates and no builder is
        // needed. When `that` is a 1-alternate union, element.getTypesUnder* unwraps it via
        // thisResult, so identical(p.typeB, that) is only true for already-canonical `that`.
        if !that_matched && let Some(b_type) = p.type_b {
            if b_type == that {
                that_matched = true;
                that_restricted = None;
            } else {
                that_restricted
                    .get_or_insert_with(UnionTypeBuilder::new)
                    .add_alternate(reg, ast, b_type);
            }
        }
    }
    let this_result = if let Some(mut b) = this_restricted {
        b.build(reg, ast)
    } else if size == 1 {
        alternates[0]
    } else {
        t
    };
    let that_result = if that_matched {
        that
    } else if let Some(mut b) = that_restricted {
        b.build(reg, ast)
    } else {
        reg.get_native_type(JSTypeNative::NO_TYPE)
    };
    TypePair::new(Some(this_result), Some(that_result))
}
