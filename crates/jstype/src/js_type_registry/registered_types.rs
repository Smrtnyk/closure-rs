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

//! Rust-only (performance divergence): the types registered for a property name
//! (`JSTypeRegistry::register_property_on_type`; Java's `Map<Integer, JSType>`),
//! plus a zero-copy sorted binary-searchable snapshot backing (`PropertyTypeIndex`)
//! so restoring `each_ref_type_indexed_by_property` (8,000+ extern properties) costs
//! O(1) time and zero heap allocations on small compiles.

use crate::TypeId;
use closure_rhino::{fast_hash::IndexMap, js_string::JsString};
use std::cmp::Ordering;
use std::ops::Deref;
use std::sync::Arc;

/// The hash codes and types, in the order of registration. Most names have one type, which needs no
/// allocation.
#[derive(Clone, Debug)]
pub(super) enum RegisteredTypes {
    One([(i32, TypeId); 1]),
    Many(Vec<(i32, TypeId)>),
}

impl Default for RegisteredTypes {
    fn default() -> Self {
        Self::Many(Vec::new())
    }
}

impl Deref for RegisteredTypes {
    type Target = [(i32, TypeId)];

    #[inline]
    fn deref(&self) -> &Self::Target {
        match self {
            Self::One(entry) => entry,
            Self::Many(entries) => entries,
        }
    }
}

impl RegisteredTypes {
    pub(super) fn insert(&mut self, index: usize, entry: (i32, TypeId)) {
        match self {
            Self::Many(entries) if entries.is_empty() => *self = Self::One([entry]),
            Self::Many(entries) => entries.insert(index, entry),
            Self::One([only]) => {
                let mut entries = vec![*only];
                entries.insert(index, entry);
                *self = Self::Many(entries);
            }
        }
    }

    pub(super) fn push(&mut self, entry: (i32, TypeId)) {
        self.insert(self.len(), entry);
    }

    /// `next` gives the `count` entries.
    pub(super) fn from_entries(count: usize, mut next: impl FnMut() -> (i32, TypeId)) -> Self {
        match count {
            1 => Self::One([next()]),
            _ => Self::Many((0..count).map(|_| next()).collect()),
        }
    }
}

/// Stack-inlined snapshot of registered `(hash, TypeId)` entries for zero-allocation queries
/// (such as `can_property_be_defined`).
pub(super) enum RegisteredTypesSmall {
    Inline { buf: [(i32, TypeId); 4], len: u8 },
    Heap(Vec<(i32, TypeId)>),
}

impl RegisteredTypesSmall {
    pub(super) const EMPTY: Self = Self::Inline {
        buf: [(0, TypeId(0)); 4],
        len: 0,
    };

    #[inline]
    fn from_slice(slice: &[(i32, TypeId)]) -> Self {
        if slice.len() <= 4 {
            let mut buf = [(0, TypeId(0)); 4];
            buf[..slice.len()].copy_from_slice(slice);
            Self::Inline {
                buf,
                len: slice.len() as u8,
            }
        } else {
            Self::Heap(slice.to_vec())
        }
    }

    #[inline]
    fn from_iter_len(len: usize, mut next: impl FnMut() -> (i32, TypeId)) -> Self {
        if len <= 4 {
            let mut buf = [(0, TypeId(0)); 4];
            for slot in &mut buf[..len] {
                *slot = next();
            }
            Self::Inline {
                buf,
                len: len as u8,
            }
        } else {
            let mut v = Vec::with_capacity(len);
            for _ in 0..len {
                v.push(next());
            }
            Self::Heap(v)
        }
    }
}

impl Deref for RegisteredTypesSmall {
    type Target = [(i32, TypeId)];

    #[inline]
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Inline { buf, len } => &buf[..usize::from(*len)],
            Self::Heap(v) => v,
        }
    }
}

