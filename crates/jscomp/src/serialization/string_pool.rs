/*
 * Copyright 2021 The Closure Compiler Authors.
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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 9e36fe5:
//   src/com/google/javascript/jscomp/serialization/StringPool.java.

//! Port of serialization/StringPool.java.
use super::protobuf::CodedInputStream;
use super::typed_ast_proto::StringPoolProto;
use super::wtf8::Wtf8;
use closure_rhino::check_state;
use closure_rhino::fast_hash::IndexMap;
use closure_rhino::js_string::JsString;
use closure_rhino::rhino_string_pool::{LazyInternedStringList, RhinoStringPool};
use std::sync::{Arc, LazyLock, OnceLock};

enum StringPoolStorage {
    Eager(LazyInternedStringList),
    /// Rust-only (performance divergence): zero-copy slices into embedded `runtime_libs.typedast`
    /// bytes decoded and interned lazily per offset on `get(offset)`, materializing a full
    /// `LazyInternedStringList` only if `get_interned_strings()` is called.
    LazyStatic {
        slices: Box<[&'static [u8]]>,
        interned: Box<[OnceLock<JsString>]>,
        eager_list: OnceLock<LazyInternedStringList>,
    },
}

/// Rust-only (performance divergence): decodes and interns an ASCII slice via a stack buffer and
/// `RhinoStringPool::add_or_get_slice`, avoiding temporary `Vec<u16>` + `JsString` heap
/// allocations on pool hits.
#[inline]
fn intern_wtf8_slice(encoded: &[u8]) -> JsString {
    if encoded.is_empty() {
        return JsString::from("");
    }
    if encoded.is_ascii() {
        if encoded.len() <= 64 {
            let mut buf = [0u16; 64];
            for (dst, &b) in buf.iter_mut().zip(encoded.iter()) {
                *dst = u16::from(b);
            }
            return RhinoStringPool::add_or_get_slice(&buf[..encoded.len()]);
        }
        let mut units = Vec::with_capacity(encoded.len());
        units.extend(encoded.iter().map(|&b| u16::from(b)));
        return RhinoStringPool::add_or_get_slice(&units);
    }
    RhinoStringPool::add_or_get(Wtf8::decoder(encoded.len() as i32).decode(encoded))
}

/// port: StringPool
///
/// Aggregates strings into a `StringPool`.
///
/// The zeroth offset in the string pool is always the empty string. This is validated inside
/// `TypedAstDeserializer`.
///
/// This implies default/unset/0-valued uint32 StringPool pointers in protos are equivalent to the
/// empty string.
pub struct StringPool {
    /// max length of any individual string in the pool
    max_length: i32,
    storage: StringPoolStorage,
}

static EMPTY: LazyLock<Arc<StringPool>> = LazyLock::new(|| Arc::new(StringPool::builder().build()));

impl StringPool {
    // port: StringPool#fromProto
    pub fn from_proto(proto: &StringPoolProto) -> Self {
        let mut decoder = Wtf8::decoder(proto.get_max_length());

        let strings_list = proto.get_strings_list();
        let mut pool: Vec<JsString> = Vec::with_capacity(strings_list.len() + 1);
        pool.push(JsString::from(""));
        for s in strings_list {
            pool.push(decoder.decode(s));
        }

        Self::new(proto.get_max_length(), pool)
    }

    /// Rust-only (performance divergence): parses a serialized `StringPoolProto` from static
    /// bytes without allocating `Vec<u8>`s or eagerly decoding WTF-8 strings. Individual offsets
    /// decode on demand in `get(offset)`.
    pub(super) fn from_static_proto_bytes(bytes: &'static [u8]) -> Self {
        let mut slices: Vec<&'static [u8]> = Vec::with_capacity(bytes.len() / 16 + 1);
        slices.push(b"");
        let mut max_length = 0i32;
        let mut input = CodedInputStream::new_instance(bytes);
        loop {
            let tag = input.read_tag().expect("valid StringPoolProto tag");
            match tag {
                0 => break,
                10 => {
                    let slen = input.read_uint32().expect("valid string length") as usize;
                    slices.push(input.read_raw_bytes(slen).expect("valid string bytes"));
                }
                16 => {
                    max_length = input.read_int32().expect("valid max_length");
                }
                _ => {
                    if !input.skip_field(tag).expect("valid skip_field") {
                        break;
                    }
                }
            }
        }
        let interned: Box<[OnceLock<JsString>]> =
            (0..slices.len()).map(|_| OnceLock::new()).collect();
        Self {
            max_length,
            storage: StringPoolStorage::LazyStatic {
                slices: slices.into_boxed_slice(),
                interned,
                eager_list: OnceLock::new(),
            },
        }
    }

    // port: StringPool#empty
    pub fn empty() -> Arc<StringPool> {
        EMPTY.clone()
    }

    // port: StringPool#<init>
    fn new(max_length: i32, pool: Vec<JsString>) -> Self {
        let first_is_empty = pool[0].is_empty();
        let this = Self {
            max_length,
            storage: StringPoolStorage::Eager(LazyInternedStringList::new(pool)),
        };

        check_state!(first_is_empty);
        this
    }

    // port: StringPool#get
    pub fn get(&self, offset: i32) -> JsString {
        match &self.storage {
            StringPoolStorage::Eager(pool) => pool.get(offset),
            StringPoolStorage::LazyStatic {
                slices, interned, ..
            } => {
                let idx = offset as usize;
                interned[idx]
                    .get_or_init(|| intern_wtf8_slice(slices[idx]))
                    .clone()
            }
        }
    }

    /// Rust-only (performance divergence): calls `f` with `get(offset)`, without another reference
    /// to the string.
    #[inline]
    pub(super) fn with_string<R>(&self, offset: i32, f: impl FnOnce(&JsString) -> R) -> R {
        match &self.storage {
            StringPoolStorage::Eager(pool) => f(&pool.get(offset)),
            StringPoolStorage::LazyStatic {
                slices, interned, ..
            } => {
                let idx = offset as usize;
                f(interned[idx].get_or_init(|| intern_wtf8_slice(slices[idx])))
            }
        }
    }

    // port: StringPool#getInternedStrings
    pub fn get_interned_strings(&self) -> &LazyInternedStringList {
        match &self.storage {
            StringPoolStorage::Eager(pool) => pool,
            StringPoolStorage::LazyStatic {
                slices,
                interned,
                eager_list,
            } => eager_list.get_or_init(|| {
                let mut decoder = Wtf8::decoder(self.max_length);
                let mut pool = Vec::with_capacity(slices.len());
                for (i, &s) in slices.iter().enumerate() {
                    if let Some(existing) = interned[i].get() {
                        pool.push(existing.clone());
                    } else if s.is_empty() {
                        pool.push(JsString::from(""));
                    } else if s.is_ascii() {
                        let mut units = Vec::with_capacity(s.len());
                        units.extend(s.iter().map(|&b| u16::from(b)));
                        pool.push(JsString::from_units(units));
                    } else {
                        pool.push(decoder.decode(s));
                    }
                }
                LazyInternedStringList::new(pool)
            }),
        }
    }

    // port: StringPool#toProto
    pub fn to_proto(&self) -> StringPoolProto {
        let mut builder = StringPoolProto::new_builder().set_max_length(self.max_length);
        for s in self.get_interned_strings().stream().skip(1) {
            builder = builder.add_strings(Wtf8::encode_to_wtf8(&s));
        }
        builder.build()
    }

    // port: StringPool#builder
    pub fn builder() -> StringPoolBuilder {
        StringPoolBuilder::new()
    }
}

impl std::fmt::Debug for StringPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StringPool")
            .field("max_length", &self.max_length)
            .finish_non_exhaustive()
    }
}

/// port: StringPool.Builder
pub struct StringPoolBuilder {
    max_length: i32,
    pool: IndexMap<JsString, i32>,
}

impl StringPoolBuilder {
    // port: StringPool.Builder#<init>
    fn new() -> Self {
        let mut this = Self {
            max_length: 0,
            pool: IndexMap::<_, _>::default(),
        };
        this.put("");
        this
    }

    /// Inserts the given string into the string pool if not present and returns its index
    // port: StringPool.Builder#put
    pub fn put(&mut self, string: impl Into<JsString>) -> i32 {
        let string = string.into();

        if string.length() as i32 > self.max_length {
            self.max_length = string.length() as i32;
        }

        let size = self.pool.len() as i32;
        *self.pool.entry(string).or_insert(size)
    }

    // port: StringPool.Builder#putAnd
    pub fn put_and(&mut self, string: impl Into<JsString>) -> &mut Self {
        self.put(string);
        self
    }

    /// Rust-only: the private `maxLength` field, read by the unit recorder's object dump.
    pub fn max_length(&self) -> i32 {
        self.max_length
    }

    /// Rust-only: the private `pool` field, read by the unit recorder's object dump.
    pub fn pool(&self) -> &IndexMap<JsString, i32> {
        &self.pool
    }

    // port: StringPool.Builder#build
    pub fn build(&self) -> StringPool {
        StringPool::new(self.max_length, self.pool.keys().cloned().collect())
    }

    /// The optimizer owns this complete pool and can intern its keys once before reconciliation.
    pub(super) fn into_interned_strings(self) -> Vec<JsString> {
        self.pool
            .into_keys()
            .map(closure_rhino::rhino_string_pool::RhinoStringPool::add_or_get)
            .collect()
    }
}
