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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit ab8910a:
//   src/com/google/javascript/rhino/jstype/BuiltinTypeInterner.java,
//   src/com/google/javascript/rhino/jstype/JSTypeRegistry.java.

//! Port of `BuiltinTypeInterner.java`: structurally interns closed, parameter-free
//! `TemplatizedType`s and insertion-order-preserving `UnionType`s behind
//! `JSTypeRegistry#createTemplatizedType`, `#createUnionType` and `JSTypeIterations#mapTypes`,
//! per `JSTypeResolver` definition epoch.
//!
//! Java keys its tables by `JSType` reference identity (`IdentityHashMap`, `System.identityHashCode`);
//! here a `TypeId` is that identity. The tables are point lookups only, never iterated by the
//! compiler. The interner lives in the registry and its operations take the registry, since
//! building a union can re-enter `createTemplatizedType` (case 7a of `UnionType.Builder`).

use crate::{
    JSTypeNative, JSTypeRegistry, TypeId,
    js_type::{JSType, JSTypeKind},
    union_type::UnionTypeBuilder,
};
use closure_rhino::{
    fast_hash::{IndexMap, IndexSet},
    node::Ast,
};
use std::hash::{Hash, Hasher};

/// The 7 concrete `ValueType` scalar singletons seeded into `internedTypes` (excluding `?`, `??`,
/// `*`, and `None`).
const SEEDED_SCALAR_NATIVES: [JSTypeNative; 7] = [
    JSTypeNative::BOOLEAN_TYPE,
    JSTypeNative::NUMBER_TYPE,
    JSTypeNative::BIGINT_TYPE,
    JSTypeNative::STRING_TYPE,
    JSTypeNative::VOID_TYPE,
    JSTypeNative::NULL_TYPE,
    JSTypeNative::SYMBOL_TYPE,
];

/// The interner's state (`BuiltinTypeInterner`'s fields).
#[derive(Clone, Debug, Default)]
pub(crate) struct BuiltinTypeInterner {
    pub(crate) cache_epoch: i32,
    /// Point lookups only; never iterated, so iteration order cannot affect determinism.
    pub(crate) interned_types: IndexSet<TypeId>,
    /// Point lookups only; never iterated, so iteration order cannot affect determinism.
    pub(crate) interned_templatized: IndexMap<IdentityKey, TypeId>,
    /// Point lookups only; never iterated, so iteration order cannot affect determinism.
    pub(crate) interned_unions: IndexMap<IdentityKey, TypeId>,
}

/// A key of identities: an optional base type and a list of types
/// (`BuiltinTypeInterner.IdentityKey`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IdentityKey {
    pub(crate) base_type: Option<TypeId>,
    pub(crate) types: Box<[TypeId]>,
}

impl Hash for IdentityKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        IdentityKeyRef {
            base_type: self.base_type,
            types: &self.types,
        }
        .hash(state);
    }
}

/// The scratch lookup key (`scratchLookupKey`): the same identities, borrowed.
struct IdentityKeyRef<'a> {
    base_type: Option<TypeId>,
    types: &'a [TypeId],
}

impl Hash for IdentityKeyRef<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.base_type.hash(state);
        self.types.hash(state);
    }
}

impl indexmap::Equivalent<IdentityKey> for IdentityKeyRef<'_> {
    fn equivalent(&self, key: &IdentityKey) -> bool {
        self.base_type == key.base_type && *self.types == *key.types
    }
}

impl IdentityKey {
    fn new(base_type: Option<TypeId>, types: &[TypeId]) -> Self {
        Self {
            base_type,
            types: types.into(),
        }
    }
}

impl BuiltinTypeInterner {
    // port: BuiltinTypeInterner#BuiltinTypeInterner
    pub(crate) fn create(reg: &mut JSTypeRegistry, ast: &Ast) -> Self {
        let mut interner = Self {
            cache_epoch: -1,
            ..Self::default()
        };
        // Java calls ensureCurrentEpoch() in the constructor, before the registry holds the
        // interner; the seeding reads only native types.
        let epoch = reg.resolver.get_definition_epoch();
        if interner.cache_epoch != epoch {
            Self::reset_and_seed_into(&mut interner, reg, ast, epoch);
        }
        interner
    }

