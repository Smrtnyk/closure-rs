/*
 * Copyright 2020 The Closure Compiler Authors.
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
/*
 * Copyright (C) 2011 The Guava Authors
 *
 * Licensed under the Apache License, Version 2.0 (the "License"); you may not use this file except
 * in compliance with the License. You may obtain a copy of the License at
 *
 * http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software distributed under the License
 * is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express
 * or implied. See the License for the specific language governing permissions and limitations under
 * the License.
 */
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit ab8910a:
//   src/com/google/javascript/jscomp/serialization/JSTypeColorIdHasher.java,
//   test/com/google/javascript/jscomp/serialization/JSTypeColorIdHasherTest.java.
// Ported from Guava 33.4.6-jre (https://github.com/google/guava):
//   com/google/common/hash/AbstractHasher.java,
//   com/google/common/hash/AbstractNonStreamingHashFunction.java,
//   com/google/common/hash/HashCode.java, com/google/common/hash/Hashing.java.

//! Port of serialization/JSTypeColorIdHasher.java.
use super::convert_types_to_colors::{FastTypesToColorsMode, fast_types_to_colors_mode};
use closure_jstype::js_type_class::JSTypeClass;
use closure_jstype::prelude::*;
use closure_rhino::common_hash::farm_hash_fingerprint64;
use closure_rhino::java_lang::string::write_bytes_utf8;
use closure_rhino::js_string::JsString;
use closure_rhino::jscomp_colors::color_id::ColorId;
use closure_rhino::jscomp_colors::standard_colors;
use closure_rhino::node::Ast;
use std::cell::RefCell;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};

// The lookup in the standard color ids by JSType#hashCode and JSType#equals, which names
// Closure's Rhino-derived JSType (MPL-1.1 / GPL-2.0-or-later), is in its own file.
#[path = "js_type_color_id_hasher_rhino.rs"]
mod rhino;

/// Maximum `TypeId` index cached in `EXTERN_COLOR_ID_CACHE` (covers restored bundled browser
/// extern types without retaining unbounded user-code types across compiles).
const EXTERN_CACHE_MAX_TYPE_ID: usize = 32_768;

/// Minimum hashed entries before committing the process-wide `EXTERN_COLOR_ID_CACHE`, so tiny
/// unit tests without browser externs do not occupy the slot.
const EXTERN_CACHE_MIN_ENTRIES: usize = 512;

/// Rust-only (performance divergence): cached `ColorId` for a named non-module object type,
/// keyed by `TypeId` and verified on `(tag, name)` (`tag` = `(has_instance as u8) |
/// ((has_source_ref as u8) << 1)`). Because `ColorId` is a pure function of `(tag, name)` when
/// `goog_module_id.is_none()`, a verified hit is mathematically identical to FarmHash64.
struct ExternColorIdEntry {
    tag: u8,
    name: JsString,
    color_id: ColorId,
}

static EXTERN_COLOR_ID_CACHE: OnceLock<Box<[Option<ExternColorIdEntry>]>> = OnceLock::new();
/// Tracks how many `JSTypeColorIdHasher`s have been created in this process so single-shot CLI
/// invocations (`prev == 0`) avoid allocating/cloning `pending_extern_cache` for a cache they
/// will never read again, while multi-compile processes populate it on the 2nd compile and hit
/// it on all subsequent compiles.
static HASHER_CREATIONS: AtomicU32 = AtomicU32::new(0);