#[derive(Clone, Debug)]
pub(super) enum LazyBytes {
    Static(&'static [u8]),
    Owned(Arc<[u8]>),
}

impl Deref for LazyBytes {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        match self {
            Self::Static(s) => s,
            Self::Owned(a) => a,
        }
    }
}

#[inline]
fn write_varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

#[inline]
fn read_varint_unchecked(bytes: &[u8], pos: &mut usize) -> u64 {
    let byte = bytes[*pos];
    *pos += 1;
    if byte < 0x80 {
        return u64::from(byte);
    }
    let next = bytes[*pos];
    *pos += 1;
    let mut v = u64::from(byte & 0x7f) | (u64::from(next & 0x7f) << 7);
    if next < 0x80 {
        return v;
    }
    let mut shift = 14u32;
    loop {
        let b = bytes[*pos];
        *pos += 1;
        v |= u64::from(b & 0x7f) << shift;
        if b < 0x80 {
            return v;
        }
        shift += 7;
    }
}

#[inline]
fn zigzag_encode(v: i32) -> u64 {
    let v = i64::from(v);
    ((v << 1) ^ (v >> 63)) as u64
}

#[inline]
fn zigzag_decode(v: u64) -> i32 {
    (((v >> 1) as i64) ^ -((v & 1) as i64)) as i32
}

/// Borrowed view over a sorted binary-searchable property-index blob:
/// `[u32 count][u32 offsets[count]][entries...]`, where each entry is:
/// `[varint (key_len << 1) | is_ascii][key bytes][varint entry_count][(varint type_id, zigzag hash)...]`
/// sorted in UTF-16 `JsString` order.
#[derive(Clone, Copy)]
pub(super) struct StaticPropertyIndexRef<'a> {
    bytes: &'a [u8],
    count: usize,
    payload_start: usize,
}

impl<'a> StaticPropertyIndexRef<'a> {
    pub(super) fn parse(bytes: &'a [u8]) -> Option<Self> {
        if bytes.len() < 4 {
            return None;
        }
        let count = u32::from_le_bytes(bytes[..4].try_into().ok()?) as usize;
        let payload_start = 4usize.checked_add(count.checked_mul(4)?)?;
        if payload_start > bytes.len() {
            return None;
        }
        Some(Self {
            bytes,
            count,
            payload_start,
        })
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        self.count
    }

    #[inline]
    fn entry_offset(&self, index: usize) -> usize {
        let off_pos = 4 + index * 4;
        self.payload_start
            + u32::from_le_bytes([
                self.bytes[off_pos],
                self.bytes[off_pos + 1],
                self.bytes[off_pos + 2],
                self.bytes[off_pos + 3],
            ]) as usize
    }

    /// Compares entry `index`'s key against `units` in UTF-16 order without allocating, returning
    /// `(Ordering, values_pos)` where `values_pos` points at `entry_count` on `Ordering::Equal`.
    #[inline]
    fn cmp_key(&self, index: usize, units: &[u16]) -> (Ordering, usize) {
        let mut pos = self.entry_offset(index);
        let hdr = read_varint_unchecked(self.bytes, &mut pos);
        let key_len = (hdr >> 1) as usize;
        let is_ascii = (hdr & 1) != 0;
        let common = key_len.min(units.len());
        if is_ascii {
            let key_bytes = &self.bytes[pos..pos + key_len];
            for i in 0..common {
                let a = u16::from(key_bytes[i]);
                let b = units[i];
                if a != b {
                    return (a.cmp(&b), 0);
                }
            }
            (key_len.cmp(&units.len()), pos + key_len)
        } else {
            let key_bytes = &self.bytes[pos..pos + key_len * 2];
            for i in 0..common {
                let a = u16::from_le_bytes([key_bytes[2 * i], key_bytes[2 * i + 1]]);
                let b = units[i];
                if a != b {
                    return (a.cmp(&b), 0);
                }
            }
            (key_len.cmp(&units.len()), pos + key_len * 2)
        }
    }

