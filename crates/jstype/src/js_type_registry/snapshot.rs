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

//! Rust-only (performance divergence): a byte encoding of the type registry's state, used by
//! closure-jscomp to restore the typing of the bundled externs from data prepared when closure-rs
//! is built (`crates/jscomp/src/typed_externs.rs`), and to compare that data with the state an
//! ordinary compile computes. Java has no counterpart.
//!
//! The encoding is complete: every field of the registry and of every type and property is
//! written, by exhaustive destructuring, so that a new field fails to compile here until it is
//! encoded. The registry fields that are inputs of a compile rather than results of typing
//! (`scope_storage`, `reporter`, `closure_namespaces`, `name_table_global_root`,
//! `non_nullable_type_names`, `forward_declared_types`) are not written; the caller guards them.
//! Shared values (`Arc`s) are written once and referred to afterwards, so a restore reproduces
//! which types share a template map, a property table or a scope.
//!
//! Nodes, JSDoc, scopes of the compiler and the compiler's validators are written by a
//! `SnapshotEnv`, which relocates node ids and knows the compiler's objects.

use super::registered_types::{
    LazyBytes, PropertyTypeIndex, StaticPropertyIndex, StaticPropertyIndexRef,
    encode_property_index_blob,
};
use super::{ClosureNamespace, JSTypeRegistry, SyntheticTemplateScope};
use crate::{
    TypeId,
    all_type::AllTypeData,
    arrow_type::{ArrowTypeData, ParameterList},
    big_int_type::BigIntTypeData,
    boolean_type::BooleanTypeData,
    builtin_type_interner::{BuiltinTypeInterner, IdentityKey},
    enum_element_type::EnumElementTypeData,
    enum_type::EnumTypeData,
    function_type::{ConstructorAmbiguity, FunctionTypeData, Kind, Parameter, PropAccess},
    instance_object_type::InstanceObjectTypeData,
    js_type::{JSTypeData, JSTypeKind, TypeValidator},
    js_type_resolver::{JSTypeResolver, State},
    known_symbol_type::KnownSymbolTypeData,
    named_type::{NamedTypeData, PropertyContinuation, ResolutionKind},
    no_object_type::NoObjectTypeData,
    no_resolved_type::NoResolvedTypeData,
    no_type::NoTypeData,
    null_type::NullTypeData,
    number_type::NumberTypeData,
    object_type::ObjectTypeData,
    property::{PropertyAccessAnnotations, PropertyData, PropertyId, PropertyKey},
    property_map::{KeyCache, PropertyMap, PropertyTable},
    prototype_object_type::PrototypeObjectTypeData,
    proxy_object_type::ProxyObjectTypeData,
    record_type::RecordTypeData,
    static_typed_scope::StaticTypedScope,
    string_type::StringTypeData,
    symbol_type::SymbolTypeData,
    template_type::TemplateTypeData,
    template_type_map::TemplateTypeMap,
    template_type_replacer::{SeenTypeCycleSet, TemplateTypeReplacer},
    templatized_type::TemplatizedTypeData,
    union_type::{UnionAlternates, UnionTypeData},
    unknown_type::UnknownTypeData,
    value_type::ValueTypeData,
    void_type::VoidTypeData,
};
use closure_rhino::{
    closure_primitive::ClosurePrimitive,
    fast_hash::{IndexMap, IndexSet},
    js_string::JsString,
    jsdoc_info::JSDocInfo,
    node::{Ast, NodeId},
    rhino_string_pool::RhinoStringPool,
};
use std::{
    collections::{BTreeSet, VecDeque},
    sync::{Arc, Mutex, OnceLock},
};

/// Why a state cannot be written: it holds something the encoding does not know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotError(pub String);

pub type SnapshotResult<T> = Result<T, SnapshotError>;

fn unsupported<T>(what: impl Into<String>) -> SnapshotResult<T> {
    Err(SnapshotError(what.into()))
}

/// The kinds of shared values, each with its own table of back references.
#[derive(Clone, Copy)]
enum Shared {
    TemplateMap,
    Alternates,
    PropertyTable,
    KnownSymbols,
    KeyCache,
    KeySet,
    SymbolKeys,
    Scope,
    Validator,
}
const SHARED_KINDS: usize = 9;

/// Writes a snapshot: LEB128 numbers, strings as indexes into a table written in front of the
/// body, shared values once.
pub struct Writer {
    body: Vec<u8>,
    strings: IndexSet<JsString>,
    /// Whether some occurrence of each string of `strings` was a string pool entry.
    pooled: Vec<bool>,
    rust_strings: IndexSet<String>,
    shared: IndexMap<(u8, usize), u32>,
    shared_counts: [u32; SHARED_KINDS],
    /// The first shared template map with each list of keys.
    template_keys: IndexMap<Vec<TypeId>, u32>,
    labels: Option<Vec<(usize, String)>>,
    /// Type ids and property ids are written as the difference to the last one written.
    last_type: u32,
    last_prop: u32,
    /// The synthetic externs' entries to leave out (see `SyntheticEntries`), and whether a left
    /// out property was referred to elsewhere.
    synthetic: Option<SyntheticNorm>,
    bad_reference: bool,
    /// The first left out type and their number (`resolution`): later types are numbered as if
    /// they were not there, and a reference to one is a bad reference.
    left_out_types: (u32, u32),
    /// Whether memos of pure computations are written.
    memos: bool,
}

/// What `Writer` leaves out and renumbers for `SyntheticEntries`.
#[derive(Clone)]
struct SyntheticNorm {
    props_start: u32,
    props_count: u32,
    names: IndexSet<JsString>,
    global_this: TypeId,
}

impl SyntheticNorm {
    fn is_synthetic_entry(&self, key: &JsString, t: TypeId) -> bool {
        t == self.global_this && self.names.contains(key)
    }

    fn is_synthetic_prop(&self, p: PropertyId) -> bool {
        (self.props_start..self.props_start + self.props_count).contains(&p.0)
    }
}

impl Default for Writer {
    fn default() -> Self {
        Self::new()
    }
}

impl Writer {
    pub fn new() -> Self {
        Self {
            body: Vec::new(),
            strings: IndexSet::default(),
            pooled: Vec::new(),
            rust_strings: IndexSet::default(),
            shared: IndexMap::default(),
            shared_counts: [0; SHARED_KINDS],
            template_keys: IndexMap::default(),
            labels: None,
            last_type: 0,
            last_prop: 0,
            synthetic: None,
            bad_reference: false,
            left_out_types: (u32::MAX, 0),
            memos: true,
        }
    }

    /// A writer that leaves out memos of pure computations.
    pub(super) fn without_memos() -> Self {
        Self {
            memos: false,
            ..Self::new()
        }
    }

    /// Leaves out the `count` types from `start`.
    pub fn set_type_norm(&mut self, start: u32, count: u32) {
        self.left_out_types = (start, count);
    }

    /// Numbers the properties as if the synthetic externs' were not there.
    pub(super) fn set_synthetic_props(&mut self, (start, count): (u32, u32)) {
        self.synthetic = Some(SyntheticNorm {
            props_start: start,
            props_count: count,
            names: IndexSet::default(),
            global_this: TypeId(u32::MAX),
        });
    }

    /// Whether something left out was referred to.
    pub fn bad_reference(&self) -> bool {
        self.bad_reference
    }

    /// Makes a template map both sides have a shared value seen before.
    pub(super) fn prime_template_map(&mut self, map: &Arc<TemplateTypeMap>) {
        self.end_template_map(map);
    }

    fn end_template_map(&mut self, map: &Arc<TemplateTypeMap>) {
        let index = self.shared_counts[Shared::TemplateMap as usize];
        if !self.template_keys.contains_key(&map.template_keys) {
            self.template_keys.insert(map.template_keys.clone(), index);
        }
        self.shared_end(Shared::TemplateMap, ptr(map));
    }

    fn type_number(&mut self, t: TypeId) -> u32 {
        let (start, count) = self.left_out_types;
        if t.0 < start {
            return t.0;
        }
        if t.0 < start + count {
            self.bad_reference = true;
        }
        t.0 - count
    }

    /// A writer that also remembers where each labelled part starts (for reports of a difference).
    pub fn with_labels() -> Self {
        let mut w = Self::new();
        w.labels = Some(Vec::new());
        w
    }

    /// Marks the start of a part, if this writer keeps labels.
    #[inline]
    pub fn label(&mut self, label: impl FnOnce() -> String) {
        if let Some(labels) = &mut self.labels {
            labels.push((self.body.len(), label()));
        }
    }

    /// The label of the part that holds body offset `offset`.
    pub fn label_at(&self, offset: usize) -> Option<&str> {
        let labels = self.labels.as_ref()?;
        let i = labels.partition_point(|(start, _)| *start <= offset);
        (i > 0).then(|| labels[i - 1].1.as_str())
    }

    pub fn body_len(&self) -> usize {
        self.body.len()
    }

    #[inline]
    pub fn u(&mut self, mut v: u64) {
        loop {
            let byte = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                self.body.push(byte);
                return;
            }
            self.body.push(byte | 0x80);
        }
    }

    #[inline]
    pub fn i(&mut self, v: i64) {
        self.u(((v << 1) ^ (v >> 63)) as u64);
    }

    #[inline]
    pub fn b(&mut self, v: bool) {
        self.body.push(u8::from(v));
    }

    #[inline]
    pub fn js(&mut self, s: &JsString) {
        let index = self.string_index(s);
        self.u(index as u64);
    }

    pub fn opt_js(&mut self, s: Option<&JsString>) {
        match s {
            None => self.u(0),
            Some(s) => {
                let index = self.string_index(s);
                self.u(index as u64 + 1);
            }
        }
    }

    /// The index of `s` in the string table, noting whether it is a string pool entry.
    fn string_index(&mut self, s: &JsString) -> usize {
        let (index, new) = self.strings.insert_full(s.clone());
        let pooled = RhinoStringPool::is_pool_entry(s);
        if new {
            self.pooled.push(pooled);
        } else {
            self.pooled[index] |= pooled;
        }
        index
    }

    pub fn rs(&mut self, s: &str) {
        let index = match self.rust_strings.get_index_of(s) {
            Some(index) => index,
            None => self.rust_strings.insert_full(s.to_owned()).0,
        };
        self.u(index as u64);
    }

    /// Writes several flags as one number (the first flag is the lowest bit).
    #[inline]
    pub fn flags(&mut self, flags: &[bool]) {
        let mut v = 0u64;
        for (i, &flag) in flags.iter().enumerate() {
            v |= u64::from(flag) << i;
        }
        self.u(v);
    }

    /// Makes `t` the base of the next type id (the id of the type being written).
    #[inline]
    pub fn type_base(&mut self, t: u32) {
        self.last_type = t;
    }

    #[inline]
    pub fn ty(&mut self, t: TypeId) {
        let id = self.type_number(t);
        self.i(i64::from(id) - i64::from(self.last_type));
        self.last_type = id;
    }

    #[inline]
    pub fn oty(&mut self, t: Option<TypeId>) {
        match t {
            None => self.u(0),
            Some(t) => {
                let id = self.type_number(t);
                let delta = i64::from(id) - i64::from(self.last_type);
                self.u((((delta << 1) ^ (delta >> 63)) as u64) + 1);
                self.last_type = id;
            }
        }
    }

    pub fn tys(&mut self, types: &[TypeId]) {
        self.u(types.len() as u64);
        for &t in types {
            self.ty(t);
        }
    }

    #[inline]
    pub fn prop(&mut self, p: PropertyId) {
        let mut id = p.0;
        if let Some(norm) = &self.synthetic
            && id >= norm.props_start
        {
            if id < norm.props_start + norm.props_count {
                self.bad_reference = true;
            }
            id -= norm.props_count;
        }
        self.i(i64::from(id) - i64::from(self.last_prop));
        self.last_prop = id;
    }

    #[inline]
    pub fn raw_bytes(&mut self, bytes: &[u8]) {
        self.u(bytes.len() as u64);
        self.body.extend_from_slice(bytes);
    }

    /// Writes a reference to a shared value seen before (and returns false), or marks a new one
    /// whose content the caller writes next, followed by `shared_end` (and returns true).
    fn shared_begin(&mut self, kind: Shared, ptr: usize) -> bool {
        if let Some(&index) = self.shared.get(&(kind as u8, ptr)) {
            self.u(u64::from(index) + 1);
            false
        } else {
            self.u(0);
            true
        }
    }

    /// Numbers a new shared value after its content (so values nested in it come first).
    fn shared_end(&mut self, kind: Shared, ptr: usize) {
        let count = &mut self.shared_counts[kind as usize];
        self.shared.insert((kind as u8, ptr), *count);
        *count += 1;
    }

    /// Numbers an unshared `KeyCache` entry (from a lazily-unallocated `PropertyMap.cache`)
    /// without inserting a pointer into `self.shared`.
    fn bump_unshared_key_cache(&mut self) {
        self.shared_counts[Shared::KeyCache as usize] += 1;
    }

    /// The snapshot: the string tables, then the body.
    pub fn finish(self) -> Vec<u8> {
        self.bytes()
    }

    /// `finish` without consuming the writer (its labels stay readable).
    pub fn bytes(&self) -> Vec<u8> {
        self.bytes_with(&mut |_| None)
    }

    /// `bytes`, writing each string that `node_string` finds held by a node (as a pair of
    /// numbers the reader's resolver turns back into the node's string) by reference instead of
    /// by content: reading it then costs no interning.
    pub fn bytes_with(
        &self,
        node_string: &mut dyn FnMut(&JsString) -> Option<(u64, u64)>,
    ) -> Vec<u8> {
        let mut out = Writer::new();
        out.u(self.strings.len() as u64);
        for (s, &pooled) in self.strings.iter().zip(&self.pooled) {
            match node_string(s) {
                Some((a, b)) => {
                    out.u(0);
                    out.u(a);
                    out.u(b);
                }
                None => {
                    // Rust-only (performance divergence): an ASCII string (the common case) is
                    // written as its bytes, which the reader widens without decoding a number per
                    // code unit; other strings as one number per code unit. The low bit of the
                    // length says which.
                    // The second bit says whether the string was a string pool entry: the reader
                    // interns only those, as the state it stands for holds the others as plain
                    // strings (the qualified names of declarations, mostly).
                    let units = s.as_units();
                    let pooled = u64::from(pooled) << 1;
                    if units.iter().all(|&unit| unit < 0x80) {
                        out.u(((units.len() as u64) << 2 | pooled | 1) + 1);
                        out.body.extend(units.iter().map(|&unit| unit as u8));
                    } else {
                        out.u(((units.len() as u64) << 2 | pooled) + 1);
                        for &unit in units {
                            out.u(u64::from(unit));
                        }
                    }
                }
            }
        }
        out.u(self.rust_strings.len() as u64);
        for s in &self.rust_strings {
            out.u(s.len() as u64);
            out.body.extend_from_slice(s.as_bytes());
        }
        let header = out.body.len();
        let mut bytes = out.body;
        bytes.reserve(self.body.len());
        bytes.extend_from_slice(&self.body);
        debug_assert!(header <= bytes.len());
        bytes
    }

    /// The length of the string tables `bytes` writes in front of the body (strings by content).
    pub fn header_len(&self) -> usize {
        self.bytes().len() - self.body.len()
    }
}

#[derive(Clone)]
enum RestoredKeyCache {
    Uncached(i32),
    Cached(Arc<Mutex<KeyCache>>),
}

/// Reads a snapshot `Writer::finish` wrote.
pub struct Reader<'a> {
    bytes: &'a [u8],
    static_bytes: Option<&'static [u8]>,
    pos: usize,
    strings: Vec<JsString>,
    rust_strings: Vec<Arc<str>>,
    template_maps: Vec<Arc<TemplateTypeMap>>,
    alternates: Vec<Arc<[TypeId]>>,
    property_tables: Vec<PropertyTable>,
    known_symbols: Vec<Arc<Vec<(TypeId, PropertyId)>>>,
    key_caches: Vec<RestoredKeyCache>,
    key_sets: Vec<Arc<BTreeSet<JsString>>>,
    symbol_keys: Vec<Arc<Vec<TypeId>>>,
    scopes: Vec<Arc<dyn StaticTypedScope>>,
    validators: Vec<TypeValidator>,
    last_type: u32,
    last_prop: u32,
    /// Restoring with synthetic externs: property ids from here on are moved up by this much.
    prop_shift: Option<(u32, u32)>,
    /// Type ids from here on are moved up by this much (see `Writer::set_type_norm`).
    type_shift: (u32, u32),
}

impl<'a> Reader<'a> {
    /// Reads the string tables (interning each string once) and stops at the body.
    pub fn new(bytes: &'a [u8]) -> Self {
        Self::new_with(bytes, &mut |_, _| {
            panic!("a node string without a resolver")
        })
    }

    /// `new`, resolving strings written by reference (`Writer::bytes_with`) with `node_string`.
    pub fn new_with(bytes: &'a [u8], node_string: &mut dyn FnMut(u64, u64) -> JsString) -> Self {
        Self::new_inner(bytes, None, node_string)
    }

