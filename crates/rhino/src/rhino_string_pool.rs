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
//   src/com/google/javascript/rhino/RhinoStringPool.java.

//! Interning pool used by Rhino nodes.
use crate::fast_hash::HashTable;
use crate::js_string::JsString;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Mutex, OnceLock};

pub struct RhinoStringPool;
// Java's weak interner. Rust-only (performance divergence): split into independently locked shards
// by hash, so that inputs parsed on several threads (jscomp `parallel_parse`) rarely wait for each
// other; which shard holds a string never matters, only that equal strings share one entry. Entries
// are never removed: an interned string lives for the rest of the process (see `JsString`).
// Each shard and worker cache uses a flat `hashbrown::HashTable` (lookup-only, never iterated) to
// avoid `IndexMap`'s second indirection.
type Interner = HashTable<JsString>;
const SHARD_BITS: usize = 6;
const SHARD_INITIAL_CAP: usize = 64;
static INTERNER: OnceLock<Vec<Mutex<Interner>>> = OnceLock::new();
static ASCII1: OnceLock<[JsString; 128]> = OnceLock::new();
thread_local! {
    static THREAD_CACHE: std::cell::RefCell<Option<Interner>> =
        const { std::cell::RefCell::new(None) };
}
/// Rust-only: with `CLOSURE_RS_REFCOUNTED_NAMES` set in the environment, the pool keeps the
/// reference-counted strings it is given instead of permanent copies (to compare the two).
fn refcounted_names() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("CLOSURE_RS_REFCOUNTED_NAMES").is_some())
}
/// Rust-only (performance divergence): mix a 32-bit `JsString` key (`JsString::key_of_units`) into
/// a full 64-bit hash so shard selection (`hash >> 32`), hashbrown bucket index, and H2 tag all
/// have strong entropy, while rehashes read `entry.hash_bits_u32()` in O(1) without touching
/// `entry.as_units()` and pool misses reuse the key without recomputing `java_hash`.
#[inline]
fn pool_hash_from_key(key: u32) -> u64 {
    let mut x = u64::from(key).wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}
#[inline]
fn entry_pool_hash(entry: &JsString) -> u64 {
    pool_hash_from_key(entry.hash_bits_u32())
}
fn shards() -> &'static [Mutex<Interner>] {
    INTERNER.get_or_init(|| {
        (0..1 << SHARD_BITS)
            .map(|_| Mutex::new(Interner::with_capacity(SHARD_INITIAL_CAP)))
            .collect()
    })
}
#[inline]
fn shard_index(hash: u64) -> usize {
    // The table uses low bits for the bucket and high bits for the control tag. Keep
    // both available within each shard.
    (hash >> 32) as usize & ((1 << SHARD_BITS) - 1)
}
fn shard(hash: u64) -> &'static Mutex<Interner> {
    &shards()[shard_index(hash)]
}
impl RhinoStringPool {
    /// Rust-only (performance divergence): O(1) table for 1-character ASCII strings (heavily
    /// repeated in minified/compiled JS identifiers), initialized lazily through `intern_shared`
    /// so entries remain canonical members of the shard pool.
    #[inline]
    fn ascii1(ch: u8) -> JsString {
        let table = ASCII1.get_or_init(|| {
            std::array::from_fn(|b| {
                let unit = [b as u16];
                let key = JsString::key_of_units(&unit);
                let hash = pool_hash_from_key(key);
                Self::intern_shared(&unit, key, hash, || {
                    if refcounted_names() {
                        JsString::from_slice_with_key(key, &unit)
                    } else {
                        JsString::interned_copy_with_key(key, &unit)
                    }
                })
            })
        });
        table[ch as usize].clone()
    }
    // port: RhinoStringPool#uncheckedEquals
    pub fn unchecked_equals(a: &JsString, b: &JsString) -> bool {
        a.ptr_eq(b)
    }
    /// A snapshot must restore canonical identity even when the pool uses reference-counted
    /// entries. A private string with the same spelling remains a separate object.
    pub fn is_pool_entry(s: &JsString) -> bool {
        s.is_interned()
            || (refcounted_names() && {
                let key = s.hash_bits_u32();
                let hash = pool_hash_from_key(key);
                let units = s.as_units();
                shard(hash)
                    .lock()
                    .unwrap()
                    .find(hash, |entry| {
                        entry.hash_bits_u32() == key && entry.as_units() == units
                    })
                    .is_some_and(|entry| s.ptr_eq(entry))
            })
    }
    // port: RhinoStringPool#addOrGet
    pub fn add_or_get(s: impl Into<JsString>) -> JsString {
        let s = s.into();
        if s.is_interned() {
            return s;
        }
        let units = s.as_units();
        if units.len() == 1 && units[0] < 128 {
            return Self::ascii1(units[0] as u8);
        }
        let key = s.hash_bits_u32();
        Self::intern_cached_with_key(units, key, || {
            if refcounted_names() {
                s.clone()
            } else {
                s.leak_interned()
            }
        })
    }

