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

//! Java String's UTF-16 storage, including unpaired surrogate code units.
use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicU32, Ordering as AtomicOrdering},
};

/// Rust-only layout (performance divergence): a string carries a key next to the reference to its
/// code units, computed once when the string is made from the code units alone, so that equal
/// strings have equal keys. Hashing reads it without touching the code units, and strings with
/// different keys compare unequal without reading them. For a string of fewer than `LONG` units
/// the key is its `hashCode()` (Java's String caches it in the object), which `hashCode` reads.
/// For a longer string (a file's text, a source map, printed code: almost never hashed) the key is
/// made from the length and a few units, and `hashCode` computes the Java hash when first asked
/// (`long_hash_code`), as Java does for a string whose hash was not asked for yet.
///
/// A string interned by `RhinoStringPool` is `Interned`: the pool keeps its code units and a
/// canonical `&'static JsString` indexed by a 24-bit pool ID (packed into the 3 padding bytes
/// alongside the `u32` hash and enum tag, keeping `JsString` 24 bytes), so copies need no
/// reference counting, two interned strings compare equal by ID, and AST string nodes store an
/// 8-byte `&'static JsString` pointer directly. Every other string is `Shared`, a
/// reference-counted array.
#[derive(Clone)]
pub struct JsString(Repr);
#[derive(Clone)]
enum Repr {
    Interned(u32, [u8; 3], &'static [u16]),
    Shared(u32, Arc<[u16]>),
}
const _: () = assert!(std::mem::size_of::<JsString>() == 24);

const POOL_CHUNK_BITS: u32 = 10;
const POOL_CHUNK_LEN: usize = 1 << POOL_CHUNK_BITS;
const POOL_MAX_CHUNKS: usize = 4096;
static NEXT_INTERNED_ID: AtomicU32 = AtomicU32::new(0);
static INTERNED_CHUNKS: [OnceLock<Box<[OnceLock<JsString>; POOL_CHUNK_LEN]>>; POOL_MAX_CHUNKS] =
    [const { OnceLock::new() }; POOL_MAX_CHUNKS];

fn register_interned(hash: u32, units: &[u16]) -> JsString {
    let idx = NEXT_INTERNED_ID.fetch_add(1, AtomicOrdering::Relaxed) as usize;
    let chunk_idx = idx >> POOL_CHUNK_BITS;
    assert!(
        chunk_idx < POOL_MAX_CHUNKS,
        "exceeded maximum interned string table capacity"
    );
    let id = [idx as u8, (idx >> 8) as u8, (idx >> 16) as u8];
    let leaked_units: &'static [u16] = Box::leak(units.into());
    let js = JsString(Repr::Interned(hash, id, leaked_units));
    let chunk = INTERNED_CHUNKS[chunk_idx]
        .get_or_init(|| Box::new(std::array::from_fn(|_| OnceLock::new())));
    let _ = chunk[idx & (POOL_CHUNK_LEN - 1)].set(js.clone());
    js
}

impl Default for JsString {
    fn default() -> Self {
        // Rust-only (performance divergence): one shared empty string (see `From<&str>`).
        empty()
    }
}
/// Rust-only: the shared empty string (Java's `""` literal is one interned object): the string
/// pool's entry, which is copied without a reference count, so that threads making empty
/// strings do not contend for one count.
fn empty() -> JsString {
    static EMPTY: std::sync::LazyLock<JsString> = std::sync::LazyLock::new(|| {
        crate::rhino_string_pool::RhinoStringPool::add_or_get(JsString::from_slice(&[]))
    });
    EMPTY.clone()
}
pub(crate) fn empty_static() -> Option<&'static JsString> {
    static EMPTY: std::sync::LazyLock<Option<&'static JsString>> =
        std::sync::LazyLock::new(|| empty().as_static_ref());
    *EMPTY
}
/// Rust-only (performance divergence): the length from which a string's key is not its
/// `hashCode()` (see `JsString`).
pub(crate) const LONG: usize = 512;
impl JsString {
    pub fn from_units(units: impl Into<Vec<u16>>) -> Self {
        let units: Vec<u16> = units.into();
        Self(Repr::Shared(Self::key(&units), units.into()))
    }
    /// Rust-only: a string of the code units `units`.
    pub fn from_slice(units: &[u16]) -> Self {
        Self(Repr::Shared(Self::key(units), units.into()))
    }
    /// Rust-only (performance divergence): the string with one code unit per byte of `bytes`
    /// (ISO-8859-1, and ASCII text in any ASCII-compatible charset), made straight in an array of
    /// the exact size: one allocation and no copy of a buffer (`from_units` copies its vector).
    pub fn from_latin1(bytes: &[u8]) -> Self {
        let key = Self::key_of_narrow_bytes(bytes);
        let units: Arc<[u16]> = bytes.iter().map(|&b| u16::from(b)).collect();
        Self(Repr::Shared(key, units))
    }
    /// Rust-only (performance divergence): the string of `len` code units that `fill` writes,
    /// made in an array of the exact size (zeroed first: the array is not shared yet, so `fill`
    /// gets it mutably without unsafe code).
    fn filled(len: usize, fill: impl FnOnce(&mut [u16])) -> Self {
        let mut units: Arc<[u16]> = std::iter::repeat_n(0, len).collect();
        fill(Arc::get_mut(&mut units).expect("a new array has one owner"));
        Self(Repr::Shared(Self::key(&units), units))
    }
    /// Rust-only: the key of a string of the code units `units` (see `JsString`): their
    /// `hashCode()` if there are fewer than `LONG`, else a mix of the length and sixteen units
    /// (eight from the start, eight from the end; `long_key`).
    #[inline]
    pub fn key_of_units(units: &[u16]) -> u32 {
        Self::key(units)
    }
    /// Rust-only (performance divergence): exact same key as `key_of_units` computed directly on
    /// narrow (Latin-1 / ASCII) byte data without expanding to `Vec<u16>`.
    #[inline]
    pub(crate) fn key_of_narrow_bytes(bytes: &[u8]) -> u32 {
        if bytes.len() < LONG {
            Self::java_hash_narrow(bytes)
        } else {
            Self::long_key_narrow(bytes)
        }
    }
    /// Rust-only (performance divergence): exact same key as `key_of_units` computed directly on
    /// little-endian UTF-16 bytes without expanding to `Vec<u16>`.
    #[inline]
    pub(crate) fn key_of_wide_le_bytes(bytes: &[u8]) -> u32 {
        let len = bytes.len() / 2;
        if len < LONG {
            Self::java_hash_wide_le(bytes)
        } else {
            Self::long_key_wide_le(bytes)
        }
    }
    #[inline]
    fn key(units: &[u16]) -> u32 {
        if units.len() < LONG {
            Self::java_hash(units)
        } else {
            Self::long_key(units)
        }
    }
    #[inline(never)]
    fn long_key(units: &[u16]) -> u32 {
        let (head, tail) = (&units[..8], &units[units.len() - 8..]);
        head.iter().chain(tail).fold(units.len() as u32, |k, &u| {
            k.wrapping_mul(31).wrapping_add(u32::from(u))
        })
    }
    #[inline(never)]
    fn long_key_narrow(bytes: &[u8]) -> u32 {
        let (head, tail) = (&bytes[..8], &bytes[bytes.len() - 8..]);
        head.iter().chain(tail).fold(bytes.len() as u32, |k, &b| {
            k.wrapping_mul(31).wrapping_add(u32::from(b))
        })
    }
    #[inline(never)]
    fn long_key_wide_le(bytes: &[u8]) -> u32 {
        let len = bytes.len() / 2;
        let head = bytes[..16].as_chunks::<2>().0;
        let tail = bytes[bytes.len() - 16..].as_chunks::<2>().0;
        head.iter().chain(tail).fold(len as u32, |k, &pair| {
            k.wrapping_mul(31)
                .wrapping_add(u32::from(u16::from_le_bytes(pair)))
        })
    }
    fn java_hash_narrow(bytes: &[u8]) -> u32 {
        const P2: i32 = 31 * 31;
        const P3: i32 = P2 * 31;
        const P4: i32 = P3 * 31;
        let (chunks, tail) = bytes.as_chunks::<4>();
        let mut h = 0i32;
        for c in chunks {
            h = h
                .wrapping_mul(P4)
                .wrapping_add(i32::from(c[0]).wrapping_mul(P3))
                .wrapping_add(i32::from(c[1]).wrapping_mul(P2))
                .wrapping_add(i32::from(c[2]).wrapping_mul(31))
                .wrapping_add(i32::from(c[3]));
        }
        tail.iter()
            .fold(h, |h, &b| h.wrapping_mul(31).wrapping_add(i32::from(b))) as u32
    }
    fn java_hash_wide_le(bytes: &[u8]) -> u32 {
        let (pairs, _) = bytes.as_chunks::<2>();
        let mut h = 0i32;
        for &pair in pairs {
            h = h
                .wrapping_mul(31)
                .wrapping_add(i32::from(u16::from_le_bytes(pair)));
        }
        h as u32
    }
    /// Rust-only: `String#hashCode` of `units`, `Σ units[i]·31^(n-1-i)` (mod 2^32).
    fn java_hash(units: &[u16]) -> u32 {
        // Rust-only (performance divergence): sixteen units per step (`h·31^16` plus the dot
        // product of the units with `31^15 .. 31^0`, the same sum mod 2^32), which the compiler
        // can vectorize, then four per step: the chain of dependent multiplications is short.
        const fn powers() -> [i32; 16] {
            let mut p = [1i32; 16];
            let mut i = 15;
            while i > 0 {
                p[i - 1] = p[i].wrapping_mul(31);
                i -= 1;
            }
            p
        }
        const POW: [i32; 16] = powers();
        const P16: i32 = POW[0].wrapping_mul(31);
        const P2: i32 = 31 * 31;
        const P3: i32 = P2 * 31;
        const P4: i32 = P3 * 31;
        let (blocks, rem) = units.as_chunks::<16>();
        let mut h = 0i32;
        for block in blocks {
            let dot = block.iter().zip(POW).fold(0i32, |sum, (&u, p)| {
                sum.wrapping_add(i32::from(u).wrapping_mul(p))
            });
            h = h.wrapping_mul(P16).wrapping_add(dot);
        }
        let (chunks, tail) = rem.as_chunks::<4>();
        for c in chunks {
            h = h
                .wrapping_mul(P4)
                .wrapping_add(i32::from(c[0]).wrapping_mul(P3))
                .wrapping_add(i32::from(c[1]).wrapping_mul(P2))
                .wrapping_add(i32::from(c[2]).wrapping_mul(31))
                .wrapping_add(i32::from(c[3]));
        }
        tail.iter()
            .fold(h, |h, c| h.wrapping_mul(31).wrapping_add(i32::from(*c))) as u32
    }
    /// Rust-only: whether the string pool made this string.
    #[inline]
    pub(crate) fn is_interned(&self) -> bool {
        matches!(self.0, Repr::Interned(..))
    }
    /// Rust-only (performance divergence): 24-bit pool ID of an interned string (`None` for
    /// non-interned `Shared` strings), allowing compact ID tables (such as `Ast::original_name`
    /// and source-map `MappingNames`) without hashing or cloning `JsString`s.
    #[inline]
    pub fn interned_pool_id(&self) -> Option<u32> {
        match self.0 {
            Repr::Interned(_, id, _) => {
                Some(u32::from(id[0]) | (u32::from(id[1]) << 8) | (u32::from(id[2]) << 16))
            }
            Repr::Shared(..) => None,
        }
    }
    /// Rust-only (performance divergence): recover the canonical `&'static JsString` for an
    /// `interned_pool_id` returned by `RhinoStringPool`.
    #[inline]
    pub fn from_interned_id_ref(idx: u32) -> &'static JsString {
        let idx = idx as usize;
        let chunk = INTERNED_CHUNKS[idx >> POOL_CHUNK_BITS]
            .get()
            .expect("valid interned chunk");
        chunk[idx & (POOL_CHUNK_LEN - 1)]
            .get()
            .expect("valid interned slot")
    }
    /// Rust-only (performance divergence): canonical `&'static JsString` handle for an interned
    /// string, allowing `Ast::strings` to store an 8-byte pointer per node instead of a 24-byte
    /// inline `JsString`.
    #[inline]
    pub(crate) fn as_static_ref(&self) -> Option<&'static JsString> {
        match self.0 {
            Repr::Interned(_, id, _) => {
                let idx =
                    usize::from(id[0]) | (usize::from(id[1]) << 8) | (usize::from(id[2]) << 16);
                let chunk = INTERNED_CHUNKS[idx >> POOL_CHUNK_BITS].get()?;
                chunk[idx & (POOL_CHUNK_LEN - 1)].get()
            }
            Repr::Shared(..) => None,
        }
    }
    /// Rust-only: an interned copy of this string whose code units live for the rest of the
    /// process, for the string pool.
    pub(crate) fn leak_interned(&self) -> Self {
        register_interned(self.hash_bits(), self.as_units())
    }
    /// A pool entry for code units with a precomputed `JsString::key_of_units` hash.
    pub(crate) fn interned_copy_with_key(hash: u32, units: &[u16]) -> Self {
        register_interned(hash, units)
    }
    /// A non-interned string for code units with a precomputed `JsString::key_of_units` hash.
    pub(crate) fn from_slice_with_key(hash: u32, units: &[u16]) -> Self {
        Self(Repr::Shared(hash, units.into()))
    }
    /// The cached key used by `Hash`. Equal strings always have equal keys, but
    /// collisions still require an equality check. Long strings use a sampled
    /// key, so use `hash_code` where Java's exact hash is observable.
    #[inline]
    pub fn hash_bits_u32(&self) -> u32 {
        self.hash_bits()
    }
    #[inline]
    fn hash_bits(&self) -> u32 {
        match &self.0 {
            Repr::Interned(hash, _, _) | Repr::Shared(hash, _) => *hash,
        }
    }
    #[inline]
    pub fn as_units(&self) -> &[u16] {
        match &self.0 {
            Repr::Interned(_, _, units) => units,
            Repr::Shared(_, units) => units,
        }
    }
    #[inline]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Repr::Interned(_, _, a), Repr::Interned(_, _, b)) => {
                std::ptr::eq(a.as_ptr(), b.as_ptr())
            }
            (Repr::Shared(_, a), Repr::Shared(_, b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
    // port: String#length
    #[inline]
    pub fn length(&self) -> usize {
        self.as_units().len()
    }
    // port: String#charAt
    pub fn char_at(&self, i: usize) -> u16 {
        self.as_units()[i]
    }
    // port: String#codePointAt
    pub fn code_point_at(&self, i: usize) -> u32 {
        let c = self.char_at(i);
        if (0xd800..=0xdbff).contains(&c) && i + 1 < self.length() {
            let d = self.char_at(i + 1);
            if (0xdc00..=0xdfff).contains(&d) {
                return 0x10000 + ((c as u32 - 0xd800) << 10) + (d as u32 - 0xdc00);
            }
        }
        c as u32
    }
    // port: String#substring(int, int)
    pub fn substring(&self, b: usize, e: usize) -> Self {
        assert!(b <= e);
        if b == 0 && e == self.length() {
            self.clone()
        } else {
            Self::from_slice(&self.as_units()[b..e])
        }
    }
    // port: String#substring(int)
    pub fn substring_from(&self, b: usize) -> Self {
        self.substring(b, self.length())
    }
    // port: String#indexOf(String)
    #[inline]
    pub fn index_of(&self, needle: impl JsStrLike) -> i32 {
        self.index_of_from(needle, 0)
    }
    // port: String#indexOf(String, int)
    #[inline]
    pub fn index_of_from(&self, needle: impl JsStrLike, from: i32) -> i32 {
        let units = self.as_units();
        let b = (from.max(0) as usize).min(units.len());
        needle.find_in(&units[b..]).map_or(-1, |i| (b + i) as i32)
    }
    // port: String#indexOf(int)
    pub fn index_of_char(&self, c: u16) -> i32 {
        self.as_units()
            .iter()
            .position(|v| *v == c)
            .map_or(-1, |i| i as i32)
    }
    // port: String#lastIndexOf(int)
    pub fn last_index_of_char(&self, c: u16) -> i32 {
        self.as_units()
            .iter()
            .rposition(|v| *v == c)
            .map_or(-1, |i| i as i32)
    }
    // port: String#lastIndexOf(String)
    pub fn last_index_of(&self, needle: impl JsStrLike) -> i32 {
        needle.with_units(|needle| {
            if needle.is_empty() {
                return self.length() as i32;
            }
            if needle.len() > self.length() {
                return -1;
            }
            self.as_units()
                .windows(needle.len())
                .rposition(|value| value == needle)
                .map_or(-1, |index| index as i32)
        })
    }
    // port: String#startsWith
    #[inline]
    pub fn starts_with(&self, s: impl JsStrLike) -> bool {
        // (Any string form: callers need not allocate a JsString for a literal.)
        s.is_prefix_of(self.as_units())
    }
    // port: String#endsWith
    #[inline]
    pub fn ends_with(&self, s: impl JsStrLike) -> bool {
        s.is_suffix_of(self.as_units())
    }
    // port: String#isEmpty
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.as_units().is_empty()
    }
    // port: String#hashCode
    #[inline]
    pub fn hash_code(&self) -> i32 {
        if self.length() >= LONG {
            return long_hash_code(self);
        }
        self.hash_bits() as i32
    }
    // port: String#compareTo
    pub fn compare_to(&self, s: &Self) -> i32 {
        for (a, b) in self.as_units().iter().zip(s.as_units().iter()) {
            if a != b {
                return *a as i32 - *b as i32;
            }
        }
        (self.length() as i32).wrapping_sub(s.length() as i32)
    }
    // port: String#concat
    pub fn concat(&self, s: &Self) -> Self {
        if s.is_empty() {
            return self.clone();
        }
        // Rust-only (performance divergence): the units of both strings are copied straight into
        // an array of the exact size (no growing buffer, no copy of one).
        let (a, b) = (self.as_units(), s.as_units());
        Self::filled(a.len() + b.len(), |units| {
            units[..a.len()].copy_from_slice(a);
            units[a.len()..].copy_from_slice(b);
        })
    }
    /// Rust-only (performance divergence): concatenate two spellings around
    /// a single UTF-16 separator in one allocation, without a temporary prefix.
    pub fn concat_with_separator(&self, separator: u16, other: &Self) -> Self {
        let (head, tail) = (self.as_units(), other.as_units());
        Self::filled(head.len() + 1 + tail.len(), |units| {
            units[..head.len()].copy_from_slice(head);
            units[head.len()] = separator;
            units[head.len() + 1..].copy_from_slice(tail);
        })
    }

    // port: String#replace(CharSequence,CharSequence)
    pub fn replace(&self, target: &Self, replacement: &Self) -> Self {
        let mut result = Vec::new();
        if target.is_empty() {
            result.extend_from_slice(replacement.as_units());
            for &unit in self.as_units() {
                result.push(unit);
                result.extend_from_slice(replacement.as_units());
            }
            return Self::from_units(result);
        }
        let mut position = self.index_of(target);
        if position < 0 {
            return self.clone();
        }
        let mut cursor = 0;
        while position >= 0 {
            let at = position as usize;
            result.extend_from_slice(&self.as_units()[cursor..at]);
            result.extend_from_slice(replacement.as_units());
            cursor = at + target.length();
            position = self.index_of_from(target, cursor as i32);
        }
        result.extend_from_slice(&self.as_units()[cursor..]);
        Self::from_units(result)
    }
    /// Explicitly lossy UTF-8 convenience conversion; Java strings stay in `as_units()`.
    pub fn to_string_lossy(&self) -> String {
        let units = self.as_units();
        crate::java_lang::charset::ascii_string(units)
            .unwrap_or_else(|| String::from_utf16_lossy(units))
    }
}
/// Rust-only (performance divergence): `hashCode()` of a string of at least `LONG` units, computed
/// when first asked for and then kept, by contents, for the rest of the process. The lock makes the
/// computation happen once for each contents, whichever threads ask. Long strings are almost never
/// asked for their hash (no time on the `chunks` benchmark), so a shared table is enough; the
/// strings it keeps alive are the few that were asked.
#[cold]
#[inline(never)]
fn long_hash_code(s: &JsString) -> i32 {
    static HASHES: std::sync::LazyLock<
        std::sync::Mutex<crate::fast_hash::IndexMap<JsString, i32>>,
    > = std::sync::LazyLock::new(Default::default);
    let mut hashes = HASHES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(&hash) = hashes.get(s) {
        return hash;
    }
    let hash = JsString::java_hash(s.as_units()) as i32;
    hashes.insert(s.clone(), hash);
    hash
}
/// Rust-only (performance divergence): the first index of `needle` (non-empty) in `hay`, as
/// `String#indexOf` finds it: scans for the first unit, then compares the rest (Java's loop does
/// the same; a window-by-window slice compare costs a call per position).
fn find_units(hay: &[u16], needle: &[u16]) -> Option<usize> {
    let (&first, rest) = needle.split_first()?;
    let last_start = hay.len().checked_sub(needle.len())?;
    let mut i = 0;
    while i <= last_start {
        let off = hay[i..=last_start].iter().position(|u| *u == first)?;
        let at = i + off;
        if hay[at + 1..at + needle.len()] == *rest {
            return Some(at);
        }
        i = at + 1;
    }
    None
}
/// Rust-only (performance divergence): find an ASCII needle directly in a UTF-16 slice without
/// copying the needle into a temporary UTF-16 buffer.
#[inline]
fn find_ascii_in_units(hay: &[u16], needle: &[u8]) -> Option<usize> {
    let (&first, rest) = needle.split_first()?;
    let first_u16 = u16::from(first);
    let last_start = hay.len().checked_sub(needle.len())?;
    let mut i = 0;
    while i <= last_start {
        let off = hay[i..=last_start].iter().position(|&u| u == first_u16)?;
        let at = i + off;
        if hay[at + 1..at + needle.len()]
            .iter()
            .zip(rest)
            .all(|(&u, &b)| u == u16::from(b))
        {
            return Some(at);
        }
        i = at + 1;
    }
    None
}
/// Rust-only: a string argument compared against JS strings without allocating a `JsString`
/// (Java passes `String`s, which need no conversion).
pub trait JsStrLike {
    /// Calls `f` with the UTF-16 code units of the string.
    fn with_units<R>(&self, f: impl FnOnce(&[u16]) -> R) -> R;
    /// Whether `units` begin with the code units of the string.
    fn is_prefix_of(&self, units: &[u16]) -> bool {
        self.with_units(|s| units.starts_with(s))
    }
    /// Whether `units` end with the code units of the string.
    fn is_suffix_of(&self, units: &[u16]) -> bool {
        self.with_units(|s| units.ends_with(s))
    }
    /// Whether `units` are the code units of the string.
    fn equals_units(&self, units: &[u16]) -> bool {
        self.with_units(|s| s == units)
    }
    /// First index of this string's code units in `hay`, or `None`.
    fn find_in(&self, hay: &[u16]) -> Option<usize> {
        self.with_units(|needle| {
            if needle.is_empty() {
                return Some(0);
            }
            if needle.len() > hay.len() {
                return None;
            }
            find_units(hay, needle)
        })
    }
}
/// Whether the code units of `s`, which is not ASCII, are `units`.
#[cold]
#[inline(never)]
fn non_ascii_equals_units(s: &str, units: &[u16]) -> bool {
    units.iter().copied().eq(s.encode_utf16())
}
#[cold]
#[inline(never)]
fn non_ascii_is_prefix_of(s: &str, units: &[u16]) -> bool {
    s.with_units(|own| units.starts_with(own))
}
#[cold]
#[inline(never)]
fn non_ascii_is_suffix_of(s: &str, units: &[u16]) -> bool {
    s.with_units(|own| units.ends_with(own))
}
#[cold]
#[inline(never)]
fn non_ascii_find_in(s: &str, hay: &[u16]) -> Option<usize> {
    s.with_units(|needle| {
        if needle.is_empty() {
            return Some(0);
        }
        if needle.len() > hay.len() {
            return None;
        }
        find_units(hay, needle)
    })
}
impl JsStrLike for str {
    /// Rust-only (performance divergence): inlined, so that for a literal (nearly every caller)
    /// its length and whether it is ASCII are known where it is compared.
    #[inline]
    fn equals_units(&self, units: &[u16]) -> bool {
        // A str of n bytes has n UTF-16 code units if it is ASCII, fewer otherwise. With n units,
        // it is equal only if every byte is ASCII and equal to its unit.
        if units.len() == self.len() {
            return units
                .iter()
                .zip(self.bytes())
                .all(|(&unit, byte)| unit < 0x80 && unit == u16::from(byte));
        }
        units.len() < self.len() && !self.is_ascii() && non_ascii_equals_units(self, units)
    }
    /// Rust-only (performance divergence): inlined so literal prefixes constant-fold `is_ascii()`,
    /// length, and first unit into a 2-instruction fast rejection.
    #[inline]
    fn is_prefix_of(&self, units: &[u16]) -> bool {
        if self.is_ascii() {
            let bytes = self.as_bytes();
            if bytes.is_empty() {
                return true;
            }
            if units.len() < bytes.len() || units[0] != u16::from(bytes[0]) {
                return false;
            }
            return bytes[1..]
                .iter()
                .zip(&units[1..bytes.len()])
                .all(|(&b, &u)| u == u16::from(b));
        }
        non_ascii_is_prefix_of(self, units)
    }
    #[inline]
    fn is_suffix_of(&self, units: &[u16]) -> bool {
        if self.is_ascii() {
            let bytes = self.as_bytes();
            if bytes.is_empty() {
                return true;
            }
            if units.len() < bytes.len()
                || units[units.len() - 1] != u16::from(bytes[bytes.len() - 1])
            {
                return false;
            }
            let start = units.len() - bytes.len();
            return bytes[..bytes.len() - 1]
                .iter()
                .zip(&units[start..units.len() - 1])
                .all(|(&b, &u)| u == u16::from(b));
        }
        non_ascii_is_suffix_of(self, units)
    }
    #[inline]
    fn find_in(&self, hay: &[u16]) -> Option<usize> {
        if self.is_ascii() {
            let bytes = self.as_bytes();
            if bytes.is_empty() {
                return Some(0);
            }
            return find_ascii_in_units(hay, bytes);
        }
        non_ascii_find_in(self, hay)
    }
    fn with_units<R>(&self, f: impl FnOnce(&[u16]) -> R) -> R {
        // A str of n bytes has at most n UTF-16 code units.
        let mut buf = [0u16; 128];
        if self.len() <= buf.len() {
            let mut n = 0;
            for unit in self.encode_utf16() {
                buf[n] = unit;
                n += 1;
            }
            f(&buf[..n])
        } else {
            f(&self.encode_utf16().collect::<Vec<_>>())
        }
    }
}
impl JsStrLike for String {
    fn with_units<R>(&self, f: impl FnOnce(&[u16]) -> R) -> R {
        self.as_str().with_units(f)
    }
    #[inline]
    fn equals_units(&self, units: &[u16]) -> bool {
        self.as_str().equals_units(units)
    }
    #[inline]
    fn is_prefix_of(&self, units: &[u16]) -> bool {
        self.as_str().is_prefix_of(units)
    }
    #[inline]
    fn is_suffix_of(&self, units: &[u16]) -> bool {
        self.as_str().is_suffix_of(units)
    }
    #[inline]
    fn find_in(&self, hay: &[u16]) -> Option<usize> {
        self.as_str().find_in(hay)
    }
}
impl JsStrLike for JsString {
    #[inline]
    fn with_units<R>(&self, f: impl FnOnce(&[u16]) -> R) -> R {
        f(self.as_units())
    }
}
impl<T: JsStrLike + ?Sized> JsStrLike for &T {
    #[inline]
    fn with_units<R>(&self, f: impl FnOnce(&[u16]) -> R) -> R {
        (**self).with_units(f)
    }
    #[inline]
    fn equals_units(&self, units: &[u16]) -> bool {
        (**self).equals_units(units)
    }
    #[inline]
    fn is_prefix_of(&self, units: &[u16]) -> bool {
        (**self).is_prefix_of(units)
    }
    #[inline]
    fn is_suffix_of(&self, units: &[u16]) -> bool {
        (**self).is_suffix_of(units)
    }
    #[inline]
    fn find_in(&self, hay: &[u16]) -> Option<usize> {
        (**self).find_in(hay)
    }
}
impl From<&str> for JsString {
    fn from(s: &str) -> Self {
        // Rust-only (performance divergence): Java's "" literal is one interned object; share one
        // empty string instead of allocating one per conversion.
        if s.is_empty() {
            return empty();
        }
        // Rust-only (performance divergence): ASCII text (nearly all) has one code unit per byte,
        // so the code units go straight into an array of the exact size (one allocation, no
        // re-growth).
        if s.is_ascii() {
            let key = Self::key_of_narrow_bytes(s.as_bytes());
            let units: Arc<[u16]> = s.bytes().map(u16::from).collect();
            return Self(Repr::Shared(key, units));
        }
        let mut units = Vec::with_capacity(s.len());
        units.extend(s.encode_utf16());
        Self::from_units(units)
    }
}
impl From<String> for JsString {
    fn from(s: String) -> Self {
        Self::from(s.as_str())
    }
}
impl From<&JsString> for JsString {
    fn from(s: &JsString) -> Self {
        s.clone()
    }
}
impl JsString {
    /// Rust-only (performance divergence): out-of-line slow path for `PartialEq` when at least one
    /// operand is non-interned (`Shared`), keeping the hot interned fast path small enough to
    /// inline into hash-table probes.
    #[cold]
    #[inline(never)]
    fn eq_slow(&self, s: &Self) -> bool {
        self.ptr_eq(s) || self.as_units() == s.as_units()
    }
}
impl PartialEq for JsString {
    #[inline]
    fn eq(&self, s: &Self) -> bool {
        match (&self.0, &s.0) {
            (Repr::Interned(_, _, a), Repr::Interned(_, _, b)) => {
                std::ptr::eq(a.as_ptr(), b.as_ptr())
            }
            _ => self.hash_bits() == s.hash_bits() && self.eq_slow(s),
        }
    }
}
impl Eq for JsString {}
impl Hash for JsString {
    #[inline]
    fn hash<H: Hasher>(&self, h: &mut H) {
        h.write_u32(self.hash_bits());
    }
}
/// Rust-only (performance divergence): borrows a `&[u16]` slice with its precomputed `JsString`
/// hash key so `IndexMap<JsString, _>` / `LookupMap<JsString, _>` can look up prefixes or
/// substrings (e.g. the root of a qualified name) without allocating a temporary `JsString`.
#[derive(Clone, Copy)]
pub struct UnitsKey<'a> {
    hash: u32,
    units: &'a [u16],
}
impl<'a> UnitsKey<'a> {
    #[inline]
    pub fn new(units: &'a [u16]) -> Self {
        Self {
            hash: JsString::key(units),
            units,
        }
    }
    #[inline]
    pub fn as_units(&self) -> &'a [u16] {
        self.units
    }
    #[inline]
    pub fn equals_js_string(&self, other: &JsString) -> bool {
        self.hash == other.hash_bits() && self.units == other.as_units()
    }
}
impl Hash for UnitsKey<'_> {
    #[inline]
    fn hash<H: Hasher>(&self, h: &mut H) {
        h.write_u32(self.hash);
    }
}
impl indexmap::Equivalent<JsString> for UnitsKey<'_> {
    #[inline]
    fn equivalent(&self, key: &JsString) -> bool {
        self.equals_js_string(key)
    }
}
impl hashbrown::Equivalent<JsString> for UnitsKey<'_> {
    #[inline]
    fn equivalent(&self, key: &JsString) -> bool {
        self.equals_js_string(key)
    }
}
impl Ord for JsString {
    fn cmp(&self, s: &Self) -> Ordering {
        if self.ptr_eq(s) {
            return Ordering::Equal;
        }
        self.as_units().cmp(s.as_units())
    }
}
impl PartialOrd for JsString {
    fn partial_cmp(&self, s: &Self) -> Option<Ordering> {
        Some(self.cmp(s))
    }
}
impl PartialEq<str> for JsString {
    #[inline]
    fn eq(&self, s: &str) -> bool {
        // Rust-only fast path (performance divergence): an ASCII str has one code unit per byte,
        // so a string of another length differs without converting the str.
        s.equals_units(self.as_units())
    }
}
impl PartialEq<&str> for JsString {
    #[inline]
    fn eq(&self, s: &&str) -> bool {
        self == *s
    }
}
impl fmt::Display for JsString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Display is UTF-8 output: use Java's encoder replacement, not a source-string conversion.
        f.write_str(&crate::java_lang::charset::utf8_encoded_text(
            self.as_units(),
        ))
    }
}
impl fmt::Debug for JsString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("JsString").field(&self.as_units()).finish()
    }
}