/// port: JSTypeColorIdHasher
pub struct JSTypeColorIdHasher {
    /// Java's `ImmutableMap<ObjectType, ColorId>`, looked up with `JSType#equals`.
    standard_color_object_ids: Vec<(i32, TypeId, ColorId)>,
    /// Rust-only (performance divergence): 64-bit Bloom mask over `standard_color_object_ids`
    /// hashes to skip the 13-entry scan for non-matching types.
    standard_hash_bloom: u64,
    /// Rust-only (performance divergence): dense `TypeId -> ColorId` direct lookup for the 13
    /// standard native object types.
    standard_direct_ids: Vec<Option<ColorId>>,
    /// True when every native key in `standard_color_object_ids` is resolved; any resolved
    /// `INSTANCE_OBJECT` not in `standard_direct_ids` cannot equal a standard key.
    all_standard_resolved: bool,
    /// Snapshot of `EXTERN_COLOR_ID_CACHE` acquired once per hasher (zero locks per hash).
    shared_extern_cache: Option<&'static [Option<ExternColorIdEntry>]>,
    /// Populated on the 2nd browser-extern compile in a multi-compile process and published on drop.
    pending_extern_cache: RefCell<Option<(Vec<Option<ExternColorIdEntry>>, usize)>>,
    /// Rust-only (performance divergence): reusable byte buffer for `farmHashFingerprint64`,
    /// avoiding a heap allocation per hashed object type and per string.
    scratch_bytes: RefCell<Vec<u8>>,
}

impl Drop for JSTypeColorIdHasher {
    fn drop(&mut self) {
        if let Some((entries, count)) = self.pending_extern_cache.get_mut().take()
            && count >= EXTERN_CACHE_MIN_ENTRIES
        {
            let _ = EXTERN_COLOR_ID_CACHE.set(entries.into_boxed_slice());
        }
    }
}

/// port: Hashing#farmHashFingerprint64 (a non-streaming hash function: its Hasher buffers the bytes
/// it is given and fingerprints them all at once)
struct Hasher<'a> {
    bytes: &'a mut Vec<u8>,
}

impl<'a> Hasher<'a> {
    fn new(bytes: &'a mut Vec<u8>) -> Self {
        bytes.clear();
        Self { bytes }
    }

    // port: AbstractHasher#putInt (little-endian)
    #[inline]
    fn put_int(&mut self, i: i32) -> &mut Self {
        self.bytes.extend_from_slice(&i.to_le_bytes());
        self
    }

    // port: AbstractHasher#putString(CharSequence, Charset)
    #[inline]
    fn put_string_utf8(&mut self, s: &JsString) -> &mut Self {
        let units = s.as_units();
        if units.iter().all(|&c| c < 0x80) {
            self.bytes.reserve(units.len());
            self.bytes.extend(units.iter().map(|&c| c as u8));
        } else {
            write_bytes_utf8(s, self.bytes);
        }
        self
    }

    // port: AbstractNonStreamingHashFunction.BufferingHasher#hash (HashCode#asLong)
    #[inline]
    fn hash_as_long(&self) -> i64 {
        farm_hash_fingerprint64::hash_bytes(self.bytes)
    }
}

/// Arbitrary constants that may get hashed into ColorId.
///
/// Since a hash may end up including combinations of markers, using int values reduces that
/// chance that two combinations will concatenate to the same bit sequence.
// port: JSTypeColorIdHasher.Marker
struct Marker;
impl Marker {
    const HAS_INSTANCE_TYPE: i32 = 0x8c8b70db_u32 as i32;
    const NO_GOOG_MODULE_ID: i32 = 0x2593c5ff;
    const UNKNOWN_SOURCEREF: i32 = 0x660be782;
}

impl JSTypeColorIdHasher {
    // port: JSTypeColorIdHasher#NATIVE_TYPE_TO_ID
    pub const NATIVE_TYPE_TO_ID: [(JSTypeNative, ColorId); 13] = [
        (JSTypeNative::ARGUMENTS_TYPE, standard_colors::ARGUMENTS_ID),
        (JSTypeNative::ARRAY_TYPE, standard_colors::ARRAY_ID),
        (
            JSTypeNative::READONLY_ARRAY_TYPE,
            standard_colors::READONLY_ARRAY_ID,
        ),
        (
            JSTypeNative::ASYNC_ITERATOR_ITERABLE_TYPE,
            standard_colors::ASYNC_ITERATOR_ITERABLE_ID,
        ),
        (JSTypeNative::GENERATOR_TYPE, standard_colors::GENERATOR_ID),
        (
            JSTypeNative::I_TEMPLATE_ARRAY_TYPE,
            standard_colors::I_TEMPLATE_ARRAY_ID,
        ),
        (JSTypeNative::ITERATOR_TYPE, standard_colors::ITERATOR_ID),
        (JSTypeNative::PROMISE_TYPE, standard_colors::PROMISE_ID),
        (
            JSTypeNative::BIGINT_OBJECT_TYPE,
            standard_colors::BIGINT_OBJECT_ID,
        ),
        (
            JSTypeNative::BOOLEAN_OBJECT_TYPE,
            standard_colors::BOOLEAN_OBJECT_ID,
        ),
        (
            JSTypeNative::NUMBER_OBJECT_TYPE,
            standard_colors::NUMBER_OBJECT_ID,
        ),
        (
            JSTypeNative::STRING_OBJECT_TYPE,
            standard_colors::STRING_OBJECT_ID,
        ),
        (
            JSTypeNative::SYMBOL_OBJECT_TYPE,
            standard_colors::SYMBOL_OBJECT_ID,
        ),
    ];