    fn intern_cached_with_key(units: &[u16], key: u32, new: impl FnOnce() -> JsString) -> JsString {
        let hash = pool_hash_from_key(key);
        THREAD_CACHE.with_borrow_mut(|cache| match cache {
            Some(cache) => {
                if let Some(found) = cache.find(hash, |entry| {
                    entry.hash_bits_u32() == key && entry.as_units() == units
                }) {
                    return found.clone();
                }
                let s = Self::intern_shared(units, key, hash, new);
                cache.insert_unique(hash, s.clone(), entry_pool_hash);
                s
            }
            None => Self::intern_shared(units, key, hash, new),
        })
    }
    /// Rust-only (performance divergence): runs `f` with a cache, private to this thread, in front
    /// of the shared pool. The cache holds pool entries (so it returns exactly what the pool would)
    /// and keeps them alive while `f` runs; it spares a thread that interns many strings (parse
    /// workers and the compiler thread) a shared lock per string. Nested calls on the same thread
    /// reuse the active cache instead of discarding it.
    pub fn with_thread_cache<R>(f: impl FnOnce() -> R) -> R {
        struct Reset(Option<Interner>);
        impl Drop for Reset {
            fn drop(&mut self) {
                THREAD_CACHE.set(self.0.take());
            }
        }
        if THREAD_CACHE.with_borrow(|cache| cache.is_some()) {
            return f();
        }
        // Rust-only (performance divergence): start with zero capacity so worker threads in
        // passes that never intern strings incur zero heap allocations.
        let _guard = Reset(THREAD_CACHE.replace(Some(Interner::new())));
        f()
    }
    /// Rust-only (performance divergence): `addOrGet` from a UTF-8 `&str` without allocating a
    /// temporary `JsString` or `Vec<u16>` on a cache/pool hit when `s` is ASCII.
    #[inline]
    pub fn add_or_get_str(s: &str) -> JsString {
        let bytes = s.as_bytes();
        if bytes.len() == 1 && bytes[0] < 128 {
            return Self::ascii1(bytes[0]);
        }
        if s.is_ascii() {
            return Self::add_or_get_ascii_bytes(bytes);
        }
        Self::add_or_get(s)
    }
    #[inline]
    fn units_eq_ascii(units: &[u16], bytes: &[u8]) -> bool {
        units.len() == bytes.len() && units.iter().zip(bytes).all(|(&u, &b)| u == u16::from(b))
    }
    fn add_or_get_ascii_bytes(bytes: &[u8]) -> JsString {
        let key = JsString::key_of_narrow_bytes(bytes);
        let hash = pool_hash_from_key(key);
        let make = || {
            if refcounted_names() {
                JsString::from_latin1(bytes)
            } else if bytes.len() <= 64 {
                let mut stack = [0u16; 64];
                for (dst, &b) in stack[..bytes.len()].iter_mut().zip(bytes) {
                    *dst = u16::from(b);
                }
                JsString::interned_copy_with_key(key, &stack[..bytes.len()])
            } else {
                let units: Vec<u16> = bytes.iter().map(|&b| u16::from(b)).collect();
                JsString::interned_copy_with_key(key, &units)
            }
        };
        THREAD_CACHE.with_borrow_mut(|cache| match cache {
            Some(cache) => {
                if let Some(found) = cache.find(hash, |entry| {
                    entry.hash_bits_u32() == key && Self::units_eq_ascii(entry.as_units(), bytes)
                }) {
                    return found.clone();
                }
                let s = Self::intern_shared_ascii(bytes, key, hash, make);
                cache.insert_unique(hash, s.clone(), entry_pool_hash);
                s
            }
            None => Self::intern_shared_ascii(bytes, key, hash, make),
        })
    }
    fn intern_shared_ascii(
        bytes: &[u8],
        key: u32,
        hash: u64,
        new: impl FnOnce() -> JsString,
    ) -> JsString {
        let mut pool = shard(hash).lock().unwrap();
        if let Some(found) = pool.find(hash, |entry| {
            entry.hash_bits_u32() == key && Self::units_eq_ascii(entry.as_units(), bytes)
        }) {
            return found.clone();
        }
        let interned = new();
        pool.insert_unique(hash, interned.clone(), entry_pool_hash);
        interned
    }
    /// Rust-only: `addOrGet` of the string of `units` without a temporary string on a hit, through
    /// the thread's cache when it has one (parse workers), so that it takes no shared lock per call.
    #[inline]
    pub(crate) fn add_or_get_units_cached(units: &[u16]) -> JsString {
        if units.len() == 1 && units[0] < 128 {
            return Self::ascii1(units[0] as u8);
        }
        let key = JsString::key_of_units(units);
        Self::intern_cached_with_key(units, key, || {
            if refcounted_names() {
                JsString::from_slice_with_key(key, units)
            } else {
                JsString::interned_copy_with_key(key, units)
            }
        })
    }
    /// Rust-only (performance divergence): `addOrGet` of a string of the binary with its
    /// precomputed `JsString::hash_bits_u32`: its code units are not copied. The string is
    /// expected to be new, so the thread's cache is left out.
    pub fn add_or_get_static(key: u32, units: &'static [u16]) -> JsString {
        debug_assert_eq!(key, JsString::key_of_units(units));
        Self::intern_shared(units, key, pool_hash_from_key(key), || {
            if refcounted_names() {
                JsString::from_slice_with_key(key, units)
            } else {
                JsString::interned_static_with_key(key, units)
            }
        })
    }
    /// `addOrGet` of the string of `units` (the same entry `add_or_get(JsString::from_slice(units))`
    /// returns) without a temporary string on a hit.
    #[inline]
    pub fn add_or_get_slice(units: &[u16]) -> JsString {
        Self::add_or_get_units_cached(units)
    }
    /// Intern a bundled spelling without allocating a temporary string on a pool hit, hitting
    /// `THREAD_CACHE` when active instead of locking sharded mutexes per extern file.
    pub(crate) fn add_or_get_units(units: &[u16]) -> JsString {
        Self::add_or_get_units_cached(units)
    }