    fn new_inner(
        bytes: &'a [u8],
        static_bytes: Option<&'static [u8]>,
        node_string: &mut dyn FnMut(u64, u64) -> JsString,
    ) -> Self {
        let large = bytes.len() > 64 * 1024;
        let mut r = Self {
            bytes,
            static_bytes,
            pos: 0,
            strings: Vec::new(),
            rust_strings: Vec::new(),
            template_maps: Vec::with_capacity(if large { 512 } else { 0 }),
            alternates: Vec::with_capacity(if large { 64 } else { 0 }),
            property_tables: Vec::with_capacity(if large { 4096 } else { 0 }),
            known_symbols: Vec::with_capacity(if large { 64 } else { 0 }),
            key_caches: Vec::with_capacity(if large { 4096 } else { 0 }),
            key_sets: Vec::with_capacity(if large { 256 } else { 0 }),
            symbol_keys: Vec::with_capacity(if large { 64 } else { 0 }),
            scopes: Vec::with_capacity(if large { 256 } else { 0 }),
            validators: Vec::with_capacity(if large { 256 } else { 0 }),
            last_type: 0,
            last_prop: 0,
            prop_shift: None,
            type_shift: (u32::MAX, 0),
        };
        let count = r.u() as usize;
        r.strings.reserve(count);
        let mut units = Vec::new();
        for _ in 0..count {
            let len = r.u() as usize;
            if len == 0 {
                let a = r.u();
                let b = r.u();
                r.strings.push(node_string(a, b));
                continue;
            }
            let (len, pooled, ascii) = ((len - 1) >> 2, (len - 1) & 2 != 0, (len - 1) & 1 != 0);
            if ascii && !pooled {
                // Rust-only (performance divergence): plain ASCII strings construct directly into
                // their final `Arc<[u16]>` without copying through an intermediate `Vec<u16>`.
                let slice = &r.bytes[r.pos..r.pos + len];
                r.pos += len;
                r.strings.push(JsString::from_latin1(slice));
                continue;
            }
            units.clear();
            if ascii {
                units.extend(r.bytes[r.pos..r.pos + len].iter().map(|&b| u16::from(b)));
                r.pos += len;
            } else {
                for _ in 0..len {
                    units.push(r.u() as u16);
                }
            }
            // Rust-only (performance divergence): the pool entry `add_or_get` would return, found
            // without a temporary string; a string that was no pool entry stays a plain string.
            r.strings.push(if pooled {
                RhinoStringPool::add_or_get_slice(&units)
            } else {
                JsString::from_slice(&units)
            });
        }
        let count = r.u() as usize;
        r.rust_strings.reserve(count);
        for _ in 0..count {
            let len = r.u() as usize;
            let s = std::str::from_utf8(&r.bytes[r.pos..r.pos + len]).expect("snapshot string");
            r.rust_strings.push(Arc::from(s));
            r.pos += len;
        }
        r
    }

    #[inline]
    fn read_lazy_bytes(&mut self) -> LazyBytes {
        let len = self.u() as usize;
        let start = self.pos;
        self.pos += len;
        match self.static_bytes {
            Some(s) => LazyBytes::Static(&s[start..start + len]),
            None => LazyBytes::Owned(Arc::from(&self.bytes[start..start + len])),
        }
    }

    pub fn at_end(&self) -> bool {
        self.pos == self.bytes.len()
    }

    /// Moves the types from `start` up by `count`.
    pub fn set_type_shift(&mut self, start: u32, count: u32) {
        self.type_shift = (start, count);
    }

    /// Moves the properties from `start` up by `count`.
    pub(super) fn set_prop_shift(&mut self, shift: (u32, u32)) {
        self.prop_shift = Some(shift);
    }

    /// See `Writer::prime_template_map`.
    pub(super) fn prime_template_map(&mut self, map: &Arc<TemplateTypeMap>) {
        self.template_maps.push(map.clone());
    }

    #[inline]
    fn shifted_type(&self, t: u32) -> TypeId {
        let (start, count) = self.type_shift;
        TypeId(if t < start { t } else { t + count })
    }

    #[inline]
    pub fn u(&mut self) -> u64 {
        let byte = self.bytes[self.pos];
        self.pos += 1;
        if byte < 0x80 {
            return u64::from(byte);
        }
        // Rust-only (performance divergence): almost all values in the typed
        // extern snapshot fit in two bytes. Keep both cases on the inline path.
        let next = self.bytes[self.pos];
        self.pos += 1;
        let v = u64::from(byte & 0x7f) | (u64::from(next & 0x7f) << 7);
        if next < 0x80 {
            return v;
        }
        self.u_slow(v)
    }

    #[cold]
    #[inline(never)]
    fn u_slow(&mut self, mut v: u64) -> u64 {
        let mut shift = 14;
        loop {
            let byte = self.bytes[self.pos];
            self.pos += 1;
            v |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return v;
            }
            shift += 7;
        }
    }

    #[inline]
    pub fn i(&mut self) -> i64 {
        let v = self.u();
        ((v >> 1) as i64) ^ -((v & 1) as i64)
    }

    #[inline]
    pub fn b(&mut self) -> bool {
        let v = self.bytes[self.pos];
        self.pos += 1;
        v != 0
    }

    #[inline]
    pub fn js(&mut self) -> JsString {
        let index = self.u() as usize;
        self.strings[index].clone()
    }

    pub fn opt_js(&mut self) -> Option<JsString> {
        match self.u() as usize {
            0 => None,
            index => Some(self.strings[index - 1].clone()),
        }
    }

    pub fn rs(&mut self) -> Arc<str> {
        let index = self.u() as usize;
        self.rust_strings[index].clone()
    }

    #[inline]
    pub fn flags(&mut self) -> u64 {
        self.u()
    }

    #[inline]
    pub fn type_base(&mut self, t: u32) {
        self.last_type = t;
    }

    #[inline]
    pub fn ty(&mut self) -> TypeId {
        let t = (i64::from(self.last_type) + self.i()) as u32;
        self.last_type = t;
        self.shifted_type(t)
    }

    #[inline]
    pub fn oty(&mut self) -> Option<TypeId> {
        match self.u() {
            0 => None,
            v => {
                let v = v - 1;
                let delta = ((v >> 1) as i64) ^ -((v & 1) as i64);
                let t = (i64::from(self.last_type) + delta) as u32;
                self.last_type = t;
                Some(self.shifted_type(t))
            }
        }
    }

    #[inline]
    pub fn tys(&mut self) -> Vec<TypeId> {
        let len = self.u() as usize;
        if len == 0 {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            out.push(self.ty());
        }
        out
    }

    #[inline]
    pub fn prop(&mut self) -> PropertyId {
        let p = (i64::from(self.last_prop) + self.i()) as u32;
        self.last_prop = p;
        match self.prop_shift {
            Some((start, count)) if p >= start => PropertyId(p + count),
            _ => PropertyId(p),
        }
    }
}

impl Reader<'static> {
    /// Like `new_with`, keeping a `'static` slice reference so lazy snapshot indexes can borrow
    /// directly out of `typed_externs.bin` with zero copying.
    pub fn new_static_with(
        bytes: &'static [u8],
        node_string: &mut dyn FnMut(u64, u64) -> JsString,
    ) -> Self {
        Self::new_inner(bytes, Some(bytes), node_string)
    }
}