    // port: BuiltinTypeInterner#resetAndSeed
    fn reset_and_seed_into(interner: &mut Self, reg: &mut JSTypeRegistry, ast: &Ast, epoch: i32) {
        interner.interned_types.clear();
        interner.interned_templatized.clear();
        interner.interned_unions.clear();

        // 1. Seed strictly the 7 concrete ValueType scalar singletons.
        for native in SEEDED_SCALAR_NATIVES {
            interner.interned_types.insert(reg.get_native_type(native));
        }

        // 2. In CLOSED epochs, seed every scalar-backed native UnionType singleton under its
        // native alternate order. In OPEN epochs, newly constructed UnionTypes remain unresolved
        // and queued on JSTypeResolver until Closer.close(), so pre-resolved native UnionType
        // singletons are not returned during OPEN epochs.
        if reg.resolver.is_closed() {
            for native_id in JSTypeNative::VALUES {
                let Some(native_type) = reg.get_native_type_opt(native_id) else {
                    continue;
                };
                if !matches!(reg.data(native_type).kind, JSTypeKind::Union(_)) {
                    continue;
                }
                let alternates = crate::union_type::get_alternates(native_type, reg, ast);
                if alternates.len() < 2 {
                    continue;
                }
                let all_seeded_scalars = alternates.iter().all(|&alt| {
                    !matches!(reg.data(alt).kind, JSTypeKind::Union(_))
                        && interner.interned_types.contains(&alt)
                });
                if all_seeded_scalars {
                    interner
                        .interned_unions
                        .entry(IdentityKey::new(None, &alternates))
                        .or_insert(native_type);
                    interner.interned_types.insert(native_type);
                }
            }
        }

        interner.cache_epoch = epoch;
    }
}

impl JSTypeRegistry {
    /// The interner, brought to the current definition epoch, when the resolver is open or
    /// closed (not closing).
    // port: JSTypeRegistry#activeBuiltinInterner
    pub(crate) fn active_builtin_interner(&mut self, ast: &Ast) -> bool {
        if self.builtin_interner.is_some() && self.resolver.is_open_or_closed() {
            self.builtin_interner_ensure_current_epoch(ast);
            return true;
        }
        false
    }

    // port: BuiltinTypeInterner#ensureCurrentEpoch
    fn builtin_interner_ensure_current_epoch(&mut self, ast: &Ast) {
        let epoch = self.resolver.get_definition_epoch();
        if self.builtin_interner.as_ref().unwrap().cache_epoch != epoch {
            let mut interner = self.builtin_interner.take().unwrap();
            BuiltinTypeInterner::reset_and_seed_into(&mut interner, self, ast, epoch);
            self.builtin_interner = Some(interner);
        }
    }

    fn interned_types_contains(&self, t: TypeId) -> bool {
        self.builtin_interner
            .as_ref()
            .unwrap()
            .interned_types
            .contains(&t)
    }

    // port: BuiltinTypeInterner#isUnknownOrCheckedUnknown
    fn is_unknown_or_checked_unknown(&self, t: TypeId) -> bool {
        t == self.get_native_type(JSTypeNative::UNKNOWN_TYPE)
            || t == self.get_native_type(JSTypeNative::CHECKED_UNKNOWN_TYPE)
    }

    // port: BuiltinTypeInterner#tryInternTemplatized
    pub(crate) fn try_intern_templatized(
        &mut self,
        ast: &Ast,
        base_type: TypeId,
        templatized_types: &[TypeId],
    ) -> Option<TypeId> {
        if !base_type.is_resolved(self)
            || matches!(
                self.data(base_type).kind,
                JSTypeKind::ProxyObject(_)
                    | JSTypeKind::Named(_)
                    | JSTypeKind::Templatized(_)
                    | JSTypeKind::Template(_)
            )
            || base_type.is_unknown_type(self, ast)
            || base_type.is_empty_type(self)
        {
            return None;
        }
        let count = templatized_types.len();
        let mut all_strictly_internable =
            count > 0 && count == base_type.get_template_param_count(self);
        for &arg in templatized_types {
            if self.interned_types_contains(arg) {
                continue;
            }
            if self.is_unknown_or_checked_unknown(arg) {
                all_strictly_internable = false;
                continue;
            }
            return None;
        }
        let lookup = IdentityKeyRef {
            base_type: Some(base_type),
            types: templatized_types,
        };
        if let Some(&cached) = self
            .builtin_interner
            .as_ref()
            .unwrap()
            .interned_templatized
            .get(&lookup)
        {
            return Some(cached);
        }
        let created = crate::templatized_type::create(self, ast, base_type, templatized_types);
        if self.resolver.is_open() || created.is_resolved(self) {
            self.builtin_interner
                .as_mut()
                .unwrap()
                .interned_templatized
                .insert(
                    IdentityKey::new(Some(base_type), templatized_types),
                    created,
                );
            if all_strictly_internable
                && self.has_only_interned_template_bindings(ast, base_type, created, count)
            {
                self.builtin_interner
                    .as_mut()
                    .unwrap()
                    .interned_types
                    .insert(created);
            }
        }
        Some(created)
    }