    /// Rust-only (performance divergence): the table `intern_unique_packed` reads for the distinct
    /// strings `strings`, written when the bundled externs are built: the strings ordered by pool
    /// shard (then by index), as columns of `u32`s (the number of strings in each shard, the
    /// indices, the keys and the lengths) and the code units.
    pub(crate) fn pack_unique<'a>(strings: impl Iterator<Item = &'a Vec<u16>>) -> Vec<u8> {
        let mut entries: Vec<(usize, u32, u32, &[u16])> = strings
            .enumerate()
            .map(|(i, units)| {
                let key = JsString::key_of_units(units);
                let shard = shard_index(pool_hash_from_key(key));
                (
                    shard,
                    u32::try_from(i).expect("string count"),
                    key,
                    &**units,
                )
            })
            .collect();
        entries.sort_unstable_by_key(|&(shard, i, ..)| (shard, i));
        let mut counts = [0u32; 1 << SHARD_BITS];
        for (shard, ..) in &entries {
            counts[*shard] += 1;
        }
        let numbers = counts
            .into_iter()
            .chain(entries.iter().map(|e| e.1))
            .chain(entries.iter().map(|e| e.2))
            .chain(entries.iter().map(|e| e.3.len() as u32));
        numbers
            .flat_map(u32::to_le_bytes)
            .chain(
                entries
                    .iter()
                    .flat_map(|e| e.3)
                    .copied()
                    .flat_map(u16::to_le_bytes),
            )
            .collect()
    }

    /// Rust-only (performance divergence): interns the strings of a `pack_unique` table with one
    /// lock per pool shard and one block for all their code units. Returns the pool's entry of
    /// each string, 1-based (the first is `None`), and, when the pool keeps reference-counted
    /// strings, whose entries have no permanent address, the entries themselves (0-based).
    pub(crate) fn intern_unique_packed(
        bytes: &[u8],
    ) -> (Vec<Option<&'static JsString>>, Vec<JsString>) {
        let number = |b: &[u8; 4]| u32::from_le_bytes(*b);
        let (counts, rest) = bytes.split_at(4 << SHARD_BITS);
        let counts = counts.as_chunks::<4>().0;
        let count = counts.iter().map(|b| number(b) as usize).sum::<usize>();
        let (indices, rest) = rest.split_at(4 * count);
        let (keys, rest) = rest.split_at(4 * count);
        let (lengths, units) = rest.split_at(4 * count);
        let units: Vec<u16> = units
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&b| u16::from_le_bytes(b))
            .collect();
        // The entries stay in the pool, which never frees a string, for the rest of the process.
        let mut units: &'static [u16] = units.leak();
        let refcounted = refcounted_names();
        let mut permanent = vec![None; count + 1];
        let mut entries = vec![JsString::default(); if refcounted { count } else { 0 }];
        let mut strings = indices
            .as_chunks::<4>()
            .0
            .iter()
            .zip(keys.as_chunks::<4>().0)
            .zip(lengths.as_chunks::<4>().0);
        for (shard, in_shard) in shards().iter().zip(counts) {
            let in_shard = number(in_shard) as usize;
            let mut pool = shard.lock().unwrap();
            pool.reserve(in_shard, entry_pool_hash);
            for ((index, key), length) in strings.by_ref().take(in_shard) {
                let (index, key) = (number(index) as usize, number(key));
                let (string, rest) = units.split_at(number(length) as usize);
                units = rest;
                let hash = pool_hash_from_key(key);
                let found = pool.find(hash, |entry| {
                    entry.hash_bits_u32() == key && entry.as_units() == string
                });
                let entry = match found {
                    Some(entry) => entry.clone(),
                    None => {
                        let entry = if refcounted {
                            JsString::from_slice_with_key(key, string)
                        } else {
                            JsString::interned_static_with_key(key, string)
                        };
                        pool.insert_unique(hash, entry.clone(), entry_pool_hash);
                        entry
                    }
                };
                permanent[index + 1] = entry.as_static_ref();
                if refcounted {
                    entries[index] = entry;
                }
            }
        }
        assert!(units.is_empty(), "trailing units in packed string table");
        (permanent, entries)
    }

    fn intern_shared(
        units: &[u16],
        key: u32,
        hash: u64,
        new: impl FnOnce() -> JsString,
    ) -> JsString {
        let mut pool = shard(hash).lock().unwrap();
        if let Some(found) = pool.find(hash, |entry| {
            entry.hash_bits_u32() == key && entry.as_units() == units
        }) {
            return found.clone();
        }
        let interned = new();
        pool.insert_unique(hash, interned.clone(), entry_pool_hash);
        interned
    }
    // port: RhinoStringPool#RhinoStringPool
    fn new() -> Self {
        Self
    }
}
impl Default for RhinoStringPool {
    fn default() -> Self {
        Self::new()
    }
}