#[cfg(test)]
mod java_hash_tests {
    use super::JsString;

    #[test]
    fn java_hash_is_java_string_hash_code() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        for len in (0..70).chain([255, 256, 1000, 4097]) {
            let units: Vec<u16> = (0..len)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    seed as u16
                })
                .collect();
            let expected = units
                .iter()
                .fold(0i32, |h, &u| h.wrapping_mul(31).wrapping_add(i32::from(u)));
            assert_eq!(JsString::java_hash(&units), expected as u32, "{len}");
            // `hashCode` gives it for strings of every length, also when asked again.
            let s = JsString::from_slice(&units);
            assert_eq!(s.hash_code(), expected, "{len}");
            assert_eq!(s.clone().hash_code(), expected, "{len}");
            assert_eq!(JsString::from_slice(&units).hash_code(), expected, "{len}");
        }
    }

    /// Strings of `LONG` units and more: equal strings, however made, are equal, hash alike and
    /// give Java's hash; strings that differ only between the units the key reads are unequal.
    #[test]
    fn long_strings_compare_and_hash_by_contents() {
        use crate::rhino_string_pool::RhinoStringPool;
        use std::hash::BuildHasher;
        let hash_of = |s: &JsString| crate::fast_hash::FastBuildHasher::default().hash_one(s);
        for len in [super::LONG - 1, super::LONG, super::LONG + 1, 5000] {
            let text: String = (0..len)
                .map(|i| char::from(b'a' + (i % 26) as u8))
                .collect();
            let units: Vec<u16> = text.encode_utf16().collect();
            let made = [
                JsString::from(text.as_str()),
                JsString::from_units(units.clone()),
                JsString::from_slice(&units),
                JsString::from_latin1(text.as_bytes()),
                JsString::from_slice(&units[..len / 2])
                    .concat(&JsString::from_slice(&units[len / 2..])),
                RhinoStringPool::add_or_get(JsString::from_slice(&units)),
            ];
            let expected = units
                .iter()
                .fold(0i32, |h, &u| h.wrapping_mul(31).wrapping_add(i32::from(u)));
            for a in &made {
                assert_eq!(a.hash_code(), expected, "{len}");
                for b in &made {
                    assert!(a == b, "{len}");
                    assert_eq!(hash_of(a), hash_of(b), "{len}");
                }
            }
            let mut other = units.clone();
            other[len / 2] = u16::from(b'#');
            let other = JsString::from_units(other);
            assert!(made[0] != other, "{len}");
            assert_eq!(made[0].cmp(&other), units[len / 2].cmp(&u16::from(b'#')));
            // Namespace lookups borrow the portion before a dot, including when
            // two roots differ only in units skipped by the long-string key.
            let mut roots = crate::fast_hash::LookupSet::default();
            roots.insert(made[0].clone());
            let qualified = made[0].concat(&JsString::from(".property"));
            assert!(roots.contains(&super::UnitsKey::new(&qualified.as_units()[..len])));
            assert!(!roots.contains(&super::UnitsKey::new(other.as_units())));
        }
    }
}

