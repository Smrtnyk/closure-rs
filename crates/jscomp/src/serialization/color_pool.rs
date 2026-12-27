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
//   src/com/google/javascript/jscomp/serialization/ColorPool.java.

//! Port of serialization/ColorPool.java.
use super::js_type_reconserializer::{
    DirectOwnProperties, DirectTypePool, DirectTypeSpec, SmallPointerSet, SupertypeEdges,
};
use super::malformed_typed_ast_exception::{DebugParam, MalformedTypedAstException};
use super::string_pool::StringPool;
use super::type_pointers::{OFFSET_TO_AXIOMATIC_COLOR, TypePointers};
use super::types_proto::{TypePool, TypeProto, TypeProtoKindCase};
use closure_jstype::property_map::OwnPropertyNames;
use closure_rhino::fast_hash::{IndexMap, IndexSet, LookupMap, LookupSet};
use closure_rhino::js_string::JsString;
use closure_rhino::jscomp_base::tri::Tri;
use closure_rhino::jscomp_colors::color::{Color, OwnPropertySource, SingleColorFlags};
use closure_rhino::jscomp_colors::color_id::ColorId;
use closure_rhino::jscomp_colors::color_registry::{self, ColorRegistry, SupertypeGraph};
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
    rt_index: ColorIdIndex,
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
            if let Some(rt_idx) = guard.rt_index.get(id) {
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
    /// Rust-only (performance divergence): the positions of the (distinct) ids, when they were
    /// prepared at build time (`add_prepared_shard`).
    prepared_index: Option<PreparedColorIds>,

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
        prepared_index: Option<PreparedColorIds>,
    ) -> Self {
        Self {
            trimmed_offset_to_id,
            prepared_index,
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

/// Rust-only: ids (`ColorId::right_aligned`) in ascending order, with their positions in the shard.
type PreparedColorIds = &'static [(i64, u32)];

/// Rust-only (performance divergence): 4096-bit (512-byte, L1-resident) Bloom filter over the
/// pre-validated `runtime_libs.typedast` `ColorId` table, rejecting ~95% of direct colors in
/// O(1) without binary-searching `PreparedColorIds`.
struct PreparedColorBloom {
    ptr: usize,
    bits: [u64; 64],
}

static PREPARED_BLOOM: OnceLock<PreparedColorBloom> = OnceLock::new();

#[inline]
fn prepared_bloom_for(sorted: PreparedColorIds) -> Option<&'static [u64; 64]> {
    let ptr = sorted.as_ptr() as usize;
    let bloom = PREPARED_BLOOM.get_or_init(|| {
        let mut bits = [0u64; 64];
        for &(raw, _) in sorted {
            let h = (raw as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            let b1 = (h >> 52) as usize;
            let b2 = ((h >> 40) & 0xfff) as usize;
            bits[b1 >> 6] |= 1u64 << (b1 & 63);
            bits[b2 >> 6] |= 1u64 << (b2 & 63);
        }
        PreparedColorBloom { ptr, bits }
    });
    (bloom.ptr == ptr).then_some(&bloom.bits)
}

static REQUIRED_IDS_BLOOM: LazyLock<u64> = LazyLock::new(|| {
    let mut mask = 0u64;
    for id in color_registry::REQUIRED_IDS.iter() {
        let h = (id.right_aligned() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        mask |= 1u64 << (h >> 58);
    }
    mask
});

#[inline]
fn is_required_id_fast(id: ColorId) -> bool {
    let h = (id.right_aligned() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    (*REQUIRED_IDS_BLOOM & (1u64 << (h >> 58))) != 0 && color_registry::REQUIRED_IDS.contains(&id)
}

/// Rust-only (performance divergence): finds the definition of a color in a shard.
enum ColorIdIndex {
    Prepared(PreparedColorIds, Option<&'static [u64; 64]>),
    Computed(LookupMap<ColorId, u32>),
}

impl ColorIdIndex {
    fn of(shard: &ShardView) -> Self {
        let ids = shard.trimmed_offset_to_id.iter().copied();
        shard.prepared_index.map_or_else(
            || Self::Computed(ids.zip(0..).collect()),
            |sorted| {
                let bloom = (!sorted.is_empty())
                    .then(|| prepared_bloom_for(sorted))
                    .flatten();
                Self::Prepared(sorted, bloom)
            },
        )
    }
    #[inline]
    fn get(&self, id: ColorId) -> Option<u32> {
        match self {
            Self::Prepared(sorted, bloom) => {
                let raw = id.right_aligned();
                if let Some(bits) = bloom {
                    let h = (raw as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                    let b1 = (h >> 52) as usize;
                    let b2 = ((h >> 40) & 0xfff) as usize;
                    if (bits[b1 >> 6] & (1u64 << (b1 & 63))) == 0
                        || (bits[b2 >> 6] & (1u64 << (b2 & 63))) == 0
                    {
                        return None;
                    }
                }
                let found = sorted.binary_search_by_key(&raw, |&(id, _)| id);
                found.ok().map(|i| sorted[i].1)
            }
            Self::Computed(map) => map.get(&id).copied(),
        }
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

    #[inline]
    fn with_string<R>(&self, offset: i32, f: impl FnOnce(&JsString) -> R) -> R {
        match self {
            Self::Serialized(pool) => pool.with_string(offset, f),
            Self::Interned(names) => f(&names[offset as usize]),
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

/// Rust-only: in the index of a color among `PoolOwnProperties`, no definition of that kind.
const NO_DEFINITION: u32 = u32::MAX;

/// Rust-only (performance divergence): tells the own properties of the colors of a compilation's
/// pool, which Java collects while it builds the pool. `index` is the color's definition among the
/// types of the compilation and that among the runtime library's (or `NO_DEFINITION`). Both keep
/// the order of Java's reconciliation: the runtime library's names come first.
struct PoolOwnProperties {
    /// Only properties whose name is in the AST count.
    ast_properties: LookupSet<JsString>,
    direct: Vec<DirectOwnProperties>,
    runtime: Option<(Arc<TypePool>, ShardStrings)>,
    /// The names of the runtime library's definitions with many of them, made when first asked for.
    many_runtime_names: Mutex<LookupMap<u32, LookupSet<JsString>>>,
}

/// From this number of names on a definition's names are looked up in a set.
const MANY_NAMES: usize = 64;

impl PoolOwnProperties {
    fn runtime_has_name(&self, index: u32, name: &JsString) -> bool {
        let Some((offsets, strings)) = self.runtime_names(index) else {
            return false;
        };
        if offsets.len() < MANY_NAMES {
            let is_name = |&offset: &i32| strings.with_string(offset, |other| other == name);
            return offsets.iter().any(is_name);
        }
        let mut sets = self.many_runtime_names.lock().unwrap();
        let names = sets
            .entry(index)
            .or_insert_with(|| offsets.iter().map(|&offset| strings.get(offset)).collect());
        names.contains(name)
    }
    /// The offsets of the names of the runtime library's definition, and its strings.
    fn runtime_names(&self, index: u32) -> Option<(&[i32], &ShardStrings)> {
        (index != NO_DEFINITION).then(|| {
            let (types, strings) = self.runtime.as_ref().unwrap();
            let object = types.get_type_list()[index as usize].get_object();
            (object.get_own_property_list(), strings)
        })
    }
    fn direct_names(&self, index: u32) -> &[OwnPropertyNames] {
        if index == NO_DEFINITION {
            &[]
        } else {
            self.direct[index as usize].as_slice()
        }
    }
}

impl OwnPropertySource for PoolOwnProperties {
    fn own_properties(&self, (direct, runtime): (u32, u32)) -> IndexSet<JsString> {
        let mut names: IndexSet<JsString> = IndexSet::default();
        if let Some((offsets, strings)) = self.runtime_names(runtime) {
            names.extend(offsets.iter().map(|&offset| strings.get(offset)));
        }
        for of_type in self.direct_names(direct) {
            of_type.for_each_filtered(
                |name| self.ast_properties.contains(name),
                |name| {
                    if !names.contains(name) {
                        names.insert(name.clone());
                    }
                },
            );
        }
        names
    }
    fn has_own_property(&self, (direct, runtime): (u32, u32), name: &JsString) -> bool {
        (self
            .direct_names(direct)
            .iter()
            .any(|names| names.contains(name))
            && self.ast_properties.contains(name))
            || self.runtime_has_name(runtime, name)
    }
    fn visit_own_properties(
        &self,
        (direct, runtime): (u32, u32),
        wanted: &dyn Fn(&JsString) -> bool,
        visit: &mut dyn FnMut(&JsString),
    ) {
        if let Some((offsets, strings)) = self.runtime_names(runtime) {
            for &offset in offsets {
                strings.with_string(offset, |name| {
                    if wanted(name) {
                        visit(name);
                    }
                });
            }
        }
        for of_type in self.direct_names(direct) {
            of_type.for_each_unordered(|name| {
                if wanted(name) && self.ast_properties.contains(name) {
                    visit(name);
                }
            });
        }
    }
}

/// Rust-only (performance divergence): the supertype edges of a pool made of at most one
/// registered shard and the types of the compilation, in Java's order (`build`): those of the
/// shard, then the others.
fn single_shard_supertypes(
    shard: Option<&ShardInputs>,
    rt_colors: &[Option<Color>],
    rt_direct_ptr: &[u32],
    direct_edges: &SupertypeEdges,
    direct_colors: &[Option<Color>],
) -> SupertypeGraph {
    let rt_color = |pointer: i32| {
        if TypePointers::is_axiomatic(pointer) {
            OFFSET_TO_AXIOMATIC_COLOR[pointer as usize].clone()
        } else {
            rt_colors[TypePointers::trim_offset(pointer) as usize]
                .clone()
                .unwrap()
        }
    };
    let direct_color = |pointer: i32| direct_colors[pointer as usize].clone().unwrap();
    let mut rt_edges = SupertypeEdges::default();
    if let Some(inputs) = shard {
        for edge in inputs.types.get_disambiguation_edges_list() {
            let subtype = validate_pointer(edge.get_subtype(), &inputs.view);
            let supertype = validate_pointer(edge.get_supertype(), &inputs.view);
            rt_edges.insert(subtype, supertype);
        }
    }
    let mut graph = SupertypeGraph::with_capacity(
        rt_edges.subtypes().len() + direct_edges.subtypes().len(),
        rt_edges.subtypes().len() + 2 * direct_edges.subtypes().len(),
    );
    let mut added = vec![false; direct_colors.len()];
    for &subtype in rt_edges.subtypes() {
        let direct_pointer = if TypePointers::is_axiomatic(subtype) {
            // The axiomatic colors have the same pointers in every shard.
            subtype
        } else {
            rt_direct_ptr[TypePointers::trim_offset(subtype) as usize] as i32
        };
        // `u32::MAX`, for a type that the compilation does not have, is negative.
        let of_direct = (direct_pointer >= 0).then(|| {
            added[direct_pointer as usize] = true;
            direct_edges.supertypes(direct_pointer).map(direct_color)
        });
        graph.add(
            rt_color(subtype),
            rt_edges
                .supertypes(subtype)
                .map(rt_color)
                .chain(of_direct.into_iter().flatten()),
        );
    }
    for &subtype in direct_edges.subtypes() {
        if !added[subtype as usize] {
            graph.add(
                direct_color(subtype),
                direct_edges.supertypes(subtype).map(direct_color),
            );
        }
    }
    graph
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
            None,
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
            None,
            |_| Arc::from(ids),
        )
    }

    /// Rust-only (performance divergence): register an immutable shard whose `trimmed_offset_to_id`
    /// table was computed and validated at build time (`runtime_libs.typedast`), with its index
    /// (see `ColorIdIndex::Prepared`).
    pub(super) fn add_prepared_shard(
        &mut self,
        type_pool: Arc<TypePool>,
        string_pool: Arc<StringPool>,
        trimmed_offset_to_id: &[ColorId],
        index: PreparedColorIds,
    ) -> Arc<ShardView> {
        debug_assert_eq!(
            trimmed_offset_to_id,
            create_trimmed_offset_to_id(&type_pool).as_ref()
        );
        self.register_shard(
            type_pool,
            ShardStrings::Serialized(string_pool),
            Some(index),
            |_| trimmed_offset_to_id.into(),
        )
    }

    fn register_shard(
        &mut self,
        type_pool: Arc<TypePool>,
        string_pool: ShardStrings,
        prepared_index: Option<PreparedColorIds>,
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
            prepared_index,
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
            copy.register_shard(type_pool.clone(), strings, view.prepared_index, |_| ids);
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

        // At most one shard is registered before (`runtime_libs`), whose color ids are distinct
        // (`create_trimmed_offset_to_id`), so tables indexed by pointer replace the table of
        // definitions by color id.
        check_state!(shards.len() <= 1, "at most one shard with a direct one");
        let rt_len = shards.first().map_or(0, |s| s.types.get_type_list().len());
        let rt_index = shards
            .first()
            .map_or(ColorIdIndex::Prepared(&[], None), |shard| {
                ColorIdIndex::of(&shard.view)
            });
        if rt_len > 0 || !direct.color_ids.is_empty() {
            self.has_proto_rows = true;
        }
        for id in standard_colors::AXIOMATIC_COLORS.keys() {
            MalformedTypedAstException::check_well_formed_with_param(
                rt_index.get(*id).is_none(),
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
            if has_runtime && let Some(rt_idx) = rt_index.get(id) {
                direct_to_rt[trimmed] = rt_idx;
                rt_direct_ptr[rt_idx as usize] = ptr as u32;
                direct_state[ptr] = 3;
            }
            if is_required_id_fast(id) {
                required_to_direct.insert(id, ptr);
            }
        }
        let own_properties: Arc<dyn OwnPropertySource> = Arc::new(PoolOwnProperties {
            ast_properties: direct.ast_properties,
            direct: direct.own_properties,
            runtime: shards
                .first()
                .map(|shard| (Arc::clone(&shard.types), shard.strings.clone())),
            many_runtime_names: Mutex::default(),
        });
        let mut rt_colors: Vec<Option<Color>> = vec![None; rt_len];
        let mut rt_state: Vec<u8> = vec![0; rt_len];

        struct SingleShardDirectReconciler<'a> {
            rt_protos: &'a [TypeProto],
            rt_ids: &'a [ColorId],
            rt_direct_ptr: &'a [u32],
            rt_colors: &'a mut [Option<Color>],
            rt_state: &'a mut [u8],
            direct_to_rt: &'a [u32],
            direct_color_ids: &'a [ColorId],
            direct_specs: &'a [DirectTypeSpec],
            direct_colors: &'a mut [Option<Color>],
            direct_state: &'a mut [u8],
            own_properties: &'a Arc<dyn OwnPropertySource>,
            axiomatic_len: usize,
        }

        impl<'a> SingleShardDirectReconciler<'a> {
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
                let specs = self.direct_specs;
                let result = match &specs[trimmed] {
                    DirectTypeSpec::Object(obj) => {
                        let instance_colors = self.resolve_direct_set(&obj.instance_pointers);
                        let prototypes = self.resolve_direct_set(&obj.prototype_pointers);
                        Color::single_with_lazy_own_properties(
                            id,
                            prototypes,
                            instance_colors,
                            obj.flags,
                            Arc::clone(self.own_properties),
                            (trimmed as u32, NO_DEFINITION),
                        )
                    }
                    DirectTypeSpec::Union(members) => {
                        let mut union =
                            IndexSet::with_capacity_and_hasher(members.len(), Default::default());
                        self.add_direct_members(&mut union, members);
                        Self::create_union(id, union)
                    }
                };
                self.direct_colors[ptr] = Some(result.clone());
                self.direct_state[ptr] = 2;
                result
            }

            fn resolve_direct_set(&mut self, pointers: &SmallPointerSet) -> IndexSet<Color> {
                let len = pointers.len();
                if len == 0 {
                    return IndexSet::default();
                }
                let mut set = IndexSet::with_capacity_and_hasher(len, Default::default());
                for ptr in pointers.iter() {
                    set.insert(self.resolve_direct(ptr as usize));
                }
                set
            }

            fn add_direct_members(&mut self, union: &mut IndexSet<Color>, members: &[i32]) {
                for &member_ptr in members {
                    let member = self.resolve_direct(member_ptr as usize);
                    check_state!(!member.is_union(), "Reconciling union with non-union");
                    union.insert(member);
                }
            }

            fn create_union(id: ColorId, members: IndexSet<Color>) -> Color {
                let result = Color::create_union_owned_flat(members);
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
                let protos = self.rt_protos;
                let proto = &protos[rt_idx];
                let direct_ptr = self.rt_direct_ptr[rt_idx];
                let direct_trimmed =
                    (direct_ptr != u32::MAX).then(|| direct_ptr as usize - self.axiomatic_len);
                let specs = self.direct_specs;
                let direct_spec = direct_trimmed.map(|trimmed| &specs[trimmed]);
                let result = match proto.get_kind_case() {
                    TypeProtoKindCase::OBJECT => {
                        let obj_proto = proto.get_object();
                        let direct_obj = direct_spec.map(|spec| match spec {
                            DirectTypeSpec::Object(obj) => obj,
                            DirectTypeSpec::Union(_) => {
                                panic!("DirectTypeSpec kind mismatch for {id}")
                            }
                        });
                        let mut instance_colors = IndexSet::default();
                        let mut prototypes = IndexSet::default();
                        for &ptr in obj_proto.get_instance_type_list() {
                            instance_colors.insert(self.resolve_runtime_ptr(ptr));
                        }
                        for &ptr in obj_proto.get_prototype_list() {
                            prototypes.insert(self.resolve_runtime_ptr(ptr));
                        }
                        let mut flags = SingleColorFlags {
                            invalidating: obj_proto.get_is_invalidating(),
                            properties_keep_original_name: obj_proto
                                .get_properties_keep_original_name(),
                            constructor: obj_proto.get_marked_constructor(),
                            closure_assert: obj_proto.get_closure_assert(),
                        };
                        if let Some(obj) = direct_obj {
                            for ptr in obj.instance_pointers.iter() {
                                instance_colors.insert(self.resolve_direct(ptr as usize));
                            }
                            for ptr in obj.prototype_pointers.iter() {
                                prototypes.insert(self.resolve_direct(ptr as usize));
                            }
                            check_state!(
                                flags.closure_assert == obj.flags.closure_assert,
                                "Inconsistent values for closure_assert"
                            );
                            flags.invalidating |= obj.flags.invalidating;
                            flags.properties_keep_original_name |=
                                obj.flags.properties_keep_original_name;
                            flags.constructor |= obj.flags.constructor;
                        }
                        Color::single_with_lazy_own_properties(
                            id,
                            prototypes,
                            instance_colors,
                            flags,
                            Arc::clone(self.own_properties),
                            (
                                direct_trimmed.map_or(NO_DEFINITION, |i| i as u32),
                                rt_idx as u32,
                            ),
                        )
                    }
                    TypeProtoKindCase::UNION => {
                        let rt_members = proto.get_union().get_union_member_list();
                        let mut union = IndexSet::with_capacity_and_hasher(
                            rt_members.len(),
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
                        match direct_spec {
                            None => {}
                            Some(DirectTypeSpec::Union(members)) => {
                                self.add_direct_members(&mut union, members);
                            }
                            Some(DirectTypeSpec::Object(_)) => {
                                panic!("DirectTypeSpec kind mismatch for {id}")
                            }
                        }
                        Self::create_union(id, union)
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
        let lazy_runtime_eligible = !self.for_testing
            && shards
                .first()
                .is_some_and(|s| s.view.prepared_index.is_some());
        {
            let (rt_protos, rt_ids) = match shards.first() {
                Some(s) => (
                    s.types.get_type_list(),
                    s.view.trimmed_offset_to_id.as_ref(),
                ),
                None => (&[][..], &[][..]),
            };
            let mut reconciler = SingleShardDirectReconciler {
                rt_protos,
                rt_ids,
                rt_direct_ptr: &rt_direct_ptr,
                rt_colors: &mut rt_colors,
                rt_state: &mut rt_state,
                direct_to_rt: &direct_to_rt,
                direct_color_ids: &direct.color_ids,
                direct_specs: &direct.specs,
                direct_colors: &mut direct_colors,
                direct_state: &mut direct_state,
                own_properties: &own_properties,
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
                            && let Some(rt_idx) = rt_index.get(color_id)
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
            } else if let Some(rt_idx) = rt_index.get(color_id) {
                rt_colors[rt_idx as usize].as_ref().unwrap().clone()
            } else {
                self.id_to_color
                    .entry(color_id)
                    .or_insert_with(|| Color::single_builder().set_id(color_id).build())
                    .clone()
            };
            self.registry.set_native_color(color);
        }

        let supertypes = single_shard_supertypes(
            shards.first(),
            &rt_colors,
            &rt_direct_ptr,
            &direct.disambiguate_edges,
            &direct_colors,
        );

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
                    rt_index,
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
            Arc::new(self.registry.build_with_supertypes(supertypes)),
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
