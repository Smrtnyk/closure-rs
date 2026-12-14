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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit ab8910a:
//   src/com/google/javascript/jscomp/serialization/ColorPool.java.

//! Port of serialization/ColorPool.java.
use super::js_type_reconserializer::{DirectObjectSpec, DirectTypePool, DirectTypeSpec};
use super::malformed_typed_ast_exception::{DebugParam, MalformedTypedAstException};
use super::string_pool::StringPool;
use super::type_pointers::{OFFSET_TO_AXIOMATIC_COLOR, TypePointers};
use super::types_proto::{TypePool, TypeProto, TypeProtoKindCase};
use closure_rhino::fast_hash::{IndexMap, IndexSet, LookupMap, LookupSet};
use closure_rhino::js_string::JsString;
use closure_rhino::jscomp_base::tri::Tri;
use closure_rhino::jscomp_colors::color::Color;
use closure_rhino::jscomp_colors::color_id::ColorId;
use closure_rhino::jscomp_colors::color_registry::{self, ColorRegistry};
use closure_rhino::jscomp_colors::standard_colors;
use closure_rhino::{check_not_null, check_state};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

/// port: ColorPool
///
/// A set of `Color`s reconstructed from possibly many `TypePool` protos.
///
/// Protos representing the same Color are reconciled while the pool is built. Reconciliation
/// ensures that, within a pool, each ColorId corresponds to at most one Color.
///
/// It's possible for two Color objects with the same ID to have different definitions between
/// different ColorPools, but mixing multiple ColorPools is likely a design error.
/// Rust-only (performance divergence): holds an immutable pre-validated runtime shard (such as
/// `runtime_libs.typedast`) inside `ColorPool` so runtime-only `Color`s that do not overlap user
/// types, `REQUIRED_IDS`, or disambiguation edges are materialized lazily on `ColorPool::get_color`
/// instead of eagerly on every compile.
struct LazyRuntimeShard {
    types: Arc<TypePool>,
    strings: ShardStrings,
    rt_ids: Arc<[ColorId]>,
    rt_id_to_idx: LookupMap<ColorId, u32>,
    rt_colors: Vec<Option<Color>>,
    rt_state: Vec<u8>,
}

impl LazyRuntimeShard {
    #[inline]
    fn resolve_runtime_ptr(&mut self, ptr: i32) -> Color {
        if TypePointers::is_axiomatic(ptr) {
            OFFSET_TO_AXIOMATIC_COLOR[ptr as usize].clone()
        } else {
            self.resolve_runtime_idx(TypePointers::trim_offset(ptr) as usize)
        }
    }

    fn resolve_runtime_idx(&mut self, rt_idx: usize) -> Color {
        if let Some(existing) = &self.rt_colors[rt_idx] {
            return existing.clone();
        }
        let id = self.rt_ids[rt_idx];
        if self.rt_state[rt_idx] == 1 {
            MalformedTypedAstException::new(format!("Cyclic Color structure detected: [{{{id}}}]"))
                .throw();
        }
        self.rt_state[rt_idx] = 1;
        // Clone the TypePool Arc cheaply so we can recursively borrow `&mut self`.
        let types = Arc::clone(&self.types);
        let proto = &types.get_type_list()[rt_idx];
        let result = match proto.get_kind_case() {
            TypeProtoKindCase::OBJECT => {
                let obj_proto = proto.get_object();
                let inst_list = obj_proto.get_instance_type_list();
                let proto_list = obj_proto.get_prototype_list();
                let own_count = obj_proto.get_own_property_count() as usize;
                let mut instance_colors = if inst_list.is_empty() {
                    IndexSet::default()
                } else {
                    IndexSet::with_capacity_and_hasher(inst_list.len(), Default::default())
                };
                let mut prototypes = if proto_list.is_empty() {
                    IndexSet::default()
                } else {
                    IndexSet::with_capacity_and_hasher(proto_list.len(), Default::default())
                };
                let mut own_properties = if own_count == 0 {
                    IndexSet::default()
                } else {
                    IndexSet::with_capacity_and_hasher(own_count, Default::default())
                };
                for &ptr in inst_list {
                    let color = self.resolve_runtime_ptr(ptr);
                    instance_colors.insert(color);
                }
                for &ptr in proto_list {
                    let color = self.resolve_runtime_ptr(ptr);
                    prototypes.insert(color);
                }
                for i in 0..obj_proto.get_own_property_count() {
                    own_properties.insert(self.strings.get(obj_proto.get_own_property(i)));
                }
                Color::single_builder()
                    .set_id(id)
                    .set_instance_colors(instance_colors)
                    .set_prototypes(prototypes)
                    .set_own_properties(own_properties)
                    .set_closure_assert(obj_proto.get_closure_assert())
                    .set_constructor(obj_proto.get_marked_constructor())
                    .set_invalidating(obj_proto.get_is_invalidating())
                    .set_properties_keep_original_name(
                        obj_proto.get_properties_keep_original_name(),
                    )
                    .build()
            }
            TypeProtoKindCase::UNION => {
                let rt_members = proto.get_union().get_union_member_list();
                let mut union =
                    IndexSet::with_capacity_and_hasher(rt_members.len(), Default::default());
                for &member_ptr in rt_members {
                    let member = self.resolve_runtime_ptr(member_ptr);
                    MalformedTypedAstException::check_well_formed_with_param(
                        !member.is_union(),
                        "Reconciling union with non-union",
                        &DebugParam(proto),
                    );
                    union.insert(member);
                }
                let result = Color::create_union_owned_flat(union);
                check_state!(id == result.get_id(), "%s == %s", id, result);
                result
            }
            _ => panic!("{proto:?}"),
        };
        self.rt_colors[rt_idx] = Some(result.clone());
        self.rt_state[rt_idx] = 2;
        result
    }
}

pub struct ColorPool {
    id_to_color: IndexMap<ColorId, Color>,
    lazy_runtime: Option<Mutex<LazyRuntimeShard>>,
    color_registry: Arc<ColorRegistry>,
    /// Non-empty for testing only. Normally empty to save on memory.
    shard_views: Vec<Arc<ShardView>>,
}

impl ColorPool {
    // port: ColorPool#<init>
    fn new(
        id_to_color: IndexMap<ColorId, Color>,
        color_registry: Arc<ColorRegistry>,
        shard_views: Vec<Arc<ShardView>>,
    ) -> Self {
        Self {
            id_to_color,
            lazy_runtime: None,
            color_registry,
            shard_views,
        }
    }

    fn new_with_lazy_runtime(
        id_to_color: IndexMap<ColorId, Color>,
        lazy_runtime: Option<Mutex<LazyRuntimeShard>>,
        color_registry: Arc<ColorRegistry>,
        shard_views: Vec<Arc<ShardView>>,
    ) -> Self {
        Self {
            id_to_color,
            lazy_runtime,
            color_registry,
            shard_views,
        }
    }

    // port: ColorPool#getColor
    pub fn get_color(&self, id: ColorId) -> Option<Color> {
        if let Some(color) = self.id_to_color.get(&id) {
            return Some(color.clone());
        }
        if let Some(lazy) = &self.lazy_runtime {
            let mut guard = lazy.lock().unwrap();
            if let Some(&rt_idx) = guard.rt_id_to_idx.get(&id) {
                return Some(guard.resolve_runtime_idx(rt_idx as usize));
            }
        }
        None
    }

    /// Rust-only (verification): return all runtime `ColorId`s held in `lazy_runtime`.
    pub(super) fn lazy_runtime_color_ids(&self) -> Vec<ColorId> {
        match &self.lazy_runtime {
            Some(lazy) => lazy.lock().unwrap().rt_ids.to_vec(),
            None => Vec::new(),
        }
    }

    // port: ColorPool#getRegistry
    pub fn get_registry(&self) -> &Arc<ColorRegistry> {
        &self.color_registry
    }

    // port: ColorPool#getOnlyShardForTesting
    pub fn get_only_shard_for_testing(&self) -> &Arc<ShardView> {
        assert_eq!(self.shard_views.len(), 1);
        &self.shard_views[0]
    }

    // port: ColorPool#builder
    pub fn builder() -> Builder {
        Builder::new()
    }