    #[inline]
    fn find_values_pos(&self, units: &[u16]) -> Option<usize> {
        let mut lo = 0usize;
        let mut hi = self.count;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let (ord, values_pos) = self.cmp_key(mid, units);
            match ord {
                Ordering::Less => lo = mid + 1,
                Ordering::Greater => hi = mid,
                Ordering::Equal => return Some(values_pos),
            }
        }
        None
    }

    #[inline]
    fn decode_values_small(&self, mut pos: usize) -> RegisteredTypesSmall {
        let count = read_varint_unchecked(self.bytes, &mut pos) as usize;
        RegisteredTypesSmall::from_iter_len(count, || {
            let t = TypeId(read_varint_unchecked(self.bytes, &mut pos) as u32);
            let hash = zigzag_decode(read_varint_unchecked(self.bytes, &mut pos));
            (hash, t)
        })
    }

    #[inline]
    fn decode_values_registered(&self, mut pos: usize) -> RegisteredTypes {
        let count = read_varint_unchecked(self.bytes, &mut pos) as usize;
        RegisteredTypes::from_entries(count, || {
            let t = TypeId(read_varint_unchecked(self.bytes, &mut pos) as u32);
            let hash = zigzag_decode(read_varint_unchecked(self.bytes, &mut pos));
            (hash, t)
        })
    }

    #[inline]
    fn decode_values_types(&self, mut pos: usize) -> Vec<TypeId> {
        let count = read_varint_unchecked(self.bytes, &mut pos) as usize;
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            let t = TypeId(read_varint_unchecked(self.bytes, &mut pos) as u32);
            let _hash = read_varint_unchecked(self.bytes, &mut pos);
            out.push(t);
        }
        out
    }

    /// Decodes entry `index` into `(JsString, RegisteredTypes)`.
    pub(super) fn decode_entry(&self, index: usize) -> (JsString, RegisteredTypes) {
        let mut pos = self.entry_offset(index);
        let hdr = read_varint_unchecked(self.bytes, &mut pos);
        let key_len = (hdr >> 1) as usize;
        let is_ascii = (hdr & 1) != 0;
        let key = if is_ascii {
            let slice = &self.bytes[pos..pos + key_len];
            pos += key_len;
            JsString::from_latin1(slice)
        } else {
            let mut units = Vec::with_capacity(key_len);
            for i in 0..key_len {
                units.push(u16::from_le_bytes([
                    self.bytes[pos + 2 * i],
                    self.bytes[pos + 2 * i + 1],
                ]));
            }
            pos += key_len * 2;
            JsString::from_slice(&units)
        };
        let entries = self.decode_values_registered(pos);
        (key, entries)
    }

    /// Checks whether entry `index` equals `(key, expected_entries)` without allocating.
    pub(super) fn entry_equals(
        &self,
        index: usize,
        key: &JsString,
        expected_entries: &[(i32, TypeId)],
    ) -> bool {
        let (ord, mut pos) = self.cmp_key(index, key.as_units());
        if ord != Ordering::Equal {
            return false;
        }
        let count = read_varint_unchecked(self.bytes, &mut pos) as usize;
        if count != expected_entries.len() {
            return false;
        }
        for &(expected_hash, expected_type) in expected_entries {
            let t = TypeId(read_varint_unchecked(self.bytes, &mut pos) as u32);
            let hash = zigzag_decode(read_varint_unchecked(self.bytes, &mut pos));
            if t != expected_type || hash != expected_hash {
                return false;
            }
        }
        true
    }
}

#[derive(Clone, Debug)]
pub(super) struct StaticPropertyIndex {
    bytes: LazyBytes,
    count: usize,
    payload_start: usize,
}

impl StaticPropertyIndex {
    pub(super) fn from_lazy_bytes(bytes: LazyBytes) -> Option<Self> {
        let parsed = StaticPropertyIndexRef::parse(&bytes)?;
        let count = parsed.count;
        let payload_start = parsed.payload_start;
        Some(Self {
            bytes,
            count,
            payload_start,
        })
    }