#[cfg(test)]
mod equals_units_tests {
    use super::JsStrLike;

    #[test]
    fn equals_units_is_equality_of_utf16_code_units() {
        let cases = [
            "",
            "a",
            "ab",
            "arguments",
            "JSCompiler_renameProperty",
            "é",
            "aé",
            "😀",
            "a😀b",
        ];
        for s in cases {
            for t in cases {
                let units: Vec<u16> = t.encode_utf16().collect();
                assert_eq!(s.equals_units(&units), s == t, "{s:?} vs {t:?}");
                assert_eq!(s.to_owned().equals_units(&units), s == t);
                let reference = s.with_units(|own| own == units.as_slice());
                assert_eq!(s.equals_units(&units), reference);
            }
        }
        for s in cases {
            for t in cases {
                let units: Vec<u16> = t.encode_utf16().collect();
                let expected = units.starts_with(&s.encode_utf16().collect::<Vec<_>>());
                assert_eq!(s.is_prefix_of(&units), expected, "{s:?} prefix of {t:?}");
            }
        }
        // Units equal to the bytes of a str's UTF-8 encoding are not its code units.
        assert!(!"é".equals_units(&[0xc3, 0xa9]));
        assert!(!"aé".equals_units(&[0x61, 0xc3, 0xa9]));
        assert!("aé".equals_units(&[0x61, 0xe9]));
        // A lone surrogate is never the encoding of a str.
        assert!(!"a".equals_units(&[0xd800]));
        assert!(!"ab".equals_units(&[u16::from(b'a'), 0xdc00]));
    }
}