    // port: JSTypeColorIdHasher#<init>
    pub fn new(registry: &JSTypeRegistry) -> Self {
        let mut standard_color_object_ids: Vec<(i32, TypeId, ColorId)> = Vec::with_capacity(13);
        let mut standard_hash_bloom = 0u64;
        let mut max_standard_idx = 0usize;
        let mut all_standard_resolved = true;
        for (native, id) in Self::NATIVE_TYPE_TO_ID {
            let key = registry.get_native_object_type(native);
            // ImmutableMap#toImmutableMap throws on a duplicate key.
            closure_rhino::check_argument!(
                standard_color_object_ids.iter().all(|&(_, k, _)| k != key),
                "Multiple entries with same key"
            );
            let hash = key.hash_code(registry);
            standard_hash_bloom |= 1u64 << ((hash as u32) & 63);
            max_standard_idx = max_standard_idx.max(key.0 as usize);
            all_standard_resolved &= key.is_resolved(registry);
            standard_color_object_ids.push((hash, key, id));
        }
        let mut standard_direct_ids = vec![None; max_standard_idx + 1];
        for &(_, key, id) in &standard_color_object_ids {
            standard_direct_ids[key.0 as usize] = Some(id);
        }
        let shared_extern_cache = EXTERN_COLOR_ID_CACHE.get().map(|b| &**b);
        let prev_creations = HASHER_CREATIONS.fetch_add(1, Ordering::Relaxed);
        let pending_extern_cache = if prev_creations >= 1
            && shared_extern_cache.is_none()
            && fast_types_to_colors_mode() != FastTypesToColorsMode::Off
        {
            Some((Vec::new(), 0))
        } else {
            None
        };
        Self {
            standard_color_object_ids,
            standard_hash_bloom,
            standard_direct_ids,
            all_standard_resolved,
            shared_extern_cache,
            pending_extern_cache: RefCell::new(pending_extern_cache),
            scratch_bytes: RefCell::new(Vec::with_capacity(64)),
        }
    }