/// Rust-only (performance divergence): Java keeps one array slot per string, replaced by the
/// interned string on first `get` (guarded by a bitset); here each string's interned form is set
/// once in its own cell, so a `get` after the first takes no lock. `get` and `stream` return what
/// Java's would.
pub struct LazyInternedStringList {
    pool: Vec<JsString>,
    interned: Vec<OnceLock<JsString>>,
}
impl LazyInternedStringList {
    // port: LazyInternedStringList#LazyInternedStringList
    pub fn new(pool: Vec<JsString>) -> Self {
        let interned = pool.iter().map(|_| OnceLock::new()).collect();
        Self { pool, interned }
    }
    // port: LazyInternedStringList#get
    pub fn get(&self, offset: i32) -> JsString {
        let offset = offset as usize;
        self.interned[offset]
            .get_or_init(|| RhinoStringPool::add_or_get(self.pool[offset].clone()))
            .clone()
    }
    // port: LazyInternedStringList#stream
    pub fn stream(&self) -> impl Iterator<Item = JsString> + '_ {
        self.pool
            .iter()
            .zip(&self.interned)
            .map(|(raw, interned)| interned.get().unwrap_or(raw).clone())
    }
}
pub struct WriteOnlyBitset {
    bits: Vec<AtomicI32>,
}
impl WriteOnlyBitset {
    const ADDRESS_BITS_PER_WORD: i32 = 5;
    // port: WriteOnlyBitset#WriteOnlyBitset
    pub fn new(size: i32) -> Self {
        let length = Self::word_index(size.wrapping_sub(1)).wrapping_add(1);
        assert!(length >= 0, "NegativeArraySizeException");
        Self {
            bits: (0..length).map(|_| AtomicI32::new(0)).collect(),
        }
    }
    // port: WriteOnlyBitset#set
    pub fn set(&self, offset: i32) {
        self.bits[Self::word_index(offset) as usize]
            .fetch_or(1i32.wrapping_shl(offset as u32), Ordering::SeqCst);
    }
    // port: WriteOnlyBitset#get
    pub fn get(&self, offset: i32) -> bool {
        self.bits[Self::word_index(offset) as usize].load(Ordering::SeqCst)
            & 1i32.wrapping_shl(offset as u32)
            != 0
    }
    // port: WriteOnlyBitset#wordIndex
    fn word_index(bit_index: i32) -> i32 {
        bit_index >> Self::ADDRESS_BITS_PER_WORD
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn narrow_keys_match_key_of_units() {
        for len in (0..=17usize).chain([511, 512, 513, 600]) {
            let narrow: Vec<u8> = (0..len)
                .map(|i| (i as u8).wrapping_mul(37).wrapping_add(11))
                .collect();
            let narrow_u16: Vec<u16> = narrow.iter().copied().map(u16::from).collect();
            assert_eq!(
                JsString::key_of_narrow_bytes(&narrow),
                JsString::key_of_units(&narrow_u16),
                "narrow len={len}"
            );
        }
    }

    #[test]
    fn intern_unique_packed_matches_add_or_get() {
        let mut samples: Vec<Vec<u16>> = vec![
            vec![],
            "window".encode_utf16().collect(),
            vec![0x00ff, 0x00e9, 0x0061],
            vec![0x0061, 0xd83d, 0xde42, 0x03b1],
            vec![0xdc00],
            vec![b'x' as u16; 600],
        ];
        samples.extend((0..500).map(|i| format!("packed{i}").encode_utf16().collect()));
        // Some of the strings are in the pool already, some are not.
        let before: Vec<JsString> = samples
            .iter()
            .step_by(3)
            .map(|units| RhinoStringPool::add_or_get_slice(units))
            .collect();
        let bytes = RhinoStringPool::pack_unique(samples.iter());
        let (permanent, refcounted) = RhinoStringPool::intern_unique_packed(&bytes);
        assert_eq!(permanent.len(), samples.len() + 1);
        assert!(permanent[0].is_none());
        for (i, units) in samples.iter().enumerate() {
            let entry = permanent[i + 1].unwrap_or_else(|| &refcounted[i]);
            assert_eq!(entry.as_units(), units);
            assert_eq!(entry.hash_bits_u32(), JsString::key_of_units(units));
            assert!(entry.ptr_eq(&RhinoStringPool::add_or_get_slice(units)));
        }
        for (entry, expected) in permanent[1..].iter().step_by(3).zip(&before) {
            assert!(entry.is_none_or(|entry| entry.ptr_eq(expected)));
        }
    }
}