    // port: ColorPool#fromOnlyShardForTesting
    pub fn from_only_shard_for_testing(
        type_pool: Arc<TypePool>,
        string_pool: Arc<StringPool>,
    ) -> Arc<ColorPool> {
        let mut builder = ColorPool::builder();
        builder.add_shard_and(type_pool, string_pool).for_testing();
        builder.build()
    }
}

/// The `TypePool.getDefaultInstance()` object: Java adds it as a shard by identity, so every
/// TypedAst without a type pool shares this one `Arc`.
static DEFAULT_TYPE_POOL: LazyLock<Arc<TypePool>> =
    LazyLock::new(|| Arc::new(TypePool::get_default_instance()));

/// Rust-only: Java's `TypePool.getDefaultInstance()` object identity.
pub fn default_type_pool() -> Arc<TypePool> {
    DEFAULT_TYPE_POOL.clone()
}

/// port: ColorPool.ShardView
///
/// A view of the pool based on one of the input shards.
pub struct ShardView {
    trimmed_offset_to_id: Arc<[ColorId]>,
    prevalidated: bool,

    // Fields only present before/while the ColorPool is being built. Null afterwards.
    pools: Mutex<Option<(Arc<TypePool>, ShardStrings)>>,

    // Set once the complete pool is built.
    color_pool: OnceLock<Arc<ColorPool>>,
}

impl ShardView {
    // port: ColorPool.ShardView#<init>
    fn new(
        type_pool: Arc<TypePool>,
        string_pool: ShardStrings,
        trimmed_offset_to_id: Arc<[ColorId]>,
        prevalidated: bool,
    ) -> Self {
        Self {
            trimmed_offset_to_id,
            prevalidated,
            pools: Mutex::new(Some((type_pool, string_pool))),
            color_pool: OnceLock::new(),
        }
    }

    // port: ColorPool.ShardView#getColor
    pub fn get_color(&self, pointer: i32) -> Color {
        let color_pool = self.color_pool.get();
        check_state!(color_pool.is_some(), "%s", "ShardView");
        color_pool.unwrap().get_color(self.get_id(pointer)).unwrap()
    }

    // port: ColorPool.ShardView#getId
    fn get_id(&self, untrimmed_offset: i32) -> ColorId {
        if TypePointers::is_axiomatic(untrimmed_offset) {
            OFFSET_TO_AXIOMATIC_COLOR[untrimmed_offset as usize].get_id()
        } else {
            self.trimmed_offset_to_id[TypePointers::trim_offset(untrimmed_offset) as usize]
        }
    }

    // port: ColorPool.ShardView#updateStateAfterColorPoolIsBuilt
    fn update_state_after_color_pool_is_built(&self, color_pool: Arc<ColorPool>) {
        let _ = self.color_pool.set(color_pool);
        *self.pools.lock().unwrap() = None;
    }

    fn pools(&self) -> (Arc<TypePool>, ShardStrings) {
        self.pools.lock().unwrap().as_ref().unwrap().clone()
    }
}

#[derive(Clone)]
enum ShardStrings {
    Serialized(Arc<StringPool>),
    Interned(Arc<[JsString]>),
}

impl ShardStrings {
    fn get(&self, offset: i32) -> JsString {
        match self {
            Self::Serialized(pool) => pool.get(offset),
            Self::Interned(names) => names[offset as usize].clone(),
        }
    }
}

struct ShardInputs {
    index: usize,
    view: Arc<ShardView>,
    types: Arc<TypePool>,
    strings: ShardStrings,
}

/// Borrow the original definitions for the duration of reconciliation. Both row order and
/// the order of contributing shards are significant for colors and diagnostics.
#[derive(Clone, Copy)]
struct Definition<'a> {
    shard: &'a ShardInputs,
    proto: &'a TypeProto,
}

