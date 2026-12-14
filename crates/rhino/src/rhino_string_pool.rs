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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit ab8910a:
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
const THREAD_CACHE_INITIAL_CAP: usize = 512;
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
#[inline]
fn units_eq_narrow(units: &[u16], narrow: &[u8]) -> bool {
    units.len() == narrow.len()
        && units
            .iter()
            .zip(narrow.iter())
            .all(|(&u, &b)| u == u16::from(b))
}
#[inline]
fn units_eq_wide_le(units: &[u16], wide_le: &[u8]) -> bool {
    units.len() * 2 == wide_le.len()
        && units
            .iter()
            .zip(wide_le.as_chunks::<2>().0.iter())
            .all(|(&u, &pair)| u == u16::from_le_bytes(pair))
}

fn shard(hash: u64) -> &'static Mutex<Interner> {
    let shards = INTERNER.get_or_init(|| {
        (0..1 << SHARD_BITS)
            .map(|_| Mutex::new(Interner::with_capacity(SHARD_INITIAL_CAP)))
            .collect()
    });
    // The table uses low bits for the bucket and high bits for the control tag. Keep
    // both available within each shard.
    &shards[(hash >> 32) as usize & ((1 << SHARD_BITS) - 1)]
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
        let _guard =
            Reset(THREAD_CACHE.replace(Some(Interner::with_capacity(THREAD_CACHE_INITIAL_CAP))));
        f()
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

    /// Rust-only (performance divergence): batch-interns a deduplicated table of packed interned
    /// strings (`header: u32 = (len << 1) | narrow`, followed by `len` narrow bytes or `len * 2`
    /// little-endian UTF-16 bytes) using at most one mutex lock per pool shard (64 locks total).
    pub(crate) fn intern_unique_from_packed(
        mut bytes: &[u8],
        count: usize,
    ) -> (Vec<JsString>, Vec<Option<&'static JsString>>) {
        let num_shards = 1usize << SHARD_BITS;
        let shard_mask = num_shards - 1;
        type PackedStringEntry<'a> = (usize, u32, u64, bool, &'a [u8]);
        let mut buckets: Vec<Vec<PackedStringEntry<'_>>> = (0..num_shards)
            .map(|_| Vec::with_capacity(count / num_shards + 8))
            .collect();
        for idx in 0..count {
            let (header_bytes, rest) = bytes
                .split_first_chunk::<4>()
                .expect("packed string header");
            let header = u32::from_le_bytes(*header_bytes);
            let narrow = header & 1 != 0;
            let len = (header >> 1) as usize;
            let byte_len = if narrow { len } else { len * 2 };
            let (data, rest) = rest.split_at(byte_len);
            bytes = rest;
            let key = if narrow {
                JsString::key_of_narrow_bytes(data)
            } else {
                JsString::key_of_wide_le_bytes(data)
            };
            let hash = pool_hash_from_key(key);
            let shard_idx = ((hash >> 32) as usize) & shard_mask;
            buckets[shard_idx].push((idx, key, hash, narrow, data));
        }
        assert!(bytes.is_empty(), "trailing bytes in packed string table");
        let shards = INTERNER.get_or_init(|| {
            (0..num_shards)
                .map(|_| Mutex::new(Interner::with_capacity(SHARD_INITIAL_CAP)))
                .collect()
        });
        let refcounted = refcounted_names();
        let mut out: Vec<JsString> = vec![JsString::default(); count];
        let mut out_static: Vec<Option<&'static JsString>> = vec![None; count];
        let mut scratch: Vec<u16> = Vec::new();
        for (shard_idx, entries) in buckets.into_iter().enumerate() {
            if entries.is_empty() {
                continue;
            }
            let mut pool = shards[shard_idx].lock().unwrap();
            pool.reserve(entries.len(), entry_pool_hash);
            for (out_idx, key, hash, narrow, data) in entries {
                let found = if narrow {
                    pool.find(hash, |entry| {
                        entry.hash_bits_u32() == key && units_eq_narrow(entry.as_units(), data)
                    })
                } else {
                    pool.find(hash, |entry| {
                        entry.hash_bits_u32() == key && units_eq_wide_le(entry.as_units(), data)
                    })
                };
                let s = if let Some(existing) = found {
                    existing.clone()
                } else {
                    scratch.clear();
                    if narrow {
                        scratch.extend(data.iter().copied().map(u16::from));
                    } else {
                        scratch.extend(
                            data.as_chunks::<2>()
                                .0
                                .iter()
                                .copied()
                                .map(u16::from_le_bytes),
                        );
                    }
                    let interned = if refcounted {
                        JsString::from_slice_with_key(key, &scratch)
                    } else {
                        JsString::interned_copy_with_key(key, &scratch)
                    };
                    pool.insert_unique(hash, interned.clone(), entry_pool_hash);
                    interned
                };
                out_static[out_idx] = s.as_static_ref();
                out[out_idx] = s;
            }
        }
        (out, out_static)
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
    fn narrow_and_wide_keys_match_key_of_units() {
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

            let wide_u16: Vec<u16> = (0..len)
                .map(|i| 0x0100u16.wrapping_add((i as u16).wrapping_mul(257)))
                .collect();
            let mut wide_le = Vec::with_capacity(len * 2);
            for &u in &wide_u16 {
                wide_le.extend_from_slice(&u.to_le_bytes());
            }
            assert_eq!(
                JsString::key_of_wide_le_bytes(&wide_le),
                JsString::key_of_units(&wide_u16),
                "wide len={len}"
            );
        }
    }

    #[test]
    fn intern_unique_from_packed_matches_add_or_get() {
        let mut bytes = Vec::new();
        let samples: [&[u16]; 4] = [
            &[],
            &[
                b'w' as u16,
                b'i' as u16,
                b'n' as u16,
                b'd' as u16,
                b'o' as u16,
                b'w' as u16,
            ],
            &[0x00ff, 0x00e9, 0x0061],
            &[0x0061, 0xd83d, 0xde42, 0x03b1],
        ];
        for units in samples {
            let narrow = units.iter().all(|&u| u <= 255);
            let header = ((units.len() as u32) << 1) | u32::from(narrow);
            bytes.extend_from_slice(&header.to_le_bytes());
            if narrow {
                bytes.extend(units.iter().map(|&u| u as u8));
            } else {
                for &u in units {
                    bytes.extend_from_slice(&u.to_le_bytes());
                }
            }
        }
        let (interned, statics) = RhinoStringPool::intern_unique_from_packed(&bytes, samples.len());
        assert_eq!(interned.len(), samples.len());
        for (i, units) in samples.iter().enumerate() {
            let expected = RhinoStringPool::add_or_get_slice(units);
            assert!(interned[i].ptr_eq(&expected));
            if let Some(st) = statics[i] {
                assert!(st.ptr_eq(&expected));
            }
        }
    }
}
