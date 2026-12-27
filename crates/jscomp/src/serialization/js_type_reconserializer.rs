/*
 * Copyright 2020 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/serialization/JSTypeReconserializer.java.

//! Port of serialization/JSTypeReconserializer.java.
//!
//! Java's reconserializer holds the JSTypeRegistry; the Rust registry lives in the compiler next to
//! the `Ast` its types refer to, so every method that reaches a type takes both.
use super::convert_types_to_colors::{FastTypesToColorsMode, fast_types_to_colors_mode};
use super::js_type_color_id_hasher::JSTypeColorIdHasher;
use super::serialization_options::SerializationOptions;
use super::string_pool::StringPoolBuilder;
use super::type_pointers::{OFFSET_TO_AXIOMATIC_COLOR, TypePointers};
use super::types_proto::{
    ObjectTypeProto, SubtypingEdge, TypePool, TypePoolDebugInfo, TypePoolDebugInfoMismatch,
    TypeProto, UnionTypeProto,
};
use crate::invalidating_types::InvalidatingTypes;
use crate::typed_scope_creator::{ExternColorIds, extern_color_ids};
use closure_jstype::js_type_class::JSTypeClass;
use closure_jstype::prelude::*;
use closure_jstype::property_map::OwnPropertyNames;
use closure_rhino::closure_primitive::ClosurePrimitive;
use closure_rhino::fast_hash::{IndexMap, IndexSet, LookupMap, LookupSet};
use closure_rhino::js_string::JsString;
use closure_rhino::jscomp_colors::color::{Color, SingleColorFlags};
use closure_rhino::jscomp_colors::color_id::ColorId;
use closure_rhino::jscomp_colors::standard_colors;
use closure_rhino::node::{Ast, NodeId};
use closure_rhino::{check_not_null, check_state};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

/// Rust-only (performance divergence): stack-inlined insertion-ordered set of `i32` type pointers
/// (up to 8 inline, spilling to `IndexSet<i32>` for larger unions) so `record_union_type` avoids
/// a heap allocation for common 2–4 element unions.
pub(super) enum SmallPointerSet {
    Inline { buf: [i32; 8], len: u8 },
    Heap(IndexSet<i32>),
}

impl SmallPointerSet {
    #[inline]
    fn new() -> Self {
        Self::Inline {
            buf: [0; 8],
            len: 0,
        }
    }

    #[inline]
    fn insert(&mut self, value: i32) {
        match self {
            Self::Inline { buf, len } => {
                let n = *len as usize;
                if buf[..n].contains(&value) {
                    return;
                }
                if n < 8 {
                    buf[n] = value;
                    *len = (n + 1) as u8;
                } else {
                    let mut set = IndexSet::with_capacity_and_hasher(16, Default::default());
                    for &v in &buf[..8] {
                        set.insert(v);
                    }
                    set.insert(value);
                    *self = Self::Heap(set);
                }
            }
            Self::Heap(set) => {
                set.insert(value);
            }
        }
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Inline { len, .. } => *len as usize,
            Self::Heap(set) => set.len(),
        }
    }

    #[inline]
    fn first(&self) -> Option<i32> {
        match self {
            Self::Inline { buf, len } => (*len > 0).then_some(buf[0]),
            Self::Heap(set) => set.first().copied(),
        }
    }

    pub(super) fn iter(&self) -> SmallPointerSetIter<'_> {
        match self {
            Self::Inline { buf, len } => SmallPointerSetIter::Inline(buf[..*len as usize].iter()),
            Self::Heap(set) => SmallPointerSetIter::Heap(set.iter()),
        }
    }

    fn into_boxed_slice(self) -> Box<[i32]> {
        match self {
            Self::Inline { buf, len } => buf[..len as usize].into(),
            Self::Heap(set) => set.into_iter().collect(),
        }
    }

    fn matches_slice(&self, other: &[i32]) -> bool {
        self.len() == other.len() && self.iter().all(|v| other.contains(&v))
    }
}

pub(super) enum SmallPointerSetIter<'a> {
    Inline(std::slice::Iter<'a, i32>),
    Heap(indexmap::set::Iter<'a, i32>),
}

impl Iterator for SmallPointerSetIter<'_> {
    type Item = i32;

    #[inline]
    fn next(&mut self) -> Option<i32> {
        match self {
            Self::Inline(it) => it.next().copied(),
            Self::Heap(it) => it.next().copied(),
        }
    }
}

/// Rust-only (performance divergence): direct object type definition bypassing `ObjectTypeProto`
/// and `StringPoolBuilder` for in-memory `ConvertTypesToColors`.
pub(super) struct DirectObjectSpec {
    pub(super) instance_pointers: SmallPointerSet,
    pub(super) prototype_pointers: SmallPointerSet,
    pub(super) flags: SingleColorFlags,
}

/// Rust-only (performance divergence): the own property names of the types of one color, one
/// `OwnPropertyNames` per type that has any, in order (see `PoolOwnProperties`).
pub(super) enum DirectOwnProperties {
    None,
    One(OwnPropertyNames),
    Several(Vec<OwnPropertyNames>),
}

impl DirectOwnProperties {
    fn push(&mut self, names: OwnPropertyNames) {
        if names.is_empty() {
            return;
        }
        *self = match std::mem::replace(self, Self::None) {
            Self::None => Self::One(names),
            Self::One(first) => Self::Several(vec![first, names]),
            Self::Several(mut several) => {
                several.push(names);
                Self::Several(several)
            }
        };
    }
    pub(super) fn as_slice(&self) -> &[OwnPropertyNames] {
        match self {
            Self::None => &[],
            Self::One(names) => std::slice::from_ref(names),
            Self::Several(names) => names,
        }
    }
}

/// Rust-only (performance divergence): Java's `disambiguateEdges` (a `LinkedHashMultimap`) with
/// the supertypes of each subtype in a table indexed by the subtype's pointer.
#[derive(Default)]
pub(super) struct SupertypeEdges {
    /// The subtypes, in insertion order.
    subtypes: Vec<i32>,
    supertypes: Vec<SmallPointerSet>,
}

impl SupertypeEdges {
    pub(super) fn insert(&mut self, subtype: i32, supertype: i32) {
        let index = subtype as usize;
        if index >= self.supertypes.len() {
            self.supertypes.resize_with(index + 1, SmallPointerSet::new);
        }
        let of_subtype = &mut self.supertypes[index];
        if of_subtype.len() == 0 {
            self.subtypes.push(subtype);
        }
        of_subtype.insert(supertype);
    }
    pub(super) fn subtypes(&self) -> &[i32] {
        &self.subtypes
    }
    pub(super) fn supertypes(&self, subtype: i32) -> impl Iterator<Item = i32> + '_ {
        let of_subtype = self.supertypes.get(subtype as usize);
        of_subtype.into_iter().flat_map(SmallPointerSet::iter)
    }
    fn iter(&self) -> impl Iterator<Item = (i32, i32)> + '_ {
        let of_subtype = |&subtype: &i32| self.supertypes(subtype).map(move |s| (subtype, s));
        self.subtypes.iter().flat_map(of_subtype)
    }
}

/// Rust-only (performance divergence): direct type entry bypassing `TypeProto` for in-memory
/// `ConvertTypesToColors`.
pub(super) enum DirectTypeSpec {
    Object(DirectObjectSpec),
    Union(Box<[i32]>),
}

/// Rust-only (verification): reference protobuf shard data produced alongside `DirectTypePool`
/// for `CLOSURE_RS_DIRECT_COLOR_POOL=verify`.
pub(super) type ReferenceShardData = (TypePool, Vec<ColorId>, Vec<JsString>);

/// Rust-only (performance divergence): complete in-memory single-shard lowering payload handed
/// directly to `ColorPool::Builder::build_with_direct_shard`.
pub(super) struct DirectTypePool {
    pub(super) color_ids: Vec<ColorId>,
    pub(super) specs: Vec<DirectTypeSpec>,
    pub(super) own_properties: Vec<DirectOwnProperties>,
    pub(super) ast_properties: LookupSet<JsString>,
    pub(super) disambiguate_edges: SupertypeEdges,
    pub(super) mismatch_locations: Vec<(ColorId, String)>,
}

/// port: JSTypeReconserializer.State
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    COLLECTING_TYPES,
    GENERATING_POOL,
    FINISHED,
}

/// port: JSTypeReconserializer.SeenTypeRecord
///
/// Java shares the record objects between `seenTypeRecords`, `typeToRecordCache` and union member
/// sets; Rust keeps them in `seen_type_records` and refers to them by `pointer`, which is their
/// insertion index there.
#[derive(Debug)]
struct SeenTypeRecord {
    color_id: ColorId,
    pointer: i32,

    /// 2021-05-25: It's faster to build a list and reconcile duplicates than to deduplicate using a
    /// set. The likely cause is that the caches head of these lists have low hit-rates for unions,
    /// and that union reconciliation doesn't actually look at most entries in this list.
    ///
    /// Rust-only (performance divergence): the first one, which most records have only, is kept
    /// apart so that it needs no allocation.
    first_jstype: Option<TypeId>,
    other_jstypes: Vec<TypeId>,

    union_members: Option<Box<[i32]>>,
}

impl SeenTypeRecord {
    // port: JSTypeReconserializer.SeenTypeRecord#<init>
    fn new(color_id: ColorId, pointer: i32) -> Self {
        Self {
            color_id,
            pointer,
            first_jstype: None,
            other_jstypes: Vec::new(),
            union_members: None,
        }
    }

    fn add_jstype(&mut self, r#type: TypeId) {
        if self.first_jstype.is_none() {
            self.first_jstype = Some(r#type);
        } else {
            self.other_jstypes.push(r#type);
        }
    }

    /// The `index`th type that was added.
    fn jstype(&self, index: usize) -> Option<TypeId> {
        match index {
            0 => self.first_jstype,
            _ => self.other_jstypes.get(index - 1).copied(),
        }
    }

    fn jstype_count(&self) -> usize {
        usize::from(self.first_jstype.is_some()) + self.other_jstypes.len()
    }
}

/// port: JSTypeReconserializer
///
/// Takes `JSType`s produced by JSCompiler's typechecker and deduplicates and serializes them into
/// the TypedAST colors format.
///
/// The deduplication phase is called "reconciliation". It's necessary because the the TypedAST
/// colors format is simpler than the `JSType` format, and so there is a many-to-one relationship
/// between `JSType`s and TypedAST colors.
pub struct JSTypeReconserializer {
    serialization_mode: SerializationOptions,
    invalidating_types: InvalidatingTypes,
    /// Rust-only (performance divergence): O(1) exact-ID set and 64-bit hash Bloom filter over
    /// `invalidating_types.get_mismatch_locations()`, accelerating `reconcile_object_types_direct`.
    invalidating_exact_ids: LookupSet<TypeId>,
    invalidating_hash_bloom: u64,
    /// Rust-only (performance divergence): zero-copy O(1) precomputed `ColorId` table for named
    /// non-module bundled extern object types from `typed_externs.bin`.
    extern_color_ids: Option<ExternColorIds>,
    hasher: JSTypeColorIdHasher,
    property_pointer: PropertyPointerSource,

    // Cache some commonly used types.
    unknown_record: i32,
    top_function_record: i32,

    // Rust-only (performance divergence): dense lookup table indexed by `TypeId.0` (`-1` = absent),
    // avoiding hash lookups on every serialized type.
    type_to_record_cache: Vec<i32>,
    seen_type_records: IndexMap<ColorId, SeenTypeRecord>,
    disambiguate_edges: SupertypeEdges,

    state: State,
}

type PropertyPointer = dyn Fn(&JsString) -> Option<i32>;

/// Rust-only (performance divergence): concrete storage for the AST-property lookup path so
/// `generate_type_pool` can borrow `properties` and `strings` once across the entire pool build
/// instead of doing a `RefCell::borrow_mut` + dynamic call on every own property of every object.
enum PropertyPointerSource {
    Callback(Box<PropertyPointer>),
    AstProperties {
        properties: Rc<RefCell<LookupSet<JsString>>>,
        strings: Rc<RefCell<StringPoolBuilder>>,
    },
    DirectOnly,
}

enum PropertyLookup<'a> {
    Callback(&'a PropertyPointer),
    AstProperties {
        properties: &'a LookupSet<JsString>,
        prop_ids: LookupMap<JsString, i32>,
        strings: &'a mut StringPoolBuilder,
    },
}

impl PropertyLookup<'_> {
    #[inline]
    fn get_or_put(&mut self, name: &JsString) -> Option<i32> {
        match self {
            Self::Callback(f) => f(name),
            Self::AstProperties {
                properties,
                prop_ids,
                strings,
            } => {
                if !properties.contains(name) {
                    return None;
                }
                if let Some(&id) = prop_ids.get(name) {
                    return Some(id);
                }
                let id = strings.put(name);
                prop_ids.insert(name.clone(), id);
                Some(id)
            }
        }
    }
}

/// Rust-only (performance divergence): scratch sets reused across `reconcile_object_types` calls.
#[derive(Default)]
struct ReconcileScratch {
    instance_pointers: IndexSet<i32>,
    prototype_pointers: IndexSet<i32>,
    own_properties: IndexSet<i32>,
}

// This is a one-way mapping because some JSTypes go to the same Color.
// port: JSTypeReconserializer#JSTYPE_NATIVE_TO_AXIOMATIC_COLOR_MAP
fn jstype_native_to_axiomatic_color_map() -> [(JSTypeNative, &'static Color); 20] {
    [
        // Merge all the various top/bottom-like/unknown types into a single unknown type.
        (JSTypeNative::ALL_TYPE, &standard_colors::UNKNOWN),
        (
            JSTypeNative::CHECKED_UNKNOWN_TYPE,
            &standard_colors::UNKNOWN,
        ),
        (JSTypeNative::NO_OBJECT_TYPE, &standard_colors::UNKNOWN),
        (JSTypeNative::NO_TYPE, &standard_colors::UNKNOWN),
        (JSTypeNative::UNKNOWN_TYPE, &standard_colors::UNKNOWN),
        // Map all the primitives in the obvious way.
        (JSTypeNative::BIGINT_TYPE, &standard_colors::BIGINT),
        (JSTypeNative::BOOLEAN_TYPE, &standard_colors::BOOLEAN),
        (JSTypeNative::GBIGINT_TYPE, &standard_colors::GBIGINT),
        (JSTypeNative::NULL_TYPE, &standard_colors::NULL_OR_VOID),
        (JSTypeNative::NUMBER_TYPE, &standard_colors::NUMBER),
        (JSTypeNative::STRING_TYPE, &standard_colors::STRING),
        (JSTypeNative::SYMBOL_TYPE, &standard_colors::SYMBOL),
        (JSTypeNative::VOID_TYPE, &standard_colors::NULL_OR_VOID),
        // Smoosh top-like function types into a single type.
        (
            JSTypeNative::FUNCTION_FUNCTION_TYPE,
            &standard_colors::TOP_FUNCTION,
        ),
        (JSTypeNative::FUNCTION_TYPE, &standard_colors::TOP_FUNCTION),
        // Smoosh top-like objects into a single type.
        (
            JSTypeNative::FUNCTION_PROTOTYPE,
            &standard_colors::TOP_OBJECT,
        ),
        (
            JSTypeNative::FUNCTION_INSTANCE_PROTOTYPE,
            &standard_colors::TOP_OBJECT,
        ),
        (
            JSTypeNative::OBJECT_FUNCTION_TYPE,
            &standard_colors::TOP_OBJECT,
        ),
        (JSTypeNative::OBJECT_PROTOTYPE, &standard_colors::TOP_OBJECT),
        (JSTypeNative::OBJECT_TYPE, &standard_colors::TOP_OBJECT),
    ]
}

impl JSTypeReconserializer {
    // port: JSTypeReconserializer#<init>
    pub(super) fn with_ast_properties(
        registry: &JSTypeRegistry,
        invalidating_types: InvalidatingTypes,
        properties: Rc<RefCell<LookupSet<JsString>>>,
        strings: Rc<RefCell<StringPoolBuilder>>,
        serialization_mode: SerializationOptions,
    ) -> Self {
        Self::new_inner(
            registry,
            invalidating_types,
            PropertyPointerSource::AstProperties {
                properties,
                strings,
            },
            serialization_mode,
        )
    }

    /// Rust-only (performance divergence): create a reconserializer for direct in-memory
    /// `JSType -> Color` lowering without allocating a `StringPoolBuilder`.
    pub(super) fn for_direct(
        registry: &JSTypeRegistry,
        invalidating_types: InvalidatingTypes,
        serialization_mode: SerializationOptions,
    ) -> Self {
        Self::new_inner(
            registry,
            invalidating_types,
            PropertyPointerSource::DirectOnly,
            serialization_mode,
        )
    }

    // port: JSTypeReconserializer#<init>
    fn new_inner(
        registry: &JSTypeRegistry,
        invalidating_types: InvalidatingTypes,
        property_pointer: PropertyPointerSource,
        serialization_mode: SerializationOptions,
    ) -> Self {
        // Rust-only (performance divergence): room for the records, of which there is about one for
        // six types.
        let records = (registry.type_count() / 4).clamp(2048, 8192);
        let mismatches = invalidating_types.get_mismatch_locations();
        let mut invalidating_exact_ids = LookupSet::with_capacity(mismatches.len());
        let mut invalidating_hash_bloom = 0u64;
        for &(t, _) in mismatches {
            invalidating_exact_ids.insert(t);
            let h = t.hash_code(registry);
            invalidating_hash_bloom |= 1u64 << ((h as u32) & 63);
        }
        let ext_color_ids = extern_color_ids(registry);
        let mut this = Self {
            hasher: JSTypeColorIdHasher::new(registry),
            invalidating_types,
            invalidating_exact_ids,
            invalidating_hash_bloom,
            extern_color_ids: ext_color_ids,
            property_pointer,
            serialization_mode,
            unknown_record: -1,
            top_function_record: -1,
            type_to_record_cache: vec![-1; registry.type_count()],
            seen_type_records: IndexMap::with_capacity_and_hasher(records, Default::default()),
            disambiguate_edges: SupertypeEdges {
                subtypes: Vec::with_capacity(records),
                supertypes: Vec::with_capacity(records),
            },
            state: State::COLLECTING_TYPES,
        };

        this.seed_caches_with_axiomatic_types(registry);

        this.unknown_record = this.seen_type_records[&standard_colors::UNKNOWN.get_id()].pointer;
        this.top_function_record =
            this.seen_type_records[&standard_colors::TOP_FUNCTION.get_id()].pointer;
        this.check_valid_linear_time();
        this
    }

    /// Initializes a JSTypeReconserializer
    ///
    /// `should_propagate_property_name` decides whether a property present on some ObjectType
    /// should actually be serialized. Used to avoid serializing properties that won't impact
    /// optimizations (because they aren't present in the AST)
    // port: JSTypeReconserializer#create
    pub fn create(
        registry: &JSTypeRegistry,
        invalidating_types: InvalidatingTypes,
        string_pool_builder: Rc<RefCell<StringPoolBuilder>>,
        should_propagate_property_name: Box<dyn Fn(&JsString) -> bool>,
        serialization_mode: SerializationOptions,
    ) -> Self {
        Self::new_inner(
            registry,
            invalidating_types,
            PropertyPointerSource::Callback(Box::new(move |name| {
                should_propagate_property_name(name)
                    .then(|| string_pool_builder.borrow_mut().put(name))
            })),
            serialization_mode,
        )
    }

    /// Returns a pointer to the given type. If it is not already serialized, serializes it too
    // port: JSTypeReconserializer#serializeType
    pub fn serialize_type(&mut self, reg: &mut JSTypeRegistry, ast: &Ast, r#type: TypeId) -> i32 {
        self.record_type(reg, ast, r#type)
    }

    #[inline]
    fn cache_record(&mut self, r#type: TypeId, record: i32) -> i32 {
        let idx = r#type.0 as usize;
        if idx >= self.type_to_record_cache.len() {
            self.type_to_record_cache.resize(idx + 1, -1);
        }
        self.type_to_record_cache[idx] = record;
        record
    }

    /// Returns the pointer of the record of `type` (Java returns the record itself).
    // port: JSTypeReconserializer#recordType
    fn record_type(&mut self, reg: &mut JSTypeRegistry, ast: &Ast, r#type: TypeId) -> i32 {
        // Rust-only (performance divergence): check the dense cache first, then dispatch once on
        // `JSTypeClass` instead of 11 sequential `is_*` trait probes, caching forwarded, unknown,
        // and plain-function results in `type_to_record_cache` as well.
        if let Some(&jstype_record) = self.type_to_record_cache.get(r#type.0 as usize)
            && jstype_record >= 0
        {
            return jstype_record;
        }

        match r#type.get_type_class(reg) {
            JSTypeClass::NAMED => {
                let forwarded =
                    closure_jstype::named_type::NamedType::get_referenced_type(r#type, reg);
                let ptr = self.record_type(reg, ast, forwarded);
                return self.cache_record(r#type, ptr);
            }
            JSTypeClass::ENUM_ELEMENT => {
                let forwarded = r#type.get_primitive_type(reg);
                let ptr = self.record_type(reg, ast, forwarded);
                return self.cache_record(r#type, ptr);
            }
            JSTypeClass::WELL_KNOWN_SYMBOL => {
                let forwarded = reg.get_native_type(JSTypeNative::SYMBOL_TYPE);
                let ptr = self.record_type(reg, ast, forwarded);
                return self.cache_record(r#type, ptr);
            }
            JSTypeClass::TEMPLATIZED => {
                let forwarded =
                    closure_jstype::templatized_type::TemplatizedType::get_referenced_type(
                        r#type, reg,
                    );
                let ptr = self.record_type(reg, ast, forwarded);
                return self.cache_record(r#type, ptr);
            }
            JSTypeClass::UNKNOWN | JSTypeClass::NO_RESOLVED | JSTypeClass::TEMPLATE => {
                return self.cache_record(r#type, self.unknown_record);
            }
            JSTypeClass::FUNCTION => {
                if let Some(canon) = r#type.get_canonical_representation(reg) {
                    let ptr = self.record_type(reg, ast, canon);
                    return self.cache_record(r#type, ptr);
                }
                if r#type.is_unknown_type(reg, ast) {
                    return self.cache_record(r#type, self.unknown_record);
                }
                if !r#type.has_instance_type(reg) && r#type.get_closure_primitive(reg).is_none() {
                    return self.cache_record(r#type, self.top_function_record);
                }
                return self.record_object_type(reg, ast, r#type);
            }
            JSTypeClass::UNION => {
                if r#type.is_unknown_type(reg, ast) {
                    return self.cache_record(r#type, self.unknown_record);
                }
                return self.record_union_type(reg, ast, r#type);
            }
            JSTypeClass::INSTANCE_OBJECT
            | JSTypeClass::PROTOTYPE_OBJECT
            | JSTypeClass::RECORD
            | JSTypeClass::ENUM
            | JSTypeClass::NO
            | JSTypeClass::NO_OBJECT => {
                if r#type.is_unknown_type(reg, ast) {
                    return self.cache_record(r#type, self.unknown_record);
                }
                return self.record_object_type(reg, ast, r#type);
            }
            _ => {}
        }

        let forwarded_type: Option<TypeId> = if r#type.is_named_type(reg) {
            Some(closure_jstype::named_type::NamedType::get_referenced_type(
                r#type.to_maybe_named_type(reg).unwrap(),
                reg,
            ))
        } else if r#type.is_enum_element_type(reg) {
            Some(
                r#type
                    .to_maybe_enum_element_type(reg)
                    .unwrap()
                    .get_primitive_type(reg),
            )
        } else if r#type.is_known_symbol_value_type(reg) {
            Some(reg.get_native_type(JSTypeNative::SYMBOL_TYPE))
        } else if r#type.is_templatized_type(reg) {
            Some(
                closure_jstype::templatized_type::TemplatizedType::get_referenced_type(
                    r#type.to_maybe_templatized_type(reg).unwrap(),
                    reg,
                ),
            )
        } else if r#type.is_function_type(reg)
            && r#type
                .to_maybe_function_type(reg)
                .unwrap()
                .get_canonical_representation(reg)
                .is_some()
        {
            r#type
                .to_maybe_function_type(reg)
                .unwrap()
                .get_canonical_representation(reg)
        } else {
            None
        };
        if let Some(forwarded_type) = forwarded_type {
            let ptr = self.record_type(reg, ast, forwarded_type);
            return self.cache_record(r#type, ptr);
        }

        if r#type.is_unknown_type(reg, ast)
            || r#type.is_no_resolved_type(reg)
            || r#type.is_template_type(reg)
        {
            // template types are not serialized because optimizations don't seem to care about them.
            // serialize as the UNKNOWN_TYPE because bounded generics are unsupported
            return self.cache_record(r#type, self.unknown_record);
        }
        if r#type.is_function_type(reg) {
            let fn_type = r#type.to_maybe_function_type(reg).unwrap();
            if !fn_type.has_instance_type(reg) && fn_type.get_closure_primitive(reg).is_none() {
                // Distinguishing different function types does not matter for optimizations unless
                // they are a constructor/interface or have a @closurePrimitive tag associated.
                // Optimization colors don't track function parameter/return/template types, and
                // function literals are all invalidating types during property disambiguation.
                return self.cache_record(r#type, self.top_function_record);
            }
        }

        if r#type.is_union_type(reg) {
            let union = r#type.to_maybe_union_type(reg).unwrap();
            return self.record_union_type(reg, ast, union);
        } else if r#type.is_object_type(reg, ast) {
            let object = r#type.to_maybe_object_type(reg).unwrap();
            return self.record_object_type(reg, ast, object);
        }

        panic!("AssertionError: {}", r#type.to_string(reg, ast));
    }

    // port: JSTypeReconserializer#recordUnionType
    fn record_union_type(&mut self, reg: &mut JSTypeRegistry, ast: &Ast, r#type: TypeId) -> i32 {
        let alternates = r#type.get_alternates(reg, ast);
        // Rust-only (performance divergence): stack-inline up to 8 pointers before spilling to
        // `IndexSet`, avoiding a heap allocation for common 2–4 element unions.
        let mut alt_records = SmallPointerSet::new();
        for &alt_type in alternates.iter() {
            let alt = self.record_type(reg, ast, alt_type);
            match &self.record(alt).union_members {
                None => {
                    alt_records.insert(alt);
                }
                Some(members) => {
                    // Flatten out any nested unions. They are possible due to proxy-like types.
                    for &member in members.iter() {
                        alt_records.insert(member);
                    }
                }
            }
        }

        // Some elements of the union may be equal as Colors
        if alt_records.len() == 1 {
            return alt_records.first().unwrap();
        }

        let union_id = ColorId::union_from_iter(
            alt_records
                .iter()
                .map(|alt_record| self.record(alt_record).color_id),
        );
        let record = self.get_or_create_record(union_id, r#type);

        let run_validation = self.serialization_mode.run_validation();
        match self.record(record).union_members.as_deref() {
            None => {
                self.record_mut(record).union_members = Some(alt_records.into_boxed_slice());
            }
            Some(union_members) if run_validation => {
                if !alt_records.matches_slice(union_members) {
                    let ids = |records: Vec<i32>| -> String {
                        let ids: Vec<String> = records
                            .into_iter()
                            .map(|r| self.record(r).color_id.to_string())
                            .collect();
                        ["[", &ids.join(", "), "]"].join("")
                    };
                    check_state!(
                        false,
                        "Unions with same ID must have same members: %s => %s == %s",
                        union_id,
                        ids(alt_records.iter().collect()),
                        ids(union_members.to_vec())
                    );
                }
            }
            Some(_) => {}
        }

        record
    }

    // port: JSTypeReconserializer#recordObjectType
    fn record_object_type(&mut self, reg: &mut JSTypeRegistry, ast: &Ast, r#type: TypeId) -> i32 {
        let id = match fast_types_to_colors_mode() {
            FastTypesToColorsMode::On => {
                if let Some(cached) = self.extern_color_ids.and_then(|c| c.get(r#type)) {
                    cached
                } else {
                    self.hasher.hash_object_type(reg, ast, r#type)
                }
            }
            FastTypesToColorsMode::Verify => {
                let computed = self.hasher.hash_object_type(reg, ast, r#type);
                if let Some(cached) = self.extern_color_ids.and_then(|c| c.get(r#type)) {
                    assert_eq!(
                        cached, computed,
                        "CLOSURE_RS_FAST_TYPES_TO_COLORS=verify: precomputed extern ColorId mismatch for {type:?}"
                    );
                }
                computed
            }
            FastTypesToColorsMode::Off => self.hasher.hash_object_type(reg, ast, r#type),
        };
        let record = self.get_or_create_record(id, r#type);
        self.add_supertype_edges(reg, ast, r#type, record);

        if r#type.is_function_type(reg) {
            let fn_type = r#type.to_maybe_function_type(reg).unwrap();
            if fn_type.has_instance_type(reg)
                && let Some(instance_type) = fn_type.get_instance_type(reg)
            {
                // We have to serialize these here ahead of time to avoid a
                // ConcurrentModificationException during reconciliation.
                self.serialize_type(reg, ast, instance_type);
                let prototype = FunctionType::get_prototype(fn_type, reg, ast);
                self.serialize_type(reg, ast, prototype);
            }
        }

        record
    }

    // port: JSTypeReconserializer#addSupertypeEdges
    fn add_supertype_edges(
        &mut self,
        reg: &mut JSTypeRegistry,
        ast: &Ast,
        subtype: TypeId,
        serialized_subtype: i32,
    ) {
        self.add_own_ancestor_interface_edges(reg, ast, subtype, serialized_subtype);
        if let Some(implicit_prototype) = subtype.get_implicit_prototype(reg, ast) {
            let supertype = self.serialize_type(reg, ast, implicit_prototype);
            self.disambiguate_edges
                .insert(serialized_subtype, supertype);
        }
    }

    // port: JSTypeReconserializer#getOrCreateRecord
    fn get_or_create_record(&mut self, id: ColorId, jstype: TypeId) -> i32 {
        check_state!(State::COLLECTING_TYPES == self.state || State::GENERATING_POOL == self.state);

        let pointer = self.seen_type_records.len() as i32;
        let record = self
            .seen_type_records
            .entry(id)
            .or_insert_with(|| SeenTypeRecord::new(id, pointer));
        record.add_jstype(jstype);
        let record = record.pointer;
        let idx = jstype.0 as usize;
        if idx >= self.type_to_record_cache.len() {
            self.type_to_record_cache.resize(idx + 1, -1);
        }
        self.type_to_record_cache[idx] = record;

        record
    }

    // port: JSTypeReconserializer#reconcileUnionTypes
    fn reconcile_union_types(&self, seen: &SeenTypeRecord) -> TypeProto {
        let mut members: Vec<i32> = seen.union_members.as_ref().unwrap().to_vec();
        members.sort();
        TypeProto::new_builder()
            .set_union(
                UnionTypeProto::new_builder()
                    .add_all_union_member(members)
                    .build(),
            )
            .build()
    }

    // port: JSTypeReconserializer#reconcileObjectTypes
    fn reconcile_object_types(
        &mut self,
        reg: &mut JSTypeRegistry,
        ast: &Ast,
        seen: i32,
        property_lookup: &mut PropertyLookup<'_>,
        scratch: &mut ReconcileScratch,
    ) -> TypeProto {
        scratch.instance_pointers.clear();
        scratch.prototype_pointers.clear();
        scratch.own_properties.clear();
        let mut is_closure_assert = false;
        let mut is_constructor = false;
        let mut is_invalidating = false;
        let mut properties_keep_original_name = false;

        // Resolving a prototype can append records. Process the original prefix in order.
        for i in 0..self.record(seen).jstype_count() {
            let r#type = self.record(seen).jstype(i).unwrap();
            let obj_type = r#type.to_maybe_object_type(reg);
            if obj_type.is_none() {
                let message = r#type.to_string(reg, ast);
                let _ = check_not_null!(obj_type, "%s", message);
            }
            let obj_type = obj_type.unwrap();

            if obj_type.is_function_type(reg) {
                let fn_type = obj_type.to_maybe_function_type(reg).unwrap();

                // Serialize prototypes and instance types for instantiable types. Even if these
                // types never appear on the AST, optimizations need to know that at runtime these
                // types may be present.
                if fn_type.has_instance_type(reg)
                    && let Some(instance_type) = fn_type.get_instance_type(reg)
                {
                    scratch
                        .instance_pointers
                        .insert(self.serialize_type(reg, ast, instance_type));
                    let prototype = FunctionType::get_prototype(fn_type, reg, ast);
                    scratch
                        .prototype_pointers
                        .insert(self.serialize_type(reg, ast, prototype));
                    is_constructor |= fn_type.is_constructor(reg);
                }

                is_closure_assert |= Self::is_closure_assert(fn_type.get_closure_primitive(reg));
            }

            closure_jstype::object_type::for_each_own_property_name(
                obj_type,
                reg,
                |own_property| {
                    // TODO(b/169899789): consider omitting common, well-known properties like
                    // "prototype" to save space.
                    if let Some(pointer) = property_lookup.get_or_put(own_property) {
                        scratch.own_properties.insert(pointer);
                    }
                },
            );

            is_invalidating |= self
                .invalidating_types
                .is_invalidating(reg, ast, Some(obj_type));

            // To support legacy code, property disambiguation never renames properties of enums
            // (e.g. 'A' in '/** @enum */ const E = {A: 0}`). In theory this would be safe to
            // remove if we clean up code depending on the lack of renaming
            properties_keep_original_name |= obj_type.is_enum_type(reg);
        }

        let object_proto = ObjectTypeProto::new_builder()
            .add_all_instance_type(scratch.instance_pointers.iter().copied())
            .add_all_own_property(scratch.own_properties.iter().copied())
            .add_all_prototype(scratch.prototype_pointers.iter().copied())
            .set_closure_assert(is_closure_assert)
            .set_is_invalidating(is_invalidating)
            .set_marked_constructor(is_constructor)
            .set_properties_keep_original_name(properties_keep_original_name)
            .set_uuid(self.record(seen).color_id.as_byte_string())
            .build();
        TypeProto::new_builder().set_object(object_proto).build()
    }

    /// Returns the interfaces directly implemented and extended by `type`, recording their
    /// disambiguation edges directly without intermediate `Vec` allocations when none or few exist.
    ///
    /// Some of these relationships represent type errors; however, the graph needs to contain
    /// those edges for safe disambiguation. In particular, code generated from other languages
    /// (e.g TS) might have more flexible subtyping rules.
    // port: JSTypeReconserializer#ownAncestorInterfacesOf
    fn add_own_ancestor_interface_edges(
        &mut self,
        reg: &mut JSTypeRegistry,
        ast: &Ast,
        r#type: TypeId,
        serialized_subtype: i32,
    ) {
        let Some(ctor_type) = ObjectType::get_constructor(r#type, reg) else {
            return;
        };
        let (ext, imp) = reg.function_own_ancestor_interfaces(ctor_type);
        let total = ext.len() + imp.len();
        if total == 0 {
            return;
        }
        // Rust-only (performance divergence): stack-inline up to 8 ancestor interfaces before
        // spilling to a heap `Vec`.
        let mut inline = [TypeId(0); 8];
        let spilled: Vec<TypeId>;
        let interfaces = if total <= inline.len() {
            for (to, &interface) in inline.iter_mut().zip(ext.iter().chain(imp)) {
                *to = interface;
            }
            &inline[..total]
        } else {
            spilled = ext.iter().chain(imp).copied().collect();
            &spilled[..]
        };
        // Java serializes all of them before it adds the first edge, which decides the order of
        // the subtypes.
        let mut serialized = SmallPointerSet::new();
        for &interface in interfaces.iter() {
            serialized.insert(self.serialize_type(reg, ast, interface));
        }
        for supertype in serialized.iter() {
            self.disambiguate_edges
                .insert(serialized_subtype, supertype);
        }
    }

    /// Inserts dummy pointers corresponding to all `PrimitiveType`s in the type pool.
    ///
    /// These types will never correspond to an actual `TypeProto`. Instead, all normal `Integer`
    /// offsets into the pool are offset by a number equivalent to the number of `PrimitiveType`
    /// enum elements.
    // port: JSTypeReconserializer#seedCachesWithAxiomaticTypes
    fn seed_caches_with_axiomatic_types(&mut self, registry: &JSTypeRegistry) {
        check_state!(self.seen_type_records.is_empty());

        // Load all the axiomatic records in the right order without any types.
        for axiomatic in OFFSET_TO_AXIOMATIC_COLOR.iter() {
            let index = self.seen_type_records.len() as i32;
            let record = SeenTypeRecord::new(axiomatic.get_id(), index);
            self.seen_type_records.insert(axiomatic.get_id(), record);
        }

        // Add JSTypes corresponding to axiomatic IDs.
        for (jstype_native, axiomatic) in jstype_native_to_axiomatic_color_map() {
            self.get_or_create_record(axiomatic.get_id(), registry.get_native_type(jstype_native));
        }

        check_state!(self.seen_type_records.len() == OFFSET_TO_AXIOMATIC_COLOR.len());
    }

    /// Checks that this instance is in a valid state.
    // port: JSTypeReconserializer#checkValidLinearTime
    fn check_valid_linear_time(&self) {
        if !self.serialization_mode.run_validation() {
            return;
        }

        let total_type_count = self.seen_type_records.len() as i32;
        for seen in self.seen_type_records.values() {
            let offset = seen.pointer;
            check_state!(offset >= 0);
            check_state!(
                offset <= total_type_count,
                "Found invalid pointer %s, out of a total of %s user-defined types",
                offset,
                total_type_count
            );
        }
    }

    /// Generates a "type-pool" representing all the types that this class has encountered through
    /// calls to `serialize_type`.
    ///
    /// After generation, no new types can be added, so subsequent calls to `serialize_type` can
    /// only be used to retrieve pointers to existing types in the type pool.
    // port: JSTypeReconserializer#generateTypePool
    pub fn generate_type_pool(&mut self, reg: &mut JSTypeRegistry, ast: &Ast) -> TypePool {
        check_state!(self.state == State::COLLECTING_TYPES);
        self.check_valid_linear_time();

        let mut builder = TypePool::new_builder();

        if self.serialization_mode.include_debug_info() {
            let mut debug_info = TypePoolDebugInfo::new_builder();
            // Key by source ref to deduplicate the strings, which are pretty long.
            // (ImmutableSetMultimap#inverse().asMap())
            let mut inverse: IndexMap<NodeId, IndexSet<TypeId>> = IndexMap::<_, _>::default();
            for (r#type, locations) in self.invalidating_types.get_mismatch_locations() {
                for &location in locations {
                    inverse.entry(location).or_default().insert(*r#type);
                }
            }
            for (location, types) in inverse {
                let mut involved_colors: Vec<i32> = Vec::new();
                for t in types {
                    if t.is_union_type(reg) {
                        let message = t.to_string(reg, ast);
                        check_state!(!t.is_union_type(reg), "%s", message);
                    }
                    // Ensure all types are recorded before reconciliation.
                    let pointer = self.serialize_type(reg, ast, t);
                    if !involved_colors.contains(&pointer) {
                        involved_colors.push(pointer);
                    }
                }
                involved_colors.sort();
                debug_info = debug_info.add_mismatch(
                    TypePoolDebugInfoMismatch::new_builder()
                        .set_source_ref(location.get_location(ast))
                        .add_all_involved_color(involved_colors)
                        .build(),
                );
            }
            builder = builder.set_debug_info(debug_info.build());
        }

        self.state = State::GENERATING_POOL;

        let mut scratch = ReconcileScratch::default();
        // Temporarily take `property_pointer` out of `self` so `reconcile_object_types` can borrow
        // `self` mutably (to serialize referenced prototypes/instances) without re-borrowing
        // `RefCell` on every property.
        let property_source = std::mem::replace(
            &mut self.property_pointer,
            PropertyPointerSource::Callback(Box::new(|_| None)),
        );
        match &property_source {
            PropertyPointerSource::AstProperties {
                properties,
                strings,
            } => {
                let props_guard = properties.borrow();
                let mut strs_guard = strings.borrow_mut();
                let mut lookup = PropertyLookup::AstProperties {
                    properties: &props_guard,
                    prop_ids: LookupMap::default(),
                    strings: &mut strs_guard,
                };
                let mut i = 0;
                while i < self.seen_type_records.len() {
                    let (color_id, pointer, is_union) = {
                        let seen = &self.seen_type_records[i];
                        (seen.color_id, seen.pointer, seen.union_members.is_some())
                    };
                    i += 1;
                    if standard_colors::AXIOMATIC_COLORS.contains_key(&color_id) {
                        check_state!(
                            TypePointers::is_axiomatic(pointer),
                            "Missing .type for SeenTypeRecord %s",
                            format!("{:?}", self.record(pointer))
                        );
                        continue;
                    }
                    let type_proto = if is_union {
                        self.reconcile_union_types(self.record(pointer))
                    } else {
                        self.reconcile_object_types(reg, ast, pointer, &mut lookup, &mut scratch)
                    };
                    builder = builder.add_type(type_proto);
                }
            }
            PropertyPointerSource::Callback(callback) => {
                let mut lookup = PropertyLookup::Callback(callback.as_ref());
                let mut i = 0;
                while i < self.seen_type_records.len() {
                    let (color_id, pointer, is_union) = {
                        let seen = &self.seen_type_records[i];
                        (seen.color_id, seen.pointer, seen.union_members.is_some())
                    };
                    i += 1;
                    if standard_colors::AXIOMATIC_COLORS.contains_key(&color_id) {
                        check_state!(
                            TypePointers::is_axiomatic(pointer),
                            "Missing .type for SeenTypeRecord %s",
                            format!("{:?}", self.record(pointer))
                        );
                        continue;
                    }
                    let type_proto = if is_union {
                        self.reconcile_union_types(self.record(pointer))
                    } else {
                        self.reconcile_object_types(reg, ast, pointer, &mut lookup, &mut scratch)
                    };
                    builder = builder.add_type(type_proto);
                }
            }
            PropertyPointerSource::DirectOnly => {
                panic!("generate_type_pool called on DirectOnly JSTypeReconserializer")
            }
        }
        self.property_pointer = property_source;

        for (subtype, supertype) in self.disambiguate_edges.iter() {
            builder = builder.add_disambiguation_edges(
                SubtypingEdge::new_builder()
                    .set_subtype(subtype)
                    .set_supertype(supertype)
                    .build(),
            );
        }

        self.state = State::FINISHED;
        self.check_valid_linear_time();
        builder.build()
    }

    /// Rust-only (performance divergence): reconcile one object `SeenTypeRecord` directly into a
    /// `DirectObjectSpec` without building an `ObjectTypeProto` or interning strings in a
    /// `StringPoolBuilder`. The property names are not collected, only where they are.
    fn reconcile_object_types_direct(
        &mut self,
        reg: &mut JSTypeRegistry,
        ast: &Ast,
        seen: i32,
    ) -> (DirectObjectSpec, DirectOwnProperties) {
        let mut instance_pointers = SmallPointerSet::new();
        let mut prototype_pointers = SmallPointerSet::new();
        let mut own_properties = DirectOwnProperties::None;
        let mut flags = SingleColorFlags::default();

        let jstypes_len = self.record(seen).jstype_count();
        for i in 0..jstypes_len {
            let r#type = self.record(seen).jstype(i).unwrap();
            let obj_type = r#type.to_maybe_object_type(reg);
            if obj_type.is_none() {
                let message = r#type.to_string(reg, ast);
                let _ = check_not_null!(obj_type, "%s", message);
            }
            let obj_type = obj_type.unwrap();

            if obj_type.is_function_type(reg) {
                let fn_type = obj_type.to_maybe_function_type(reg).unwrap();
                if fn_type.has_instance_type(reg)
                    && let Some(instance_type) = fn_type.get_instance_type(reg)
                {
                    instance_pointers.insert(self.serialize_type(reg, ast, instance_type));
                    let prototype = FunctionType::get_prototype(fn_type, reg, ast);
                    prototype_pointers.insert(self.serialize_type(reg, ast, prototype));
                    flags.constructor |= fn_type.is_constructor(reg);
                }
                flags.closure_assert |= Self::is_closure_assert(fn_type.get_closure_primitive(reg));
            }
            own_properties.push(OwnPropertyNames::of(obj_type, reg));
            if !flags.invalidating {
                flags.invalidating = self.is_invalidating_object_fast(reg, ast, obj_type);
            }
            flags.properties_keep_original_name |= obj_type.is_enum_type(reg);
        }

        let spec = DirectObjectSpec {
            instance_pointers,
            prototype_pointers,
            flags,
        };
        (spec, own_properties)
    }

    /// Rust-only (performance divergence): fast `InvalidatingTypes::is_invalidating` for an
    /// already-unwrapped non-unknown, non-empty, non-union, non-templatized `ObjectType`. Checks
    /// `is_ambiguous_or_structural` first (pure `JSTypeClass` dispatch, zero hashing), then the
    /// exact-ID set and 64-bit hash Bloom filter before falling back to `InvalidatingTypes`.
    #[inline]
    fn is_invalidating_object_fast(
        &self,
        reg: &mut JSTypeRegistry,
        ast: &Ast,
        obj_type: TypeId,
    ) -> bool {
        let fast = match obj_type.get_type_class(reg) {
            JSTypeClass::UNKNOWN
            | JSTypeClass::NO
            | JSTypeClass::NO_OBJECT
            | JSTypeClass::NO_RESOLVED
            | JSTypeClass::RECORD
            | JSTypeClass::PROXY_OBJECT => true,
            JSTypeClass::ENUM => self.in_invalidating_set(reg, ast, obj_type),
            JSTypeClass::FUNCTION => {
                !obj_type.is_nominal_constructor_or_interface(reg)
                    || obj_type.is_ambiguous_constructor(reg, ast)
                    || self.in_invalidating_set(reg, ast, obj_type)
            }
            JSTypeClass::PROTOTYPE_OBJECT => {
                let ambig = match obj_type.get_owner_function(reg) {
                    None => true,
                    Some(owner) => {
                        !owner.is_nominal_constructor_or_interface(reg)
                            || owner.is_ambiguous_constructor(reg, ast)
                            || owner.is_structural_interface(reg)
                    }
                };
                ambig || self.in_invalidating_set(reg, ast, obj_type)
            }
            JSTypeClass::INSTANCE_OBJECT => {
                let ambig = match obj_type.get_constructor(reg) {
                    None => true,
                    Some(ctor) => {
                        ctor.is_ambiguous_constructor(reg, ast) || ctor.is_structural_interface(reg)
                    }
                };
                ambig || self.in_invalidating_set(reg, ast, obj_type)
            }
            _ => self
                .invalidating_types
                .is_invalidating(reg, ast, Some(obj_type)),
        };
        if fast_types_to_colors_mode() == FastTypesToColorsMode::Verify {
            let expected = self
                .invalidating_types
                .is_invalidating(reg, ast, Some(obj_type));
            assert_eq!(
                fast, expected,
                "CLOSURE_RS_FAST_TYPES_TO_COLORS=verify: is_invalidating_object_fast mismatch for {obj_type:?}"
            );
        }
        fast
    }

    #[inline]
    fn in_invalidating_set(&self, reg: &mut JSTypeRegistry, ast: &Ast, obj_type: TypeId) -> bool {
        if self.invalidating_exact_ids.contains(&obj_type) {
            return true;
        }
        let hash = obj_type.hash_code(reg);
        if (self.invalidating_hash_bloom & (1u64 << ((hash as u32) & 63))) == 0 {
            return false;
        }
        self.invalidating_types
            .is_invalidating(reg, ast, Some(obj_type))
    }

    /// Rust-only (performance divergence): lower all collected `JSType`s straight into a
    /// `ColorPool` and dense `pointer -> Color` table, skipping `TypePool` protobuf serialization,
    /// `StringPoolBuilder`, and `ColorPool` `Definitions` construction for the optimization shard.
    pub(super) fn into_color_pool_direct(
        self,
        reg: &mut JSTypeRegistry,
        ast: &Ast,
        ast_properties: LookupSet<JsString>,
        color_pool_builder: &mut super::color_pool::Builder,
    ) -> (Arc<super::color_pool::ColorPool>, Vec<Option<Color>>) {
        let (pool, colors, _) =
            self.into_color_pool_direct_inner(reg, ast, ast_properties, color_pool_builder, false);
        (pool, colors)
    }

    /// Rust-only (verification): runs `into_color_pool_direct` and, from the exact same
    /// single-pass `seen_type_records` (avoiding double `FunctionType::get_prototype` mutation on
    /// `JSTypeRegistry`), also produces the reference `(TypePool, Vec<ColorId>, Vec<JsString>)`
    /// via `reconcile_object_types` / `reconcile_union_types` so `CLOSURE_RS_DIRECT_COLOR_POOL=verify`
    /// can compare `build_with_direct_shard` against `add_optimization_shard` + `build()`.
    pub(super) fn into_color_pool_direct_with_reference(
        self,
        reg: &mut JSTypeRegistry,
        ast: &Ast,
        ast_properties: LookupSet<JsString>,
        color_pool_builder: &mut super::color_pool::Builder,
    ) -> (
        Arc<super::color_pool::ColorPool>,
        Vec<Option<Color>>,
        ReferenceShardData,
    ) {
        let (pool, colors, reference) =
            self.into_color_pool_direct_inner(reg, ast, ast_properties, color_pool_builder, true);
        (pool, colors, reference.unwrap())
    }

    fn into_color_pool_direct_inner(
        mut self,
        reg: &mut JSTypeRegistry,
        ast: &Ast,
        ast_properties: LookupSet<JsString>,
        color_pool_builder: &mut super::color_pool::Builder,
        build_reference: bool,
    ) -> (
        Arc<super::color_pool::ColorPool>,
        Vec<Option<Color>>,
        Option<ReferenceShardData>,
    ) {
        check_state!(self.state == State::COLLECTING_TYPES);
        self.check_valid_linear_time();

        let mut mismatch_locations = Vec::new();
        let mut ref_type_pool_builder = build_reference.then(TypePool::new_builder);
        let mut ref_string_pool = build_reference.then(super::string_pool::StringPool::builder);
        let mut ref_prop_ids: LookupMap<JsString, i32> = LookupMap::default();
        if self.serialization_mode.include_debug_info() {
            let mut ref_debug_info = build_reference.then(TypePoolDebugInfo::new_builder);
            let mut inverse: IndexMap<NodeId, IndexSet<TypeId>> = IndexMap::default();
            for (r#type, locations) in self.invalidating_types.get_mismatch_locations() {
                for &location in locations {
                    inverse.entry(location).or_default().insert(*r#type);
                }
            }
            for (location, types) in inverse {
                let mut involved_colors: Vec<i32> = Vec::new();
                for t in types {
                    if t.is_union_type(reg) {
                        let message = t.to_string(reg, ast);
                        check_state!(!t.is_union_type(reg), "%s", message);
                    }
                    let pointer = self.serialize_type(reg, ast, t);
                    if !involved_colors.contains(&pointer) {
                        involved_colors.push(pointer);
                    }
                }
                involved_colors.sort();
                let source_ref = location.get_location(ast);
                if let Some(debug_info) = &mut ref_debug_info {
                    *debug_info = std::mem::replace(debug_info, TypePoolDebugInfo::new_builder())
                        .add_mismatch(
                            TypePoolDebugInfoMismatch::new_builder()
                                .set_source_ref(source_ref.clone())
                                .add_all_involved_color(involved_colors.iter().copied())
                                .build(),
                        );
                }
                for pointer in involved_colors {
                    mismatch_locations.push((self.record(pointer).color_id, source_ref.clone()));
                }
            }
            if let (Some(builder), Some(debug_info)) = (&mut ref_type_pool_builder, ref_debug_info)
            {
                *builder = std::mem::replace(builder, TypePool::new_builder())
                    .set_debug_info(debug_info.build());
            }
        }

        self.state = State::GENERATING_POOL;

        let axiomatic_len = OFFSET_TO_AXIOMATIC_COLOR.len();
        let mut specs: Vec<DirectTypeSpec> =
            Vec::with_capacity(self.seen_type_records.len().saturating_sub(axiomatic_len));
        let mut own_properties: Vec<DirectOwnProperties> = Vec::with_capacity(specs.capacity());
        let mut ref_scratch = ReconcileScratch::default();
        // Rust-only (performance divergence): `seed_caches_with_axiomatic_types` inserts all
        // axiomatic colors at indices `0..axiomatic_len`, so start directly at `axiomatic_len`
        // instead of probing `AXIOMATIC_COLORS` on every record.
        let mut i = axiomatic_len;
        while i < self.seen_type_records.len() {
            let (color_id, pointer, is_union) = {
                let seen = &self.seen_type_records[i];
                (seen.color_id, seen.pointer, seen.union_members.is_some())
            };
            i += 1;
            debug_assert!(!standard_colors::AXIOMATIC_COLORS.contains_key(&color_id));
            let _ = color_id;
            let spec = if is_union {
                let mut members: Vec<i32> = self
                    .record(pointer)
                    .union_members
                    .as_deref()
                    .unwrap()
                    .to_vec();
                members.sort();
                own_properties.push(DirectOwnProperties::None);
                DirectTypeSpec::Union(members.into_boxed_slice())
            } else {
                let (spec, names) = self.reconcile_object_types_direct(reg, ast, pointer);
                own_properties.push(names);
                DirectTypeSpec::Object(spec)
            };
            specs.push(spec);

            if let (Some(builder), Some(string_pool)) =
                (&mut ref_type_pool_builder, &mut ref_string_pool)
            {
                let type_proto = if is_union {
                    self.reconcile_union_types(self.record(pointer))
                } else {
                    let mut lookup = PropertyLookup::AstProperties {
                        properties: &ast_properties,
                        prop_ids: std::mem::take(&mut ref_prop_ids),
                        strings: string_pool,
                    };
                    let proto = self.reconcile_object_types(
                        reg,
                        ast,
                        pointer,
                        &mut lookup,
                        &mut ref_scratch,
                    );
                    if let PropertyLookup::AstProperties { prop_ids, .. } = lookup {
                        ref_prop_ids = prop_ids;
                    }
                    proto
                };
                *builder = std::mem::replace(builder, TypePool::new_builder()).add_type(type_proto);
            }
        }

        let reference = if let (Some(mut builder), Some(string_pool)) =
            (ref_type_pool_builder, ref_string_pool)
        {
            for (subtype, supertype) in self.disambiguate_edges.iter() {
                builder = builder.add_disambiguation_edges(
                    SubtypingEdge::new_builder()
                        .set_subtype(subtype)
                        .set_supertype(supertype)
                        .build(),
                );
            }
            Some((builder.build(), string_pool.into_interned_strings()))
        } else {
            None
        };

        self.state = State::FINISHED;
        self.check_valid_linear_time();

        let color_ids: Vec<ColorId> = self
            .seen_type_records
            .into_keys()
            .skip(axiomatic_len)
            .collect();
        let reference =
            reference.map(|(type_pool, strings)| (type_pool, color_ids.clone(), strings));
        let direct = DirectTypePool {
            color_ids,
            specs,
            own_properties,
            ast_properties,
            disambiguate_edges: self.disambiguate_edges,
            mismatch_locations,
        };
        let (color_pool, direct_colors) = color_pool_builder.build_with_direct_shard(direct);
        (color_pool, direct_colors, reference)
    }

    /// The records are in pointer order. The axiomatic colors have no entries in the shard.
    pub(super) fn into_shard_color_ids(self) -> Vec<ColorId> {
        self.seen_type_records
            .into_keys()
            .skip(OFFSET_TO_AXIOMATIC_COLOR.len())
            .collect()
    }

    /// Returns a map from `ObjectTypeProto#getUuid()` to the originating `JSType`s.
    ///
    /// Only intended to be used for debug logging.
    // port: JSTypeReconserializer#getColorIdToJSTypeMapForDebugging
    pub fn get_color_id_to_jstype_map_for_debugging(&self) -> IndexMap<String, Vec<TypeId>> {
        // note: returns JSType values instead of String values, even though all that's needed for
        // debugging are the strings, to avoid the memory overhead of calculating all string
        // representations at once
        let mut color_id_to_types: IndexMap<String, Vec<TypeId>> = IndexMap::<_, _>::default();
        for (idx, &record) in self.type_to_record_cache.iter().enumerate() {
            if record < 0 {
                continue;
            }
            let jstype = TypeId(idx as u32);
            color_id_to_types
                .entry(self.record(record).color_id.to_string())
                .or_default()
                .push(jstype);
        }
        // ImmutableMultimap.Builder#orderKeysBy(naturalOrder())
        color_id_to_types.sort_keys();
        color_id_to_types
    }

    /// Rust-only: the record with the given pointer (its index in `seen_type_records`).
    fn record(&self, pointer: i32) -> &SeenTypeRecord {
        &self.seen_type_records[pointer as usize]
    }

    /// Rust-only: the record with the given pointer (its index in `seen_type_records`).
    fn record_mut(&mut self, pointer: i32) -> &mut SeenTypeRecord {
        &mut self.seen_type_records[pointer as usize]
    }

    /// Returns whether this is some assertion call that should be removed by optimizations when
    /// --remove_closure_asserts is enabled.
    // port: JSTypeReconserializer#isClosureAssert
    fn is_closure_assert(primitive: Option<ClosurePrimitive>) -> bool {
        let Some(primitive) = primitive else {
            return false;
        };

        match primitive {
            ClosurePrimitive::ASSERTS_TRUTHY | ClosurePrimitive::ASSERTS_MATCHES_RETURN => true,
            ClosurePrimitive::ASSERTS_FAIL =>
            // technically an assertion function, but not removed by ClosureCodeRemoval
            {
                false
            }
        }
    }
}
