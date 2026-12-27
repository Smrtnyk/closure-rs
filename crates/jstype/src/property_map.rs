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
 *   Nick Santos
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
//   src/com/google/javascript/rhino/jstype/ObjectType.java,
//   src/com/google/javascript/rhino/jstype/PropertyMap.java.

use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex, OnceLock},
};

use crate::{
    TypeId,
    function_type::FunctionType,
    js_type::{JSType, JSTypeKind},
    js_type_registry::JSTypeRegistry,
    object_type::ObjectType,
    property::{OwnedProperty, Property, PropertyId, PropertyKey},
};
use closure_rhino::{check_state, fast_hash::LookupMap, js_string::JsString, node::Ast};

#[derive(Debug, Default)]
pub(crate) struct KeyCache {
    pub(crate) counter: i32,
    pub(crate) string_keys: Option<Arc<BTreeSet<JsString>>>,
    pub(crate) symbol_keys: Option<Arc<Vec<TypeId>>>,
}

const SMALL_PROP_CAP: usize = 4;

#[derive(Clone, Debug)]
pub(crate) struct SmallPropertyTable {
    len: u8,
    entries: [Option<(JsString, PropertyId)>; SMALL_PROP_CAP],
}

impl SmallPropertyTable {
    fn empty() -> Self {
        Self {
            len: 0,
            entries: [None, None, None, None],
        }
    }

    #[inline]
    fn len(&self) -> usize {
        usize::from(self.len)
    }

    #[inline]
    fn get(&self, name: &JsString) -> Option<PropertyId> {
        for slot in &self.entries[..usize::from(self.len)] {
            if let Some((k, v)) = slot
                && k == name
            {
                return Some(*v);
            }
        }
        None
    }

    fn insert(&mut self, name: JsString, prop: PropertyId) -> Result<(), (JsString, PropertyId)> {
        let len = usize::from(self.len);
        for slot in &mut self.entries[..len] {
            if let Some((k, v)) = slot
                && *k == name
            {
                *v = prop;
                return Ok(());
            }
        }
        if len < SMALL_PROP_CAP {
            self.entries[len] = Some((name, prop));
            self.len += 1;
            Ok(())
        } else {
            Err((name, prop))
        }
    }

    fn shift_insert(
        &mut self,
        index: usize,
        name: JsString,
        prop: PropertyId,
    ) -> Result<(), (JsString, PropertyId)> {
        let len = usize::from(self.len);
        for slot in &mut self.entries[..len] {
            if let Some((k, v)) = slot
                && *k == name
            {
                *v = prop;
                return Ok(());
            }
        }
        if len < SMALL_PROP_CAP {
            let mut pos = len;
            while pos > index {
                self.entries[pos] = self.entries[pos - 1].take();
                pos -= 1;
            }
            self.entries[index] = Some((name, prop));
            self.len += 1;
            Ok(())
        } else {
            Err((name, prop))
        }
    }