    // port: JSTypeColorIdHasher#hashObjectType
    pub fn hash_object_type(
        &self,
        registry: &mut JSTypeRegistry,
        ast: &Ast,
        r#type: TypeId,
    ) -> ColorId {
        match fast_types_to_colors_mode() {
            FastTypesToColorsMode::Off => self.hash_object_type_reference(registry, ast, r#type),
            FastTypesToColorsMode::On => self.hash_object_type_fast(registry, ast, r#type),
            FastTypesToColorsMode::Verify => {
                let fast = self.hash_object_type_fast(registry, ast, r#type);
                let reference = self.hash_object_type_reference(registry, ast, r#type);
                assert_eq!(
                    fast, reference,
                    "CLOSURE_RS_FAST_TYPES_TO_COLORS=verify: JSTypeColorIdHasher mismatch for {type:?}"
                );
                fast
            }
        }
    }

    #[inline]
    fn record_extern_entry(&self, r#type: TypeId, tag: u8, name: JsString, color_id: ColorId) {
        let idx = r#type.0 as usize;
        if idx >= EXTERN_CACHE_MAX_TYPE_ID {
            return;
        }
        let mut pending = self.pending_extern_cache.borrow_mut();
        if let Some((entries, count)) = pending.as_mut() {
            if idx >= entries.len() {
                entries.resize_with(idx + 1, || None);
            }
            if entries[idx].is_none() {
                entries[idx] = Some(ExternColorIdEntry {
                    tag,
                    name,
                    color_id,
                });
                *count += 1;
            }
        }
    }

    /// Rust-only (performance divergence): single `JSTypeClass` dispatch skipping redundant
    /// `is_*` checks and `standard_color_object_id` (`hash_code`) for non-instance/non-proxy
    /// classes, plus O(1) `standard_direct_ids` and verified multi-compile extern `ColorId` cache.
    fn hash_object_type_fast(
        &self,
        registry: &mut JSTypeRegistry,
        ast: &Ast,
        r#type: TypeId,
    ) -> ColorId {
        let cls = r#type.get_type_class(registry);
        let (has_instance, name, source_ref) = match cls {
            JSTypeClass::ENUM_ELEMENT
            | JSTypeClass::NO_RESOLVED
            | JSTypeClass::TEMPLATIZED
            | JSTypeClass::UNKNOWN
            | JSTypeClass::TEMPLATE => {
                let message = r#type.to_string(registry, ast);
                closure_rhino::check_state!(false, "%s", message);
                unreachable!()
            }
            JSTypeClass::FUNCTION => {
                if r#type.is_unknown_type(registry, ast) {
                    let message = r#type.to_string(registry, ast);
                    closure_rhino::check_state!(false, "%s", message);
                }
                (
                    r#type.has_instance_type(registry),
                    r#type.get_reference_name(registry),
                    Some(r#type),
                )
            }
            JSTypeClass::INSTANCE_OBJECT => {
                if r#type.is_unknown_type(registry, ast) {
                    let message = r#type.to_string(registry, ast);
                    closure_rhino::check_state!(false, "%s", message);
                }
                if let Some(&Some(box_id)) = self.standard_direct_ids.get(r#type.0 as usize) {
                    return box_id;
                }
                if !(self.all_standard_resolved && r#type.is_resolved(registry))
                    && let Some(box_id) = self.standard_color_object_id(registry, ast, r#type)
                {
                    return box_id;
                }
                let ctor = r#type.get_constructor(registry);
                (
                    false,
                    ctor.and_then(|c| c.get_reference_name(registry)),
                    ctor,
                )
            }
            JSTypeClass::PROTOTYPE_OBJECT => {
                if r#type.is_unknown_type(registry, ast) {
                    let message = r#type.to_string(registry, ast);
                    closure_rhino::check_state!(false, "%s", message);
                }
                (
                    false,
                    r#type.get_reference_name(registry),
                    r#type.get_owner_function(registry),
                )
            }
            JSTypeClass::ENUM => {
                if r#type.is_unknown_type(registry, ast) {
                    let message = r#type.to_string(registry, ast);
                    closure_rhino::check_state!(false, "%s", message);
                }
                (false, r#type.get_reference_name(registry), Some(r#type))
            }
            JSTypeClass::RECORD | JSTypeClass::NO_OBJECT => {
                if r#type.is_unknown_type(registry, ast) {
                    let message = r#type.to_string(registry, ast);
                    closure_rhino::check_state!(false, "%s", message);
                }
                (false, r#type.get_reference_name(registry), None)
            }
            _ => {
                return self.hash_object_type_reference(registry, ast, r#type);
            }
        };

        if let Some(name) = name {
            let has_source_ref = source_ref.is_some();
            let module_id = source_ref.and_then(|sr| {
                closure_jstype::js_type::WithSourceRef::get_goog_module_id(sr, registry)
            });
            if let Some(module_id) = module_id {
                let mut scratch = self.scratch_bytes.borrow_mut();
                let mut hasher = Hasher::new(&mut scratch);
                if has_instance {
                    hasher.put_int(Marker::HAS_INSTANCE_TYPE);
                }
                hasher.put_string_utf8(&name);
                hasher.put_string_utf8(&module_id);
                ColorId::from_unsigned(hasher.hash_as_long())
            } else {
                let tag = (has_instance as u8) | ((has_source_ref as u8) << 1);
                if let Some(cache) = self.shared_extern_cache
                    && let Some(Some(entry)) = cache.get(r#type.0 as usize)
                    && entry.tag == tag
                    && entry.name == name
                {
                    return entry.color_id;
                }
                let id = {
                    let mut scratch = self.scratch_bytes.borrow_mut();
                    let mut hasher = Hasher::new(&mut scratch);
                    if has_instance {
                        hasher.put_int(Marker::HAS_INSTANCE_TYPE);
                    }
                    hasher.put_string_utf8(&name);
                    hasher.put_int(if has_source_ref {
                        Marker::NO_GOOG_MODULE_ID
                    } else {
                        Marker::UNKNOWN_SOURCEREF
                    });
                    ColorId::from_unsigned(hasher.hash_as_long())
                };
                if self.shared_extern_cache.is_none() {
                    self.record_extern_entry(r#type, tag, name, id);
                }
                id
            }
        } else {
            let is_function_type = cls == JSTypeClass::FUNCTION;
            let mut scratch = self.scratch_bytes.borrow_mut();
            let mut hasher = Hasher::new(&mut scratch);
            if has_instance {
                hasher.put_int(Marker::HAS_INSTANCE_TYPE);
            }
            closure_jstype::object_type::for_each_own_property_name(r#type, registry, |prop| {
                if is_function_type && prop == "prototype" {
                    // FunctionType lazily materializes its "prototype" slot on first
                    // getPrototype() call, so exclude it to keep ColorIds independent of prior
                    // prototype reads.
                    return;
                }
                hasher.put_string_utf8(prop);
            });
            ColorId::from_unsigned(hasher.hash_as_long())
        }
    }

    // port: JSTypeColorIdHasher#hashObjectType (reference)
    fn hash_object_type_reference(
        &self,
        registry: &mut JSTypeRegistry,
        ast: &Ast,
        r#type: TypeId,
    ) -> ColorId {
        let valid = !r#type.is_enum_element_type(registry)
            && !r#type.is_no_resolved_type(registry)
            && !r#type.is_templatized_type(registry)
            && !r#type.is_unknown_type(registry, ast)
            && !r#type.is_template_type(registry);
        if !valid {
            let message = r#type.to_string(registry, ast);
            closure_rhino::check_state!(valid, "%s", message);
        }

        if let Some(box_id) = self.standard_color_object_id(registry, ast, r#type) {
            return box_id;
        }

        let mut scratch = self.scratch_bytes.borrow_mut();
        let mut hasher = Hasher::new(&mut scratch);

        let is_function_type = r#type.is_function_type(registry);
        if is_function_type {
            let fn_type = r#type.to_maybe_function_type(registry).unwrap();
            if fn_type.has_instance_type(registry) {
                hasher.put_int(Marker::HAS_INSTANCE_TYPE);
            }
        }

        if let Some(name) = r#type.get_reference_name(registry) {
            Self::put_reference_name_type(&mut hasher, registry, r#type, &name);
        } else {
            closure_jstype::object_type::for_each_own_property_name(r#type, registry, |name| {
                if is_function_type && name == "prototype" {
                    // FunctionType lazily materializes its "prototype" slot on first
                    // getPrototype() call, so exclude it to keep ColorIds independent of prior
                    // prototype reads.
                    return;
                }
                Self::put_utf8(&mut hasher, name);
            });
        }

        ColorId::from_unsigned(hasher.hash_as_long())
    }

    // port: JSTypeColorIdHasher#putReferenceNameType
    fn put_reference_name_type(
        hasher: &mut Hasher<'_>,
        registry: &JSTypeRegistry,
        r#type: TypeId,
        name: &JsString,
    ) {
        Self::put_utf8(hasher, name);

        let Some(source_ref) = Self::source_ref_for(registry, r#type) else {
            // TODO(b/185519307): This is a hack to work around bugs in the typesystem.
            hasher.put_int(Marker::UNKNOWN_SOURCEREF);
            return;
        };

        match closure_jstype::js_type::WithSourceRef::get_goog_module_id(source_ref, registry) {
            None => {
                hasher.put_int(Marker::NO_GOOG_MODULE_ID);
            }
            Some(module_id) => {
                Self::put_utf8(hasher, &module_id);
            }
        }
    }

    // port: JSTypeColorIdHasher#sourceRefFor
    fn source_ref_for(registry: &JSTypeRegistry, r#type: TypeId) -> Option<TypeId> {
        if r#type.is_enum_type(registry) {
            return r#type.to_maybe_enum_type(registry);
        } else if r#type.is_enum_element_type(registry) {
            // EnumElementTypes are proxied to their underlying type when transformed to colors.
            panic!("AssertionError: {type:?}");
        }

        if r#type.is_function_type(registry) {
            return r#type.to_maybe_function_type(registry);
        } else if r#type.is_function_prototype_type(registry) {
            return r#type.get_owner_function(registry);
        } else if r#type.get_constructor(registry).is_some() {
            return r#type.get_constructor(registry);
        }

        None
    }