    /// Checks in O(prefilled superclass bindings) that every resolved template binding on
    /// `created` is in `internedTypes`, avoiding `JSType#hasAnyTemplateTypes()` (which is
    /// unmemoized on unresolved types during `OPEN` epochs and would re-walk shared DAGs).
    // port: BuiltinTypeInterner#hasOnlyInternedTemplateBindings
    #[allow(clippy::nonminimal_bool)] // Java's shape.
    fn has_only_interned_template_bindings(
        &mut self,
        ast: &Ast,
        base_type: TypeId,
        created: TypeId,
        arg_count: usize,
    ) -> bool {
        let base_map = base_type.get_template_type_map(self);
        let keys = base_map.get_template_keys();
        let prefilled_count = base_map.get_template_values().len();
        if keys.len() - prefilled_count != arg_count {
            return false;
        }
        if prefilled_count == 0 {
            return true;
        }
        let created_map = created.get_template_type_map(self);
        for &key in &keys[..prefilled_count] {
            let resolved = created_map.get_resolved_template_type(self, ast, key);
            if !self.interned_types_contains(resolved)
                && !(resolved.is_resolved(self) && !resolved.has_any_template_types(self, ast))
            {
                return false;
            }
        }
        true
    }

    // port: BuiltinTypeInterner#tryInternUnion
    pub(crate) fn try_intern_union(&mut self, ast: &Ast, variants: &[TypeId]) -> Option<TypeId> {
        let no_type = self.get_native_type(JSTypeNative::NO_TYPE);
        let mut scratch: Vec<TypeId> = Vec::with_capacity(variants.len());
        for &variant in variants {
            if variant == no_type {
                continue;
            }
            if matches!(self.data(variant).kind, JSTypeKind::Union(_)) {
                if !self.resolver.is_open() && !variant.is_resolved(self) {
                    return None;
                }
                let alternates = crate::union_type::get_alternates(variant, self, ast);
                for &alt in alternates.iter() {
                    if !self.interned_types_contains(alt) {
                        return None;
                    }
                    scratch.push(alt);
                }
                continue;
            }
            if !self.interned_types_contains(variant) {
                return None;
            }
            scratch.push(variant);
        }
        Some(self.lookup_or_build_union_from_scratch(ast, scratch))
    }

    // port: BuiltinTypeInterner#lookupOrBuildUnionFromScratch
    fn lookup_or_build_union_from_scratch(
        &mut self,
        ast: &Ast,
        ordered_inputs: Vec<TypeId>,
    ) -> TypeId {
        let count = ordered_inputs.len();
        if count == 0 {
            return self.get_native_type(JSTypeNative::NO_TYPE);
        }
        if count == 1 || (count == 2 && ordered_inputs[0] == ordered_inputs[1]) {
            return ordered_inputs[0];
        }
        let lookup = IdentityKeyRef {
            base_type: None,
            types: &ordered_inputs,
        };
        if let Some(&cached) = self
            .builtin_interner
            .as_ref()
            .unwrap()
            .interned_unions
            .get(&lookup)
        {
            return cached;
        }
        // Case 7a of UnionType.Builder may re-enter createTemplatizedType.
        let mut builder = UnionTypeBuilder::new();
        for &alternate in &ordered_inputs {
            builder.add_alternate(self, ast, alternate);
        }
        let built = builder.build(self, ast);
        self.cache_and_canonicalize_union(ast, built, ordered_inputs)
    }

    // port: BuiltinTypeInterner#cacheAndCanonicalizeUnion
    fn cache_and_canonicalize_union(
        &mut self,
        ast: &Ast,
        mut built: TypeId,
        ordered_inputs: Vec<TypeId>,
    ) -> TypeId {
        if !self.resolver.is_open() && !built.is_resolved(self) {
            return built;
        }
        if matches!(self.data(built).kind, JSTypeKind::Union(_)) {
            let built_union = built;
            let built_alts = crate::union_type::get_alternates(built_union, self, ast);
            let all_built_alts_interned = built_alts.len() >= 2
                && built_alts
                    .iter()
                    .all(|&alt| self.interned_types_contains(alt));
            if all_built_alts_interned {
                let interner = self.builtin_interner.as_mut().unwrap();
                let lookup = IdentityKeyRef {
                    base_type: None,
                    types: &built_alts,
                };
                if let Some(&existing_canonical) = interner.interned_unions.get(&lookup) {
                    built = existing_canonical;
                } else {
                    interner.interned_types.insert(built_union);
                    if *built_alts != *ordered_inputs {
                        interner
                            .interned_unions
                            .insert(IdentityKey::new(None, &built_alts), built_union);
                    }
                }
            }
        }
        self.builtin_interner
            .as_mut()
            .unwrap()
            .interned_unions
            .insert(
                IdentityKey {
                    base_type: None,
                    types: ordered_inputs.into_boxed_slice(),
                },
                built,
            );
        built
    }
}