/// Most colors are defined in one shard. Keep the first definition in the table itself.
enum DefinitionRow<'a> {
    One(Definition<'a>),
    Several(Vec<Definition<'a>>),
}

impl<'a> DefinitionRow<'a> {
    fn push(&mut self, definition: Definition<'a>) {
        match self {
            Self::One(first) => *self = Self::Several(vec![*first, definition]),
            Self::Several(definitions) => definitions.push(definition),
        }
    }

    fn as_slice(&self) -> &[Definition<'a>] {
        match self {
            Self::One(first) => std::slice::from_ref(first),
            Self::Several(definitions) => definitions,
        }
    }
}

type Definitions<'a> = IndexMap<ColorId, DefinitionRow<'a>>;

/// port: ColorPool.Builder
///
/// Collects `TypePool`s and other data into `ShardView`s and then reconciles them into a single
/// `ColorPool`.
pub struct Builder {
    /// LinkedIdentityHashMap<TypePool, ShardView>: keyed by the TypePool's `Arc` address.
    proto_to_shard: IndexMap<usize, (Arc<TypePool>, Arc<ShardView>)>,
    id_to_color: IndexMap<ColorId, Color>,
    registry: color_registry::Builder,
    // Java uses a nonempty definition table as the guard against building twice.
    has_proto_rows: bool,
    for_testing: bool,

    reconcilation_debug_stack: Vec<ColorId>,
}

static PENDING_COLOR: LazyLock<Color> = LazyLock::new(|| {
    Color::single_builder()
        .set_id(ColorId::from_unsigned(0xDEADBEEF))
        .build()
});

impl Builder {
    // port: ColorPool.Builder#<init>
    fn new() -> Self {
        let mut id_to_color = IndexMap::<_, _>::default();
        for (id, color) in standard_colors::AXIOMATIC_COLORS.iter() {
            id_to_color.insert(*id, color.clone());
        }
        Self {
            proto_to_shard: IndexMap::<_, _>::default(),
            id_to_color,
            registry: ColorRegistry::builder(),
            has_proto_rows: false,
            for_testing: false,
            reconcilation_debug_stack: Vec::new(),
        }
    }

    // port: ColorPool.Builder#addShardAnd
    pub fn add_shard_and(
        &mut self,
        type_pool: Arc<TypePool>,
        string_pool: Arc<StringPool>,
    ) -> &mut Self {
        self.add_shard(type_pool, string_pool);
        self
    }

    // port: ColorPool.Builder#forTesting
    fn for_testing(&mut self) -> &mut Self {
        self.for_testing = true;
        self
    }

    // port: ColorPool.Builder#addShard
    pub fn add_shard(
        &mut self,
        type_pool: Arc<TypePool>,
        string_pool: Arc<StringPool>,
    ) -> Arc<ShardView> {
        self.register_shard(
            type_pool,
            ShardStrings::Serialized(string_pool),
            false,
            create_trimmed_offset_to_id,
        )
    }

    /// An in-memory compilation has already assigned these color IDs and string pointers.
    /// Deserialized shards still derive and validate their IDs from the serialized definitions.
    pub(super) fn add_optimization_shard(
        &mut self,
        type_pool: TypePool,
        ids: Vec<ColorId>,
        strings: Vec<JsString>,
    ) -> Arc<ShardView> {
        debug_assert_eq!(
            ids.as_slice(),
            create_trimmed_offset_to_id(&type_pool).as_ref()
        );
        self.register_shard(
            Arc::new(type_pool),
            ShardStrings::Interned(strings.into()),
            false,
            |_| Arc::from(ids),
        )
    }

    /// Rust-only (performance divergence): register an immutable shard whose `trimmed_offset_to_id`
    /// table has already been computed and validated once (e.g. cached `runtime_libs.typedast`),
    /// avoiding repeated per-compile validation and ID hashing.
    pub(super) fn add_prevalidated_shard(
        &mut self,
        type_pool: Arc<TypePool>,
        string_pool: Arc<StringPool>,
        trimmed_offset_to_id: Arc<[ColorId]>,
    ) -> Arc<ShardView> {
        debug_assert_eq!(
            trimmed_offset_to_id.as_ref(),
            create_trimmed_offset_to_id(&type_pool).as_ref()
        );
        self.register_shard(
            type_pool,
            ShardStrings::Serialized(string_pool),
            true,
            |_| trimmed_offset_to_id,
        )
    }

    fn register_shard(
        &mut self,
        type_pool: Arc<TypePool>,
        string_pool: ShardStrings,
        prevalidated: bool,
        color_ids: impl FnOnce(&TypePool) -> Arc<[ColorId]>,
    ) -> Arc<ShardView> {
        check_state!(!self.has_proto_rows, "build has already been called");

        let key = Arc::as_ptr(&type_pool) as usize;
        if let Some((_, existing)) = self.proto_to_shard.get(&key) {
            check_state!(
                Arc::ptr_eq(&type_pool, &DEFAULT_TYPE_POOL),
                "%s",
                format!("{type_pool:?}")
            );
            return existing.clone();
        }

        let trimmed_offset_to_id = color_ids(&type_pool);
        let shard = Arc::new(ShardView::new(
            type_pool.clone(),
            string_pool,
            trimmed_offset_to_id,
            prevalidated,
        ));
        self.proto_to_shard
            .insert(key, (type_pool.clone(), shard.clone()));

        if type_pool.has_debug_info() {
            for m in type_pool.get_debug_info().get_mismatch_list() {
                for &pointer in m.get_involved_color_list() {
                    self.registry.add_mismatch_location(
                        shard.get_id(pointer),
                        m.get_source_ref().to_string(),
                    );
                }
            }
        }

        shard
    }

    /// Rust-only (verification): clone this builder's registered shards (e.g. `runtime_libs`)
    /// into a fresh `Builder` so `CLOSURE_RS_DIRECT_COLOR_POOL=verify` can run the reference
    /// protobuf path side-by-side without mutating the live `runtime_libs` `ShardView`.
    pub(super) fn clone_registered_shards_for_verify(&self) -> Self {
        check_state!(!self.has_proto_rows, "build has already been called");
        let mut copy = Self::new();
        for (type_pool, view) in self.proto_to_shard.values() {
            let (_, strings) = view.pools();
            let ids = Arc::clone(&view.trimmed_offset_to_id);
            copy.register_shard(type_pool.clone(), strings, view.prevalidated, |_| ids);
        }
        copy
    }

    /// Rust-only (performance divergence): build a `ColorPool` and dense `pointer -> Color`
    /// array directly from a `DirectTypePool` alongside any already-registered shards (such as
    /// `runtime_libs`), skipping `TypePool` protobuf construction, `Definitions` table insertion,
    /// and `id_to_color` hash lookups for the single-shard optimization types.
    pub(super) fn build_with_direct_shard(
        &mut self,
        direct: DirectTypePool,
    ) -> (Arc<ColorPool>, Vec<Option<Color>>) {
        check_state!(!self.has_proto_rows, "build has already been called");

        for (id, location) in direct.mismatch_locations {
            self.registry.add_mismatch_location(id, location);
        }

        let shards: Vec<_> = self
            .proto_to_shard
            .values()
            .enumerate()
            .map(|(index, (_, view))| {
                let (types, strings) = view.pools();
                ShardInputs {
                    index,
                    view: view.clone(),
                    types,
                    strings,
                }
            })
            .collect();
        let axiomatic_len = OFFSET_TO_AXIOMATIC_COLOR.len();
        let direct_count = direct.color_ids.len();
        let total_direct_len = axiomatic_len + direct_count;

        // Rust-only (performance divergence): fast dense-indexed reconciliation when there is at
        // most one pre-registered shard (the common `runtime_libs` case) with unique ColorIds.
        // Avoids building `Definitions` (`IndexMap<ColorId, DefinitionRow>`), recursive
        // `id_to_color` / `runtime_rows` / `runtime_to_direct` hash probes, and `id_to_color`
        // lookups on every runtime disambiguation edge.
        if shards.len() <= 1 {
            let mut unique_runtime = true;
            let rt_len = shards.first().map_or(0, |s| s.types.get_type_list().len());
            let mut rt_id_to_idx: LookupMap<ColorId, u32> = LookupMap::with_capacity(rt_len);
            if let Some(shard) = shards.first() {
                for (i, &id) in shard.view.trimmed_offset_to_id.iter().enumerate() {
                    if rt_id_to_idx.insert(id, i as u32).is_some() {
                        unique_runtime = false;
                        break;
                    }
                }
            }
            if unique_runtime {
                if rt_len > 0 || !direct.color_ids.is_empty() {
                    self.has_proto_rows = true;
                }
                for id in standard_colors::AXIOMATIC_COLORS.keys() {
                    MalformedTypedAstException::check_well_formed_with_param(
                        !rt_id_to_idx.contains_key(id),
                        "Found serialized definiton for axiomatic color",
                        id,
                    );
                }

                let mut direct_colors: Vec<Option<Color>> = vec![None; total_direct_len];
                // State: 0 = unvisited direct-only, 1 = visiting direct-only, 2 = resolved,
                //        3 = overlaps runtime shard (resolved via `resolve_runtime_idx`).
                let mut direct_state: Vec<u8> = vec![0; total_direct_len];
                for (i, color) in OFFSET_TO_AXIOMATIC_COLOR.iter().enumerate() {
                    direct_colors[i] = Some(color.clone());
                    direct_state[i] = 2;
                }

                let mut direct_to_rt: Vec<u32> = vec![u32::MAX; direct_count];
                let mut rt_direct_ptr: Vec<u32> = vec![u32::MAX; rt_len];
                let mut required_to_direct: LookupMap<ColorId, usize> = LookupMap::default();
                let has_runtime = rt_len > 0;
                for (trimmed, &id) in direct.color_ids.iter().enumerate() {
                    let ptr = axiomatic_len + trimmed;
                    if has_runtime && let Some(&rt_idx) = rt_id_to_idx.get(&id) {
                        direct_to_rt[trimmed] = rt_idx;
                        rt_direct_ptr[rt_idx as usize] = ptr as u32;
                        direct_state[ptr] = 3;
                    }
                    if color_registry::REQUIRED_IDS.contains(&id) {
                        required_to_direct.insert(id, ptr);
                    }
                }
                let mut direct_specs: Vec<Option<DirectTypeSpec>> =
                    direct.specs.into_iter().map(Some).collect();
                let mut rt_colors: Vec<Option<Color>> = vec![None; rt_len];
                let mut rt_state: Vec<u8> = vec![0; rt_len];

                struct SingleShardDirectReconciler<'a> {
                    rt_protos: &'a [TypeProto],
                    rt_ids: &'a [ColorId],
                    rt_strings: Option<&'a ShardStrings>,
                    rt_direct_ptr: &'a [u32],
                    rt_colors: &'a mut [Option<Color>],
                    rt_state: &'a mut [u8],
                    direct_to_rt: &'a [u32],
                    direct_color_ids: &'a [ColorId],
                    direct_specs: &'a mut [Option<DirectTypeSpec>],
                    direct_colors: &'a mut [Option<Color>],
                    direct_state: &'a mut [u8],
                    axiomatic_len: usize,
                }

                impl SingleShardDirectReconciler<'_> {
                    #[inline]
                    fn resolve_runtime_ptr(&mut self, ptr: i32) -> Color {
                        if TypePointers::is_axiomatic(ptr) {
                            OFFSET_TO_AXIOMATIC_COLOR[ptr as usize].clone()
                        } else {
                            self.resolve_runtime_idx(TypePointers::trim_offset(ptr) as usize)
                        }
                    }

                    fn resolve_direct(&mut self, ptr: usize) -> Color {
                        if let Some(existing) = &self.direct_colors[ptr] {
                            return existing.clone();
                        }
                        let trimmed = ptr - self.axiomatic_len;
                        let id = self.direct_color_ids[trimmed];
                        match self.direct_state[ptr] {
                            3 => {
                                let rt_idx = self.direct_to_rt[trimmed] as usize;
                                return self.resolve_runtime_idx(rt_idx);
                            }
                            1 => {
                                MalformedTypedAstException::new(format!(
                                    "Cyclic Color structure detected: [{{{id}}}]"
                                ))
                                .throw();
                            }
                            _ => {}
                        }
                        self.direct_state[ptr] = 1;
                        let spec = self.direct_specs[trimmed].take().expect("spec taken once");
                        let result = match spec {
                            DirectTypeSpec::Object(obj) => self.build_direct_object(id, obj),
                            DirectTypeSpec::Union(members) => self.build_direct_union(id, &members),
                        };
                        self.direct_colors[ptr] = Some(result.clone());
                        self.direct_state[ptr] = 2;
                        result
                    }

                    fn build_direct_object(&mut self, id: ColorId, obj: DirectObjectSpec) -> Color {
                        let instance_colors = if obj.instance_pointers.is_empty() {
                            IndexSet::default()
                        } else {
                            let mut set = IndexSet::with_capacity_and_hasher(
                                obj.instance_pointers.len(),
                                Default::default(),
                            );
                            for ptr in obj.instance_pointers {
                                set.insert(self.resolve_direct(ptr as usize));
                            }
                            set
                        };
                        let prototypes = if obj.prototype_pointers.is_empty() {
                            IndexSet::default()
                        } else {
                            let mut set = IndexSet::with_capacity_and_hasher(
                                obj.prototype_pointers.len(),
                                Default::default(),
                            );
                            for ptr in obj.prototype_pointers {
                                set.insert(self.resolve_direct(ptr as usize));
                            }
                            set
                        };
                        Color::single_builder()
                            .set_id(id)
                            .set_instance_colors(instance_colors)
                            .set_prototypes(prototypes)
                            .set_own_properties(obj.own_properties)
                            .set_closure_assert(obj.is_closure_assert)
                            .set_constructor(obj.is_constructor)
                            .set_invalidating(obj.is_invalidating)
                            .set_properties_keep_original_name(obj.properties_keep_original_name)
                            .build()
                    }

                    fn build_direct_union(&mut self, id: ColorId, members: &[i32]) -> Color {
                        let mut union =
                            IndexSet::with_capacity_and_hasher(members.len(), Default::default());
                        for &member_ptr in members {
                            let member = self.resolve_direct(member_ptr as usize);
                            check_state!(!member.is_union(), "Reconciling union with non-union");
                            union.insert(member);
                        }
                        let result = Color::create_union_owned_flat(union);
                        check_state!(id == result.get_id(), "%s == %s", id, result);
                        result
                    }

                    fn resolve_runtime_idx(&mut self, rt_idx: usize) -> Color {
                        if let Some(existing) = &self.rt_colors[rt_idx] {
                            return existing.clone();
                        }
                        let id = self.rt_ids[rt_idx];
                        if self.rt_state[rt_idx] == 1 {
                            MalformedTypedAstException::new(format!(
                                "Cyclic Color structure detected: [{{{id}}}]"
                            ))
                            .throw();
                        }
                        self.rt_state[rt_idx] = 1;
                        let proto = &self.rt_protos[rt_idx];
                        let direct_ptr = self.rt_direct_ptr[rt_idx];
                        let direct_spec = (direct_ptr != u32::MAX).then(|| {
                            self.direct_specs[direct_ptr as usize - self.axiomatic_len]
                                .take()
                                .unwrap()
                        });
                        let strings = self.rt_strings.unwrap();
                        let result = match proto.get_kind_case() {
                            TypeProtoKindCase::OBJECT => {
                                let obj_proto = proto.get_object();
                                let mut direct_obj = direct_spec.map(|spec| match spec {
                                    DirectTypeSpec::Object(obj) => obj,
                                    _ => panic!("DirectTypeSpec kind mismatch for {id}"),
                                });
                                let inst_cap = obj_proto.get_instance_type_list().len()
                                    + direct_obj.as_ref().map_or(0, |o| o.instance_pointers.len());
                                let proto_cap = obj_proto.get_prototype_list().len()
                                    + direct_obj
                                        .as_ref()
                                        .map_or(0, |o| o.prototype_pointers.len());
                                let rt_own_count = obj_proto.get_own_property_count() as usize;
                                let mut instance_colors = if inst_cap == 0 {
                                    IndexSet::default()
                                } else {
                                    IndexSet::with_capacity_and_hasher(inst_cap, Default::default())
                                };
                                let mut prototypes = if proto_cap == 0 {
                                    IndexSet::default()
                                } else {
                                    IndexSet::with_capacity_and_hasher(
                                        proto_cap,
                                        Default::default(),
                                    )
                                };
                                // Rust-only (performance divergence): when the runtime shard adds
                                // no own properties, reuse `direct_obj.own_properties` directly
                                // without re-hashing while preserving exact runtime-before-direct
                                // property order.
                                let mut own_properties = if rt_own_count == 0 {
                                    if let Some(obj) = direct_obj.as_mut()
                                        && !obj.own_properties.is_empty()
                                    {
                                        std::mem::take(&mut obj.own_properties)
                                    } else {
                                        IndexSet::default()
                                    }
                                } else {
                                    let own_cap = rt_own_count
                                        + direct_obj.as_ref().map_or(0, |o| o.own_properties.len());
                                    IndexSet::with_capacity_and_hasher(own_cap, Default::default())
                                };
                                for &ptr in obj_proto.get_instance_type_list() {
                                    let color = self.resolve_runtime_ptr(ptr);
                                    instance_colors.insert(color);
                                }
                                let closure_assert_bool = obj_proto.get_closure_assert();
                                let mut is_closure_assert = Tri::for_boolean(closure_assert_bool);
                                let mut is_constructor = obj_proto.get_marked_constructor();
                                let mut is_invalidating = obj_proto.get_is_invalidating();
                                let mut properties_keep_original_name =
                                    obj_proto.get_properties_keep_original_name();
                                for &ptr in obj_proto.get_prototype_list() {
                                    let color = self.resolve_runtime_ptr(ptr);
                                    prototypes.insert(color);
                                }
                                for i in 0..obj_proto.get_own_property_count() {
                                    own_properties
                                        .insert(strings.get(obj_proto.get_own_property(i)));
                                }
                                if let Some(obj) = direct_obj {
                                    for ptr in obj.instance_pointers {
                                        instance_colors.insert(self.resolve_direct(ptr as usize));
                                    }
                                    check_state!(
                                        is_closure_assert.to_boolean(obj.is_closure_assert)
                                            == obj.is_closure_assert,
                                        "Inconsistent values for closure_assert"
                                    );
                                    is_closure_assert = Tri::for_boolean(obj.is_closure_assert);
                                    is_constructor |= obj.is_constructor;
                                    is_invalidating |= obj.is_invalidating;
                                    properties_keep_original_name |=
                                        obj.properties_keep_original_name;
                                    for ptr in obj.prototype_pointers {
                                        prototypes.insert(self.resolve_direct(ptr as usize));
                                    }
                                    if !obj.own_properties.is_empty() {
                                        own_properties.extend(obj.own_properties);
                                    }
                                }
                                Color::single_builder()
                                    .set_id(id)
                                    .set_instance_colors(instance_colors)
                                    .set_prototypes(prototypes)
                                    .set_own_properties(own_properties)
                                    .set_closure_assert(is_closure_assert.to_boolean(false))
                                    .set_constructor(is_constructor)
                                    .set_invalidating(is_invalidating)
                                    .set_properties_keep_original_name(
                                        properties_keep_original_name,
                                    )
                                    .build()
                            }
                            TypeProtoKindCase::UNION => {
                                let rt_members = proto.get_union().get_union_member_list();
                                let direct_members = direct_spec.map(|spec| match spec {
                                    DirectTypeSpec::Union(m) => m,
                                    _ => panic!("DirectTypeSpec kind mismatch for {id}"),
                                });
                                let mut union = IndexSet::with_capacity_and_hasher(
                                    rt_members.len()
                                        + direct_members.as_ref().map_or(0, |m| m.len()),
                                    Default::default(),
                                );
                                for &member_ptr in rt_members {
                                    let member = self.resolve_runtime_ptr(member_ptr);
                                    MalformedTypedAstException::check_well_formed_with_param(
                                        !member.is_union(),
                                        "Reconciling union with non-union",
                                        &DebugParam(proto),
                                    );
                                    union.insert(member);
                                }
                                if let Some(members) = direct_members {
                                    for &member_ptr in members.iter() {
                                        let member = self.resolve_direct(member_ptr as usize);
                                        check_state!(
                                            !member.is_union(),
                                            "Reconciling union with non-union"
                                        );
                                        union.insert(member);
                                    }
                                }
                                let result = Color::create_union_owned_flat(union);
                                check_state!(id == result.get_id(), "%s == %s", id, result);
                                result
                            }
                            _ => panic!("{proto:?}"),
                        };

                        self.rt_colors[rt_idx] = Some(result.clone());
                        self.rt_state[rt_idx] = 2;
                        if direct_ptr != u32::MAX {
                            let p = direct_ptr as usize;
                            self.direct_colors[p] = Some(result.clone());
                            self.direct_state[p] = 2;
                        }
                        result
                    }
                }

                // Rust-only (performance divergence): when the sole pre-registered shard is
                // pre-validated (built-in `runtime_libs.typedast`), resolve only direct-overlapping
                // runtime colors, `REQUIRED_IDS`, and disambiguation-edge endpoints eagerly, and
                // defer untouched runtime-only colors to `ColorPool::lazy_runtime`.
                let lazy_runtime_eligible =
                    !self.for_testing && shards.first().is_some_and(|s| s.view.prevalidated);
                {
                    let (rt_protos, rt_ids, rt_strings) = match shards.first() {
                        Some(s) => (
                            s.types.get_type_list(),
                            s.view.trimmed_offset_to_id.as_ref(),
                            Some(&s.strings),
                        ),
                        None => (&[][..], &[][..], None),
                    };
                    let mut reconciler = SingleShardDirectReconciler {
                        rt_protos,
                        rt_ids,
                        rt_strings,
                        rt_direct_ptr: &rt_direct_ptr,
                        rt_colors: &mut rt_colors,
                        rt_state: &mut rt_state,
                        direct_to_rt: &direct_to_rt,
                        direct_color_ids: &direct.color_ids,
                        direct_specs: &mut direct_specs,
                        direct_colors: &mut direct_colors,
                        direct_state: &mut direct_state,
                        axiomatic_len,
                    };
                    closure_rhino::rhino_string_pool::RhinoStringPool::with_thread_cache(|| {
                        if lazy_runtime_eligible {
                            for ptr in axiomatic_len..total_direct_len {
                                if reconciler.direct_colors[ptr].is_none() {
                                    reconciler.resolve_direct(ptr);
                                }
                            }
                            for &color_id in color_registry::REQUIRED_IDS.iter() {
                                if !required_to_direct.contains_key(&color_id)
                                    && let Some(&rt_idx) = rt_id_to_idx.get(&color_id)
                                    && reconciler.rt_colors[rt_idx as usize].is_none()
                                {
                                    reconciler.resolve_runtime_idx(rt_idx as usize);
                                }
                            }
                            if let Some(inputs) = shards.first() {
                                let shard = &inputs.view;
                                for edge in inputs.types.get_disambiguation_edges_list() {
                                    let sub_p = validate_pointer(edge.get_subtype(), shard);
                                    if !TypePointers::is_axiomatic(sub_p) {
                                        let idx = TypePointers::trim_offset(sub_p) as usize;
                                        if reconciler.rt_colors[idx].is_none() {
                                            reconciler.resolve_runtime_idx(idx);
                                        }
                                    }
                                    let sup_p = validate_pointer(edge.get_supertype(), shard);
                                    if !TypePointers::is_axiomatic(sup_p) {
                                        let idx = TypePointers::trim_offset(sup_p) as usize;
                                        if reconciler.rt_colors[idx].is_none() {
                                            reconciler.resolve_runtime_idx(idx);
                                        }
                                    }
                                }
                            }
                        } else {
                            for rt_idx in 0..rt_len {
                                if reconciler.rt_colors[rt_idx].is_none() {
                                    reconciler.resolve_runtime_idx(rt_idx);
                                }
                            }
                            for ptr in axiomatic_len..total_direct_len {
                                if reconciler.direct_colors[ptr].is_none() {
                                    reconciler.resolve_direct(ptr);
                                }
                            }
                        }
                    });
                }

                if !lazy_runtime_eligible && let Some(shard) = shards.first() {
                    let rt_ids = shard.view.trimmed_offset_to_id.as_ref();
                    self.id_to_color.reserve(rt_len);
                    for (rt_idx, color) in rt_colors.iter().enumerate() {
                        self.id_to_color
                            .insert(rt_ids[rt_idx], color.as_ref().unwrap().clone());
                    }
                }

                for &color_id in color_registry::REQUIRED_IDS.iter() {
                    let color = if let Some(&ptr) = required_to_direct.get(&color_id) {
                        let c = direct_colors[ptr].as_ref().unwrap().clone();
                        self.id_to_color
                            .entry(color_id)
                            .or_insert_with(|| c.clone());
                        c
                    } else if let Some(&rt_idx) = rt_id_to_idx.get(&color_id) {
                        rt_colors[rt_idx as usize].as_ref().unwrap().clone()
                    } else {
                        self.id_to_color
                            .entry(color_id)
                            .or_insert_with(|| Color::single_builder().set_id(color_id).build())
                            .clone()
                    };
                    self.registry.set_native_color(color);
                }

                if let Some(inputs) = shards.first() {
                    let shard = &inputs.view;
                    for edge in inputs.types.get_disambiguation_edges_list() {
                        let sub_p = validate_pointer(edge.get_subtype(), shard);
                        let sup_p = validate_pointer(edge.get_supertype(), shard);
                        let subtype = if TypePointers::is_axiomatic(sub_p) {
                            OFFSET_TO_AXIOMATIC_COLOR[sub_p as usize].clone()
                        } else {
                            rt_colors[TypePointers::trim_offset(sub_p) as usize]
                                .as_ref()
                                .unwrap()
                                .clone()
                        };
                        let supertype = if TypePointers::is_axiomatic(sup_p) {
                            OFFSET_TO_AXIOMATIC_COLOR[sup_p as usize].clone()
                        } else {
                            rt_colors[TypePointers::trim_offset(sup_p) as usize]
                                .as_ref()
                                .unwrap()
                                .clone()
                        };
                        self.registry.add_disambiguation_edge(subtype, supertype);
                    }
                }
                for (sub_ptr, sup_ptrs) in direct.disambiguate_edges {
                    let subtype = direct_colors[sub_ptr as usize].as_ref().unwrap().clone();
                    for sup_ptr in sup_ptrs {
                        let supertype = direct_colors[sup_ptr as usize].as_ref().unwrap().clone();
                        self.registry
                            .add_disambiguation_edge(subtype.clone(), supertype);
                    }
                }

                let mut shard_views_for_testing = Vec::new();
                if self.for_testing {
                    for (_, shard) in self.proto_to_shard.values() {
                        shard_views_for_testing.push(shard.clone());
                    }
                }

                let lazy_runtime = if lazy_runtime_eligible {
                    shards.into_iter().next().map(|shard| {
                        Mutex::new(LazyRuntimeShard {
                            types: shard.types,
                            strings: shard.strings,
                            rt_ids: Arc::clone(&shard.view.trimmed_offset_to_id),
                            rt_id_to_idx,
                            rt_colors,
                            rt_state,
                        })
                    })
                } else {
                    None
                };

                let color_pool = Arc::new(ColorPool::new_with_lazy_runtime(
                    std::mem::take(&mut self.id_to_color),
                    lazy_runtime,
                    Arc::new(self.registry.build()),
                    shard_views_for_testing,
                ));
                for (_, shard) in self.proto_to_shard.values() {
                    shard.update_state_after_color_pool_is_built(color_pool.clone());
                }
                return (color_pool, direct_colors);
            }
        }

        let total_runtime_protos: usize = shards
            .iter()
            .map(|s| s.types.get_type_count() as usize)
            .sum();
        let mut runtime_rows =
            Definitions::with_capacity_and_hasher(total_runtime_protos, Default::default());
        for shard in &shards {
            for (i, proto) in shard.types.get_type_list().iter().enumerate() {
                let id = shard.view.trimmed_offset_to_id[i];
                let definition = Definition { shard, proto };
                runtime_rows
                    .entry(id)
                    .and_modify(|row| row.push(definition))
                    .or_insert(DefinitionRow::One(definition));
                self.has_proto_rows = true;
            }
        }
        if !direct.color_ids.is_empty() {
            self.has_proto_rows = true;
        }
        for id in standard_colors::AXIOMATIC_COLORS.keys() {
            MalformedTypedAstException::check_well_formed_with_param(
                !runtime_rows.contains_key(id),
                "Found serialized definiton for axiomatic color",
                id,
            );
        }

        let mut direct_colors: Vec<Option<Color>> = vec![None; total_direct_len];
        // State: 0 = unvisited direct-only, 1 = visiting direct-only, 2 = resolved,
        //        3 = overlaps `runtime_rows` (must resolve via `resolve_runtime`).
        let mut direct_state: Vec<u8> = vec![0; total_direct_len];
        for (i, color) in OFFSET_TO_AXIOMATIC_COLOR.iter().enumerate() {
            direct_colors[i] = Some(color.clone());
            direct_state[i] = 2;
        }

        let mut runtime_to_direct: LookupMap<ColorId, usize> = LookupMap::default();
        let mut required_to_direct: LookupMap<ColorId, usize> = LookupMap::default();
        let has_runtime_rows = !runtime_rows.is_empty();
        for (trimmed, &id) in direct.color_ids.iter().enumerate() {
            let ptr = axiomatic_len + trimmed;
            if has_runtime_rows && runtime_rows.contains_key(&id) {
                runtime_to_direct.insert(id, ptr);
                direct_state[ptr] = 3;
            }
            if color_registry::REQUIRED_IDS.contains(&id) {
                required_to_direct.insert(id, ptr);
            }
        }
        let mut direct_specs: Vec<Option<DirectTypeSpec>> =
            direct.specs.into_iter().map(Some).collect();

        struct DirectReconciler<'a, 's> {
            id_to_color: &'a mut IndexMap<ColorId, Color>,
            runtime_rows: &'a Definitions<'s>,
            runtime_to_direct: &'a LookupMap<ColorId, usize>,
            direct_color_ids: &'a [ColorId],
            direct_specs: &'a mut [Option<DirectTypeSpec>],
            direct_colors: &'a mut [Option<Color>],
            direct_state: &'a mut [u8],
            axiomatic_len: usize,
        }

        impl DirectReconciler<'_, '_> {
            fn resolve_direct(&mut self, ptr: usize) -> Color {
                if let Some(existing) = &self.direct_colors[ptr] {
                    return existing.clone();
                }
                let trimmed = ptr - self.axiomatic_len;
                let id = self.direct_color_ids[trimmed];
                match self.direct_state[ptr] {
                    3 => return self.resolve_runtime(id),
                    1 => {
                        MalformedTypedAstException::new(format!(
                            "Cyclic Color structure detected: [{{{id}}}]"
                        ))
                        .throw();
                    }
                    _ => {}
                }
                self.direct_state[ptr] = 1;
                let spec = self.direct_specs[trimmed].take().expect("spec taken once");
                let result = match spec {
                    DirectTypeSpec::Object(obj) => self.build_direct_object(id, obj),
                    DirectTypeSpec::Union(members) => self.build_direct_union(id, &members),
                };
                self.direct_colors[ptr] = Some(result.clone());
                self.direct_state[ptr] = 2;
                result
            }

            fn build_direct_object(&mut self, id: ColorId, obj: DirectObjectSpec) -> Color {
                let instance_colors = if obj.instance_pointers.is_empty() {
                    IndexSet::default()
                } else {
                    let mut set = IndexSet::with_capacity_and_hasher(
                        obj.instance_pointers.len(),
                        Default::default(),
                    );
                    for ptr in obj.instance_pointers {
                        set.insert(self.resolve_direct(ptr as usize));
                    }
                    set
                };
                let prototypes = if obj.prototype_pointers.is_empty() {
                    IndexSet::default()
                } else {
                    let mut set = IndexSet::with_capacity_and_hasher(
                        obj.prototype_pointers.len(),
                        Default::default(),
                    );
                    for ptr in obj.prototype_pointers {
                        set.insert(self.resolve_direct(ptr as usize));
                    }
                    set
                };
                Color::single_builder()
                    .set_id(id)
                    .set_instance_colors(instance_colors)
                    .set_prototypes(prototypes)
                    .set_own_properties(obj.own_properties)
                    .set_closure_assert(obj.is_closure_assert)
                    .set_constructor(obj.is_constructor)
                    .set_invalidating(obj.is_invalidating)
                    .set_properties_keep_original_name(obj.properties_keep_original_name)
                    .build()
            }

            fn build_direct_union(&mut self, id: ColorId, members: &[i32]) -> Color {
                let mut union =
                    IndexSet::with_capacity_and_hasher(members.len(), Default::default());
                for &member_ptr in members {
                    let member = self.resolve_direct(member_ptr as usize);
                    check_state!(!member.is_union(), "Reconciling union with non-union");
                    union.insert(member);
                }
                let result = Color::create_union_owned_flat(union);
                check_state!(id == result.get_id(), "%s == %s", id, result);
                result
            }

            fn resolve_runtime(&mut self, id: ColorId) -> Color {
                if let Some(existing) = self.id_to_color.get(&id) {
                    if existing.ptr_eq(&PENDING_COLOR) {
                        MalformedTypedAstException::new(format!(
                            "Cyclic Color structure detected: [{{{id}}}]"
                        ))
                        .throw();
                    }
                    return existing.clone();
                }
                self.id_to_color.insert(id, PENDING_COLOR.clone());

                let row = check_not_null!(self.runtime_rows.get(&id), "%s", id).as_slice();
                let direct_ptr = self.runtime_to_direct.get(&id).copied();
                let direct_spec =
                    direct_ptr.map(|p| self.direct_specs[p - self.axiomatic_len].take().unwrap());
                let sample = row[0].proto;
                let result = match sample.get_kind_case() {
                    TypeProtoKindCase::OBJECT => {
                        let mut instance_colors = IndexSet::default();
                        let mut prototypes = IndexSet::default();
                        let mut own_properties = IndexSet::default();
                        let mut is_closure_assert = Tri::UNKNOWN;
                        let mut is_constructor = false;
                        let mut is_invalidating = false;
                        let mut properties_keep_original_name = false;

                        for Definition { shard, proto } in row {
                            check_state!(proto.has_object());
                            let obj_proto = proto.get_object();
                            for &ptr in obj_proto.get_instance_type_list() {
                                let color = self.resolve_runtime(shard.view.get_id(ptr));
                                instance_colors.insert(color);
                            }
                            let closure_assert_bool = obj_proto.get_closure_assert();
                            MalformedTypedAstException::check_well_formed_with_param(
                                is_closure_assert.to_boolean(closure_assert_bool)
                                    == closure_assert_bool,
                                "Inconsistent values for closure_assert",
                                &DebugParam(&obj_proto),
                            );
                            is_closure_assert = Tri::for_boolean(closure_assert_bool);
                            is_constructor |= obj_proto.get_marked_constructor();
                            is_invalidating |= obj_proto.get_is_invalidating();
                            properties_keep_original_name |=
                                obj_proto.get_properties_keep_original_name();
                            for &ptr in obj_proto.get_prototype_list() {
                                let color = self.resolve_runtime(shard.view.get_id(ptr));
                                prototypes.insert(color);
                            }
                            for i in 0..obj_proto.get_own_property_count() {
                                own_properties
                                    .insert(shard.strings.get(obj_proto.get_own_property(i)));
                            }
                        }
                        if let Some(spec) = direct_spec {
                            let DirectTypeSpec::Object(obj) = spec else {
                                panic!("DirectTypeSpec kind mismatch for {id}");
                            };
                            for ptr in obj.instance_pointers {
                                instance_colors.insert(self.resolve_direct(ptr as usize));
                            }
                            check_state!(
                                is_closure_assert.to_boolean(obj.is_closure_assert)
                                    == obj.is_closure_assert,
                                "Inconsistent values for closure_assert"
                            );
                            is_closure_assert = Tri::for_boolean(obj.is_closure_assert);
                            is_constructor |= obj.is_constructor;
                            is_invalidating |= obj.is_invalidating;
                            properties_keep_original_name |= obj.properties_keep_original_name;
                            for ptr in obj.prototype_pointers {
                                prototypes.insert(self.resolve_direct(ptr as usize));
                            }
                            own_properties.extend(obj.own_properties);
                        }
                        Color::single_builder()
                            .set_id(id)
                            .set_instance_colors(instance_colors)
                            .set_prototypes(prototypes)
                            .set_own_properties(own_properties)
                            .set_closure_assert(is_closure_assert.to_boolean(false))
                            .set_constructor(is_constructor)
                            .set_invalidating(is_invalidating)
                            .set_properties_keep_original_name(properties_keep_original_name)
                            .build()
                    }
                    TypeProtoKindCase::UNION => {
                        let mut union = IndexSet::default();
                        for Definition { shard, proto } in row {
                            check_state!(proto.has_union(), "%s", format!("{proto:?}"));
                            for &member_ptr in proto.get_union().get_union_member_list() {
                                let member = self.resolve_runtime(shard.view.get_id(member_ptr));
                                MalformedTypedAstException::check_well_formed_with_param(
                                    !member.is_union(),
                                    "Reconciling union with non-union",
                                    &DebugParam(&proto),
                                );
                                union.insert(member);
                            }
                        }
                        if let Some(spec) = direct_spec {
                            let DirectTypeSpec::Union(members) = spec else {
                                panic!("DirectTypeSpec kind mismatch for {id}");
                            };
                            for &member_ptr in members.iter() {
                                let member = self.resolve_direct(member_ptr as usize);
                                check_state!(
                                    !member.is_union(),
                                    "Reconciling union with non-union"
                                );
                                union.insert(member);
                            }
                        }
                        let result = Color::create_union_owned_flat(union);
                        check_state!(id == result.get_id(), "%s == %s", id, result);
                        result
                    }
                    _ => panic!("{sample:?}"),
                };

                self.id_to_color.insert(id, result.clone());
                if let Some(p) = direct_ptr {
                    self.direct_colors[p] = Some(result.clone());
                    self.direct_state[p] = 2;
                }
                result
            }
        }

        {
            let mut reconciler = DirectReconciler {
                id_to_color: &mut self.id_to_color,
                runtime_rows: &runtime_rows,
                runtime_to_direct: &runtime_to_direct,
                direct_color_ids: &direct.color_ids,
                direct_specs: &mut direct_specs,
                direct_colors: &mut direct_colors,
                direct_state: &mut direct_state,
                axiomatic_len,
            };
            for &id in runtime_rows.keys() {
                if !reconciler.id_to_color.contains_key(&id) {
                    reconciler.resolve_runtime(id);
                }
            }
            for ptr in axiomatic_len..total_direct_len {
                if reconciler.direct_colors[ptr].is_none() {
                    reconciler.resolve_direct(ptr);
                }
            }
        }

        for &color_id in color_registry::REQUIRED_IDS.iter() {
            let color = if let Some(&ptr) = required_to_direct.get(&color_id) {
                let c = direct_colors[ptr].as_ref().unwrap().clone();
                self.id_to_color
                    .entry(color_id)
                    .or_insert_with(|| c.clone());
                c
            } else {
                self.id_to_color
                    .entry(color_id)
                    .or_insert_with(|| Color::single_builder().set_id(color_id).build())
                    .clone()
            };
            self.registry.set_native_color(color);
        }

        for inputs in &shards {
            let shard = &inputs.view;
            for edge in inputs.types.get_disambiguation_edges_list() {
                let subtype = self.id_to_color
                    [&shard.get_id(validate_pointer(edge.get_subtype(), shard))]
                    .clone();
                let supertype = self.id_to_color
                    [&shard.get_id(validate_pointer(edge.get_supertype(), shard))]
                    .clone();
                self.registry.add_disambiguation_edge(subtype, supertype);
            }
        }
        for (sub_ptr, sup_ptrs) in direct.disambiguate_edges {
            let subtype = direct_colors[sub_ptr as usize].as_ref().unwrap().clone();
            for sup_ptr in sup_ptrs {
                let supertype = direct_colors[sup_ptr as usize].as_ref().unwrap().clone();
                self.registry
                    .add_disambiguation_edge(subtype.clone(), supertype);
            }
        }

        let mut shard_views_for_testing = Vec::new();
        if self.for_testing {
            for (_, shard) in self.proto_to_shard.values() {
                shard_views_for_testing.push(shard.clone());
            }
        }

        let color_pool = Arc::new(ColorPool::new(
            std::mem::take(&mut self.id_to_color),
            Arc::new(self.registry.build()),
            shard_views_for_testing,
        ));
        for (_, shard) in self.proto_to_shard.values() {
            shard.update_state_after_color_pool_is_built(color_pool.clone());
        }
        (color_pool, direct_colors)
    }

    // port: ColorPool.Builder#build
    pub fn build(&mut self) -> Arc<ColorPool> {
        check_state!(!self.has_proto_rows, "build has already been called");

        let shards: Vec<_> = self
            .proto_to_shard
            .values()
            .enumerate()
            .map(|(index, (_, view))| {
                let (types, strings) = view.pools();
                ShardInputs {
                    index,
                    view: view.clone(),
                    types,
                    strings,
                }
            })
            .collect();
        let total_protos: usize = shards
            .iter()
            .map(|s| s.types.get_type_count() as usize)
            .sum();
        let mut rows = Definitions::with_capacity_and_hasher(total_protos, Default::default());
        for shard in &shards {
            for (i, proto) in shard.types.get_type_list().iter().enumerate() {
                let id = shard.view.trimmed_offset_to_id[i];
                let definition = Definition { shard, proto };
                rows.entry(id)
                    .and_modify(|row| row.push(definition))
                    .or_insert(DefinitionRow::One(definition));
                self.has_proto_rows = true;
            }
        }
        self.id_to_color.reserve(rows.len());

        for id in standard_colors::AXIOMATIC_COLORS.keys() {
            MalformedTypedAstException::check_well_formed_with_param(
                !rows.contains_key(id),
                "Found serialized definiton for axiomatic color",
                id,
            );
        }

        for &id in rows.keys() {
            if !self.id_to_color.contains_key(&id) {
                self.lookup_or_reconcile_color(id, &rows);
            }
        }

        for &color_id in color_registry::REQUIRED_IDS.iter() {
            let color = self
                .id_to_color
                .entry(color_id)
                .or_insert_with(|| Color::single_builder().set_id(color_id).build())
                .clone();
            self.registry.set_native_color(color);
        }

        for inputs in &shards {
            let shard = &inputs.view;
            for edge in inputs.types.get_disambiguation_edges_list() {
                let subtype = self.id_to_color
                    [&shard.get_id(validate_pointer(edge.get_subtype(), shard))]
                    .clone();
                let supertype = self.id_to_color
                    [&shard.get_id(validate_pointer(edge.get_supertype(), shard))]
                    .clone();
                self.registry.add_disambiguation_edge(subtype, supertype);
            }
        }

        let mut shard_views_for_testing = Vec::new();
        if self.for_testing {
            for (_, shard) in self.proto_to_shard.values() {
                shard_views_for_testing.push(shard.clone());
            }
        }

        let color_pool = Arc::new(ColorPool::new(
            std::mem::take(&mut self.id_to_color),
            Arc::new(self.registry.build()),
            shard_views_for_testing,
        ));

        for (_, shard) in self.proto_to_shard.values() {
            shard.update_state_after_color_pool_is_built(color_pool.clone());
        }
        color_pool
    }

    // port: ColorPool.Builder#lookupOrReconcileColor
    fn lookup_or_reconcile_color(&mut self, id: ColorId, rows: &Definitions) -> Color {
        self.reconcilation_debug_stack.push(id);
        if let Some(existing) = self.id_to_color.get(&id) {
            if existing.ptr_eq(&PENDING_COLOR) {
                let rows: Vec<String> = self
                    .reconcilation_debug_stack
                    .iter()
                    .map(|id| {
                        let row = rows.get(id).map(DefinitionRow::as_slice);
                        let entries: Vec<String> = row
                            .into_iter()
                            .flatten()
                            .map(|entry| {
                                format!("ShardView#{}={:?}", entry.shard.index, entry.proto)
                            })
                            .collect();
                        format!("{{{}}}", entries.join(", "))
                    })
                    .collect();
                MalformedTypedAstException::new(format!(
                    "Cyclic Color structure detected: [{}]",
                    rows.join(", ")
                ))
                .throw();
            }
            let existing = existing.clone();
            self.reconcilation_debug_stack.pop();
            return existing;
        }
        self.id_to_color.insert(id, PENDING_COLOR.clone());

        let row = check_not_null!(rows.get(&id), "%s", id).as_slice();
        let sample = row[0].proto;
        let result = match sample.get_kind_case() {
            TypeProtoKindCase::OBJECT => self.reconcile_object_protos(id, row, rows),
            TypeProtoKindCase::UNION => self.reconcile_union_protos(id, row, rows),
            _ => panic!("{sample:?}"),
        };

        self.id_to_color.insert(id, result.clone());
        self.reconcilation_debug_stack.pop();
        result
    }

    // port: ColorPool.Builder#reconcileObjectProtos
    fn reconcile_object_protos(
        &mut self,
        id: ColorId,
        row: &[Definition<'_>],
        rows: &Definitions,
    ) -> Color {
        let (inst_cap, proto_cap, prop_cap) = if row.len() == 1 && row[0].proto.has_object() {
            let obj = row[0].proto.get_object();
            (
                obj.get_instance_type_list().len(),
                obj.get_prototype_list().len(),
                obj.get_own_property_count() as usize,
            )
        } else {
            (0, 0, 0)
        };
        let mut instance_colors: IndexSet<Color> = if inst_cap > 0 {
            IndexSet::with_capacity_and_hasher(inst_cap, Default::default())
        } else {
            IndexSet::default()
        };
        let mut prototypes: IndexSet<Color> = if proto_cap > 0 {
            IndexSet::with_capacity_and_hasher(proto_cap, Default::default())
        } else {
            IndexSet::default()
        };
        let mut own_properties: IndexSet<JsString> = if prop_cap > 0 {
            IndexSet::with_capacity_and_hasher(prop_cap, Default::default())
        } else {
            IndexSet::default()
        };
        let mut is_closure_assert = Tri::UNKNOWN;
        let mut is_constructor = false;
        let mut is_invalidating = false;
        let mut properties_keep_original_name = false;

        for Definition { shard, proto } in row {
            check_state!(proto.has_object());
            let obj_proto = proto.get_object();

            let instance_type_ids = obj_proto.get_instance_type_list();
            for &instance_type_pointer in instance_type_ids {
                let color =
                    self.lookup_or_reconcile_color(shard.view.get_id(instance_type_pointer), rows);
                instance_colors.insert(color);
            }

            let is_closure_assert_bool = obj_proto.get_closure_assert();
            MalformedTypedAstException::check_well_formed_with_param(
                is_closure_assert.to_boolean(is_closure_assert_bool) == is_closure_assert_bool,
                "Inconsistent values for closure_assert",
                &DebugParam(&obj_proto),
            );
            is_closure_assert = Tri::for_boolean(is_closure_assert_bool);

            is_constructor |= obj_proto.get_marked_constructor();
            is_invalidating |= obj_proto.get_is_invalidating();
            properties_keep_original_name |= obj_proto.get_properties_keep_original_name();

            let prototype_ids = obj_proto.get_prototype_list();
            for &prototype_pointer in prototype_ids {
                let color =
                    self.lookup_or_reconcile_color(shard.view.get_id(prototype_pointer), rows);
                prototypes.insert(color);
            }
            for i in 0..obj_proto.get_own_property_count() {
                own_properties.insert(shard.strings.get(obj_proto.get_own_property(i)));
            }
        }

        Color::single_builder()
            .set_id(id)
            .set_instance_colors(instance_colors)
            .set_prototypes(prototypes)
            .set_own_properties(own_properties)
            .set_closure_assert(is_closure_assert.to_boolean(false))
            .set_constructor(is_constructor)
            .set_invalidating(is_invalidating)
            .set_properties_keep_original_name(properties_keep_original_name)
            .build()
    }

    // port: ColorPool.Builder#reconcileUnionProtos
    fn reconcile_union_protos(
        &mut self,
        id: ColorId,
        row: &[Definition<'_>],
        rows: &Definitions,
    ) -> Color {
        let union_cap = if row.len() == 1 && row[0].proto.has_union() {
            row[0].proto.get_union().get_union_member_list().len()
        } else {
            0
        };
        let mut union: IndexSet<Color> = if union_cap > 0 {
            IndexSet::with_capacity_and_hasher(union_cap, Default::default())
        } else {
            IndexSet::default()
        };
        for Definition { shard, proto } in row {
            check_state!(proto.has_union(), "%s", format!("{proto:?}"));
            let union_member_list = proto.get_union().get_union_member_list();
            for &member_pointer in union_member_list {
                let member_id = shard.view.get_id(member_pointer);
                let member = self.lookup_or_reconcile_color(member_id, rows);
                MalformedTypedAstException::check_well_formed_with_param(
                    !member.is_union(),
                    "Reconciling union with non-union",
                    &DebugParam(&proto),
                );
                union.insert(member);
            }
        }

        let result = Color::create_union_owned_flat(union);
        check_state!(id == result.get_id(), "%s == %s", id, result);
        result
    }
}

/// Rust-only: shared entrypoint for precomputing and validating a shard's `trimmed_offset_to_id`
/// table once (used by cached `runtime_libs.typedast`).
pub(super) fn compute_trimmed_offset_to_id(type_pool: &TypePool) -> Arc<[ColorId]> {
    create_trimmed_offset_to_id(type_pool)
}

// port: ColorPool#createTrimmedOffsetToId
#[allow(clippy::needless_range_loop)] // Java index loops over ids
fn create_trimmed_offset_to_id(type_pool: &TypePool) -> Arc<[ColorId]> {
    let mut ids: Vec<Option<ColorId>> = vec![None; type_pool.get_type_count() as usize];

    for i in 0..ids.len() {
        let proto = type_pool.get_type(i as i32);
        match proto.get_kind_case() {
            TypeProtoKindCase::OBJECT => {
                ids[i] = Some(ColorId::from_byte_string(proto.get_object().get_uuid()));
            }
            TypeProtoKindCase::UNION => {
                // Defer generating union IDs until we have the IDs of all the element types.
            }
            _ => MalformedTypedAstException::new(format!("{proto:?}")).throw(),
        }
    }

    for i in 0..ids.len() {
        let proto = type_pool.get_type(i as i32);
        match proto.get_kind_case() {
            TypeProtoKindCase::OBJECT => {}
            TypeProtoKindCase::UNION => ids[i] = Some(create_union_color_id(proto, &ids)),
            _ => panic!("{proto:?}"),
        }
    }

    let mut seen_ids: LookupSet<ColorId> = LookupSet::with_capacity(ids.len());
    for (i, id) in ids.iter().enumerate() {
        let proto = type_pool.get_type(i as i32);
        MalformedTypedAstException::check_well_formed_with_param(
            seen_ids.insert(id.unwrap()),
            "Duplicate ID in single shard",
            &DebugParam(&proto),
        );
    }

    ids.into_iter().map(Option::unwrap).collect()
}

// port: ColorPool#createUnionColorId
fn create_union_color_id(proto: &TypeProto, all_object_ids: &[Option<ColorId>]) -> ColorId {
    MalformedTypedAstException::check_well_formed_with_param(
        proto.get_union().get_union_member_count() > 1,
        "Union has too few members",
        &DebugParam(&proto),
    );
    let union_member_list = proto.get_union().get_union_member_list();
    ColorId::union_from_iter(union_member_list.iter().map(|&member_pointer| {
        let member_id = if TypePointers::is_axiomatic(member_pointer) {
            Some(OFFSET_TO_AXIOMATIC_COLOR[member_pointer as usize].get_id())
        } else {
            all_object_ids[TypePointers::trim_offset(member_pointer) as usize]
        };
        MalformedTypedAstException::check_well_formed_with_param(
            member_id.is_some(),
            "Union member not found",
            &DebugParam(&proto),
        );
        member_id.unwrap()
    }))
}

// port: ColorPool#validatePointer
fn validate_pointer(offset: i32, shard: &ShardView) -> i32 {
    MalformedTypedAstException::check_well_formed_with_param(
        0 <= offset
            && offset < TypePointers::untrim_offset(shard.trimmed_offset_to_id.len() as i32),
        "Pointer offset outside of shard",
        &offset,
    );
    offset
}