    #[inline]
    pub(super) fn as_ref(&self) -> StaticPropertyIndexRef<'_> {
        StaticPropertyIndexRef {
            bytes: &self.bytes,
            count: self.count,
            payload_start: self.payload_start,
        }
    }
}

/// Encodes sorted `(key, entries)` pairs into a `StaticPropertyIndex` blob.
pub(super) fn encode_property_index_blob(entries: &[(&JsString, &[(i32, TypeId)])]) -> Vec<u8> {
    let count = entries.len();
    let payload_start = 4 + count * 4;
    let mut payload = Vec::with_capacity(count * 24);
    let mut offsets = Vec::with_capacity(count);
    for &(key, vals) in entries {
        offsets.push(payload.len() as u32);
        let units = key.as_units();
        if units.iter().all(|&u| u < 0x80) {
            write_varint(&mut payload, ((units.len() as u64) << 1) | 1);
            payload.extend(units.iter().map(|&u| u as u8));
        } else {
            write_varint(&mut payload, (units.len() as u64) << 1);
            for &u in units {
                payload.extend_from_slice(&u.to_le_bytes());
            }
        }
        write_varint(&mut payload, vals.len() as u64);
        for &(hash, t) in vals {
            write_varint(&mut payload, u64::from(t.0));
            write_varint(&mut payload, zigzag_encode(hash));
        }
    }
    let mut out = Vec::with_capacity(payload_start + payload.len());
    out.extend_from_slice(&(count as u32).to_le_bytes());
    for off in offsets {
        out.extend_from_slice(&off.to_le_bytes());
    }
    out.extend_from_slice(&payload);
    out
}

/// Rust-only (performance divergence): property-to-types index backed by an optional zero-copy
/// static sorted snapshot blob (`base`) overlaid with an `IndexMap` (`overrides`) for entries
/// added or modified at runtime.
#[derive(Clone, Debug, Default)]
pub(super) struct PropertyTypeIndex {
    base: Option<StaticPropertyIndex>,
    overrides: IndexMap<JsString, RegisteredTypes>,
}

impl PropertyTypeIndex {
    pub(super) fn from_base(base: StaticPropertyIndex, override_cap: usize) -> Self {
        Self {
            base: (base.count > 0).then_some(base),
            overrides: if override_cap > 0 {
                IndexMap::with_capacity_and_hasher(override_cap, Default::default())
            } else {
                IndexMap::default()
            },
        }
    }

    pub(super) fn len_hint(&self) -> usize {
        self.base.as_ref().map_or(0, |b| b.count) + self.overrides.len()
    }

    #[inline]
    pub(super) fn has_base(&self) -> bool {
        self.base.is_some()
    }

    #[inline]
    pub(super) fn overrides(&self) -> &IndexMap<JsString, RegisteredTypes> {
        &self.overrides
    }

    #[inline]
    pub(super) fn get_small(&self, name: &JsString) -> RegisteredTypesSmall {
        if let Some(entries) = self.overrides.get(name) {
            return RegisteredTypesSmall::from_slice(entries);
        }
        if let Some(base) = &self.base {
            let view = base.as_ref();
            if let Some(pos) = view.find_values_pos(name.as_units()) {
                return view.decode_values_small(pos);
            }
        }
        RegisteredTypesSmall::EMPTY
    }

    #[inline]
    pub(super) fn get_types(&self, name: &JsString) -> Vec<TypeId> {
        if let Some(entries) = self.overrides.get(name) {
            return entries.iter().map(|&(_, t)| t).collect();
        }
        if let Some(base) = &self.base {
            let view = base.as_ref();
            if let Some(pos) = view.find_values_pos(name.as_units()) {
                return view.decode_values_types(pos);
            }
        }
        Vec::new()
    }