    fn into_large(self, extra_cap: usize) -> LargePropertyTable {
        let len = usize::from(self.len);
        let cap = len + extra_cap;
        let mut map = LookupMap::with_capacity(cap);
        let mut keys = Vec::with_capacity(cap);
        for (k, v) in self.entries.into_iter().take(len).flatten() {
            map.insert(k.clone(), v);
            keys.push(k);
        }
        LargePropertyTable { map, keys }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct LargePropertyTable {
    map: LookupMap<JsString, PropertyId>,
    /// Insertion-ordered keys kept for deterministic iteration and `snapshot.rs` wire parity.
    keys: Vec<JsString>,
}

impl LargePropertyTable {
    fn with_capacity(cap: usize) -> Self {
        Self {
            map: LookupMap::with_capacity(cap),
            keys: Vec::with_capacity(cap),
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.keys.len()
    }

    #[inline]
    fn get(&self, name: &JsString) -> Option<PropertyId> {
        self.map.get(name).copied()
    }

    fn insert(&mut self, name: JsString, prop: PropertyId) {
        if self.map.insert(name.clone(), prop).is_none() {
            self.keys.push(name);
        }
    }

    fn shift_insert(&mut self, index: usize, name: JsString, prop: PropertyId) {
        if self.map.insert(name.clone(), prop).is_none() {
            self.keys.insert(index, name);
        }
    }
}

/// Rust-only (performance divergence): Java's `TreeMap<String, Property>` of a property map, kept
/// as an inline 4-entry array for small maps (the common case for JS objects/records) and a flat
/// `LookupMap` + insertion-ordered key list for larger maps. Lookups avoid `IndexMap` indirection
/// while `sorted_values` and `key_set` give Java's order and `for_each_entry` preserves exact
/// insertion order for `snapshot.rs`.
#[derive(Clone, Debug, Default)]
pub(crate) enum PropertyTable {
    #[default]
    Empty,
    /// Rust-only (performance divergence): single-entry table stored inline without an `Arc`
    /// allocation for the common 1-property object/prototype case.
    One(JsString, PropertyId),
    Small(Arc<SmallPropertyTable>),
    Large(Arc<LargePropertyTable>),
}

/// Rust-only (performance divergence): large property tables compare the same names
/// many times in Java UTF-16 order. Cache up to eight leading bytes per sort key.
/// Stop at the first unit >= 255 so two saturated units never compare by their suffix.
/// The full string breaks all ties, including zero padding and non-Latin-1 text.
fn property_sort_key(name: &JsString) -> (u64, &JsString) {
    let mut prefix = [0; 8];
    for (byte, &unit) in prefix.iter_mut().zip(name.as_units()) {
        if unit >= u16::from(u8::MAX) {
            *byte = u8::MAX;
            break;
        }
        *byte = unit as u8;
    }
    (u64::from_be_bytes(prefix), name)
}

impl PropertyTable {
    #[inline]
    pub(crate) fn get(&self, name: &JsString) -> Option<PropertyId> {
        match self {
            Self::Empty => None,
            Self::One(k, v) => (k == name).then_some(*v),
            Self::Small(s) => s.get(name),
            Self::Large(l) => l.get(name),
        }
    }
    #[inline]
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::One(_, _) => 1,
            Self::Small(s) => s.len(),
            Self::Large(l) => l.len(),
        }
    }
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Pointer identity of the backing `Arc` for `snapshot.rs` sharing deduplication.
    #[inline]
    pub(crate) fn shared_ptr(&self) -> Option<usize> {
        match self {
            Self::Empty | Self::One(_, _) => None,
            Self::Small(s) => Some(Arc::as_ptr(s) as usize),
            Self::Large(l) => Some(Arc::as_ptr(l) as usize),
        }
    }
    #[inline]
    pub(crate) fn same_storage(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Empty, Self::Empty) => true,
            (Self::One(ak, av), Self::One(bk, bv)) => av == bv && ak == bk,
            (Self::Small(a), Self::Small(b)) => Arc::ptr_eq(a, b),
            (Self::Large(a), Self::Large(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
    fn insert(&mut self, name: JsString, prop: PropertyId) {
        match self {
            Self::Empty => {
                *self = Self::One(name, prop);
            }
            Self::One(k, v) => {
                if *k == name {
                    *v = prop;
                } else {
                    let mut small = SmallPropertyTable::empty();
                    small.entries[0] = Some((k.clone(), *v));
                    small.entries[1] = Some((name, prop));
                    small.len = 2;
                    *self = Self::Small(Arc::new(small));
                }
            }
            Self::Small(arc) => {
                let small = Arc::make_mut(arc);
                if let Err((name, prop)) = small.insert(name, prop) {
                    let mut large = small.clone().into_large(4);
                    large.insert(name, prop);
                    *self = Self::Large(Arc::new(large));
                }
            }
            Self::Large(arc) => {
                Arc::make_mut(arc).insert(name, prop);
            }
        }
    }
    /// Inserts at an exact insertion-order index (used by `snapshot.rs` synthetic extern restore).
    pub(crate) fn shift_insert(&mut self, index: usize, name: JsString, prop: PropertyId) {
        match self {
            Self::Empty => {
                *self = Self::One(name, prop);
            }
            Self::One(k, v) => {
                if *k == name {
                    *v = prop;
                } else {
                    let mut small = SmallPropertyTable::empty();
                    small.entries[0] = Some((k.clone(), *v));
                    small.len = 1;
                    let _ = small.shift_insert(index, name, prop);
                    *self = Self::Small(Arc::new(small));
                }
            }
            Self::Small(arc) => {
                let small = Arc::make_mut(arc);
                if let Err((name, prop)) = small.shift_insert(index, name, prop) {
                    let mut large = small.clone().into_large(4);
                    large.shift_insert(index, name, prop);
                    *self = Self::Large(Arc::new(large));
                }
            }
            Self::Large(arc) => {
                Arc::make_mut(arc).shift_insert(index, name, prop);
            }
        }
    }
    /// Rust-only (performance divergence): ensures `Large` backing with headroom for `extra`
    /// new properties (used by batch `extern_inference::apply`).
    pub(crate) fn reserve_additional(&mut self, extra: usize) {
        if self.len() + extra <= SMALL_PROP_CAP {
            return;
        }
        match self {
            Self::Empty => {
                *self = Self::Large(Arc::new(LargePropertyTable::with_capacity(extra)));
            }
            Self::One(k, v) => {
                let mut large = LargePropertyTable::with_capacity(1 + extra);
                large.insert(k.clone(), *v);
                *self = Self::Large(Arc::new(large));
            }
            Self::Small(arc) => {
                let large = (**arc).clone().into_large(extra);
                *self = Self::Large(Arc::new(large));
            }
            Self::Large(arc) => {
                let large = Arc::make_mut(arc);
                large.map.reserve(extra);
                large.keys.reserve(extra);
            }
        }
    }
    pub(crate) fn from_snapshot_entries(
        len: usize,
        mut next_entry: impl FnMut() -> (JsString, PropertyId),
    ) -> Self {
        // Rust-only (performance divergence): snapshot entries are serialized from unique map
        // keys, so populate slots directly without per-entry duplicate scans.
        if len == 0 {
            Self::Empty
        } else if len == 1 {
            let (name, prop) = next_entry();
            Self::One(name, prop)
        } else if len <= SMALL_PROP_CAP {
            let mut small = SmallPropertyTable::empty();
            for slot in &mut small.entries[..len] {
                *slot = Some(next_entry());
            }
            small.len = len as u8;
            Self::Small(Arc::new(small))
        } else {
            let mut large = LargePropertyTable::with_capacity(len);
            for _ in 0..len {
                let (name, prop) = next_entry();
                large.map.insert(name.clone(), prop);
                large.keys.push(name);
            }
            Self::Large(Arc::new(large))
        }
    }
    /// Visits all `(name, prop)` pairs in exact insertion order.
    pub(crate) fn for_each_entry(&self, mut visit: impl FnMut(&JsString, PropertyId)) {
        match self {
            Self::Empty => {}
            Self::One(k, v) => visit(k, *v),
            Self::Small(s) => {
                for (k, v) in s.entries[..s.len()].iter().flatten() {
                    visit(k, *v);
                }
            }
            Self::Large(l) => {
                for k in &l.keys {
                    if let Some(&v) = l.map.get(k) {
                        visit(k, v);
                    }
                }
            }
        }
    }
    /// Visits all keys in insertion order.
    pub(crate) fn for_each_key(&self, mut visit: impl FnMut(&JsString)) {
        match self {
            Self::Empty => {}
            Self::One(k, _) => visit(k),
            Self::Small(s) => {
                for (k, _) in s.entries[..s.len()].iter().flatten() {
                    visit(k);
                }
            }
            Self::Large(l) => {
                for k in &l.keys {
                    visit(k);
                }
            }
        }
    }
    /// Rust-only (performance divergence): visits own property names matching `pred` in Java
    /// TreeMap (UTF-16 sorted) order, filtering before collecting and sorting so large extern
    /// property maps avoid allocating and sorting filtered-out keys.
    pub(crate) fn for_each_key_filtered(
        &self,
        mut pred: impl FnMut(&JsString) -> bool,
        mut visit: impl FnMut(&JsString),
    ) {
        let len = self.len();
        if len == 0 {
            return;
        }
        if len == 1 {
            self.for_each_key(|k| {
                if pred(k) {
                    visit(k);
                }
            });
            return;
        }
        const INLINE_CAP: usize = 16;
        let mut inline: [Option<&JsString>; INLINE_CAP] = [None; INLINE_CAP];
        let mut inline_len = 0usize;
        let mut spill = Vec::new();
        macro_rules! push_matched {
            ($k:expr) => {{
                let k = $k;
                if pred(k) {
                    if !spill.is_empty() {
                        spill.push(property_sort_key(k));
                    } else if inline_len < INLINE_CAP {
                        inline[inline_len] = Some(k);
                        inline_len += 1;
                    } else {
                        spill.reserve(INLINE_CAP * 2);
                        for slot in &inline[..inline_len] {
                            spill.push(property_sort_key(slot.unwrap()));
                        }
                        spill.push(property_sort_key(k));
                    }
                }
            }};
        }
        match self {
            Self::Empty => {}
            Self::One(k, _) => push_matched!(k),
            Self::Small(s) => {
                for (k, _) in s.entries[..s.len()].iter().flatten() {
                    push_matched!(k);
                }
            }
            Self::Large(l) => {
                for k in &l.keys {
                    push_matched!(k);
                }
            }
        }
        if !spill.is_empty() {
            spill.sort_unstable();
            for (_, name) in spill {
                visit(name);
            }
        } else if inline_len == 1 {
            visit(inline[0].unwrap());
        } else if inline_len > 1 {
            inline[..inline_len].sort_unstable_by(|a, b| a.unwrap().cmp(b.unwrap()));
            for slot in &inline[..inline_len] {
                visit(slot.unwrap());
            }
        }
    }
    /// Returns `(start_index, last k entries)` in insertion order, or `None` if `self.len() < k`.
    pub(crate) fn tail_entries(&self, k: usize) -> Option<(usize, Vec<(JsString, PropertyId)>)> {
        let total = self.len();
        if total < k {
            return None;
        }
        let start = total - k;
        let mut out = Vec::with_capacity(k);
        match self {
            Self::Empty => {}
            Self::One(name, prop) => {
                if k == 1 {
                    out.push((name.clone(), *prop));
                }
            }
            Self::Small(s) => {
                for (name, prop) in s.entries[start..total].iter().flatten() {
                    out.push((name.clone(), *prop));
                }
            }
            Self::Large(l) => {
                for name in &l.keys[start..total] {
                    if let Some(&prop) = l.map.get(name) {
                        out.push((name.clone(), prop));
                    }
                }
            }
        }
        Some((start, out))
    }
    /// The values in key order.
    fn sorted_values(&self) -> Vec<PropertyId> {
        let mut entries: Vec<(&JsString, PropertyId)> = Vec::with_capacity(self.len());
        match self {
            Self::Empty => return Vec::new(),
            Self::One(_, v) => return vec![*v],
            Self::Small(s) => {
                for (k, v) in s.entries[..s.len()].iter().flatten() {
                    entries.push((k, *v));
                }
            }
            Self::Large(l) => {
                for k in &l.keys {
                    if let Some(&v) = l.map.get(k) {
                        entries.push((k, v));
                    }
                }
            }
        }
        entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
        entries.into_iter().map(|(_, v)| v).collect()
    }
    /// The keys, sorted.
    fn key_set(&self) -> BTreeSet<JsString> {
        let mut set = BTreeSet::new();
        self.for_each_key(|k| {
            set.insert(k.clone());
        });
        set
    }
    /// The sum of the keys' hash codes (Java `AbstractSet#hashCode`, order-free).
    fn key_hash_sum(&self) -> i32 {
        let mut hash = 0_i32;
        self.for_each_key(|key| {
            hash = hash.wrapping_add(key.hash_code());
        });
        hash
    }
}

/// Rust-only (performance divergence): the own property names of an object type
/// (`getOwnPropertyNames()`), readable without the registry. It shares the type's property table
/// (copy-on-write), so taking it costs nothing per name.
#[derive(Clone, Debug, Default)]
pub struct OwnPropertyNames {
    names: PropertyTable,
    /// `FunctionType` keeps "prototype" in a slot of its own and lists it first.
    prototype_slot: bool,
}

impl OwnPropertyNames {
    // port: ObjectType#getOwnPropertyNames
    pub fn of(t: TypeId, reg: &JSTypeRegistry) -> Self {
        let kind = &reg.data(t).kind;
        let prototype_slot = matches!(
            kind,
            JSTypeKind::Function(_) | JSTypeKind::NoObject(_) | JSTypeKind::No(_)
        ) && reg.function_data(t).prototype_slot.is_some();
        Self {
            names: t.get_property_map(reg).properties.clone(),
            prototype_slot,
        }
    }
    pub fn is_empty(&self) -> bool {
        !self.prototype_slot && self.names.is_empty()
    }
    pub fn contains(&self, name: &JsString) -> bool {
        (self.prototype_slot && name == "prototype") || self.names.get(name).is_some()
    }
    /// Visits the names in any order.
    pub fn for_each_unordered(&self, mut visit: impl FnMut(&JsString)) {
        if self.prototype_slot {
            visit(&JsString::from("prototype"));
        }
        self.names.for_each_key(visit);
    }
    /// Visits the names that `pred` accepts, in Java's order, without sorting the others.
    pub fn for_each_filtered(
        &self,
        mut pred: impl FnMut(&JsString) -> bool,
        mut visit: impl FnMut(&JsString),
    ) {
        if self.prototype_slot {
            let prototype = JsString::from("prototype");
            if pred(&prototype) {
                visit(&prototype);
            }
            self.names
                .for_each_key_filtered(|name| name != &prototype && pred(name), visit);
        } else {
            self.names.for_each_key_filtered(pred, visit);
        }
    }
}

#[derive(Clone, Debug)]
pub struct PropertyMap {
    pub(crate) parent_source: Option<TypeId>,
    // Java's PropertyMap is a reference type; callers here clone it to release the registry
    // borrow. The maps are shared copy-on-write (Arc::make_mut on insertion) so a clone
    // is O(1) instead of a deep copy; the snapshot semantics are unchanged.
    pub(crate) properties: PropertyTable,
    pub(crate) known_symbols: Option<Arc<Vec<(TypeId, PropertyId)>>>,
    /// Rust-only (performance divergence): inline mutation counter + lazily initialized
    /// `KeyCache` so 99%+ of `PropertyMap`s that never call `get_all_keys` pay zero heap
    /// allocation and zero `Mutex` locking on construction, mutation, or snapshot restore.
    pub(crate) key_counter: i32,
    pub(crate) cache: OnceLock<Arc<Mutex<KeyCache>>>,
    pub(crate) immutable_empty: bool,
}
impl Default for PropertyMap {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AllKeys {
    pub string_keys: Arc<BTreeSet<JsString>>,
    pub known_symbol_keys: Arc<Vec<TypeId>>,
}
impl AllKeys {
    // port: PropertyMap#AllKeys
    pub fn new(string_keys: Arc<BTreeSet<JsString>>, known_symbol_keys: Arc<Vec<TypeId>>) -> Self {
        Self {
            string_keys,
            known_symbol_keys,
        }
    }
    pub fn string_keys(&self) -> Arc<BTreeSet<JsString>> {
        self.string_keys.clone()
    }
    pub fn known_symbol_keys(&self) -> Arc<Vec<TypeId>> {
        self.known_symbol_keys.clone()
    }
}

impl PropertyMap {
    // port: PropertyMap#PropertyMap
    pub fn new() -> Self {
        Self::from_maps(PropertyTable::default(), None, false)
    }
    // port: PropertyMap#PropertyMap
    fn from_maps(
        properties: PropertyTable,
        known_symbols: Option<Arc<Vec<(TypeId, PropertyId)>>>,
        immutable_empty: bool,
    ) -> Self {
        Self {
            parent_source: None,
            properties,
            known_symbols,
            key_counter: 0,
            cache: OnceLock::new(),
            immutable_empty,
        }
    }
    // port: PropertyMap#immutableEmptyMap
    pub fn immutable_empty_map() -> &'static Self {
        static EMPTY: std::sync::OnceLock<PropertyMap> = std::sync::OnceLock::new();
        EMPTY.get_or_init(|| {
            Self::from_maps(PropertyTable::default(), Some(Arc::new(Vec::new())), true)
        })
    }
    // port: PropertyMap#setParentSource
    pub fn set_parent_source(&mut self, owner_type: TypeId) {
        if self.immutable_empty {
            return;
        }
        self.parent_source = Some(owner_type);
        self.increment_cached_key_set_counter();
    }
    // port: PropertyMap#setParentForTesting
    pub fn set_parent_for_testing(&mut self, parent: &PropertyMap) {
        self.parent_source = parent.parent_source;
        self.increment_cached_key_set_counter();
    }
    // port: PropertyMap#getPrimaryParent
    pub fn get_primary_parent(&self, reg: &mut JSTypeRegistry, ast: &Ast) -> Option<PropertyMap> {
        self.parent_source
            .and_then(|t| t.get_implicit_prototype(reg, ast))
            .map(|t| t.get_property_map(reg).clone())
    }
    #[allow(clippy::collapsible_if)] // Keep Java's constructor and abstract checks.
    // port: PropertyMap#getSecondaryParentObjects
    fn get_secondary_parent_objects(&self, reg: &mut JSTypeRegistry, ast: &Ast) -> Vec<TypeId> {
        Self::secondary_parent_objects_of(self.parent_source, reg, ast)
    }
    // port: PropertyMap#getSecondaryParentObjects
    /// Rust-only: `getSecondaryParentObjects` of the map whose parent source is `parent_source`.
    #[allow(clippy::collapsible_if)] // Keep Java's constructor and abstract checks.
    fn secondary_parent_objects_of(
        parent_source: Option<TypeId>,
        reg: &mut JSTypeRegistry,
        ast: &Ast,
    ) -> Vec<TypeId> {
        let Some(parent_source) = parent_source else {
            return Vec::new();
        };
        if let Some(ctor) = parent_source.get_constructor(reg) {
            if ctor.is_abstract(reg) {
                return ctor.get_own_implemented_interfaces(reg);
            }
        }
        parent_source.get_ctor_extended_interfaces(reg, ast)
    }
    // port: PropertyMap#findClosest
    pub fn find_closest(
        &self,
        reg: &mut JSTypeRegistry,
        ast: &Ast,
        name: impl Into<PropertyKey>,
    ) -> Option<OwnedProperty> {
        let name = name.into();
        if let Some(prop) = self.get_own_property(reg, ast, &name) {
            return Some(OwnedProperty::new(self.parent_source, prop));
        }
        Self::find_closest_after_own(self.parent_source, reg, ast, &name)
    }
    /// Rust-only: `findClosest` on the property map of `t`, without copying that map.
    pub fn find_closest_of_type(
        t: TypeId,
        reg: &mut JSTypeRegistry,
        ast: &Ast,
        name: &PropertyKey,
    ) -> Option<OwnedProperty> {
        let (prop, parent_source) = Self::own_property_of_type(t, reg, ast, name);
        if let Some(prop) = prop {
            return Some(OwnedProperty::new(parent_source, prop));
        }
        Self::find_closest_after_own(parent_source, reg, ast, name)
    }
    // port: PropertyMap#findClosest
    /// Rust-only (performance divergence): fast check whether `secondary_parent_objects_of` can
    /// return a non-empty list for `source`, avoiding a second prototype-chain walk and empty `Vec`
    /// allocations on every property miss for normal classes and object literals.
    #[inline]
    pub(crate) fn may_have_secondary_parents(source: TypeId, reg: &JSTypeRegistry) -> bool {
        match &reg.data(source).kind {
            crate::js_type::JSTypeKind::InstanceObject(d) => {
                let fd = reg.function_data(d.constructor);
                if fd.is_abstract {
                    !fd.implemented_interfaces.is_empty()
                } else {
                    !fd.extended_interfaces.is_empty()
                }
            }
            crate::js_type::JSTypeKind::PrototypeObject(p) => p
                .owner_function
                .is_some_and(|owner| !reg.function_data(owner).extended_interfaces.is_empty()),
            crate::js_type::JSTypeKind::Enum(d) => d
                .prototype
                .owner_function
                .is_some_and(|owner| !reg.function_data(owner).extended_interfaces.is_empty()),
            crate::js_type::JSTypeKind::Record(d) => d
                .prototype
                .owner_function
                .is_some_and(|owner| !reg.function_data(owner).extended_interfaces.is_empty()),
            crate::js_type::JSTypeKind::Function(d) => d
                .prototype
                .owner_function
                .is_some_and(|owner| !reg.function_data(owner).extended_interfaces.is_empty()),
            crate::js_type::JSTypeKind::No(_)
            | crate::js_type::JSTypeKind::NoObject(_)
            | crate::js_type::JSTypeKind::NoResolved(_)
            | crate::js_type::JSTypeKind::Unknown(_) => false,
            _ => true,
        }
    }
    // port: PropertyMap#findClosest
    /// Rust-only: the rest of `findClosest` once the start map (whose parent source is
    /// `parent_source`) lacks the property. Java walks PropertyMap objects; the walk only needs
    /// each map's parent source and own lookup, so it reads the maps in place instead of copying
    /// each one (same calls in the same order, performance divergence).
    fn find_closest_after_own(
        parent_source: Option<TypeId>,
        reg: &mut JSTypeRegistry,
        ast: &Ast,
        name: &PropertyKey,
    ) -> Option<OwnedProperty> {
        let mut source = parent_source?;
        let mut has_secondary = false;
        loop {
            has_secondary |= Self::may_have_secondary_parents(source, reg);
            let Some(next) = source.get_implicit_prototype(reg, ast) else {
                break;
            };
            let (prop, next_source) = Self::own_property_of_type(next, reg, ast, name);
            if let Some(prop) = prop {
                return Some(OwnedProperty::new(next_source, prop));
            }
            let Some(ns) = next_source else {
                break;
            };
            source = ns;
        }
        if !has_secondary {
            return None;
        }
        let mut source = parent_source;
        loop {
            for o in Self::secondary_parent_objects_of(source, reg, ast) {
                if let Some(e) = Self::find_closest_of_type(o, reg, ast, name) {
                    return Some(e);
                }
            }
            let next = source.and_then(|t| t.get_implicit_prototype(reg, ast))?;
            source = next.get_property_map(reg).parent_source;
        }
    }
    /// Rust-only: `getOwnProperty` on the property map of `t` and that map's parent source.
    fn own_property_of_type(
        t: TypeId,
        reg: &mut JSTypeRegistry,
        ast: &Ast,
        name: &PropertyKey,
    ) -> (Option<PropertyId>, Option<TypeId>) {
        let map = t.get_property_map(reg);
        let parent_source = map.parent_source;
        match name {
            PropertyKey::String(n) => (map.properties.get(n), parent_source),
            PropertyKey::Symbol(_) => {
                let map = map.clone();
                (map.get_own_property(reg, ast, name), parent_source)
            }
        }
    }
    // port: PropertyMap#getOwnProperty
    pub fn get_own_property(
        &self,
        reg: &mut JSTypeRegistry,
        ast: &Ast,
        name: &PropertyKey,
    ) -> Option<PropertyId> {
        match name {
            PropertyKey::String(n) => self.properties.get(n),
            PropertyKey::Symbol(s) => self.known_symbols.as_ref().and_then(|items| {
                items
                    .iter()
                    .find(|(key, _)| {
                        key.hash_code(reg) == s.hash_code(reg) && key.equals(reg, ast, *s)
                    })
                    .map(|(_, p)| *p)
            }),
        }
    }
    /// Rust-only (performance divergence): true when this map itself stores no own string or
    /// known-symbol properties (without touching parents or caches).
    pub fn is_own_empty(&self) -> bool {
        self.properties.is_empty() && self.known_symbols.as_ref().is_none_or(|v| v.is_empty())
    }
    // port: PropertyMap#getPropertiesCount
    pub fn get_properties_count(&self, reg: &mut JSTypeRegistry, ast: &Ast) -> usize {
        if self.get_primary_parent(reg, ast).is_none() {
            self.properties.len()
        } else {
            self.get_all_keys(reg, ast).string_keys.len()
        }
    }
    // port: PropertyMap#getOwnPropertyNames
    pub fn get_own_property_names(&self) -> BTreeSet<JsString> {
        self.properties.key_set()
    }
    /// Visit the keys in Java TreeMap order without constructing an owned set.
    pub(crate) fn for_each_own_property_name(&self, mut visit: impl FnMut(&JsString)) {
        let len = self.properties.len();
        if len == 0 {
            return;
        }
        if len == 1 {
            self.properties.for_each_key(visit);
        } else {
            let mut sorted: Vec<&JsString> = Vec::with_capacity(len);
            match &self.properties {
                PropertyTable::Empty => {}
                PropertyTable::One(k, _) => sorted.push(k),
                PropertyTable::Small(s) => {
                    for (k, _) in s.entries[..s.len()].iter().flatten() {
                        sorted.push(k);
                    }
                }
                PropertyTable::Large(l) => {
                    sorted.extend(l.keys.iter());
                }
            }
            sorted.sort_unstable();
            for name in sorted {
                visit(name);
            }
        }
    }
    // port: PropertyMap#getOwnKnownSymbols
    pub fn get_own_known_symbols(&self) -> Vec<TypeId> {
        self.known_symbols
            .as_ref()
            .map_or_else(Vec::new, |symbols| {
                symbols.iter().map(|(s, _)| *s).collect()
            })
    }
    #[inline]
    fn current_counter(&self) -> i32 {
        if let Some(cache) = self.cache.get() {
            cache.lock().unwrap().counter
        } else {
            self.key_counter
        }
    }
    // port: PropertyMap#getAllKeys
    pub fn get_all_keys(&self, reg: &mut JSTypeRegistry, ast: &Ast) -> AllKeys {
        if self.immutable_empty {
            let cache = Self::immutable_empty_map().cache.get_or_init(|| {
                Arc::new(Mutex::new(KeyCache {
                    counter: 0,
                    string_keys: Some(Arc::new(BTreeSet::new())),
                    symbol_keys: Some(Arc::new(Vec::new())),
                }))
            });
            let guard = cache.lock().unwrap();
            return AllKeys::new(
                guard.string_keys.clone().unwrap(),
                guard.symbol_keys.clone().unwrap(),
            );
        }
        let self_cache = self.cache.get_or_init(|| {
            if let Some(owner) = self.parent_source
                && let Some(live) = reg.prototype_data_opt(owner)
                && live.properties.key_counter == self.key_counter
                && live.properties.properties.same_storage(&self.properties)
            {
                return Arc::clone(live.properties.cache.get_or_init(|| {
                    Arc::new(Mutex::new(KeyCache {
                        counter: live.properties.key_counter,
                        string_keys: None,
                        symbol_keys: None,
                    }))
                }));
            }
            Arc::new(Mutex::new(KeyCache {
                counter: self.key_counter,
                string_keys: None,
                symbol_keys: None,
            }))
        });
        let mut ancestors: Vec<(Option<TypeId>, PropertyMap)> = Vec::new();
        let mut visited_owners: Vec<TypeId> = Vec::new();
        self.collect_all_ancestors_inner(reg, ast, None, &mut ancestors, &mut visited_owners);
        let max_ancestor_counter = ancestors
            .iter()
            .map(|(_, m)| m.current_counter())
            .max()
            .unwrap_or(0);
        let invalid = {
            let cache = self_cache.lock().unwrap();
            max_ancestor_counter != cache.counter || cache.string_keys.is_none()
        };
        if invalid {
            let mut keys = BTreeSet::new();
            let mut known_symbol_keys = Vec::new();
            for (owner_id, ancestor) in &ancestors {
                if let Some(cache) = ancestor.cache.get() {
                    let mut guard = cache.lock().unwrap();
                    guard.counter = max_ancestor_counter;
                    guard.string_keys = None;
                    guard.symbol_keys = None;
                }
                if let Some(owner) = *owner_id
                    && let Some(live) = reg.prototype_data_opt_mut(owner)
                {
                    live.properties.key_counter = max_ancestor_counter;
                    if let Some(cache) = live.properties.cache.get() {
                        let mut guard = cache.lock().unwrap();
                        guard.counter = max_ancestor_counter;
                        guard.string_keys = None;
                        guard.symbol_keys = None;
                    }
                }
                ancestor.properties.for_each_key(|k| {
                    keys.insert(k.clone());
                });
                for symbol in ancestor.get_own_known_symbols() {
                    if !known_symbol_keys.iter().any(|&s: &TypeId| {
                        s.hash_code(reg) == symbol.hash_code(reg) && s.equals(reg, ast, symbol)
                    }) {
                        known_symbol_keys.push(symbol);
                    }
                }
            }
            if let Some(owner) = self.parent_source
                && let Some(live) = reg.prototype_data_opt_mut(owner)
                && live
                    .properties
                    .cache
                    .get()
                    .is_some_and(|c| Arc::ptr_eq(c, self_cache))
            {
                live.properties.key_counter = max_ancestor_counter;
            }
            let mut cache = self_cache.lock().unwrap();
            cache.counter = max_ancestor_counter;
            cache.string_keys = Some(Arc::new(keys));
            cache.symbol_keys = Some(Arc::new(known_symbol_keys));
        }
        let cache = self_cache.lock().unwrap();
        AllKeys::new(
            cache.string_keys.clone().unwrap(),
            cache.symbol_keys.clone().unwrap(),
        )
    }
    // port: PropertyMap#collectAllAncestors
    fn collect_all_ancestors_inner(
        &self,
        reg: &mut JSTypeRegistry,
        ast: &Ast,
        owner_id: Option<TypeId>,
        ancestors: &mut Vec<(Option<TypeId>, PropertyMap)>,
        visited_owners: &mut Vec<TypeId>,
    ) {
        if let Some(cache) = self.cache.get()
            && ancestors
                .iter()
                .any(|(_, m)| m.cache.get().is_some_and(|c| Arc::ptr_eq(c, cache)))
        {
            return;
        }
        if let Some(id) = owner_id {
            if visited_owners.contains(&id) {
                return;
            }
            visited_owners.push(id);
        }
        ancestors.push((owner_id, self.clone()));
        if let Some(primary_type) = self
            .parent_source
            .and_then(|t| t.get_implicit_prototype(reg, ast))
        {
            let primary_map = primary_type.get_property_map(reg).clone();
            primary_map.collect_all_ancestors_inner(
                reg,
                ast,
                Some(primary_type),
                ancestors,
                visited_owners,
            );
        }
        for parent_type in self.get_secondary_parent_objects(reg, ast) {
            let parent_map = parent_type.get_property_map(reg).clone();
            parent_map.collect_all_ancestors_inner(
                reg,
                ast,
                Some(parent_type),
                ancestors,
                visited_owners,
            );
        }
    }
    // port: PropertyMap#putProperty
    pub fn put_property(
        &mut self,
        reg: &mut JSTypeRegistry,
        ast: &Ast,
        name: impl Into<PropertyKey>,
        new_prop: PropertyId,
    ) {
        let name = name.into();
        // PropertyMap also accepts slots created under another name. Such keys must
        // continue to see any annotation the original slot acquires later.
        if let PropertyKey::String(key) = &name
            && !matches!(&reg.property(new_prop).name, PropertyKey::String(actual) if key == actual)
        {
            reg.note_property_access_annotations(
                key.clone(),
                crate::property::PropertyAccessAnnotations::ALL,
            );
        }
        let old_prop = self.get_own_property(reg, ast, &name);
        match name {
            PropertyKey::String(n) => {
                Self::inherit_string_property_jsdoc(reg, new_prop, old_prop);
                self.store_string_property(n, new_prop, old_prop);
            }
            PropertyKey::Symbol(symbol) => {
                check_state!(!self.immutable_empty);
                let found = self.known_symbols.as_ref().and_then(|items| {
                    items.iter().position(|(key, _)| {
                        key.hash_code(reg) == symbol.hash_code(reg) && key.equals(reg, ast, symbol)
                    })
                });
                if found.is_none() {
                    self.increment_cached_key_set_counter();
                }
                let symbols = Arc::make_mut(
                    self.known_symbols
                        .get_or_insert_with(|| Arc::new(Vec::new())),
                );
                if let Some(index) = found {
                    symbols[index].1 = new_prop;
                } else {
                    symbols.push((symbol, new_prop));
                }
            }
        }
    }
    fn inherit_string_property_jsdoc(
        reg: &mut JSTypeRegistry,
        new: PropertyId,
        old: Option<PropertyId>,
    ) {
        if let Some(old) = old {
            let info = old.get_jsdoc_info(reg);
            new.set_jsdoc_info(reg, info);
        }
    }

    fn store_string_property(&mut self, name: JsString, new: PropertyId, old: Option<PropertyId>) {
        check_state!(!self.immutable_empty);
        if old.is_none() {
            self.increment_cached_key_set_counter();
        }
        self.properties.insert(name, new);
    }

    /// String keys need the registry only to copy JSDoc from a previous property. Keep the
    /// map in its owner while doing this, then write the real table after releasing that borrow.
    pub(crate) fn put_prototype_string(
        reg: &mut JSTypeRegistry,
        owner: TypeId,
        name: JsString,
        new: PropertyId,
    ) {
        let old = reg.prototype_data(owner).properties.properties.get(&name);
        Self::inherit_string_property_jsdoc(reg, new, old);
        let data = if reg.note_watched_addition(owner, &name, old) {
            reg.prototype_data_mut_memo(owner)
        } else {
            reg.prototype_data_mut(owner)
        };
        data.properties.store_string_property(name, new, old);
    }

    // port: PropertyMap#values
    pub fn values(&self) -> Vec<PropertyId> {
        self.properties.sorted_values()
    }
    /// Rust-only (performance divergence): tests `pred` on every own property without allocating or
    /// sorting a `Vec`.
    #[inline]
    pub fn all_own_properties(&self, mut pred: impl FnMut(PropertyId) -> bool) -> bool {
        if let Some(symbols) = &self.known_symbols
            && !symbols.iter().all(|&(_, prop)| pred(prop))
        {
            return false;
        }
        match &self.properties {
            PropertyTable::Empty => true,
            PropertyTable::One(_, prop) => pred(*prop),
            PropertyTable::Small(s) => {
                for (_, prop) in s.entries[..s.len()].iter().flatten() {
                    if !pred(*prop) {
                        return false;
                    }
                }
                true
            }
            PropertyTable::Large(l) => {
                for k in &l.keys {
                    if let Some(&prop) = l.map.get(k)
                        && !pred(prop)
                    {
                        return false;
                    }
                }
                true
            }
        }
    }
    // port: PropertyMap#hashCode
    pub fn hash_code(&self, reg: &JSTypeRegistry) -> i32 {
        let strings = self.properties.key_hash_sum();
        match &self.known_symbols {
            None => strings,
            Some(symbols) => {
                let symbol_hash = symbols.iter().fold(0_i32, |hash, (key, _)| {
                    hash.wrapping_add(key.hash_code(reg))
                });
                31_i32
                    .wrapping_add(strings)
                    .wrapping_mul(31)
                    .wrapping_add(symbol_hash)
            }
        }
    }
    // port: PropertyMap#incrementCachedKeySetCounter
    fn increment_cached_key_set_counter(&mut self) {
        if let Some(cache) = self.cache.get() {
            let mut cache = cache.lock().unwrap();
            let next = cache.counter.wrapping_add(1);
            cache.counter = next;
            cache.string_keys = None;
            check_state!(next >= 0);
            self.key_counter = next;
        } else {
            self.key_counter = self.key_counter.wrapping_add(1);
            check_state!(self.key_counter >= 0);
        }
    }

    /// Adjusts the cached key counter by `delta` (used by `snapshot.rs` synthetic extern restore).
    pub(crate) fn add_cached_key_set_counter(&mut self, delta: i32) {
        self.key_counter += delta;
        if let Some(cache) = self.cache.get() {
            cache.lock().unwrap().counter += delta;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filtered_property_names_keep_utf16_order_across_prefix_collisions() {
        let mut names: Vec<_> = (0..24)
            .rev()
            .map(|i| JsString::from(format!("longPrefix{i}")))
            .collect();
        for units in [
            vec![0x100, 1],
            vec![0xff, 2],
            vec![0xd800],
            vec![0xd800, 0xdc00],
            vec![0xfffe],
            vec![97, 0, 0],
            vec![97],
            vec![97, 0],
            vec![],
        ] {
            names.push(JsString::from_units(units));
        }
        let mut map = PropertyMap::new();
        for (i, name) in names.iter().enumerate() {
            map.properties.insert(name.clone(), PropertyId(i as u32));
        }
        for limit in [0, 1, 16, 17, names.len()] {
            let mut actual = Vec::new();
            let mut seen = 0;
            map.properties.for_each_key_filtered(
                |name| {
                    assert_eq!(name, &names[seen]);
                    seen += 1;
                    seen > names.len() - limit
                },
                |name| actual.push(name.clone()),
            );
            let mut expected = names[names.len() - limit..].to_vec();
            expected.sort_by(|a, b| a.as_units().cmp(b.as_units()));
            assert_eq!(actual, expected);
        }
    }
}