    // port: JSTypeColorIdHasher#putUtf8
    fn put_utf8(hasher: &mut Hasher<'_>, s: &JsString) {
        hasher.put_string_utf8(s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use closure_rhino::error_reporter::AlwaysThrowsErrorReporter;

    // port: JSTypeColorIdHasherTest#haveSameIds_functionTypeBeforeAndAfterGetPrototype
    #[test]
    fn have_same_ids_function_type_before_and_after_get_prototype() {
        let mut ast = Ast::new();
        let mut registry = JSTypeRegistry::new(
            &mut ast,
            Box::new(AlwaysThrowsErrorReporter),
            std::iter::empty(),
        );
        let hasher = JSTypeColorIdHasher::new(&registry);
        let void_type = registry.get_native_type(JSTypeNative::VOID_TYPE);
        let fn_without_prototype = registry.create_function_type(&ast, void_type, &[]);
        let fn_with_prototype = registry.create_function_type(&ast, void_type, &[]);
        let _unused_prototype = fn_with_prototype.get_prototype(&mut registry, &ast);

        let id_without_prototype =
            hasher.hash_object_type(&mut registry, &ast, fn_without_prototype);
        let id_with_prototype = hasher.hash_object_type(&mut registry, &ast, fn_with_prototype);

        assert!(
            !fn_without_prototype
                .get_own_property_names(&registry)
                .contains(&JsString::from("prototype"))
        );
        assert!(
            fn_with_prototype
                .get_own_property_names(&registry)
                .contains(&JsString::from("prototype"))
        );
        assert_eq!(id_with_prototype, id_without_prototype);
    }

    // port: JSTypeColorIdHasherTest#haveDifferentIds_functionTypesWithDifferentOwnPropertiesAfterGetPrototype
    #[test]
    fn have_different_ids_function_types_with_different_own_properties_after_get_prototype() {
        let mut ast = Ast::new();
        let mut registry = JSTypeRegistry::new(
            &mut ast,
            Box::new(AlwaysThrowsErrorReporter),
            std::iter::empty(),
        );
        let hasher = JSTypeColorIdHasher::new(&registry);
        let void_type = registry.get_native_type(JSTypeNative::VOID_TYPE);
        let number_type = registry.get_native_type(JSTypeNative::NUMBER_TYPE);
        let string_type = registry.get_native_type(JSTypeNative::STRING_TYPE);
        let plain_fn = registry.create_function_type(&ast, void_type, &[]);
        let fn_with_prop = registry.create_function_type(&ast, number_type, &[]);
        fn_with_prop.define_declared_property(&mut registry, &ast, "extra", string_type, None);
        let _unused_plain_prototype = plain_fn.get_prototype(&mut registry, &ast);
        let _unused_prop_prototype = fn_with_prop.get_prototype(&mut registry, &ast);

        let plain_id = hasher.hash_object_type(&mut registry, &ast, plain_fn);
        let prop_id = hasher.hash_object_type(&mut registry, &ast, fn_with_prop);

        assert_ne!(prop_id, plain_id);
    }
}