    #[inline]
    pub(super) fn get_override_at(&self, name: &JsString, index: usize) -> Option<(i32, TypeId)> {
        self.overrides.get(name).and_then(|v| v.get(index)).copied()
    }

    /// Inserts `entry` at `list_index` for `key`, materializing `key` from `base` if needed.
    pub(super) fn insert_at(&mut self, key: JsString, list_index: usize, entry: (i32, TypeId)) {
        if let Some(list) = self.overrides.get_mut(&key) {
            list.insert(list_index, entry);
            return;
        }
        if let Some(base) = &self.base {
            let view = base.as_ref();
            if let Some(pos) = view.find_values_pos(key.as_units()) {
                let mut list = view.decode_values_registered(pos);
                list.insert(list_index, entry);
                self.overrides.insert(key, list);
                return;
            }
        }
        let mut list = RegisteredTypes::default();
        list.insert(list_index, entry);
        self.overrides.insert(key, list);
    }

    /// Appends `(hash, type_)` directly into `overrides` (caller already ensured `name` is
    /// materialized in `overrides` and not equal to any existing entry).
    #[inline]
    pub(super) fn push_override(&mut self, name: JsString, entry: (i32, TypeId)) {
        self.overrides.entry(name).or_default().push(entry);
    }

    /// Fast registration path for `register_property_on_resolved_type`.
    /// Returns:
    /// - `RegisterOutcome::AlreadyPresent` if exact `TypeId` with matching hash is already there
    /// - `RegisterOutcome::Inserted` if inserted with no hash collision (epoch should increment)
    /// - `RegisterOutcome::CheckCollision { start, len }` if `name` is now in `overrides` and
    ///   entries `start..len` need `JSType::equals` checks against `type_`.
    #[inline]
    pub(super) fn try_register(
        &mut self,
        name: JsString,
        hash: i32,
        type_: TypeId,
    ) -> RegisterOutcome {
        if let Some(values) = self.overrides.get_mut(&name) {
            let mut first_collision = None;
            for (i, &(stored_hash, t)) in values.iter().enumerate() {
                if stored_hash == hash {
                    if t == type_ {
                        return RegisterOutcome::AlreadyPresent;
                    }
                    if first_collision.is_none() {
                        first_collision = Some(i);
                    }
                }
            }
            if let Some(start) = first_collision {
                return RegisterOutcome::CheckCollision {
                    start,
                    len: values.len(),
                };
            }
            values.push((hash, type_));
            return RegisterOutcome::Inserted;
        }
        if let Some(base) = &self.base {
            let view = base.as_ref();
            if let Some(pos) = view.find_values_pos(name.as_units()) {
                let mut values = view.decode_values_registered(pos);
                let mut first_collision = None;
                for (i, &(stored_hash, t)) in values.iter().enumerate() {
                    if stored_hash == hash {
                        if t == type_ {
                            return RegisterOutcome::AlreadyPresent;
                        }
                        if first_collision.is_none() {
                            first_collision = Some(i);
                        }
                    }
                }
                if let Some(start) = first_collision {
                    let len = values.len();
                    self.overrides.insert(name, values);
                    return RegisterOutcome::CheckCollision { start, len };
                }
                values.push((hash, type_));
                self.overrides.insert(name, values);
                return RegisterOutcome::Inserted;
            }
        }
        self.overrides
            .insert(name, RegisteredTypes::One([(hash, type_)]));
        RegisterOutcome::Inserted
    }

