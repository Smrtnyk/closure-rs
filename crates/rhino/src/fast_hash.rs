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

//! Rust-only, not in Java (crates/DESIGN.md, "Performance divergences"): a fast non-cryptographic
//! hasher for hash tables on the compiler's hot paths. The std default (SipHash with a random key)
//! resists hash flooding, which a compiler reading its own inputs does not need, and costs several
//! times more per key. Insertion-ordered maps (`IndexMap`, `IndexSet`) iterate in insertion order
//! whatever the hasher, so switching their hasher never changes output.
//!
//! Each word is mixed in by rotate, xor and a multiply by the 64-bit golden-ratio constant
//! (Knuth's multiplicative hashing); `finish` rotates the well-mixed high bits down to the low
//! bits that pick the hash table bucket.

use std::borrow::Borrow;
use std::fmt;
use std::hash::{BuildHasherDefault, Hash, Hasher};

/// The port's `IndexMap` (Java `LinkedHashMap`): `indexmap::IndexMap` with `FastHasher` by
/// default. Construct with `default()` / `from_iter`.
pub type IndexMap<K, V, S = FastBuildHasher> = indexmap::IndexMap<K, V, S>;
/// The port's `IndexSet` (Java `LinkedHashSet`), see `IndexMap`.
pub type IndexSet<T, S = FastBuildHasher> = indexmap::IndexSet<T, S>;
pub type FastBuildHasher = BuildHasherDefault<FastHasher>;
pub(crate) use hashbrown::HashTable;

/// Rust-only (performance divergence): a lookup-only hash map backed by `hashbrown::HashMap` with
/// `FastBuildHasher`. Unlike `IndexMap`, lookups touch a single flat table without a second
/// entries-vector indirection or dual heap allocation; it intentionally exposes no iteration API
/// so non-deterministic bucket order cannot reach compiler output.
#[derive(Clone)]
pub struct LookupMap<K, V>(hashbrown::HashMap<K, V, FastBuildHasher>);

impl<K, V> Default for LookupMap<K, V> {
    #[inline]
    fn default() -> Self {
        Self(hashbrown::HashMap::with_hasher(FastBuildHasher::default()))
    }
}

impl<K, V> fmt::Debug for LookupMap<K, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LookupMap")
            .field("len", &self.0.len())
            .finish()
    }
}

impl<K, V> LookupMap<K, V> {
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }
    #[inline]
    pub fn with_capacity(capacity: usize) -> Self {
        Self(hashbrown::HashMap::with_capacity_and_hasher(
            capacity,
            FastBuildHasher::default(),
        ))
    }
    #[inline]
    pub fn len(&self) -> usize {
        self.0.len()
    }
    #[inline]
    pub fn capacity(&self) -> usize {
        self.0.capacity()
    }
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    #[inline]
    pub fn clear(&mut self) {
        self.0.clear();
    }
    #[inline]
    pub fn retain<F>(&mut self, f: F)
    where
        F: FnMut(&K, &mut V) -> bool,
    {
        self.0.retain(f);
    }
    /// Crate-internal move of all entries into another `LookupMap` (order-independent remapping).
    #[inline]
    pub(crate) fn drain_into(self, mut f: impl FnMut(K, V)) {
        for (k, v) in self.0 {
            f(k, v);
        }
    }
}