/// Writes and reads what the registry cannot: the compiler's nodes (relocated), its JSDoc, its
/// scopes and its validators.
pub trait SnapshotEnv {
    fn write_node(&mut self, w: &mut Writer, n: NodeId) -> SnapshotResult<()>;
    fn read_node(&mut self, r: &mut Reader<'_>) -> NodeId;
    fn write_jsdoc(&mut self, w: &mut Writer, doc: &Arc<JSDocInfo>) -> SnapshotResult<()>;
    fn read_jsdoc(&mut self, r: &mut Reader<'_>, ast: &Ast) -> Arc<JSDocInfo>;
    /// A scope that is not a `SyntheticTemplateScope`.
    fn write_scope(
        &mut self,
        w: &mut Writer,
        scope: &Arc<dyn StaticTypedScope>,
    ) -> SnapshotResult<()>;
    fn read_scope(&mut self, r: &mut Reader<'_>) -> Arc<dyn StaticTypedScope>;
    fn write_validator(&mut self, w: &mut Writer, validator: &TypeValidator) -> SnapshotResult<()>;
    fn read_validator(&mut self, r: &mut Reader<'_>) -> TypeValidator;
}

/// The environment of types that refer to none of the compiler's objects.
pub(super) struct NoEnv;

impl SnapshotEnv for NoEnv {
    fn write_node(&mut self, _: &mut Writer, _: NodeId) -> SnapshotResult<()> {
        unsupported("a node")
    }
    fn read_node(&mut self, _: &mut Reader<'_>) -> NodeId {
        unreachable!("a node")
    }
    fn write_jsdoc(&mut self, _: &mut Writer, _: &Arc<JSDocInfo>) -> SnapshotResult<()> {
        unsupported("a JSDoc")
    }
    fn read_jsdoc(&mut self, _: &mut Reader<'_>, _: &Ast) -> Arc<JSDocInfo> {
        unreachable!("a JSDoc")
    }
    fn write_scope(&mut self, _: &mut Writer, _: &Arc<dyn StaticTypedScope>) -> SnapshotResult<()> {
        unsupported("a scope")
    }
    fn read_scope(&mut self, _: &mut Reader<'_>) -> Arc<dyn StaticTypedScope> {
        unreachable!("a scope")
    }
    fn write_validator(&mut self, _: &mut Writer, _: &TypeValidator) -> SnapshotResult<()> {
        unsupported("a validator")
    }
    fn read_validator(&mut self, _: &mut Reader<'_>) -> TypeValidator {
        unreachable!("a validator")
    }
}

/// Writes types without the compiler's objects they refer to.
pub(super) struct BlindEnv;

impl SnapshotEnv for BlindEnv {
    fn write_node(&mut self, _: &mut Writer, _: NodeId) -> SnapshotResult<()> {
        Ok(())
    }
    fn read_node(&mut self, _: &mut Reader<'_>) -> NodeId {
        unreachable!("a node")
    }
    fn write_jsdoc(&mut self, _: &mut Writer, _: &Arc<JSDocInfo>) -> SnapshotResult<()> {
        Ok(())
    }
    fn read_jsdoc(&mut self, _: &mut Reader<'_>, _: &Ast) -> Arc<JSDocInfo> {
        unreachable!("a JSDoc")
    }
    fn write_scope(&mut self, _: &mut Writer, _: &Arc<dyn StaticTypedScope>) -> SnapshotResult<()> {
        Ok(())
    }
    fn read_scope(&mut self, _: &mut Reader<'_>) -> Arc<dyn StaticTypedScope> {
        unreachable!("a scope")
    }
    fn write_validator(&mut self, _: &mut Writer, _: &TypeValidator) -> SnapshotResult<()> {
        Ok(())
    }
    fn read_validator(&mut self, _: &mut Reader<'_>) -> TypeValidator {
        unreachable!("a validator")
    }
}

fn write_opt_node(
    w: &mut Writer,
    env: &mut dyn SnapshotEnv,
    n: Option<NodeId>,
) -> SnapshotResult<()> {
    match n {
        None => {
            w.b(false);
            Ok(())
        }
        Some(n) => {
            w.b(true);
            env.write_node(w, n)
        }
    }
}

fn read_opt_node(r: &mut Reader<'_>, env: &mut dyn SnapshotEnv) -> Option<NodeId> {
    r.b().then(|| env.read_node(r))
}

fn ptr<T: ?Sized>(arc: &Arc<T>) -> usize {
    Arc::as_ptr(arc) as *const () as usize
}

pub(super) fn write_template_map(w: &mut Writer, map: &Arc<TemplateTypeMap>) {
    if w.shared_begin(Shared::TemplateMap, ptr(map)) {
        let TemplateTypeMap {
            template_keys,
            template_values,
            resolved_template_values,
            sub_map_starts,
        } = &**map;
        // Most maps have the keys of an earlier one, and most values resolve to themselves.
        match w.template_keys.get(template_keys) {
            Some(&index) => w.u(u64::from(index) + 1),
            None => {
                w.u(0);
                w.tys(template_keys);
            }
        }
        w.tys(template_values);
        w.b(resolved_template_values == template_values);
        if resolved_template_values != template_values {
            w.tys(resolved_template_values);
        }
        w.u(sub_map_starts.len() as u64);
        for &start in sub_map_starts {
            w.b(start);
        }
        w.end_template_map(map);
    }
}

fn read_template_map(r: &mut Reader<'_>) -> Arc<TemplateTypeMap> {
    match r.u() as usize {
        0 => {
            let template_keys = match r.u() as usize {
                0 => r.tys(),
                index => r.template_maps[index - 1].template_keys.clone(),
            };
            let template_values = r.tys();
            let resolved_template_values = match r.b() {
                true => template_values.clone(),
                false => r.tys(),
            };
            let len = r.u() as usize;
            let sub_map_starts = (0..len).map(|_| r.b()).collect();
            let map = Arc::new(TemplateTypeMap {
                template_keys,
                template_values,
                resolved_template_values,
                sub_map_starts,
            });
            r.template_maps.push(map.clone());
            map
        }
        index => r.template_maps[index - 1].clone(),
    }
}

fn write_scope_arc(
    w: &mut Writer,
    env: &mut dyn SnapshotEnv,
    scope: &Arc<dyn StaticTypedScope>,
) -> SnapshotResult<()> {
    if w.shared_begin(Shared::Scope, ptr(scope)) {
        if let Some((delegate, types)) = scope.snapshot_template_scope() {
            w.b(true);
            write_scope_arc(w, env, delegate)?;
            w.u(types.len() as u64);
            for (name, &t) in types {
                w.js(name);
                w.ty(t);
            }
        } else {
            w.b(false);
            env.write_scope(w, scope)?;
        }
        w.shared_end(Shared::Scope, ptr(scope));
    }
    Ok(())
}

fn read_scope_arc(r: &mut Reader<'_>, env: &mut dyn SnapshotEnv) -> Arc<dyn StaticTypedScope> {
    match r.u() as usize {
        0 => {
            let scope: Arc<dyn StaticTypedScope> = if r.b() {
                let delegate = read_scope_arc(r, env);
                let len = r.u() as usize;
                let mut types = IndexMap::with_capacity_and_hasher(len, Default::default());
                for _ in 0..len {
                    let name = r.js();
                    types.insert(name, r.ty());
                }
                Arc::new(SyntheticTemplateScope { delegate, types })
            } else {
                env.read_scope(r)
            };
            r.scopes.push(scope.clone());
            scope
        }
        index => r.scopes[index - 1].clone(),
    }
}

fn write_validator_arc(
    w: &mut Writer,
    env: &mut dyn SnapshotEnv,
    validator: &TypeValidator,
) -> SnapshotResult<()> {
    if w.shared_begin(Shared::Validator, ptr(validator)) {
        env.write_validator(w, validator)?;
        w.shared_end(Shared::Validator, ptr(validator));
    }
    Ok(())
}

fn read_validator_arc(r: &mut Reader<'_>, env: &mut dyn SnapshotEnv) -> TypeValidator {
    match r.u() as usize {
        0 => {
            let validator = env.read_validator(r);
            r.validators.push(validator.clone());
            validator
        }
        index => r.validators[index - 1].clone(),
    }
}

fn write_object(
    w: &mut Writer,
    env: &mut dyn SnapshotEnv,
    o: &ObjectTypeData,
) -> SnapshotResult<()> {
    let ObjectTypeData {
        visited,
        doc_info,
        unknown,
    } = o;
    w.flags(&[*visited, doc_info.is_some(), *unknown && w.memos]);
    if let Some(doc) = doc_info {
        env.write_jsdoc(w, doc)?;
    }
    Ok(())
}

fn read_object(r: &mut Reader<'_>, env: &mut dyn SnapshotEnv, ast: &Ast) -> ObjectTypeData {
    let flags = r.flags();
    let visited = flags & 1 != 0;
    let doc_info = (flags & 2 != 0).then(|| env.read_jsdoc(r, ast));
    let unknown = flags & 4 != 0;
    ObjectTypeData {
        visited,
        doc_info,
        unknown,
    }
}

fn write_property_map(
    w: &mut Writer,
    env: &mut dyn SnapshotEnv,
    m: &PropertyMap,
) -> SnapshotResult<()> {
    let _ = env;
    let PropertyMap {
        parent_source,
        properties,
        known_symbols,
        key_counter,
        cache,
        immutable_empty,
    } = m;
    w.oty(*parent_source);
    // The cache of the process-wide immutable empty map is shared by every clone of that map.
    let static_cache = *immutable_empty;
    // The synthetic externs' properties are left out, and so are the counts they added.
    let mut synthetic = 0usize;
    if !properties.is_empty()
        && let Some(norm) = w.synthetic.as_ref()
    {
        properties.for_each_entry(|_, p| {
            if norm.is_synthetic_prop(p) {
                synthetic += 1;
            }
        });
    }
    let kept_len = properties.len() - synthetic;
    let table_mode: u64 = match kept_len {
        0 => 0,
        1 => 1,
        _ => 2,
    };
    w.u(table_mode
        | u64::from(known_symbols.is_some()) << 2
        | u64::from(static_cache) << 3
        | u64::from(*immutable_empty) << 4);
    if table_mode == 1 {
        properties.for_each_entry(|name, p| {
            if !w
                .synthetic
                .as_ref()
                .is_some_and(|norm| norm.is_synthetic_prop(p))
            {
                w.js(name);
                w.prop(p);
            }
        });
    } else if table_mode == 2 {
        let table_ptr = properties
            .shared_ptr()
            .expect("PropertyTable with len >= 2 is Arc-backed");
        if w.shared_begin(Shared::PropertyTable, table_ptr) {
            w.u(kept_len as u64);
            properties.for_each_entry(|name, p| {
                if w.synthetic
                    .as_ref()
                    .is_some_and(|norm| norm.is_synthetic_prop(p))
                {
                    return;
                }
                w.js(name);
                w.prop(p);
            });
            w.shared_end(Shared::PropertyTable, table_ptr);
        }
    }
    if let Some(symbols) = known_symbols
        && w.shared_begin(Shared::KnownSymbols, ptr(symbols))
    {
        w.u(symbols.len() as u64);
        for &(t, p) in symbols.iter() {
            w.ty(t);
            w.prop(p);
        }
        w.shared_end(Shared::KnownSymbols, ptr(symbols));
    }
    if !static_cache && w.memos {
        if let Some(cache) = cache.get() {
            if w.shared_begin(Shared::KeyCache, ptr(cache)) {
                let guard = cache.lock().unwrap();
                let KeyCache {
                    counter,
                    string_keys,
                    symbol_keys,
                } = &*guard;
                w.i(i64::from(*counter) - synthetic as i64);
                w.flags(&[string_keys.is_some(), symbol_keys.is_some()]);
                if let Some(keys) = string_keys
                    && w.shared_begin(Shared::KeySet, ptr(keys))
                {
                    w.u(keys.len() as u64);
                    for key in keys.iter() {
                        w.js(key);
                    }
                    w.shared_end(Shared::KeySet, ptr(keys));
                }
                if let Some(keys) = symbol_keys
                    && w.shared_begin(Shared::SymbolKeys, ptr(keys))
                {
                    w.tys(keys);
                    w.shared_end(Shared::SymbolKeys, ptr(keys));
                }
                drop(guard);
                w.shared_end(Shared::KeyCache, ptr(cache));
            }
        } else {
            w.u(0);
            w.i(i64::from(*key_counter) - synthetic as i64);
            w.flags(&[false, false]);
            w.bump_unshared_key_cache();
        }
    }
    Ok(())
}

fn read_property_map(r: &mut Reader<'_>) -> PropertyMap {
    let parent_source = r.oty();
    let flags = r.flags();
    let properties = match flags & 3 {
        0 => PropertyTable::Empty,
        1 => {
            let name = r.js();
            PropertyTable::One(name, r.prop())
        }
        _ => match r.u() as usize {
            0 => {
                let len = r.u() as usize;
                let table = PropertyTable::from_snapshot_entries(len, || {
                    let name = r.js();
                    (name, r.prop())
                });
                r.property_tables.push(table.clone());
                table
            }
            index => r.property_tables[index - 1].clone(),
        },
    };
    let known_symbols = if flags & 4 != 0 {
        Some(match r.u() as usize {
            0 => {
                let len = r.u() as usize;
                let symbols: Vec<(TypeId, PropertyId)> =
                    (0..len).map(|_| (r.ty(), r.prop())).collect();
                let symbols = Arc::new(symbols);
                r.known_symbols.push(symbols.clone());
                symbols
            }
            index => r.known_symbols[index - 1].clone(),
        })
    } else {
        None
    };
    let (key_counter, cache) = if flags & 8 != 0 {
        (0, OnceLock::new())
    } else {
        match r.u() as usize {
            0 => {
                let counter = r.i() as i32;
                let key_flags = r.flags();
                let string_keys = if key_flags & 1 != 0 {
                    Some(match r.u() as usize {
                        0 => {
                            let len = r.u() as usize;
                            let keys: BTreeSet<JsString> = (0..len).map(|_| r.js()).collect();
                            let keys = Arc::new(keys);
                            r.key_sets.push(keys.clone());
                            keys
                        }
                        index => r.key_sets[index - 1].clone(),
                    })
                } else {
                    None
                };
                let symbol_keys = if key_flags & 2 != 0 {
                    Some(match r.u() as usize {
                        0 => {
                            let keys = Arc::new(r.tys());
                            r.symbol_keys.push(keys.clone());
                            keys
                        }
                        index => r.symbol_keys[index - 1].clone(),
                    })
                } else {
                    None
                };
                if string_keys.is_none() && symbol_keys.is_none() {
                    r.key_caches.push(RestoredKeyCache::Uncached(counter));
                    (counter, OnceLock::new())
                } else {
                    let cache = Arc::new(Mutex::new(KeyCache {
                        counter,
                        string_keys,
                        symbol_keys,
                    }));
                    r.key_caches.push(RestoredKeyCache::Cached(cache.clone()));
                    (counter, OnceLock::from(cache))
                }
            }
            index => match &r.key_caches[index - 1] {
                RestoredKeyCache::Uncached(counter) => (*counter, OnceLock::new()),
                RestoredKeyCache::Cached(arc) => {
                    let counter = arc.lock().unwrap().counter;
                    (counter, OnceLock::from(arc.clone()))
                }
            },
        }
    };
    let immutable_empty = flags & 16 != 0;
    PropertyMap {
        parent_source,
        properties,
        known_symbols,
        key_counter,
        cache,
        immutable_empty,
    }
}

fn write_prototype(
    w: &mut Writer,
    env: &mut dyn SnapshotEnv,
    p: &PrototypeObjectTypeData,
) -> SnapshotResult<()> {
    let PrototypeObjectTypeData {
        object,
        class_name,
        template_param_count,
        properties,
        native_type,
        anonymous_type,
        implicit_prototype_fallback,
        owner_function,
        pretty_print,
    } = p;
    write_object(w, env, object)?;
    w.opt_js(class_name.as_ref());
    w.u(*template_param_count as u64);
    write_property_map(w, env, properties)?;
    w.flags(&[*native_type, *anonymous_type, *pretty_print]);
    w.oty(*implicit_prototype_fallback);
    w.oty(*owner_function);
    Ok(())
}

fn read_prototype(
    r: &mut Reader<'_>,
    env: &mut dyn SnapshotEnv,
    ast: &Ast,
) -> PrototypeObjectTypeData {
    let object = read_object(r, env, ast);
    let class_name = r.opt_js();
    let template_param_count = r.u() as usize;
    let properties = read_property_map(r);
    let flags = r.flags();
    let native_type = flags & 1 != 0;
    let anonymous_type = flags & 2 != 0;
    let pretty_print = flags & 4 != 0;
    let implicit_prototype_fallback = r.oty();
    let owner_function = r.oty();
    PrototypeObjectTypeData {
        object,
        class_name,
        template_param_count,
        properties,
        native_type,
        anonymous_type,
        implicit_prototype_fallback,
        owner_function,
        pretty_print,
    }
}

fn write_proxy(
    w: &mut Writer,
    env: &mut dyn SnapshotEnv,
    p: &ProxyObjectTypeData,
) -> SnapshotResult<()> {
    let ProxyObjectTypeData {
        object,
        referenced_type,
        referenced_obj_type,
    } = p;
    write_object(w, env, object)?;
    w.ty(*referenced_type);
    w.oty(*referenced_obj_type);
    Ok(())
}

fn read_proxy(r: &mut Reader<'_>, env: &mut dyn SnapshotEnv, ast: &Ast) -> ProxyObjectTypeData {
    let object = read_object(r, env, ast);
    let referenced_type = r.ty();
    let referenced_obj_type = r.oty();
    ProxyObjectTypeData {
        object,
        referenced_type,
        referenced_obj_type,
    }
}

fn write_function(
    w: &mut Writer,
    env: &mut dyn SnapshotEnv,
    f: &FunctionTypeData,
) -> SnapshotResult<()> {
    let FunctionTypeData {
        prototype,
        constructor_ambiguity,
        call,
        prototype_slot,
        kind,
        prop_access,
        type_of_this,
        source,
        goog_module_id,
        is_structural_interface,
        is_abstract,
        implemented_interfaces,
        extended_interfaces,
        closure_primitive,
        canonical_representation,
    } = f;
    write_prototype(w, env, prototype)?;
    let ambiguity: u64 = match constructor_ambiguity {
        ConstructorAmbiguity::UNKNOWN => 0,
        ConstructorAmbiguity::IS_AMBIGUOUS_CONSTRUCTOR => 1,
        ConstructorAmbiguity::IS_UNAMBIGUOUS_CONSTRUCTOR => 2,
    };
    let kind: u64 = match kind {
        Kind::ORDINARY => 0,
        Kind::CONSTRUCTOR => 1,
        Kind::INTERFACE => 2,
        Kind::NONE => 3,
    };
    let access: u64 = match prop_access {
        None => 0,
        Some(PropAccess::ANY) => 1,
        Some(PropAccess::ANY_EXPLICIT) => 2,
        Some(PropAccess::STRUCT) => 3,
        Some(PropAccess::DICT) => 4,
    };
    let primitive: u64 = match closure_primitive {
        None => 0,
        Some(ClosurePrimitive::ASSERTS_FAIL) => 1,
        Some(ClosurePrimitive::ASSERTS_MATCHES_RETURN) => 2,
        Some(ClosurePrimitive::ASSERTS_TRUTHY) => 3,
    };
    w.u(ambiguity
        | kind << 2
        | access << 4
        | primitive << 7
        | u64::from(*is_structural_interface) << 9
        | u64::from(*is_abstract) << 10
        | u64::from(prototype_slot.is_some()) << 11
        | u64::from(source.is_some()) << 12
        | u64::from(!implemented_interfaces.is_empty()) << 13
        | u64::from(!extended_interfaces.is_empty()) << 14);
    w.oty(*call);
    if let Some(slot) = prototype_slot {
        w.prop(*slot);
    }
    w.oty(*type_of_this);
    if let Some(source) = source {
        env.write_node(w, *source)?;
    }
    w.opt_js(goog_module_id.as_ref());
    if !implemented_interfaces.is_empty() {
        w.tys(implemented_interfaces);
    }
    if !extended_interfaces.is_empty() {
        w.tys(extended_interfaces);
    }
    w.oty(*canonical_representation);
    Ok(())
}

fn read_function(r: &mut Reader<'_>, env: &mut dyn SnapshotEnv, ast: &Ast) -> FunctionTypeData {
    let prototype = read_prototype(r, env, ast);
    let packed = r.u();
    let constructor_ambiguity = match packed & 3 {
        0 => ConstructorAmbiguity::UNKNOWN,
        1 => ConstructorAmbiguity::IS_AMBIGUOUS_CONSTRUCTOR,
        _ => ConstructorAmbiguity::IS_UNAMBIGUOUS_CONSTRUCTOR,
    };
    let kind = match (packed >> 2) & 3 {
        0 => Kind::ORDINARY,
        1 => Kind::CONSTRUCTOR,
        2 => Kind::INTERFACE,
        _ => Kind::NONE,
    };
    let prop_access = match (packed >> 4) & 7 {
        0 => None,
        1 => Some(PropAccess::ANY),
        2 => Some(PropAccess::ANY_EXPLICIT),
        3 => Some(PropAccess::STRUCT),
        _ => Some(PropAccess::DICT),
    };
    let closure_primitive = match (packed >> 7) & 3 {
        0 => None,
        1 => Some(ClosurePrimitive::ASSERTS_FAIL),
        2 => Some(ClosurePrimitive::ASSERTS_MATCHES_RETURN),
        _ => Some(ClosurePrimitive::ASSERTS_TRUTHY),
    };
    let is_structural_interface = packed & (1 << 9) != 0;
    let is_abstract = packed & (1 << 10) != 0;
    let call = r.oty();
    let prototype_slot = (packed & (1 << 11) != 0).then(|| r.prop());
    let type_of_this = r.oty();
    let source = (packed & (1 << 12) != 0).then(|| env.read_node(r));
    let goog_module_id = r.opt_js();
    let implemented_interfaces = if packed & (1 << 13) != 0 {
        r.tys()
    } else {
        Vec::new()
    };
    let extended_interfaces = if packed & (1 << 14) != 0 {
        r.tys()
    } else {
        Vec::new()
    };
    let canonical_representation = r.oty();
    FunctionTypeData {
        prototype,
        constructor_ambiguity,
        call,
        prototype_slot,
        kind,
        prop_access,
        type_of_this,
        source,
        goog_module_id,
        is_structural_interface,
        is_abstract,
        implemented_interfaces,
        extended_interfaces,
        closure_primitive,
        canonical_representation,
    }
}

fn write_property_key(w: &mut Writer, key: &PropertyKey) {
    match key {
        PropertyKey::String(s) => {
            w.u(0);
            w.js(s);
        }
        PropertyKey::Symbol(t) => {
            w.u(1);
            w.ty(*t);
        }
    }
}

fn read_property_key(r: &mut Reader<'_>) -> PropertyKey {
    match r.u() {
        0 => PropertyKey::String(r.js()),
        _ => PropertyKey::Symbol(r.ty()),
    }
}

fn write_named(w: &mut Writer, env: &mut dyn SnapshotEnv, n: &NamedTypeData) -> SnapshotResult<()> {
    let NamedTypeData {
        proxy,
        reference,
        source_name,
        lineno,
        charno,
        resolution_kind,
        resolution_scope,
        validator,
        property_continuations,
        template_types,
        restrict_by_null,
    } = n;
    write_proxy(w, env, proxy)?;
    w.js(reference);
    w.rs(source_name);
    w.i(i64::from(*lineno));
    w.i(i64::from(*charno));
    w.u(match resolution_kind {
        ResolutionKind::NONE => 0,
        ResolutionKind::TYPE_NAME => 1,
        ResolutionKind::TYPEOF => 2,
    });
    match resolution_scope {
        None => w.b(false),
        Some(scope) => {
            w.b(true);
            write_scope_arc(w, env, scope)?;
        }
    }
    match validator {
        None => w.b(false),
        Some(validator) => {
            w.b(true);
            write_validator_arc(w, env, validator)?;
        }
    }
    match property_continuations {
        None => w.b(false),
        Some(continuations) => {
            w.b(true);
            w.u(continuations.len() as u64);
            for c in continuations {
                let PropertyContinuation {
                    property_name,
                    type_,
                    inferred,
                    property_node,
                } = c;
                write_property_key(w, property_name);
                w.ty(*type_);
                w.b(*inferred);
                write_opt_node(w, env, *property_node)?;
            }
        }
    }
    w.tys(template_types);
    w.b(*restrict_by_null);
    Ok(())
}

fn read_named(r: &mut Reader<'_>, env: &mut dyn SnapshotEnv, ast: &Ast) -> NamedTypeData {
    let proxy = read_proxy(r, env, ast);
    let reference = r.js();
    let source_name = r.rs();
    let lineno = r.i() as i32;
    let charno = r.i() as i32;
    let resolution_kind = match r.u() {
        0 => ResolutionKind::NONE,
        1 => ResolutionKind::TYPE_NAME,
        _ => ResolutionKind::TYPEOF,
    };
    let resolution_scope = r.b().then(|| read_scope_arc(r, env));
    let validator = r.b().then(|| read_validator_arc(r, env));
    let property_continuations = r.b().then(|| {
        let len = r.u() as usize;
        (0..len)
            .map(|_| {
                let property_name = read_property_key(r);
                let type_ = r.ty();
                let inferred = r.b();
                let property_node = read_opt_node(r, env);
                PropertyContinuation {
                    property_name,
                    type_,
                    inferred,
                    property_node,
                }
            })
            .collect()
    });
    let template_types = r.tys();
    let restrict_by_null = r.b();
    NamedTypeData {
        proxy,
        reference,
        source_name,
        lineno,
        charno,
        resolution_kind,
        resolution_scope,
        validator,
        property_continuations,
        template_types,
        restrict_by_null,
    }
}

fn write_replacer(w: &mut Writer, t: &TemplateTypeReplacer) {
    let TemplateTypeReplacer {
        bindings,
        visit_properties,
        use_unknown_for_missing_keys,
        use_unknown_for_missing_values,
        has_made_replacement,
        key_type,
        own_sub_map_boundary,
        seen_types,
        visited_object_types,
    } = t;
    write_template_map(w, bindings);
    w.b(*visit_properties);
    w.b(*use_unknown_for_missing_keys);
    w.b(*use_unknown_for_missing_values);
    w.b(*has_made_replacement);
    w.oty(*key_type);
    w.i(i64::from(*own_sub_map_boundary));
    if !seen_types.is_initialized() {
        w.b(false);
    } else {
        w.b(true);
        w.u(seen_types.len() as u64);
        for t in seen_types.iter() {
            w.ty(t);
        }
    }
    match visited_object_types {
        None => w.b(false),
        Some(visited) => {
            w.b(true);
            w.u(visited.len() as u64);
            for (&k, &v) in visited {
                w.ty(k);
                w.ty(v);
            }
        }
    }
}

fn read_replacer(r: &mut Reader<'_>) -> TemplateTypeReplacer {
    let bindings = read_template_map(r);
    let visit_properties = r.b();
    let use_unknown_for_missing_keys = r.b();
    let use_unknown_for_missing_values = r.b();
    let has_made_replacement = r.b();
    let key_type = r.oty();
    let own_sub_map_boundary = r.i() as i32;
    let seen_types = if r.b() {
        let len = r.u() as usize;
        SeenTypeCycleSet::from_snapshot(true, (0..len).map(|_| r.ty()))
    } else {
        SeenTypeCycleSet::new()
    };
    let visited_object_types = r.b().then(|| {
        let len = r.u() as usize;
        let mut map = IndexMap::with_capacity_and_hasher(len, Default::default());
        for _ in 0..len {
            let k = r.ty();
            map.insert(k, r.ty());
        }
        map
    });
    TemplateTypeReplacer {
        bindings,
        visit_properties,
        use_unknown_for_missing_keys,
        use_unknown_for_missing_values,
        has_made_replacement,
        key_type,
        own_sub_map_boundary,
        seen_types,
        visited_object_types,
    }
}

fn write_value_type(w: &mut Writer, v: &ValueTypeData) {
    let ValueTypeData = v;
    let _ = w;
}

/// The code of a type's kind (written with the type's flags, see `write_type`).
fn kind_code(kind: &JSTypeKind) -> u64 {
    match kind {
        JSTypeKind::All(_) => 0,
        JSTypeKind::Arrow(_) => 1,
        JSTypeKind::Boolean(_) => 2,
        JSTypeKind::BigInt(_) => 3,
        JSTypeKind::Enum(_) => 4,
        JSTypeKind::EnumElement(_) => 5,
        JSTypeKind::Function(_) => 6,
        JSTypeKind::InstanceObject(_) => 7,
        JSTypeKind::Named(_) => 8,
        JSTypeKind::No(_) => 9,
        JSTypeKind::NoObject(_) => 10,
        JSTypeKind::NoResolved(_) => 11,
        JSTypeKind::Null(_) => 12,
        JSTypeKind::Number(_) => 13,
        JSTypeKind::PrototypeObject(_) => 14,
        JSTypeKind::ProxyObject(_) => 15,
        JSTypeKind::Record(_) => 16,
        JSTypeKind::String(_) => 17,
        JSTypeKind::Symbol(_) => 18,
        JSTypeKind::KnownSymbol(_) => 19,
        JSTypeKind::Template(_) => 20,
        JSTypeKind::Templatized(_) => 21,
        JSTypeKind::Union(_) => 22,
        JSTypeKind::Unknown(_) => 23,
        JSTypeKind::Void(_) => 24,
        JSTypeKind::UnitTesting(_) => 31,
    }
}

fn write_kind(w: &mut Writer, env: &mut dyn SnapshotEnv, kind: &JSTypeKind) -> SnapshotResult<()> {
    match kind {
        JSTypeKind::All(d) => {
            let AllTypeData = d;
        }
        JSTypeKind::Arrow(d) => {
            let ArrowTypeData {
                parameter_list,
                return_type,
                return_type_inferred,
            } = d;
            w.u(parameter_list.len() as u64);
            for p in parameter_list.iter() {
                w.ty(p.get_jstype());
                w.b(p.is_optional());
                w.b(p.is_variadic());
            }
            w.ty(*return_type);
            w.b(*return_type_inferred);
        }
        JSTypeKind::Boolean(d) => {
            let BooleanTypeData { value } = d;
            write_value_type(w, value);
        }
        JSTypeKind::BigInt(d) => {
            let BigIntTypeData { value } = d;
            write_value_type(w, value);
        }
        JSTypeKind::Enum(d) => {
            let EnumTypeData {
                prototype,
                element_type,
                elements,
                source,
                goog_module_id,
            } = &**d;
            write_prototype(w, env, prototype)?;
            w.oty(*element_type);
            w.u(elements.len() as u64);
            for e in elements {
                w.js(e);
            }
            write_opt_node(w, env, *source)?;
            w.opt_js(goog_module_id.as_ref());
        }
        JSTypeKind::EnumElement(d) => {
            let EnumElementTypeData {
                object,
                primitive_type,
                primitive_object_type,
                name,
                enum_type,
            } = d;
            write_object(w, env, object)?;
            w.ty(*primitive_type);
            w.oty(*primitive_object_type);
            w.opt_js(name.as_ref());
            w.ty(*enum_type);
        }
        JSTypeKind::Function(d) => {
            write_function(w, env, d)?;
        }
        JSTypeKind::InstanceObject(d) => {
            let InstanceObjectTypeData {
                prototype,
                constructor,
            } = d;
            write_prototype(w, env, prototype)?;
            w.ty(*constructor);
        }
        JSTypeKind::Named(d) => {
            write_named(w, env, d)?;
        }
        JSTypeKind::No(d) => {
            let NoTypeData { no_object } = &**d;
            let NoObjectTypeData { function } = no_object;
            write_function(w, env, function)?;
        }
        JSTypeKind::NoObject(d) => {
            let NoObjectTypeData { function } = &**d;
            write_function(w, env, function)?;
        }
        JSTypeKind::NoResolved(d) => {
            let NoResolvedTypeData {
                object,
                reference_name,
                template_types,
            } = d;
            write_object(w, env, object)?;
            w.js(reference_name);
            match template_types {
                None => w.b(false),
                Some(types) => {
                    w.b(true);
                    w.tys(types);
                }
            }
        }
        JSTypeKind::Null(d) => {
            let NullTypeData { value } = d;
            write_value_type(w, value);
        }
        JSTypeKind::Number(d) => {
            let NumberTypeData { value } = d;
            write_value_type(w, value);
        }
        JSTypeKind::PrototypeObject(d) => {
            write_prototype(w, env, d)?;
        }
        JSTypeKind::ProxyObject(d) => {
            write_proxy(w, env, d)?;
        }
        JSTypeKind::Record(d) => {
            let RecordTypeData {
                prototype,
                declared,
                is_frozen,
            } = d;
            write_prototype(w, env, prototype)?;
            w.b(*declared);
            w.b(*is_frozen);
        }
        JSTypeKind::String(d) => {
            let StringTypeData { value } = d;
            write_value_type(w, value);
        }
        JSTypeKind::Symbol(d) => {
            let SymbolTypeData { value } = d;
            write_value_type(w, value);
        }
        JSTypeKind::KnownSymbol(d) => {
            let KnownSymbolTypeData { symbol, name } = d;
            let SymbolTypeData { value } = symbol;
            write_value_type(w, value);
            w.js(name);
        }
        JSTypeKind::Template(d) => {
            let TemplateTypeData {
                proxy,
                name,
                bound,
                type_transformation,
            } = d;
            write_proxy(w, env, proxy)?;
            w.js(name);
            w.ty(*bound);
            write_opt_node(w, env, *type_transformation)?;
        }
        JSTypeKind::Templatized(d) => {
            let TemplatizedTypeData {
                proxy,
                template_types,
                is_specialized_only_with_unknown,
                replacer,
            } = &**d;
            write_proxy(w, env, proxy)?;
            w.tys(template_types);
            w.b(*is_specialized_only_with_unknown);
            write_replacer(w, replacer);
        }
        JSTypeKind::Union(d) => {
            let UnionTypeData {
                alternates,
                alternates_resolved_before_build,
                resolved_alternates_at_last_build,
            } = d;
            match alternates {
                UnionAlternates::Inline(buf, len) => {
                    w.u(u64::from(*len));
                    for &alt in &buf[..usize::from(*len)] {
                        w.ty(alt);
                    }
                }
                UnionAlternates::Heap(arc) => {
                    w.u(0);
                    if w.shared_begin(Shared::Alternates, ptr(arc)) {
                        w.tys(arc);
                        w.shared_end(Shared::Alternates, ptr(arc));
                    }
                }
            }
            w.b(*alternates_resolved_before_build);
            if w.memos {
                w.i(i64::from(*resolved_alternates_at_last_build));
            }
        }
        JSTypeKind::Unknown(d) => {
            let UnknownTypeData { object, is_checked } = d;
            write_object(w, env, object)?;
            w.b(*is_checked);
        }
        JSTypeKind::Void(d) => {
            let VoidTypeData { value } = d;
            write_value_type(w, value);
        }
        JSTypeKind::UnitTesting(_) => return unsupported("a unit-testing type"),
    }
    Ok(())
}

fn read_kind(r: &mut Reader<'_>, env: &mut dyn SnapshotEnv, ast: &Ast, code: u64) -> JSTypeKind {
    let value = || ValueTypeData;
    match code {
        0 => JSTypeKind::All(AllTypeData),
        1 => {
            let len = r.u() as usize;
            let parameter_list = ParameterList::from_iter_len(len, || {
                let t = r.ty();
                let optional = r.b();
                Parameter::create(t, optional, r.b())
            });
            let return_type = r.ty();
            let return_type_inferred = r.b();
            JSTypeKind::Arrow(ArrowTypeData {
                parameter_list,
                return_type,
                return_type_inferred,
            })
        }
        2 => JSTypeKind::Boolean(BooleanTypeData { value: value() }),
        3 => JSTypeKind::BigInt(BigIntTypeData { value: value() }),
        4 => {
            let prototype = read_prototype(r, env, ast);
            let element_type = r.oty();
            let len = r.u() as usize;
            let mut elements = IndexSet::with_capacity_and_hasher(len, Default::default());
            for _ in 0..len {
                elements.insert(r.js());
            }
            let source = read_opt_node(r, env);
            let goog_module_id = r.opt_js();
            JSTypeKind::Enum(Box::new(EnumTypeData {
                prototype,
                element_type,
                elements,
                source,
                goog_module_id,
            }))
        }
        5 => {
            let object = read_object(r, env, ast);
            let primitive_type = r.ty();
            let primitive_object_type = r.oty();
            let name = r.opt_js();
            let enum_type = r.ty();
            JSTypeKind::EnumElement(EnumElementTypeData {
                object,
                primitive_type,
                primitive_object_type,
                name,
                enum_type,
            })
        }
        6 => JSTypeKind::Function(Box::new(read_function(r, env, ast))),
        7 => {
            let prototype = read_prototype(r, env, ast);
            let constructor = r.ty();
            JSTypeKind::InstanceObject(InstanceObjectTypeData {
                prototype,
                constructor,
            })
        }
        8 => JSTypeKind::Named(Box::new(read_named(r, env, ast))),
        9 => JSTypeKind::No(Box::new(NoTypeData {
            no_object: NoObjectTypeData {
                function: read_function(r, env, ast),
            },
        })),
        10 => JSTypeKind::NoObject(Box::new(NoObjectTypeData {
            function: read_function(r, env, ast),
        })),
        11 => {
            let object = read_object(r, env, ast);
            let reference_name = r.js();
            let template_types = r.b().then(|| r.tys());
            JSTypeKind::NoResolved(NoResolvedTypeData {
                object,
                reference_name,
                template_types,
            })
        }
        12 => JSTypeKind::Null(NullTypeData { value: value() }),
        13 => JSTypeKind::Number(NumberTypeData { value: value() }),
        14 => JSTypeKind::PrototypeObject(read_prototype(r, env, ast)),
        15 => JSTypeKind::ProxyObject(read_proxy(r, env, ast)),
        16 => {
            let prototype = read_prototype(r, env, ast);
            let declared = r.b();
            let is_frozen = r.b();
            JSTypeKind::Record(RecordTypeData {
                prototype,
                declared,
                is_frozen,
            })
        }
        17 => JSTypeKind::String(StringTypeData { value: value() }),
        18 => JSTypeKind::Symbol(SymbolTypeData { value: value() }),
        19 => JSTypeKind::KnownSymbol(KnownSymbolTypeData {
            symbol: SymbolTypeData { value: value() },
            name: r.js(),
        }),
        20 => {
            let proxy = read_proxy(r, env, ast);
            let name = r.js();
            let bound = r.ty();
            let type_transformation = read_opt_node(r, env);
            JSTypeKind::Template(TemplateTypeData {
                proxy,
                name,
                bound,
                type_transformation,
            })
        }
        21 => {
            let proxy = read_proxy(r, env, ast);
            let template_types = r.tys();
            let is_specialized_only_with_unknown = r.b();
            let replacer = read_replacer(r);
            JSTypeKind::Templatized(Box::new(TemplatizedTypeData {
                proxy,
                template_types,
                is_specialized_only_with_unknown,
                replacer,
            }))
        }
        22 => {
            let alternates = match r.u() as usize {
                0 => match r.u() as usize {
                    0 => {
                        let len = r.u() as usize;
                        let mut buf = Vec::with_capacity(len);
                        for _ in 0..len {
                            buf.push(r.ty());
                        }
                        let arc: Arc<[TypeId]> = Arc::from(buf);
                        r.alternates.push(arc.clone());
                        UnionAlternates::Heap(arc)
                    }
                    index => UnionAlternates::Heap(r.alternates[index - 1].clone()),
                },
                len => {
                    let mut buf = [TypeId(0); 4];
                    for slot in &mut buf[..len] {
                        *slot = r.ty();
                    }
                    UnionAlternates::Inline(buf, len as u8)
                }
            };
            let alternates_resolved_before_build = r.b();
            let resolved_alternates_at_last_build = r.i() as i32;
            JSTypeKind::Union(UnionTypeData {
                alternates,
                alternates_resolved_before_build,
                resolved_alternates_at_last_build,
            })
        }
        23 => {
            let object = read_object(r, env, ast);
            let is_checked = r.b();
            JSTypeKind::Unknown(UnknownTypeData { object, is_checked })
        }
        _ => JSTypeKind::Void(VoidTypeData { value: value() }),
    }
}

pub(super) fn write_type(
    w: &mut Writer,
    env: &mut dyn SnapshotEnv,
    d: &JSTypeData,
) -> SnapshotResult<()> {
    let JSTypeData {
        resolve_result,
        template_type_map,
        loosen_typechecking_due_to_forward_referenced_supertype,
        hash_code_in_progress,
        in_templated_check_visit,
        template_check_result,
        unknown_state: _,
        kind,
    } = d;
    let check: u64 = if w.memos {
        u64::from(template_check_result.load(std::sync::atomic::Ordering::Relaxed))
    } else {
        0
    };
    // The kind and the flags in one number.
    w.u(kind_code(kind)
        | u64::from(*loosen_typechecking_due_to_forward_referenced_supertype) << 5
        | u64::from(hash_code_in_progress.load(std::sync::atomic::Ordering::Relaxed)) << 6
        | u64::from(in_templated_check_visit.load(std::sync::atomic::Ordering::Relaxed)) << 7
        | check << 8);
    w.oty(*resolve_result);
    write_template_map(w, template_type_map);
    write_kind(w, env, kind)
}

pub(super) fn read_type(r: &mut Reader<'_>, env: &mut dyn SnapshotEnv, ast: &Ast) -> JSTypeData {
    let packed = r.u();
    let loosen_typechecking_due_to_forward_referenced_supertype = packed & (1 << 5) != 0;
    let hash_code_in_progress = std::sync::atomic::AtomicBool::new(packed & (1 << 6) != 0);
    let in_templated_check_visit = std::sync::atomic::AtomicBool::new(packed & (1 << 7) != 0);
    let template_check_result = std::sync::atomic::AtomicU8::new(match (packed >> 8) & 3 {
        0 => 0,
        1 => 1,
        _ => 2,
    });
    let resolve_result = r.oty();
    let template_type_map = read_template_map(r);
    let kind = read_kind(r, env, ast, packed & 31);
    let unknown_state = JSTypeData::initial_unknown_state(&kind);
    JSTypeData {
        resolve_result,
        template_type_map,
        loosen_typechecking_due_to_forward_referenced_supertype,
        hash_code_in_progress,
        in_templated_check_visit,
        template_check_result,
        unknown_state,
        kind,
    }
}

fn write_property(
    w: &mut Writer,
    env: &mut dyn SnapshotEnv,
    p: &PropertyData,
) -> SnapshotResult<()> {
    let PropertyData {
        name,
        type_,
        inferred,
        property_node,
        doc_info,
    } = p;
    w.flags(&[
        matches!(name, PropertyKey::Symbol(_)),
        *inferred,
        property_node.is_some(),
        doc_info.is_some(),
    ]);
    match name {
        PropertyKey::String(s) => w.js(s),
        PropertyKey::Symbol(t) => w.ty(*t),
    }
    w.ty(*type_);
    if let Some(n) = property_node {
        env.write_node(w, *n)?;
    }
    if let Some(doc) = doc_info {
        env.write_jsdoc(w, doc)?;
    }
    Ok(())
}

fn read_property(r: &mut Reader<'_>, env: &mut dyn SnapshotEnv, ast: &Ast) -> PropertyData {
    let flags = r.flags();
    let name = if flags & 1 != 0 {
        PropertyKey::Symbol(r.ty())
    } else {
        PropertyKey::String(r.js())
    };
    let type_ = r.ty();
    let inferred = flags & 2 != 0;
    let property_node = (flags & 4 != 0).then(|| env.read_node(r));
    let doc_info = (flags & 8 != 0).then(|| env.read_jsdoc(r, ast));
    PropertyData {
        name,
        type_,
        inferred,
        property_node,
        doc_info,
    }
}

/// An index by property name, encoded as a self-contained sorted binary-searchable blob so
/// `snapshot_restore` borrows it directly out of `typed_externs.bin` in O(1) time.
/// Returns the number of synthetic extern entries stripped from the index.
fn write_indexed_by_property(w: &mut Writer, map: &PropertyTypeIndex) -> u64 {
    let mut kept_owned: Vec<(JsString, Vec<(i32, TypeId)>)> = Vec::with_capacity(map.len_hint());
    let mut left_out = 0u64;
    map.for_each_sorted(|name, entries| {
        let filtered: Vec<(i32, TypeId)> = match &w.synthetic {
            Some(norm) => entries
                .iter()
                .copied()
                .filter(|&(_, t)| !norm.is_synthetic_entry(name, t))
                .collect(),
            None => entries.to_vec(),
        };
        left_out += (entries.len() - filtered.len()) as u64;
        if !filtered.is_empty() {
            kept_owned.push((name.clone(), filtered));
        }
    });
    let refs: Vec<(&JsString, &[(i32, TypeId)])> =
        kept_owned.iter().map(|(k, v)| (k, v.as_slice())).collect();
    let blob = encode_property_index_blob(&refs);
    w.raw_bytes(&blob);
    left_out
}

fn read_indexed_by_property(r: &mut Reader<'_>, headroom: usize) -> PropertyTypeIndex {
    debug_assert_eq!(r.type_shift, (u32::MAX, 0));
    let bytes = r.read_lazy_bytes();
    let base = StaticPropertyIndex::from_lazy_bytes(bytes).expect("valid property index blob");
    PropertyTypeIndex::from_base(base, headroom)
}

fn write_string_set(w: &mut Writer, set: &IndexSet<JsString>) {
    w.u(set.len() as u64);
    for s in set {
        w.js(s);
    }
}

fn read_string_set(r: &mut Reader<'_>, headroom: usize) -> IndexSet<JsString> {
    let len = r.u() as usize;
    let mut set = IndexSet::with_capacity_and_hasher(len + headroom, Default::default());
    for _ in 0..len {
        set.insert(r.js());
    }
    set
}

fn write_resolver(w: &mut Writer, resolver: &JSTypeResolver) {
    let JSTypeResolver {
        capture_stack,
        resolution_queue,
        state,
        definition_epoch,
    } = resolver;
    w.u(capture_stack.len() as u64);
    for &t in capture_stack {
        w.ty(t);
    }
    w.u(resolution_queue.len() as u64);
    for &t in resolution_queue {
        w.ty(t);
    }
    w.u(match state {
        State::CLOSED => 0,
        State::OPEN => 1,
        State::CLOSING => 2,
    });
    w.i(i64::from(*definition_epoch));
}

/// The interner's tables are lookups only; they are written in insertion order, which a typing
/// of the same inputs repeats.
fn write_builtin_interner(w: &mut Writer, interner: &Option<BuiltinTypeInterner>) {
    let Some(interner) = interner else {
        w.b(false);
        return;
    };
    w.b(true);
    let BuiltinTypeInterner {
        cache_epoch,
        interned_types,
        interned_templatized,
        interned_unions,
    } = interner;
    w.i(i64::from(*cache_epoch));
    w.u(interned_types.len() as u64);
    for &t in interned_types {
        w.ty(t);
    }
    for map in [interned_templatized, interned_unions] {
        w.u(map.len() as u64);
        for (IdentityKey { base_type, types }, &t) in map {
            w.oty(*base_type);
            w.tys(types);
            w.ty(t);
        }
    }
}

fn read_builtin_interner(r: &mut Reader<'_>) -> Option<BuiltinTypeInterner> {
    if !r.b() {
        return None;
    }
    let cache_epoch = r.i() as i32;
    let len = r.u() as usize;
    let mut interned_types = IndexSet::with_capacity_and_hasher(len, Default::default());
    for _ in 0..len {
        interned_types.insert(r.ty());
    }
    let read_map = |r: &mut Reader<'_>| {
        let len = r.u() as usize;
        let mut map = IndexMap::with_capacity_and_hasher(len, Default::default());
        for _ in 0..len {
            let base_type = r.oty();
            let types = r.tys().into_boxed_slice();
            map.insert(IdentityKey { base_type, types }, r.ty());
        }
        map
    };
    let interned_templatized = read_map(r);
    let interned_unions = read_map(r);
    Some(BuiltinTypeInterner {
        cache_epoch,
        interned_types,
        interned_templatized,
        interned_unions,
    })
}

fn read_resolver(r: &mut Reader<'_>) -> JSTypeResolver {
    let len = r.u() as usize;
    let capture_stack: VecDeque<TypeId> = (0..len).map(|_| r.ty()).collect();
    let len = r.u() as usize;
    let resolution_queue: VecDeque<TypeId> = (0..len).map(|_| r.ty()).collect();
    let state = match r.u() {
        0 => State::CLOSED,
        1 => State::OPEN,
        _ => State::CLOSING,
    };
    let definition_epoch = r.i() as i32;
    JSTypeResolver {
        capture_stack,
        resolution_queue,
        state,
        definition_epoch,
    }
}

/// An entry of an index by property name: the key's position, the key, the entry's position in
/// its list and the entry.
type IndexEntry = (usize, JsString, usize, (i32, TypeId));

/// What a compile's synthetic externs (the `var x;` statements VarCheck adds for undeclared
/// names, typed before the bundled externs) added to the registry: for each name a property of
/// the global this type, its entry in that type's property table (and one more in the table's
/// key counter), and its registration in the indexes by property name (and one more in the
/// registration epoch). A snapshot made with them leaves them out and numbers the properties
/// after them as if they were not there, so that it applies whatever the program's undeclared
/// names are; a restore puts them back where they were.
#[derive(Clone, Debug)]
pub struct SyntheticEntries {
    names: IndexSet<JsString>,
    global_this: TypeId,
    props_start: u32,
    properties: Vec<PropertyData>,
    table_position: usize,
    table_entries: Vec<(JsString, PropertyId)>,
    /// Per index (non-ref, each-ref): the key's position, the key, the entry's position in its
    /// list and the entry, in key order.
    index_entries: [Vec<IndexEntry>; 2],
}

impl SyntheticEntries {
    /// The id of the first synthetic property and their number.
    pub fn properties(&self) -> (u32, u32) {
        (self.props_start, self.properties.len() as u32)
    }

    fn norm(&self) -> SyntheticNorm {
        SyntheticNorm {
            props_start: self.props_start,
            props_count: self.properties.len() as u32,
            names: self.names.clone(),
            global_this: self.global_this,
        }
    }

    /// Puts the entries back into a restored registry (whose ids already leave room for them).
    fn put_back(&self, reg: &mut JSTypeRegistry) {
        let start = self.props_start as usize;
        reg.properties
            .splice(start..start, self.properties.iter().cloned());
        let k = self.table_entries.len();
        let map = &mut crate::js_type::prototype_data_mut(self.global_this, reg).properties;
        for (i, (name, p)) in self.table_entries.iter().enumerate() {
            map.properties
                .shift_insert(self.table_position + i, name.clone(), *p);
        }
        map.add_cached_key_set_counter(k as i32);
        let mut epoch = 0;
        for (index, entries) in [
            &mut reg.non_ref_types_indexed_by_property,
            &mut reg.each_ref_type_indexed_by_property,
        ]
        .into_iter()
        .zip(&self.index_entries)
        {
            for (_, key, list_index, entry) in entries {
                index.insert_at(key.clone(), *list_index, *entry);
                epoch += 1;
            }
        }
        reg.property_registration_epoch += epoch;
    }
}

impl JSTypeRegistry {
    /// The entries the synthetic externs declaring `names` (with these NAME nodes) added, which
    /// must be the last properties made and the last entries of the global this type's table.
    pub fn snapshot_synthetic_entries(
        &self,
        names: &[JsString],
        nodes: &[NodeId],
    ) -> Result<SyntheticEntries, String> {
        let k = names.len();
        let total = self.properties.len();
        if total < k {
            return Err("fewer properties than synthetic externs".into());
        }
        let props_start = total - k;
        for (j, (name, &node)) in names.iter().zip(nodes).enumerate() {
            let p = &self.properties[props_start + j];
            if !matches!(&p.name, PropertyKey::String(n) if n == name)
                || p.property_node != Some(node)
            {
                return Err(format!("the property of synthetic extern {name}"));
            }
        }
        let global_this = self.get_native_type(crate::JSTypeNative::GLOBAL_THIS);
        let map = &crate::js_type::prototype_data(global_this, self).properties;
        let Some((table_position, tail)) = map.properties.tail_entries(k) else {
            return Err("the global this table".into());
        };
        let mut table_entries = Vec::with_capacity(k);
        for (j, (name, p)) in tail.into_iter().enumerate() {
            if name != names[j] || p.0 as usize != props_start + j {
                return Err(format!(
                    "the global this entry of synthetic extern {}",
                    names[j]
                ));
            }
            table_entries.push((name, p));
        }
        let names: IndexSet<JsString> = names.iter().cloned().collect();
        let mut index_entries: [Vec<_>; 2] = [Vec::new(), Vec::new()];
        let mut count = 0;
        for (out, index) in index_entries.iter_mut().zip([
            &self.non_ref_types_indexed_by_property,
            &self.each_ref_type_indexed_by_property,
        ]) {
            debug_assert!(!index.has_base());
            for key in &names {
                let Some(list) = index.overrides().get(key) else {
                    continue;
                };
                for (list_index, &(hash, t)) in list.iter().enumerate() {
                    if t == global_this {
                        out.push((0, key.clone(), list_index, (hash, t)));
                        count += 1;
                    }
                }
            }
        }
        if count != k {
            return Err("the index entries of the synthetic externs".into());
        }
        Ok(SyntheticEntries {
            names,
            global_this,
            props_start: props_start as u32,
            properties: self.properties[props_start..].to_vec(),
            table_position,
            table_entries,
            index_entries,
        })
    }
}

impl JSTypeRegistry {
    /// The names of the global this type's own properties.
    pub fn snapshot_global_this_names(&self) -> IndexSet<JsString> {
        let global_this = self.get_native_type(crate::JSTypeNative::GLOBAL_THIS);
        let mut names = IndexSet::default();
        crate::js_type::prototype_data(global_this, self)
            .properties
            .properties
            .for_each_key(|name| {
                names.insert(name.clone());
            });
        names
    }
}

/// The names the registry was asked about while a lookup log was kept (see
/// `JSTypeRegistry::snapshot_start_lookup_log`): the inputs of a compile that typing reads.
#[derive(Debug, Default, Clone)]
pub struct LookupLog {
    /// `isNonNullableName`: the name-table root of the lookup and the name.
    pub non_nullable: IndexSet<(NodeId, JsString)>,
    /// `isForwardDeclaredType`.
    pub forward_declared: IndexSet<JsString>,
    /// `resolveViaClosureNamespace` while a namespace was registered.
    pub closure_namespace: IndexSet<JsString>,
    /// The type names resolution looks up (see `resolution`).
    pub types: super::resolution::TypeLookups,
}

impl JSTypeRegistry {
    /// Writes the registry's state (see the module comment for what is left out).
    pub fn snapshot_encode(
        &self,
        w: &mut Writer,
        env: &mut dyn SnapshotEnv,
        synthetic: Option<&SyntheticEntries>,
    ) -> SnapshotResult<()> {
        w.synthetic = synthetic.map(SyntheticEntries::norm);
        w.bad_reference = false;
        let result = self.snapshot_encode_fields(w, env);
        w.synthetic = None;
        result?;
        if w.bad_reference {
            return unsupported("a reference to a synthetic extern's property");
        }
        Ok(())
    }

    fn snapshot_encode_fields(
        &self,
        w: &mut Writer,
        env: &mut dyn SnapshotEnv,
    ) -> SnapshotResult<()> {
        let JSTypeRegistry {
            scope_storage: _,
            types,
            properties,
            property_access_annotations,
            resolver,
            builtin_interner,
            empty_template_type_map,
            reporter: _,
            native_types,
            scoped_name_table,
            qualified_type_roots,
            has_this_qualified_type_root,
            closure_namespaces: _,
            name_table_global_root: _,
            non_nullable_type_names: _,
            forward_declared_types: _,
            non_ref_types_indexed_by_property,
            sentinel_object_literal,
            properties_of_supertypes_in_unions,
            dropped_properties_of_unions,
            each_ref_type_indexed_by_property,
            property_registration_epoch,
            prototype_mutation_epoch: _,
            property_mutation_epoch: _,
            snapshot_lookups: _,
            extern_watch: _,
            noted_types: _,
            noted_properties: _,
            extern_changes: _,
            extern_ids: _,
            extern_type_names: _,
            #[cfg(debug_assertions)]
                structural_comparisons: _,
            i_object_index_template_key,
            i_object_element_template_key,
            iterable_value_template,
            iterable_return_template,
            iterator_iterable_value_template,
            iterator_iterable_return_template,
            iterator_like_value_template,
            iterator_like_return_template,
            iterator_value_template,
            iterator_return_template,
            iiterable_result_value_template,
            async_iterable_value_template,
            async_iterable_return_template,
            async_iterator_value_template,
            async_iterator_return_template,
            generator_value_template,
            generator_return_template,
            i_thenable_template_key,
            promise_template_key,
            array_element_template_key,
            readonly_array_element_template_key,
            readonly_map_key_template_key,
            readonly_map_value_template_key,
            map_key_template_key,
            map_value_template_key,
        } = self;
        w.label(|| "registry: empty template map".into());
        match empty_template_type_map {
            None => w.b(false),
            Some(map) => {
                w.b(true);
                write_template_map(w, map);
            }
        }
        w.u(types.len() as u64);
        for (i, t) in types.iter().enumerate() {
            w.label(|| format!("type {i}"));
            w.type_base(i as u32);
            write_type(w, env, t).map_err(|e| SnapshotError(format!("type {i}: {}", e.0)))?;
        }
        let synthetic_props = w.synthetic.as_ref().map_or(0..0, |norm| {
            norm.props_start as usize..(norm.props_start + norm.props_count) as usize
        });
        w.u((properties.len() - synthetic_props.len()) as u64);
        for (i, p) in properties.iter().enumerate() {
            if synthetic_props.contains(&i) {
                continue;
            }
            w.label(|| format!("property {i}"));
            write_property(w, env, p)
                .map_err(|e| SnapshotError(format!("property {i}: {}", e.0)))?;
        }
        w.label(|| "registry: property access annotations".into());
        w.u(property_access_annotations.len() as u64);
        for (name, annotations) in property_access_annotations {
            let PropertyAccessAnnotations {
                visibility,
                constant,
                deprecated,
            } = annotations;
            w.js(name);
            w.b(*visibility);
            w.b(*constant);
            w.b(*deprecated);
        }
        w.label(|| "registry: resolver".into());
        write_resolver(w, resolver);
        w.label(|| "registry: builtin interner".into());
        write_builtin_interner(w, builtin_interner);
        w.label(|| "registry: native types".into());
        w.u(native_types.len() as u64);
        for &t in native_types {
            w.oty(t);
        }
        w.label(|| "registry: scoped name table".into());
        w.u(scoped_name_table.len() as u64);
        for ((root, name), &t) in scoped_name_table {
            env.write_node(w, *root)?;
            w.js(name);
            w.ty(t);
        }
        w.label(|| "registry: qualified type roots".into());
        write_string_set(w, qualified_type_roots);
        w.b(*has_this_qualified_type_root);
        w.label(|| "registry: non-ref types by property".into());
        let left_out_non_ref = write_indexed_by_property(w, non_ref_types_indexed_by_property);
        w.oty(*sentinel_object_literal);
        w.label(|| "registry: union property sets".into());
        write_string_set(w, properties_of_supertypes_in_unions);
        write_string_set(w, dropped_properties_of_unions);
        w.label(|| "registry: ref types by property".into());
        let left_out_ref = write_indexed_by_property(w, each_ref_type_indexed_by_property);
        // Each entry of an index added one to the epoch.
        let left_out = left_out_non_ref + left_out_ref;
        w.u(*property_registration_epoch - left_out);
        w.label(|| "registry: template keys".into());
        for key in [
            i_object_index_template_key,
            i_object_element_template_key,
            iterable_value_template,
            iterable_return_template,
            iterator_iterable_value_template,
            iterator_iterable_return_template,
            iterator_like_value_template,
            iterator_like_return_template,
            iterator_value_template,
            iterator_return_template,
            iiterable_result_value_template,
            async_iterable_value_template,
            async_iterable_return_template,
            async_iterator_value_template,
            async_iterator_return_template,
            generator_value_template,
            generator_return_template,
            i_thenable_template_key,
            promise_template_key,
            array_element_template_key,
            readonly_array_element_template_key,
            readonly_map_key_template_key,
            readonly_map_value_template_key,
            map_key_template_key,
            map_value_template_key,
        ] {
            w.oty(*key);
        }
        Ok(())
    }

    /// Replaces the state `snapshot_encode` writes with the state in `r`.
    /// Rust-only (performance divergence): `headroom` is how many types and properties to make
    /// room for beyond the restored ones, so that the tables are not copied when what follows
    /// the restore adds to them; only capacity changes.
    pub fn snapshot_restore(
        &mut self,
        r: &mut Reader<'_>,
        env: &mut dyn SnapshotEnv,
        ast: &Ast,
        synthetic: Option<&SyntheticEntries>,
        headroom: (usize, usize),
    ) {
        r.prop_shift = synthetic.map(|s| (s.props_start, s.properties.len() as u32));
        // The synthetic properties are put back into the restored table.
        let headroom = (
            headroom.0,
            headroom.1 + synthetic.map_or(0, |s| s.properties.len()),
        );
        self.snapshot_restore_fields(r, env, ast, headroom);
        r.prop_shift = None;
        if let Some(synthetic) = synthetic {
            synthetic.put_back(self);
        }
    }

    fn snapshot_restore_fields(
        &mut self,
        r: &mut Reader<'_>,
        env: &mut dyn SnapshotEnv,
        ast: &Ast,
        headroom: (usize, usize),
    ) {
        self.empty_template_type_map = r.b().then(|| read_template_map(r));
        let len = r.u() as usize;
        let mut types = Vec::with_capacity((len + headroom.0).max(self.types.capacity()));
        for i in 0..len {
            r.type_base(i as u32);
            types.push(read_type(r, env, ast));
        }
        self.types = types;
        let len = r.u() as usize;
        let mut properties = Vec::with_capacity((len + headroom.1).max(self.properties.capacity()));
        for _ in 0..len {
            properties.push(read_property(r, env, ast));
        }
        self.properties = properties;
        let len = r.u() as usize;
        let mut annotations = IndexMap::with_capacity_and_hasher(len, Default::default());
        for _ in 0..len {
            let name = r.js();
            let visibility = r.b();
            let constant = r.b();
            let deprecated = r.b();
            annotations.insert(
                name,
                PropertyAccessAnnotations {
                    visibility,
                    constant,
                    deprecated,
                },
            );
        }
        self.property_access_annotations = annotations;
        self.resolver = read_resolver(r);
        self.builtin_interner = read_builtin_interner(r);
        let len = r.u() as usize;
        self.native_types = (0..len).map(|_| r.oty()).collect();
        let len = r.u() as usize;
        let mut table =
            IndexMap::with_capacity_and_hasher(len + headroom.0 / 4, Default::default());
        for _ in 0..len {
            let root = env.read_node(r);
            let name = r.js();
            table.insert((root, name), r.ty());
        }
        self.scoped_name_table = table;
        self.qualified_type_roots = read_string_set(r, headroom.0 / 8);
        self.has_this_qualified_type_root = r.b();
        self.non_ref_types_indexed_by_property = read_indexed_by_property(r, 0);
        self.sentinel_object_literal = r.oty();
        self.properties_of_supertypes_in_unions = read_string_set(r, 0);
        self.dropped_properties_of_unions = read_string_set(r, 0);
        self.each_ref_type_indexed_by_property = read_indexed_by_property(r, 0);
        self.property_registration_epoch = r.u();
        for key in [
            &mut self.i_object_index_template_key,
            &mut self.i_object_element_template_key,
            &mut self.iterable_value_template,
            &mut self.iterable_return_template,
            &mut self.iterator_iterable_value_template,
            &mut self.iterator_iterable_return_template,
            &mut self.iterator_like_value_template,
            &mut self.iterator_like_return_template,
            &mut self.iterator_value_template,
            &mut self.iterator_return_template,
            &mut self.iiterable_result_value_template,
            &mut self.async_iterable_value_template,
            &mut self.async_iterable_return_template,
            &mut self.async_iterator_value_template,
            &mut self.async_iterator_return_template,
            &mut self.generator_value_template,
            &mut self.generator_return_template,
            &mut self.i_thenable_template_key,
            &mut self.promise_template_key,
            &mut self.array_element_template_key,
            &mut self.readonly_array_element_template_key,
            &mut self.readonly_map_key_template_key,
            &mut self.readonly_map_value_template_key,
            &mut self.map_key_template_key,
            &mut self.map_value_template_key,
        ] {
            *key = r.oty();
        }
    }

    /// Starts recording the names the inputs of a compile are asked about (`LookupLog`).
    pub fn snapshot_start_lookup_log(&mut self) {
        self.snapshot_lookups = Some(Box::new(Mutex::new(LookupLog::default())));
    }

    /// Stops recording and returns the names recorded since `snapshot_start_lookup_log`.
    pub fn snapshot_take_lookup_log(&mut self) -> Option<LookupLog> {
        self.snapshot_lookups
            .take()
            .map(|log| log.into_inner().unwrap())
    }

    /// The names registered as non-nullable for the name-table root `root`.
    pub fn snapshot_non_nullable_names(&self, root: NodeId) -> Option<&IndexSet<JsString>> {
        self.non_nullable_type_names.get(&root)
    }

    /// The roots that have non-nullable names.
    pub fn snapshot_non_nullable_roots(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.non_nullable_type_names.keys().copied()
    }

    /// Whether every registered Closure namespace is a legacy one (`goog.provide`): then
    /// `resolveViaClosureNamespace` finds no type, as with no namespace at all.
    pub fn snapshot_closure_namespaces_are_legacy(&self) -> bool {
        self.closure_namespaces
            .values()
            .all(ClosureNamespace::is_legacy)
    }

    /// The root of the global name table (made with the registry).
    pub fn snapshot_name_table_global_root(&self) -> NodeId {
        self.name_table_global_root
    }

    /// Whether the registry's forward-declared type set may contain any entry.
    pub fn snapshot_has_forward_declared_types(&self) -> bool {
        !self.forward_declared_types.is_empty()
    }

    /// A digest of the registry fields `snapshot_encode` leaves out, to check that typing did not
    /// change them.
    pub fn snapshot_input_digest(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (name, namespace) in &self.closure_namespaces {
            out.push(format!(
                "namespace {name} {} {:?} {:?}",
                namespace.is_legacy(),
                namespace.definition_node(),
                namespace.type_()
            ));
        }
        for (root, names) in &self.non_nullable_type_names {
            for name in names {
                out.push(format!("non-nullable {root:?} {name}"));
            }
        }
        out.push(format!("global root {:?}", self.name_table_global_root));
        out
    }

    /// Rust-only: records a lookup while a log is kept.
    #[inline]
    pub(crate) fn note_lookup(&self, record: impl FnOnce(&mut LookupLog)) {
        if let Some(log) = &self.snapshot_lookups {
            record(&mut log.lock().unwrap());
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Zero-allocation structural verification against an encoded snapshot (`typed_externs::check`).

enum RawString<'a> {
    Ascii(&'a [u8]),
    Units(Vec<u16>),
}

impl RawString<'_> {
    #[inline]
    fn eq_js(&self, s: &JsString) -> bool {
        let units = s.as_units();
        match self {
            RawString::Ascii(bytes) => {
                units.len() == bytes.len()
                    && units.iter().zip(*bytes).all(|(&u, &b)| u == u16::from(b))
            }
            RawString::Units(expected) => units == expected.as_slice(),
        }
    }

    #[inline]
    fn fill_units(&self, buf: &mut Vec<u16>) {
        buf.clear();
        match self {
            RawString::Ascii(bytes) => buf.extend(bytes.iter().map(|&b| u16::from(b))),
            RawString::Units(units) => buf.extend_from_slice(units),
        }
    }

    fn to_js_unpooled(&self) -> JsString {
        match self {
            RawString::Ascii(bytes) => JsString::from_latin1(bytes),
            RawString::Units(units) => JsString::from_slice(units),
        }
    }
}

#[inline]
pub fn read_varint(bytes: &[u8], pos: &mut usize) -> Option<u64> {
    let byte = *bytes.get(*pos)?;
    *pos += 1;
    if byte < 0x80 {
        return Some(u64::from(byte));
    }
    read_varint_slow(bytes, pos, byte)
}

#[cold]
#[inline(never)]
fn read_varint_slow(bytes: &[u8], pos: &mut usize, first: u8) -> Option<u64> {
    let mut v = u64::from(first & 0x7f);
    let mut shift = 7u32;
    loop {
        let byte = *bytes.get(*pos)?;
        *pos += 1;
        if shift >= 64 {
            return None;
        }
        v |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(v);
        }
        shift += 7;
    }
}

/// Skips past the `strings` and `rust_strings` header tables of a snapshot without allocating or
/// interning any strings, returning the byte offset of the body.
pub fn skip_string_tables(bytes: &[u8]) -> Option<usize> {
    let mut pos = 0usize;
    let count = read_varint(bytes, &mut pos)? as usize;
    for _ in 0..count {
        let len = read_varint(bytes, &mut pos)? as usize;
        if len == 0 {
            read_varint(bytes, &mut pos)?;
            read_varint(bytes, &mut pos)?;
            continue;
        }
        let (slen, ascii) = ((len - 1) >> 2, (len - 1) & 1 != 0);
        if ascii {
            pos = pos.checked_add(slen)?;
            if pos > bytes.len() {
                return None;
            }
        } else {
            for _ in 0..slen {
                read_varint(bytes, &mut pos)?;
            }
        }
    }
    let count = read_varint(bytes, &mut pos)? as usize;
    for _ in 0..count {
        let len = read_varint(bytes, &mut pos)? as usize;
        pos = pos.checked_add(len)?;
        if pos > bytes.len() {
            return None;
        }
    }
    Some(pos)
}

/// Lightweight reader for string-set sections (`non_nullable`, `queried`) that borrows ASCII
/// slices directly out of the snapshot bytes without interning or allocating `JsString`s.
pub struct RawStringTable<'a> {
    bytes: &'a [u8],
    pos: usize,
    strings: Vec<RawString<'a>>,
}

impl<'a> RawStringTable<'a> {
    pub fn parse(bytes: &'a [u8]) -> Option<Self> {
        let mut pos = 0usize;
        let count = read_varint(bytes, &mut pos)? as usize;
        let mut strings = Vec::with_capacity(count);
        for _ in 0..count {
            let len = read_varint(bytes, &mut pos)? as usize;
            if len == 0 {
                return None;
            }
            let (slen, ascii) = ((len - 1) >> 2, (len - 1) & 1 != 0);
            if ascii {
                let end = pos.checked_add(slen)?;
                let slice = bytes.get(pos..end)?;
                pos = end;
                strings.push(RawString::Ascii(slice));
            } else {
                let mut units = Vec::with_capacity(slen);
                for _ in 0..slen {
                    units.push(read_varint(bytes, &mut pos)? as u16);
                }
                strings.push(RawString::Units(units));
            }
        }
        let rcount = read_varint(bytes, &mut pos)? as usize;
        for _ in 0..rcount {
            let len = read_varint(bytes, &mut pos)? as usize;
            pos = pos.checked_add(len)?;
            if pos > bytes.len() {
                return None;
            }
        }
        Some(Self {
            bytes,
            pos,
            strings,
        })
    }

    #[inline]
    pub fn u(&mut self) -> Option<u64> {
        read_varint(self.bytes, &mut self.pos)
    }

    #[inline]
    pub fn next_units<'b>(
        &mut self,
        buf: &'b mut Vec<u16>,
    ) -> Option<closure_rhino::js_string::UnitsKey<'b>> {
        let idx = self.u()? as usize;
        self.strings.get(idx)?.fill_units(buf);
        Some(closure_rhino::js_string::UnitsKey::new(buf.as_slice()))
    }

    #[inline]
    pub fn next_js_unpooled(&mut self) -> Option<JsString> {
        let idx = self.u()? as usize;
        Some(self.strings.get(idx)?.to_js_unpooled())
    }
}

/// Compiler-side verifier companion to `SnapshotEnv`.
pub trait VerifyEnv {
    fn check_node(&mut self, v: &mut Verifier<'_>, n: NodeId) -> bool;
    fn check_jsdoc(&mut self, v: &mut Verifier<'_>, doc: &Arc<JSDocInfo>) -> bool;
    fn check_scope(&mut self, v: &mut Verifier<'_>, scope: &Arc<dyn StaticTypedScope>) -> bool;
    fn check_validator(&mut self, v: &mut Verifier<'_>, validator: &TypeValidator) -> bool;
}

/// Streams through a snapshot produced by `Writer::bytes` and verifies that a live state would
/// encode to the exact same bytes (including string pool flags and `Arc` pointer-sharing graph)
/// without allocating a `Writer`, label strings, or temporary `JsString`s.
pub struct Verifier<'a> {
    bytes: &'a [u8],
    pos: usize,
    strings: Vec<RawString<'a>>,
    expected_pooled: Vec<bool>,
    actual_pooled: Vec<bool>,
    rust_strings: Vec<&'a str>,
    shared: [Vec<usize>; SHARED_KINDS],
    template_maps: Vec<Arc<TemplateTypeMap>>,
    last_type: u32,
    last_prop: u32,
    synthetic: Option<SyntheticNorm>,
}

impl<'a> Verifier<'a> {
    pub fn new(bytes: &'a [u8]) -> Option<Self> {
        let mut pos = 0usize;
        let count = read_varint(bytes, &mut pos)? as usize;
        let mut strings = Vec::with_capacity(count);
        let mut expected_pooled = Vec::with_capacity(count);
        for _ in 0..count {
            let len = read_varint(bytes, &mut pos)? as usize;
            if len == 0 {
                // Node-referenced strings are only used in post-state, never pre-state.
                return None;
            }
            let (slen, pooled, ascii) = ((len - 1) >> 2, (len - 1) & 2 != 0, (len - 1) & 1 != 0);
            expected_pooled.push(pooled);
            if ascii {
                let end = pos.checked_add(slen)?;
                let slice = bytes.get(pos..end)?;
                pos = end;
                strings.push(RawString::Ascii(slice));
            } else {
                let mut units = Vec::with_capacity(slen);
                for _ in 0..slen {
                    units.push(read_varint(bytes, &mut pos)? as u16);
                }
                strings.push(RawString::Units(units));
            }
        }
        let rcount = read_varint(bytes, &mut pos)? as usize;
        let mut rust_strings = Vec::with_capacity(rcount);
        for _ in 0..rcount {
            let len = read_varint(bytes, &mut pos)? as usize;
            let end = pos.checked_add(len)?;
            let s = std::str::from_utf8(bytes.get(pos..end)?).ok()?;
            pos = end;
            rust_strings.push(s);
        }
        let actual_pooled = vec![false; count];
        Some(Self {
            bytes,
            pos,
            strings,
            expected_pooled,
            actual_pooled,
            rust_strings,
            template_maps: Vec::new(),
            shared: std::array::from_fn(|_| Vec::new()),
            last_type: 0,
            last_prop: 0,
            synthetic: None,
        })
    }

    pub fn finish(&self) -> bool {
        self.pos == self.bytes.len() && self.actual_pooled == self.expected_pooled
    }

    #[inline]
    pub fn u(&mut self) -> Option<u64> {
        read_varint(self.bytes, &mut self.pos)
    }

    #[inline]
    pub fn i(&mut self) -> Option<i64> {
        let v = self.u()?;
        Some(((v >> 1) as i64) ^ -((v & 1) as i64))
    }

    #[inline]
    pub fn b(&mut self) -> Option<bool> {
        let v = *self.bytes.get(self.pos)?;
        self.pos += 1;
        Some(v != 0)
    }

    #[inline]
    pub fn check_u(&mut self, expected: u64) -> bool {
        self.u() == Some(expected)
    }

    #[inline]
    pub fn check_i(&mut self, expected: i64) -> bool {
        self.i() == Some(expected)
    }

    #[inline]
    pub fn check_b(&mut self, expected: bool) -> bool {
        self.b() == Some(expected)
    }

    #[inline]
    pub fn check_flags(&mut self, flags: &[bool]) -> bool {
        let mut v = 0u64;
        for (i, &flag) in flags.iter().enumerate() {
            v |= u64::from(flag) << i;
        }
        self.check_u(v)
    }

    #[inline]
    pub fn type_base(&mut self, t: u32) {
        self.last_type = t;
    }

    #[inline]
    pub fn check_ty(&mut self, t: TypeId) -> bool {
        let Some(delta) = self.i() else {
            return false;
        };
        let actual = (i64::from(self.last_type) + delta) as u32;
        self.last_type = actual;
        actual == t.0
    }

    #[inline]
    pub fn check_oty(&mut self, t: Option<TypeId>) -> bool {
        match t {
            None => self.check_u(0),
            Some(t) => {
                let Some(v) = self.u() else {
                    return false;
                };
                if v == 0 {
                    return false;
                }
                let v = v - 1;
                let delta = ((v >> 1) as i64) ^ -((v & 1) as i64);
                let actual = (i64::from(self.last_type) + delta) as u32;
                self.last_type = actual;
                actual == t.0
            }
        }
    }

    pub fn check_tys(&mut self, types: &[TypeId]) -> bool {
        if !self.check_u(types.len() as u64) {
            return false;
        }
        types.iter().all(|&t| self.check_ty(t))
    }

    #[inline]
    pub fn check_js(&mut self, s: &JsString) -> bool {
        let Some(idx) = self.u().map(|v| v as usize) else {
            return false;
        };
        let Some(raw) = self.strings.get(idx) else {
            return false;
        };
        if !raw.eq_js(s) {
            return false;
        }
        self.actual_pooled[idx] |= RhinoStringPool::is_pool_entry(s);
        true
    }

    #[inline]
    pub fn check_opt_js(&mut self, s: Option<&JsString>) -> bool {
        match s {
            None => self.check_u(0),
            Some(s) => {
                let Some(code) = self.u().map(|v| v as usize) else {
                    return false;
                };
                if code == 0 {
                    return false;
                }
                let idx = code - 1;
                let Some(raw) = self.strings.get(idx) else {
                    return false;
                };
                if !raw.eq_js(s) {
                    return false;
                }
                self.actual_pooled[idx] |= RhinoStringPool::is_pool_entry(s);
                true
            }
        }
    }

    #[inline]
    pub fn check_rs(&mut self, s: &str) -> bool {
        let Some(idx) = self.u().map(|v| v as usize) else {
            return false;
        };
        self.rust_strings.get(idx) == Some(&s)
    }

    #[inline]
    fn check_prop(&mut self, p: PropertyId) -> bool {
        let mut id = p.0;
        if let Some(norm) = &self.synthetic
            && id >= norm.props_start
        {
            if id < norm.props_start + norm.props_count {
                return false;
            }
            id -= norm.props_count;
        }
        let Some(delta) = self.i() else {
            return false;
        };
        let actual = (i64::from(self.last_prop) + delta) as u32;
        self.last_prop = actual;
        actual == id
    }

    #[inline]
    fn is_synthetic_prop(&self, p: PropertyId) -> bool {
        self.synthetic
            .as_ref()
            .is_some_and(|norm| norm.is_synthetic_prop(p))
    }

    fn check_shared_begin(&mut self, kind: Shared, ptr: usize) -> Option<bool> {
        let code = self.u()? as usize;
        let table = &self.shared[kind as usize];
        if code == 0 {
            if table.contains(&ptr) {
                return None;
            }
            Some(true)
        } else if table.get(code - 1) == Some(&ptr) {
            Some(false)
        } else {
            None
        }
    }

    fn shared_end(&mut self, kind: Shared, ptr: usize) {
        self.shared[kind as usize].push(ptr);
    }

    fn bump_unshared_key_cache(&mut self) {
        self.shared[Shared::KeyCache as usize].push(0);
    }
}

fn verify_opt_node(v: &mut Verifier<'_>, env: &mut dyn VerifyEnv, n: Option<NodeId>) -> bool {
    match n {
        None => v.check_b(false),
        Some(n) => v.check_b(true) && env.check_node(v, n),
    }
}

fn verify_template_map(v: &mut Verifier<'_>, map: &Arc<TemplateTypeMap>) -> bool {
    let Some(is_new) = v.check_shared_begin(Shared::TemplateMap, ptr(map)) else {
        return false;
    };
    if is_new {
        let TemplateTypeMap {
            template_keys,
            template_values,
            resolved_template_values,
            sub_map_starts,
        } = &**map;
        let same_keys = match v.u() {
            None => false,
            Some(0) => v.check_tys(template_keys),
            Some(index) => v
                .template_maps
                .get(index as usize - 1)
                .is_some_and(|earlier| earlier.template_keys == *template_keys),
        };
        let resolved_differ = resolved_template_values != template_values;
        if !same_keys
            || !v.check_tys(template_values)
            || !v.check_b(!resolved_differ)
            || (resolved_differ && !v.check_tys(resolved_template_values))
            || !v.check_u(sub_map_starts.len() as u64)
            || !sub_map_starts.iter().all(|&start| v.check_b(start))
        {
            return false;
        }
        v.template_maps.push(map.clone());
        v.shared_end(Shared::TemplateMap, ptr(map));
    }
    true
}

fn verify_scope_arc(
    v: &mut Verifier<'_>,
    env: &mut dyn VerifyEnv,
    scope: &Arc<dyn StaticTypedScope>,
) -> bool {
    let Some(is_new) = v.check_shared_begin(Shared::Scope, ptr(scope)) else {
        return false;
    };
    if is_new {
        if let Some((delegate, types)) = scope.snapshot_template_scope() {
            if !v.check_b(true)
                || !verify_scope_arc(v, env, delegate)
                || !v.check_u(types.len() as u64)
            {
                return false;
            }
            for (name, &t) in types {
                if !v.check_js(name) || !v.check_ty(t) {
                    return false;
                }
            }
        } else if !v.check_b(false) || !env.check_scope(v, scope) {
            return false;
        }
        v.shared_end(Shared::Scope, ptr(scope));
    }
    true
}

fn verify_validator_arc(
    v: &mut Verifier<'_>,
    env: &mut dyn VerifyEnv,
    validator: &TypeValidator,
) -> bool {
    let Some(is_new) = v.check_shared_begin(Shared::Validator, ptr(validator)) else {
        return false;
    };
    if is_new {
        if !env.check_validator(v, validator) {
            return false;
        }
        v.shared_end(Shared::Validator, ptr(validator));
    }
    true
}

fn verify_object(v: &mut Verifier<'_>, env: &mut dyn VerifyEnv, o: &ObjectTypeData) -> bool {
    let ObjectTypeData {
        visited,
        doc_info,
        unknown,
    } = o;
    if !v.check_flags(&[*visited, doc_info.is_some(), *unknown]) {
        return false;
    }
    if let Some(doc) = doc_info
        && !env.check_jsdoc(v, doc)
    {
        return false;
    }
    true
}

fn verify_property_map(v: &mut Verifier<'_>, m: &PropertyMap) -> bool {
    let PropertyMap {
        parent_source,
        properties,
        known_symbols,
        key_counter,
        cache,
        immutable_empty,
    } = m;
    if !v.check_oty(*parent_source) {
        return false;
    }
    let static_cache = *immutable_empty;
    let mut synthetic = 0usize;
    if !properties.is_empty()
        && let Some(norm) = v.synthetic.as_ref()
    {
        properties.for_each_entry(|_, p| {
            if norm.is_synthetic_prop(p) {
                synthetic += 1;
            }
        });
    }
    let kept_len = properties.len() - synthetic;
    let table_mode: u64 = match kept_len {
        0 => 0,
        1 => 1,
        _ => 2,
    };
    if !v.check_u(
        table_mode
            | u64::from(known_symbols.is_some()) << 2
            | u64::from(static_cache) << 3
            | u64::from(*immutable_empty) << 4,
    ) {
        return false;
    }
    if table_mode == 1 {
        let mut ok = true;
        properties.for_each_entry(|name, p| {
            if ok && !v.is_synthetic_prop(p) {
                ok = v.check_js(name) && v.check_prop(p);
            }
        });
        if !ok {
            return false;
        }
    } else if table_mode == 2 {
        let Some(table_ptr) = properties.shared_ptr() else {
            return false;
        };
        let Some(is_new) = v.check_shared_begin(Shared::PropertyTable, table_ptr) else {
            return false;
        };
        if is_new {
            if !v.check_u(kept_len as u64) {
                return false;
            }
            let mut ok = true;
            properties.for_each_entry(|name, p| {
                if ok && !v.is_synthetic_prop(p) {
                    ok = v.check_js(name) && v.check_prop(p);
                }
            });
            if !ok {
                return false;
            }
            v.shared_end(Shared::PropertyTable, table_ptr);
        }
    }
    if let Some(symbols) = known_symbols {
        let Some(is_new) = v.check_shared_begin(Shared::KnownSymbols, ptr(symbols)) else {
            return false;
        };
        if is_new {
            if !v.check_u(symbols.len() as u64) {
                return false;
            }
            for &(t, p) in symbols.iter() {
                if !v.check_ty(t) || !v.check_prop(p) {
                    return false;
                }
            }
            v.shared_end(Shared::KnownSymbols, ptr(symbols));
        }
    }
    if !static_cache {
        if let Some(cache) = cache.get() {
            let Some(is_new) = v.check_shared_begin(Shared::KeyCache, ptr(cache)) else {
                return false;
            };
            if is_new {
                let guard = cache.lock().unwrap();
                let KeyCache {
                    counter,
                    string_keys,
                    symbol_keys,
                } = &*guard;
                if !v.check_i(i64::from(*counter) - synthetic as i64)
                    || !v.check_flags(&[string_keys.is_some(), symbol_keys.is_some()])
                {
                    return false;
                }
                if let Some(keys) = string_keys {
                    let Some(knew) = v.check_shared_begin(Shared::KeySet, ptr(keys)) else {
                        return false;
                    };
                    if knew {
                        if !v.check_u(keys.len() as u64) || !keys.iter().all(|k| v.check_js(k)) {
                            return false;
                        }
                        v.shared_end(Shared::KeySet, ptr(keys));
                    }
                }
                if let Some(keys) = symbol_keys {
                    let Some(knew) = v.check_shared_begin(Shared::SymbolKeys, ptr(keys)) else {
                        return false;
                    };
                    if knew {
                        if !v.check_tys(keys) {
                            return false;
                        }
                        v.shared_end(Shared::SymbolKeys, ptr(keys));
                    }
                }
                drop(guard);
                v.shared_end(Shared::KeyCache, ptr(cache));
            }
        } else {
            if !v.check_u(0)
                || !v.check_i(i64::from(*key_counter) - synthetic as i64)
                || !v.check_flags(&[false, false])
            {
                return false;
            }
            v.bump_unshared_key_cache();
        }
    }
    true
}

fn verify_prototype(
    v: &mut Verifier<'_>,
    env: &mut dyn VerifyEnv,
    p: &PrototypeObjectTypeData,
) -> bool {
    let PrototypeObjectTypeData {
        object,
        class_name,
        template_param_count,
        properties,
        native_type,
        anonymous_type,
        implicit_prototype_fallback,
        owner_function,
        pretty_print,
    } = p;
    verify_object(v, env, object)
        && v.check_opt_js(class_name.as_ref())
        && v.check_u(*template_param_count as u64)
        && verify_property_map(v, properties)
        && v.check_flags(&[*native_type, *anonymous_type, *pretty_print])
        && v.check_oty(*implicit_prototype_fallback)
        && v.check_oty(*owner_function)
}

fn verify_proxy(v: &mut Verifier<'_>, env: &mut dyn VerifyEnv, p: &ProxyObjectTypeData) -> bool {
    let ProxyObjectTypeData {
        object,
        referenced_type,
        referenced_obj_type,
    } = p;
    verify_object(v, env, object)
        && v.check_ty(*referenced_type)
        && v.check_oty(*referenced_obj_type)
}

fn verify_function(v: &mut Verifier<'_>, env: &mut dyn VerifyEnv, f: &FunctionTypeData) -> bool {
    let FunctionTypeData {
        prototype,
        constructor_ambiguity,
        call,
        prototype_slot,
        kind,
        prop_access,
        type_of_this,
        source,
        goog_module_id,
        is_structural_interface,
        is_abstract,
        implemented_interfaces,
        extended_interfaces,
        closure_primitive,
        canonical_representation,
    } = f;
    if !verify_prototype(v, env, prototype) {
        return false;
    }
    let ambiguity: u64 = match constructor_ambiguity {
        ConstructorAmbiguity::UNKNOWN => 0,
        ConstructorAmbiguity::IS_AMBIGUOUS_CONSTRUCTOR => 1,
        ConstructorAmbiguity::IS_UNAMBIGUOUS_CONSTRUCTOR => 2,
    };
    let kind: u64 = match kind {
        Kind::ORDINARY => 0,
        Kind::CONSTRUCTOR => 1,
        Kind::INTERFACE => 2,
        Kind::NONE => 3,
    };
    let access: u64 = match prop_access {
        None => 0,
        Some(PropAccess::ANY) => 1,
        Some(PropAccess::ANY_EXPLICIT) => 2,
        Some(PropAccess::STRUCT) => 3,
        Some(PropAccess::DICT) => 4,
    };
    let primitive: u64 = match closure_primitive {
        None => 0,
        Some(ClosurePrimitive::ASSERTS_FAIL) => 1,
        Some(ClosurePrimitive::ASSERTS_MATCHES_RETURN) => 2,
        Some(ClosurePrimitive::ASSERTS_TRUTHY) => 3,
    };
    let packed = ambiguity
        | kind << 2
        | access << 4
        | primitive << 7
        | u64::from(*is_structural_interface) << 9
        | u64::from(*is_abstract) << 10
        | u64::from(prototype_slot.is_some()) << 11
        | u64::from(source.is_some()) << 12
        | u64::from(!implemented_interfaces.is_empty()) << 13
        | u64::from(!extended_interfaces.is_empty()) << 14;
    if !v.check_u(packed) || !v.check_oty(*call) {
        return false;
    }
    if let Some(slot) = prototype_slot
        && !v.check_prop(*slot)
    {
        return false;
    }
    if !v.check_oty(*type_of_this) {
        return false;
    }
    if let Some(source) = source
        && !env.check_node(v, *source)
    {
        return false;
    }
    if !v.check_opt_js(goog_module_id.as_ref()) {
        return false;
    }
    if !implemented_interfaces.is_empty() && !v.check_tys(implemented_interfaces) {
        return false;
    }
    if !extended_interfaces.is_empty() && !v.check_tys(extended_interfaces) {
        return false;
    }
    v.check_oty(*canonical_representation)
}

fn verify_property_key(v: &mut Verifier<'_>, key: &PropertyKey) -> bool {
    match key {
        PropertyKey::String(s) => v.check_u(0) && v.check_js(s),
        PropertyKey::Symbol(t) => v.check_u(1) && v.check_ty(*t),
    }
}

fn verify_named(v: &mut Verifier<'_>, env: &mut dyn VerifyEnv, n: &NamedTypeData) -> bool {
    let NamedTypeData {
        proxy,
        reference,
        source_name,
        lineno,
        charno,
        resolution_kind,
        resolution_scope,
        validator,
        property_continuations,
        template_types,
        restrict_by_null,
    } = n;
    let res_kind = match resolution_kind {
        ResolutionKind::NONE => 0,
        ResolutionKind::TYPE_NAME => 1,
        ResolutionKind::TYPEOF => 2,
    };
    if !verify_proxy(v, env, proxy)
        || !v.check_js(reference)
        || !v.check_rs(source_name)
        || !v.check_i(i64::from(*lineno))
        || !v.check_i(i64::from(*charno))
        || !v.check_u(res_kind)
    {
        return false;
    }
    match resolution_scope {
        None => {
            if !v.check_b(false) {
                return false;
            }
        }
        Some(scope) => {
            if !v.check_b(true) || !verify_scope_arc(v, env, scope) {
                return false;
            }
        }
    }
    match validator {
        None => {
            if !v.check_b(false) {
                return false;
            }
        }
        Some(validator) => {
            if !v.check_b(true) || !verify_validator_arc(v, env, validator) {
                return false;
            }
        }
    }
    match property_continuations {
        None => {
            if !v.check_b(false) {
                return false;
            }
        }
        Some(continuations) => {
            if !v.check_b(true) || !v.check_u(continuations.len() as u64) {
                return false;
            }
            for c in continuations {
                let PropertyContinuation {
                    property_name,
                    type_,
                    inferred,
                    property_node,
                } = c;
                if !verify_property_key(v, property_name)
                    || !v.check_ty(*type_)
                    || !v.check_b(*inferred)
                    || !verify_opt_node(v, env, *property_node)
                {
                    return false;
                }
            }
        }
    }
    v.check_tys(template_types) && v.check_b(*restrict_by_null)
}

fn verify_replacer(v: &mut Verifier<'_>, t: &TemplateTypeReplacer) -> bool {
    let TemplateTypeReplacer {
        bindings,
        visit_properties,
        use_unknown_for_missing_keys,
        use_unknown_for_missing_values,
        has_made_replacement,
        key_type,
        own_sub_map_boundary,
        seen_types,
        visited_object_types,
    } = t;
    if !verify_template_map(v, bindings)
        || !v.check_b(*visit_properties)
        || !v.check_b(*use_unknown_for_missing_keys)
        || !v.check_b(*use_unknown_for_missing_values)
        || !v.check_b(*has_made_replacement)
        || !v.check_oty(*key_type)
        || !v.check_i(i64::from(*own_sub_map_boundary))
    {
        return false;
    }
    if !seen_types.is_initialized() {
        if !v.check_b(false) {
            return false;
        }
    } else if !v.check_b(true)
        || !v.check_u(seen_types.len() as u64)
        || !seen_types.iter().all(|t| v.check_ty(t))
    {
        return false;
    }
    match visited_object_types {
        None => v.check_b(false),
        Some(visited) => {
            v.check_b(true)
                && v.check_u(visited.len() as u64)
                && visited
                    .iter()
                    .all(|(&k, &val)| v.check_ty(k) && v.check_ty(val))
        }
    }
}

fn verify_value_type(val: &ValueTypeData) -> bool {
    let ValueTypeData = val;
    true
}

fn verify_kind(v: &mut Verifier<'_>, env: &mut dyn VerifyEnv, kind: &JSTypeKind) -> bool {
    match kind {
        JSTypeKind::All(d) => {
            let AllTypeData = d;
            true
        }
        JSTypeKind::Arrow(d) => {
            let ArrowTypeData {
                parameter_list,
                return_type,
                return_type_inferred,
            } = d;
            if !v.check_u(parameter_list.len() as u64) {
                return false;
            }
            for p in parameter_list.iter() {
                if !v.check_ty(p.get_jstype())
                    || !v.check_b(p.is_optional())
                    || !v.check_b(p.is_variadic())
                {
                    return false;
                }
            }
            v.check_ty(*return_type) && v.check_b(*return_type_inferred)
        }
        JSTypeKind::Boolean(d) => {
            let BooleanTypeData { value } = d;
            verify_value_type(value)
        }
        JSTypeKind::BigInt(d) => {
            let BigIntTypeData { value } = d;
            verify_value_type(value)
        }
        JSTypeKind::Enum(d) => {
            let EnumTypeData {
                prototype,
                element_type,
                elements,
                source,
                goog_module_id,
            } = &**d;
            verify_prototype(v, env, prototype)
                && v.check_oty(*element_type)
                && v.check_u(elements.len() as u64)
                && elements.iter().all(|e| v.check_js(e))
                && verify_opt_node(v, env, *source)
                && v.check_opt_js(goog_module_id.as_ref())
        }
        JSTypeKind::EnumElement(d) => {
            let EnumElementTypeData {
                object,
                primitive_type,
                primitive_object_type,
                name,
                enum_type,
            } = d;
            verify_object(v, env, object)
                && v.check_ty(*primitive_type)
                && v.check_oty(*primitive_object_type)
                && v.check_opt_js(name.as_ref())
                && v.check_ty(*enum_type)
        }
        JSTypeKind::Function(d) => verify_function(v, env, d),
        JSTypeKind::InstanceObject(d) => {
            let InstanceObjectTypeData {
                prototype,
                constructor,
            } = d;
            verify_prototype(v, env, prototype) && v.check_ty(*constructor)
        }
        JSTypeKind::Named(d) => verify_named(v, env, d),
        JSTypeKind::No(d) => {
            let NoTypeData { no_object } = &**d;
            let NoObjectTypeData { function } = no_object;
            verify_function(v, env, function)
        }
        JSTypeKind::NoObject(d) => {
            let NoObjectTypeData { function } = &**d;
            verify_function(v, env, function)
        }
        JSTypeKind::NoResolved(d) => {
            let NoResolvedTypeData {
                object,
                reference_name,
                template_types,
            } = d;
            verify_object(v, env, object)
                && v.check_js(reference_name)
                && match template_types {
                    None => v.check_b(false),
                    Some(types) => v.check_b(true) && v.check_tys(types),
                }
        }
        JSTypeKind::Null(d) => {
            let NullTypeData { value } = d;
            verify_value_type(value)
        }
        JSTypeKind::Number(d) => {
            let NumberTypeData { value } = d;
            verify_value_type(value)
        }
        JSTypeKind::PrototypeObject(d) => verify_prototype(v, env, d),
        JSTypeKind::ProxyObject(d) => verify_proxy(v, env, d),
        JSTypeKind::Record(d) => {
            let RecordTypeData {
                prototype,
                declared,
                is_frozen,
            } = d;
            verify_prototype(v, env, prototype) && v.check_b(*declared) && v.check_b(*is_frozen)
        }
        JSTypeKind::String(d) => {
            let StringTypeData { value } = d;
            verify_value_type(value)
        }
        JSTypeKind::Symbol(d) => {
            let SymbolTypeData { value } = d;
            verify_value_type(value)
        }
        JSTypeKind::KnownSymbol(d) => {
            let KnownSymbolTypeData { symbol, name } = d;
            let SymbolTypeData { value } = symbol;
            verify_value_type(value) && v.check_js(name)
        }
        JSTypeKind::Template(d) => {
            let TemplateTypeData {
                proxy,
                name,
                bound,
                type_transformation,
            } = d;
            verify_proxy(v, env, proxy)
                && v.check_js(name)
                && v.check_ty(*bound)
                && verify_opt_node(v, env, *type_transformation)
        }
        JSTypeKind::Templatized(d) => {
            let TemplatizedTypeData {
                proxy,
                template_types,
                is_specialized_only_with_unknown,
                replacer,
            } = &**d;
            verify_proxy(v, env, proxy)
                && v.check_tys(template_types)
                && v.check_b(*is_specialized_only_with_unknown)
                && verify_replacer(v, replacer)
        }
        JSTypeKind::Union(d) => {
            let UnionTypeData {
                alternates,
                alternates_resolved_before_build,
                resolved_alternates_at_last_build,
            } = d;
            match alternates {
                UnionAlternates::Inline(buf, len) => {
                    if !v.check_u(u64::from(*len)) {
                        return false;
                    }
                    if !buf[..usize::from(*len)].iter().all(|&alt| v.check_ty(alt)) {
                        return false;
                    }
                }
                UnionAlternates::Heap(arc) => {
                    if !v.check_u(0) {
                        return false;
                    }
                    let Some(is_new) = v.check_shared_begin(Shared::Alternates, ptr(arc)) else {
                        return false;
                    };
                    if is_new {
                        if !v.check_tys(arc) {
                            return false;
                        }
                        v.shared_end(Shared::Alternates, ptr(arc));
                    }
                }
            }
            v.check_b(*alternates_resolved_before_build)
                && v.check_i(i64::from(*resolved_alternates_at_last_build))
        }
        JSTypeKind::Unknown(d) => {
            let UnknownTypeData { object, is_checked } = d;
            verify_object(v, env, object) && v.check_b(*is_checked)
        }
        JSTypeKind::Void(d) => {
            let VoidTypeData { value } = d;
            verify_value_type(value)
        }
        JSTypeKind::UnitTesting(_) => false,
    }
}

fn verify_type(v: &mut Verifier<'_>, env: &mut dyn VerifyEnv, d: &JSTypeData) -> bool {
    let JSTypeData {
        resolve_result,
        template_type_map,
        loosen_typechecking_due_to_forward_referenced_supertype,
        hash_code_in_progress,
        in_templated_check_visit,
        template_check_result,
        unknown_state,
        kind,
    } = d;
    debug_assert_eq!(*unknown_state, JSTypeData::initial_unknown_state(kind));
    let check: u64 = u64::from(template_check_result.load(std::sync::atomic::Ordering::Relaxed));
    let packed = kind_code(kind)
        | u64::from(*loosen_typechecking_due_to_forward_referenced_supertype) << 5
        | u64::from(hash_code_in_progress.load(std::sync::atomic::Ordering::Relaxed)) << 6
        | u64::from(in_templated_check_visit.load(std::sync::atomic::Ordering::Relaxed)) << 7
        | check << 8;
    v.check_u(packed)
        && v.check_oty(*resolve_result)
        && verify_template_map(v, template_type_map)
        && verify_kind(v, env, kind)
}

fn verify_property(v: &mut Verifier<'_>, env: &mut dyn VerifyEnv, p: &PropertyData) -> bool {
    let PropertyData {
        name,
        type_,
        inferred,
        property_node,
        doc_info,
    } = p;
    if !v.check_flags(&[
        matches!(name, PropertyKey::Symbol(_)),
        *inferred,
        property_node.is_some(),
        doc_info.is_some(),
    ]) {
        return false;
    }
    let key_ok = match name {
        PropertyKey::String(s) => v.check_js(s),
        PropertyKey::Symbol(t) => v.check_ty(*t),
    };
    if !key_ok || !v.check_ty(*type_) {
        return false;
    }
    if let Some(n) = property_node
        && !env.check_node(v, *n)
    {
        return false;
    }
    if let Some(doc) = doc_info
        && !env.check_jsdoc(v, doc)
    {
        return false;
    }
    true
}

fn verify_string_set(v: &mut Verifier<'_>, set: &IndexSet<JsString>) -> bool {
    v.check_u(set.len() as u64) && set.iter().all(|s| v.check_js(s))
}

fn verify_indexed_by_property(v: &mut Verifier<'_>, map: &PropertyTypeIndex) -> Option<u64> {
    let blob_len = v.u()? as usize;
    let end = v.pos.checked_add(blob_len)?;
    let blob = v.bytes.get(v.pos..end)?;
    v.pos = end;
    let expected = StaticPropertyIndexRef::parse(blob)?;
    let mut idx = 0usize;
    let mut total_left_out = 0u64;
    let mut ok = true;
    let mut filtered_buf: Vec<(i32, TypeId)> = Vec::new();
    map.for_each_sorted(|key, entries| {
        if !ok {
            return;
        }
        let slice: &[(i32, TypeId)] = match &v.synthetic {
            Some(norm) => {
                filtered_buf.clear();
                for &entry in entries {
                    if !norm.is_synthetic_entry(key, entry.1) {
                        filtered_buf.push(entry);
                    }
                }
                total_left_out += (entries.len() - filtered_buf.len()) as u64;
                &filtered_buf
            }
            None => entries,
        };
        if slice.is_empty() {
            return;
        }
        if idx >= expected.len() || !expected.entry_equals(idx, key, slice) {
            ok = false;
            return;
        }
        idx += 1;
    });
    (ok && idx == expected.len()).then_some(total_left_out)
}

fn verify_resolver(v: &mut Verifier<'_>, resolver: &JSTypeResolver) -> bool {
    let JSTypeResolver {
        capture_stack,
        resolution_queue,
        state,
        definition_epoch,
    } = resolver;
    let state_code = match state {
        State::CLOSED => 0,
        State::OPEN => 1,
        State::CLOSING => 2,
    };
    v.check_u(capture_stack.len() as u64)
        && capture_stack.iter().all(|&t| v.check_ty(t))
        && v.check_u(resolution_queue.len() as u64)
        && resolution_queue.iter().all(|&t| v.check_ty(t))
        && v.check_u(state_code)
        && v.check_i(i64::from(*definition_epoch))
}

fn verify_builtin_interner(v: &mut Verifier<'_>, interner: &Option<BuiltinTypeInterner>) -> bool {
    let Some(interner) = interner else {
        return v.check_b(false);
    };
    if !v.check_b(true) {
        return false;
    }
    let BuiltinTypeInterner {
        cache_epoch,
        interned_types,
        interned_templatized,
        interned_unions,
    } = interner;
    if !v.check_i(i64::from(*cache_epoch))
        || !v.check_u(interned_types.len() as u64)
        || !interned_types.iter().all(|&t| v.check_ty(t))
    {
        return false;
    }
    for map in [interned_templatized, interned_unions] {
        if !v.check_u(map.len() as u64) {
            return false;
        }
        for (IdentityKey { base_type, types }, &t) in map {
            if !v.check_oty(*base_type) || !v.check_tys(types) || !v.check_ty(t) {
                return false;
            }
        }
    }
    true
}

impl JSTypeRegistry {
    /// Verifies that `self` would encode via `snapshot_encode` to the exact byte stream in `v`.
    pub fn snapshot_verify(
        &self,
        v: &mut Verifier<'_>,
        env: &mut dyn VerifyEnv,
        synthetic: Option<&SyntheticEntries>,
    ) -> bool {
        v.synthetic = synthetic.map(SyntheticEntries::norm);
        let ok = self.snapshot_verify_fields(v, env);
        v.synthetic = None;
        ok
    }

    fn snapshot_verify_fields(&self, v: &mut Verifier<'_>, env: &mut dyn VerifyEnv) -> bool {
        let JSTypeRegistry {
            scope_storage: _,
            types,
            properties,
            property_access_annotations,
            resolver,
            builtin_interner,
            empty_template_type_map,
            reporter: _,
            native_types,
            scoped_name_table,
            qualified_type_roots,
            has_this_qualified_type_root,
            closure_namespaces: _,
            name_table_global_root: _,
            non_nullable_type_names: _,
            forward_declared_types: _,
            non_ref_types_indexed_by_property,
            sentinel_object_literal,
            properties_of_supertypes_in_unions,
            dropped_properties_of_unions,
            each_ref_type_indexed_by_property,
            property_registration_epoch,
            prototype_mutation_epoch: _,
            property_mutation_epoch: _,
            snapshot_lookups: _,
            extern_watch: _,
            noted_types: _,
            noted_properties: _,
            extern_changes: _,
            extern_ids: _,
            extern_type_names: _,
            #[cfg(debug_assertions)]
                structural_comparisons: _,
            i_object_index_template_key,
            i_object_element_template_key,
            iterable_value_template,
            iterable_return_template,
            iterator_iterable_value_template,
            iterator_iterable_return_template,
            iterator_like_value_template,
            iterator_like_return_template,
            iterator_value_template,
            iterator_return_template,
            iiterable_result_value_template,
            async_iterable_value_template,
            async_iterable_return_template,
            async_iterator_value_template,
            async_iterator_return_template,
            generator_value_template,
            generator_return_template,
            i_thenable_template_key,
            promise_template_key,
            array_element_template_key,
            readonly_array_element_template_key,
            readonly_map_key_template_key,
            readonly_map_value_template_key,
            map_key_template_key,
            map_value_template_key,
        } = self;
        match empty_template_type_map {
            None => {
                if !v.check_b(false) {
                    return false;
                }
            }
            Some(map) => {
                if !v.check_b(true) || !verify_template_map(v, map) {
                    return false;
                }
            }
        }
        if !v.check_u(types.len() as u64) {
            return false;
        }
        for (i, t) in types.iter().enumerate() {
            v.type_base(i as u32);
            if !verify_type(v, env, t) {
                return false;
            }
        }
        let synthetic_props = v.synthetic.as_ref().map_or(0..0, |norm| {
            norm.props_start as usize..(norm.props_start + norm.props_count) as usize
        });
        if !v.check_u((properties.len() - synthetic_props.len()) as u64) {
            return false;
        }
        for (i, p) in properties.iter().enumerate() {
            if synthetic_props.contains(&i) {
                continue;
            }
            if !verify_property(v, env, p) {
                return false;
            }
        }
        if !v.check_u(property_access_annotations.len() as u64) {
            return false;
        }
        for (name, annotations) in property_access_annotations {
            let PropertyAccessAnnotations {
                visibility,
                constant,
                deprecated,
            } = annotations;
            if !v.check_js(name)
                || !v.check_b(*visibility)
                || !v.check_b(*constant)
                || !v.check_b(*deprecated)
            {
                return false;
            }
        }
        if !verify_resolver(v, resolver)
            || !verify_builtin_interner(v, builtin_interner)
            || !v.check_u(native_types.len() as u64)
            || !native_types.iter().all(|&t| v.check_oty(t))
            || !v.check_u(scoped_name_table.len() as u64)
        {
            return false;
        }
        for ((root, name), &t) in scoped_name_table {
            if !env.check_node(v, *root) || !v.check_js(name) || !v.check_ty(t) {
                return false;
            }
        }
        if !verify_string_set(v, qualified_type_roots) || !v.check_b(*has_this_qualified_type_root)
        {
            return false;
        }
        let Some(left_out_non_ref) =
            verify_indexed_by_property(v, non_ref_types_indexed_by_property)
        else {
            return false;
        };
        if !v.check_oty(*sentinel_object_literal)
            || !verify_string_set(v, properties_of_supertypes_in_unions)
            || !verify_string_set(v, dropped_properties_of_unions)
        {
            return false;
        }
        let Some(left_out_ref) = verify_indexed_by_property(v, each_ref_type_indexed_by_property)
        else {
            return false;
        };
        let left_out = left_out_non_ref + left_out_ref;
        if !v.check_u(*property_registration_epoch - left_out) {
            return false;
        }
        for key in [
            i_object_index_template_key,
            i_object_element_template_key,
            iterable_value_template,
            iterable_return_template,
            iterator_iterable_value_template,
            iterator_iterable_return_template,
            iterator_like_value_template,
            iterator_like_return_template,
            iterator_value_template,
            iterator_return_template,
            iiterable_result_value_template,
            async_iterable_value_template,
            async_iterable_return_template,
            async_iterator_value_template,
            async_iterator_return_template,
            generator_value_template,
            generator_return_template,
            i_thenable_template_key,
            promise_template_key,
            array_element_template_key,
            readonly_array_element_template_key,
            readonly_map_key_template_key,
            readonly_map_value_template_key,
            map_key_template_key,
            map_value_template_key,
        ] {
            if !v.check_oty(*key) {
                return false;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::{Reader, Writer};

    #[test]
    fn read_adjacent_varints_across_length_boundaries() {
        let values = [
            0,
            0x7f,
            0x80,
            0xff,
            0x3fff,
            0x4000,
            0x1f_ffff,
            0x20_0000,
            u32::MAX as u64,
            u64::MAX,
            129,
        ];
        let mut writer = Writer::new();
        for value in values {
            writer.u(value);
        }
        let bytes = writer.finish();
        let mut reader = Reader::new(&bytes);
        for value in values {
            assert_eq!(reader.u(), value);
        }
        assert!(reader.at_end());
    }
}