    /// Visits every `(key, entries)` in ascending UTF-16 `JsString` order, merging `base` and
    /// `overrides` (with `overrides` taking precedence for shared keys).
    pub(super) fn for_each_sorted(&self, mut visit: impl FnMut(&JsString, &[(i32, TypeId)])) {
        let mut sorted_overrides: Vec<(&JsString, &RegisteredTypes)> =
            self.overrides.iter().collect();
        sorted_overrides.sort_unstable_by(|a, b| a.0.cmp(b.0));

        let Some(base) = &self.base else {
            for (k, v) in sorted_overrides {
                visit(k, v);
            }
            return;
        };

        let view = base.as_ref();
        let mut bi = 0usize;
        let mut oi = 0usize;
        while bi < view.count && oi < sorted_overrides.len() {
            let (ov_key, ov_vals) = sorted_overrides[oi];
            let (ord, _) = view.cmp_key(bi, ov_key.as_units());
            match ord {
                Ordering::Less => {
                    let (bk, bv) = view.decode_entry(bi);
                    visit(&bk, &bv);
                    bi += 1;
                }
                Ordering::Equal => {
                    visit(ov_key, ov_vals);
                    bi += 1;
                    oi += 1;
                }
                Ordering::Greater => {
                    visit(ov_key, ov_vals);
                    oi += 1;
                }
            }
        }
        while bi < view.count {
            let (bk, bv) = view.decode_entry(bi);
            visit(&bk, &bv);
            bi += 1;
        }
        while oi < sorted_overrides.len() {
            let (ov_key, ov_vals) = sorted_overrides[oi];
            visit(ov_key, ov_vals);
            oi += 1;
        }
    }
}

pub(super) enum RegisterOutcome {
    AlreadyPresent,
    Inserted,
    CheckCollision { start: usize, len: usize },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_order() {
        let entry = |i: i32| (i, TypeId(i as u32));
        let mut types = RegisteredTypes::default();
        assert!(types.is_empty());
        types.push(entry(1));
        assert_eq!(*types, [entry(1)]);
        types.push(entry(2));
        types.insert(0, entry(0));
        assert_eq!(*types, [entry(0), entry(1), entry(2)]);
        let mut one = RegisteredTypes::from_entries(1, || entry(5));
        one.insert(0, entry(4));
        assert_eq!(*one, [entry(4), entry(5)]);
        // The niche of the vector's capacity.
        assert_eq!(
            size_of::<RegisteredTypes>(),
            size_of::<Vec<(i32, TypeId)>>()
        );
    }

    #[test]
    fn static_property_index_round_trip() {
        let k1 = JsString::from("alpha");
        let k2 = JsString::from("beta");
        let k3 = JsString::from_units(vec![0x100, 0x200]);
        let e1 = [(11, TypeId(1))];
        let e2 = [(-5, TypeId(2)), (99, TypeId(3))];
        let e3 = [(0, TypeId(42))];
        let blob = encode_property_index_blob(&[(&k1, &e1), (&k2, &e2), (&k3, &e3)]);
        let base = StaticPropertyIndex::from_lazy_bytes(LazyBytes::Owned(Arc::from(blob))).unwrap();
        let mut index = PropertyTypeIndex::from_base(base, 0);
        assert_eq!(&*index.get_small(&k1), &e1);
        assert_eq!(&*index.get_small(&k2), &e2);
        assert_eq!(&*index.get_small(&k3), &e3);
        assert!(index.get_small(&JsString::from("missing")).is_empty());
        assert_eq!(index.get_types(&k2), vec![TypeId(2), TypeId(3)]);

        // Duplicate registration of existing base entry does not allocate an override.
        assert!(matches!(
            index.try_register(k1.clone(), 11, TypeId(1)),
            RegisterOutcome::AlreadyPresent
        ));
        assert!(index.overrides().is_empty());

        // Appending a new entry materializes only that key.
        assert!(matches!(
            index.try_register(k1.clone(), 22, TypeId(9)),
            RegisterOutcome::Inserted
        ));
        assert_eq!(&*index.get_small(&k1), &[(11, TypeId(1)), (22, TypeId(9))]);

        let mut merged = Vec::new();
        index.for_each_sorted(|k, v| merged.push((k.clone(), v.to_vec())));
        assert_eq!(
            merged,
            vec![
                (k1, vec![(11, TypeId(1)), (22, TypeId(9))]),
                (k2, e2.to_vec()),
                (k3, e3.to_vec()),
            ]
        );
    }
}