impl<K: Eq + Hash, V> LookupMap<K, V> {
    #[inline]
    pub fn reserve(&mut self, additional: usize) {
        self.0.reserve(additional);
    }
    #[inline]
    pub fn contains_key<Q: ?Sized + Hash + Eq>(&self, k: &Q) -> bool
    where
        K: Borrow<Q>,
    {
        self.0.contains_key(k)
    }
    #[inline]
    pub fn get<Q: ?Sized + Hash + Eq>(&self, k: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
    {
        self.0.get(k)
    }
    #[inline]
    pub fn get_mut<Q: ?Sized + Hash + Eq>(&mut self, k: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
    {
        self.0.get_mut(k)
    }
    #[inline]
    pub fn insert(&mut self, k: K, v: V) -> Option<V> {
        self.0.insert(k, v)
    }
    #[inline]
    pub fn remove<Q: ?Sized + Hash + Eq>(&mut self, k: &Q) -> Option<V>
    where
        K: Borrow<Q>,
    {
        self.0.remove(k)
    }
    #[inline]
    pub fn entry(&mut self, k: K) -> hashbrown::hash_map::Entry<'_, K, V, FastBuildHasher> {
        self.0.entry(k)
    }
}

/// Rust-only (performance divergence): lookup-only hash set companion to [`LookupMap`] with no
/// iteration API.
#[derive(Clone)]
pub struct LookupSet<T>(hashbrown::HashSet<T, FastBuildHasher>);

impl<T> Default for LookupSet<T> {
    #[inline]
    fn default() -> Self {
        Self(hashbrown::HashSet::with_hasher(FastBuildHasher::default()))
    }
}

impl<T> fmt::Debug for LookupSet<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LookupSet")
            .field("len", &self.0.len())
            .finish()
    }
}

impl<T> LookupSet<T> {
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }
    #[inline]
    pub fn with_capacity(capacity: usize) -> Self {
        Self(hashbrown::HashSet::with_capacity_and_hasher(
            capacity,
            FastBuildHasher::default(),
        ))
    }
    #[inline]
    pub fn len(&self) -> usize {
        self.0.len()
    }
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    #[inline]
    pub fn clear(&mut self) {
        self.0.clear();
    }
}

impl<T: Eq + Hash> LookupSet<T> {
    #[inline]
    pub fn reserve(&mut self, additional: usize) {
        self.0.reserve(additional);
    }
    #[inline]
    pub fn contains<Q: ?Sized + Hash + Eq>(&self, value: &Q) -> bool
    where
        T: Borrow<Q>,
    {
        self.0.contains(value)
    }
    #[inline]
    pub fn insert(&mut self, value: T) -> bool {
        self.0.insert(value)
    }
    #[inline]
    pub fn remove<Q: ?Sized + Hash + Eq>(&mut self, value: &Q) -> bool
    where
        T: Borrow<Q>,
    {
        self.0.remove(value)
    }
}

impl<T: Eq + Hash> FromIterator<T> for LookupSet<T> {
    fn from_iter<I: IntoIterator<Item = T>>(iter: I) -> Self {
        Self(hashbrown::HashSet::from_iter(iter))
    }
}

impl<K: Eq + Hash, V> FromIterator<(K, V)> for LookupMap<K, V> {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(iter: I) -> Self {
        Self(hashbrown::HashMap::from_iter(iter))
    }
}

const SEED: u64 = 0x9e37_79b9_7f4a_7c15;

#[derive(Default, Clone, Copy)]
pub struct FastHasher {
    hash: u64,
}

impl FastHasher {
    #[inline]
    fn add_to_hash(&mut self, word: u64) {
        self.hash = (self.hash.rotate_left(5) ^ word).wrapping_mul(SEED);
    }
}

impl Hasher for FastHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut chunks = bytes.chunks_exact(8);
        for chunk in &mut chunks {
            self.add_to_hash(u64::from_le_bytes(chunk.try_into().unwrap()));
        }
        let mut rest = chunks.remainder();
        if rest.len() >= 4 {
            self.add_to_hash(u64::from(u32::from_le_bytes(rest[..4].try_into().unwrap())));
            rest = &rest[4..];
        }
        if rest.len() >= 2 {
            self.add_to_hash(u64::from(u16::from_le_bytes(rest[..2].try_into().unwrap())));
            rest = &rest[2..];
        }
        if let Some(&byte) = rest.first() {
            self.add_to_hash(u64::from(byte));
        }
    }
    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.add_to_hash(u64::from(i));
    }
    #[inline]
    fn write_u16(&mut self, i: u16) {
        self.add_to_hash(u64::from(i));
    }
    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.add_to_hash(u64::from(i));
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add_to_hash(i);
    }
    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add_to_hash(i as u64);
    }
    #[inline]
    fn finish(&self) -> u64 {
        self.hash.rotate_left(26)
    }
}
