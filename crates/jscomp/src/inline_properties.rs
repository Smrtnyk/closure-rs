/*
 * Copyright 2004 The Closure Compiler Authors.
 * Copyright 2012 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/InlineProperties.java,
//   src/com/google/javascript/jscomp/NodeTraversal.java.

use crate::{
    abstract_compiler::AbstractCompiler,
    colors::{Color, ColorRegistry, standard_colors},
    compiler_pass::CompilerPass,
    convert_to_dotted_properties::{QuickPassFastMode, quick_pass_fast_mode},
    function_vars::{
        IIFE_SPLIT_MAX_DEPTH, callee_iife_function, should_split_cached_iife, splittable_iife_body,
        unwrap_iife_call,
    },
    node_traversal::{Callback, NodeTraversal},
    node_util::NodeUtil,
    parallel_parse::root_source_chars,
    syntactic_scope_cache::{DeepFunctionStamp, SyntacticScopeCache},
};
use closure_rhino::fast_hash::{IndexMap, IndexSet, LookupMap, LookupSet};
use closure_rhino::{
    check_not_null, check_state,
    ir::IR,
    js_string::JsString,
    node::{Ast, NodeId, TokenSet},
    token::Token,
};
use std::sync::Arc;

const IP_BLOOM64K_WORDS: usize = 1024;

#[inline]
fn ip_bloom64k_hashes(s: &JsString) -> (usize, u64, usize, u64) {
    let h1 = (s.hash_code() as u32).wrapping_mul(0x9e37_79b1);
    let h2 = h1.rotate_right(17).wrapping_mul(0x85eb_ca6b);
    (
        ((h1 >> 22) & 1023) as usize,
        1u64 << ((h1 >> 16) & 63),
        ((h2 >> 22) & 1023) as usize,
        1u64 << ((h2 >> 16) & 63),
    )
}

#[inline]
fn ip_bloom64k_insert(bloom: &mut [u64; IP_BLOOM64K_WORDS], s: &JsString) {
    let (w1, b1, w2, b2) = ip_bloom64k_hashes(s);
    bloom[w1] |= b1;
    bloom[w2] |= b2;
}

#[inline]
fn ip_bloom64k_contains(bloom: &[u64; IP_BLOOM64K_WORDS], s: &JsString) -> bool {
    let (w1, b1, w2, b2) = ip_bloom64k_hashes(s);
    (bloom[w1] & b1) != 0 && (bloom[w2] & b2) != 0
}

#[inline]
fn ip_name_bloom_bit(name: &JsString) -> u16 {
    (name.hash_code() as usize & 4095) as u16
}

/// Rust-only (performance divergence): compact 4096-bit Bloom summary of property names inside a
/// cached `GatherLog` unit (for skipping non-matching units during invalidation merge and
/// replacement).
#[derive(Default, PartialEq, Debug)]
enum IpBloom {
    #[default]
    Empty,
    Small(Vec<u16>),
    Full(Box<[u64; 64]>),
}

impl IpBloom {
    #[inline]
    fn insert(&mut self, bit: u16) {
        match self {
            Self::Empty => *self = Self::Small(vec![bit]),
            Self::Small(v) => {
                if v.contains(&bit) {
                    return;
                }
                if v.len() < 16 {
                    v.push(bit);
                } else {
                    let mut arr = Box::new([0u64; 64]);
                    for &b in v.iter() {
                        arr[(b >> 6) as usize] |= 1u64 << (b & 63);
                    }
                    arr[(bit >> 6) as usize] |= 1u64 << (bit & 63);
                    *self = Self::Full(arr);
                }
            }
            Self::Full(arr) => {
                arr[(bit >> 6) as usize] |= 1u64 << (bit & 63);
            }
        }
    }

    #[inline]
    fn intersects(&self, mask: &[u64; 64]) -> bool {
        match self {
            Self::Empty => false,
            Self::Small(v) => v
                .iter()
                .any(|&b| (mask[(b >> 6) as usize] & (1u64 << (b & 63))) != 0),
            Self::Full(arr) => (0..64).any(|i| (arr[i] & mask[i]) != 0),
        }
    }
}

/// Rust-only (performance divergence): exact dense bitset indexed by `JsString::interned_pool_id`
/// with non-interned escape hatch for O(1) extern-property and candidate-property filtering.
#[derive(Default)]
struct IpPoolBitSet {
    bits: Vec<u64>,
    has_non_interned: bool,
}

impl IpPoolBitSet {
    #[inline]
    fn insert(&mut self, s: &JsString) {
        if let Some(pid) = s.interned_pool_id() {
            let word = (pid >> 6) as usize;
            if word >= self.bits.len() {
                self.bits.resize(word + 1, 0);
            }
            self.bits[word] |= 1u64 << (pid & 63);
        } else {
            self.has_non_interned = true;
        }
    }

    /// Returns `Some(true)` if definitely present, `Some(false)` if definitely absent, or `None`
    /// if a fallback lookup is needed.
    #[inline]
    fn contains_interned(&self, s: &JsString) -> Option<bool> {
        let pid = s.interned_pool_id()?;
        let word = (pid >> 6) as usize;
        if let Some(&w) = self.bits.get(word)
            && (w & (1u64 << (pid & 63))) != 0
        {
            return Some(true);
        }
        if !self.has_non_interned {
            Some(false)
        } else {
            None
        }
    }
}

/// InlineProperties attempts to find references to properties that are known to be constants and
/// inline the known value.
///
/// This pass relies on type information to find these property references and properties are
/// assumed to be constant if they are assigned exactly once, unconditionally, in either of the
/// following contexts: (1) statically on a constructor, or (2) on a class's prototype.
///
/// The current implementation only inlines immutable values (as defined by
/// NodeUtil.isImmutableValue).
pub struct InlineProperties {
    registry: Arc<ColorRegistry>,
    /// Rust-only (performance divergence): shared interned extern property set probed directly
    /// instead of cloning ~10K `String -> JsString` entries into `props` on every run.
    extern_props: Arc<IndexSet<JsString>>,
    /// Rust-only (performance divergence): cached 64K-bit 2-hash Bloom filter + exact pool bitset
    /// for `extern_props`.
    extern_props_bloom: Option<Arc<[u64; IP_BLOOM64K_WORDS]>>,
    extern_props_pool: Option<Arc<IpPoolBitSet>>,
    // Java: Map<String, PropertyInfo> with the shared INVALIDATED instance; `None` here is
    // INVALIDATED (the only PropertyInfo whose color and value are null).
    props: LookupMap<JsString, Option<PropertyInfo>>,
    /// Keys ever inserted into `props` with `Some(PropertyInfo)` so we can build candidate Bloom /
    /// `IpPoolBitSet` masks without iterating `LookupMap`.
    candidate_keys: Vec<JsString>,
    /// Number of entries in `props` that currently hold `Some(PropertyInfo)`.
    candidate_count: usize,
}

// port: InlineProperties.PropertyInfo
struct PropertyInfo {
    color: Color,
    value: NodeId,
}

impl InlineProperties {
    // port: InlineProperties#InlineProperties
    pub fn new(compiler: &AbstractCompiler) -> Self {
        let extern_props = check_not_null!(compiler.get_extern_property_set_js()).clone();
        let mut this = Self {
            registry: compiler.get_color_registry().clone(),
            extern_props,
            extern_props_bloom: None,
            extern_props_pool: None,
            props: LookupMap::default(),
            candidate_keys: Vec::new(),
            candidate_count: 0,
        };
        if quick_pass_fast_mode() == QuickPassFastMode::Off {
            this.invalidate_extern_properties(check_not_null!(compiler.get_extern_properties()));
        }
        this
    }

    // port: InlineProperties#invalidateExternProperties
    fn invalidate_extern_properties(&mut self, extern_properties: &IndexSet<String>) {
        // Invalidate properties defined in externs.
        let names = extern_properties;
        // Rust-only (performance divergence): room for them all at once (only capacity changes).
        self.props.reserve(names.len());
        for name in names {
            self.props.insert(JsString::from(name.as_str()), None);
        }
    }

    /// This method gets the JSType from the Node argument and verifies that it is present.
    // port: InlineProperties#getColor
    fn get_color(ast: &Ast, n: NodeId) -> Color {
        let color = n.get_color(ast);

        match color {
            None => standard_colors::UNKNOWN.clone(),
            Some(color) => color,
        }
    }

    // port: InlineProperties#removeNullAndUndefinedIfUnion
    fn remove_null_and_undefined_if_union(original: Color) -> Color {
        if original.is_union() {
            original.subtract_null_or_void()
        } else {
            original
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DirectReplaceMode {
    Off,
    On,
    Verify,
}

/// `CLOSURE_RS_INLINE_PROPERTIES_DIRECT=off` replaces in a second traversal as Java does;
/// `=verify` does too and checks that it visits the recorded GETPROPs in order.
static DIRECT_REPLACE_MODE: std::sync::LazyLock<DirectReplaceMode> =
    std::sync::LazyLock::new(|| {
        match std::env::var("CLOSURE_RS_INLINE_PROPERTIES_DIRECT").as_deref() {
            Ok("off") => DirectReplaceMode::Off,
            Ok("verify") => DirectReplaceMode::Verify,
            _ => DirectReplaceMode::On,
        }
    });

#[derive(Clone, Copy, PartialEq, Eq)]
enum GatherCacheMode {
    Off,
    On,
    Verify,
}

/// `CLOSURE_RS_INLINE_PROPERTIES_CACHE=off` traverses every top-level statement in every run;
/// `=verify` traverses them all and compares the log of each one the cache would have replayed,
/// and that of the walk over the tree links (`GatherCandidates::walk_unit`) for every one.
static GATHER_CACHE_MODE: std::sync::LazyLock<GatherCacheMode> = std::sync::LazyLock::new(|| {
    match std::env::var("CLOSURE_RS_INLINE_PROPERTIES_CACHE").as_deref() {
        Ok("off") => GatherCacheMode::Off,
        Ok("verify") => GatherCacheMode::Verify,
        _ => GatherCacheMode::On,
    }
});

/// Rust-only (performance divergence): what the gathering traversal of each top-level statement
/// of a script found in the last run, kept in the compiler for the next run (the optimization
/// loop runs InlineProperties several times; Java traverses the whole program in every run).
///
/// The traversal of a top-level statement starts outside every function and hoist scope, and
/// what it does to the candidate map is a sequence of updates, each a property name with either
/// nothing (an invalidation) or a definition that would be stored if the name were not in the
/// map yet; whether a definition qualifies depends only on the statement's subtree (its value, its
/// place, the enclosing function's JSDoc and form) and the colors read from nodes of the subtree.
/// So the log keeps the updates and the GETPROPs in traversal order, and is replayed (the updates
/// applied as the traversal applies them, the GETPROPs appended to the replacement list) while
/// the statement and every function in it keep their change stamps with flags (structure and
/// in-place JSDoc), and every color and static-member flag the traversal read is the same.
#[derive(Default)]
pub(crate) struct InlinePropertiesCache {
    units: LookupMap<NodeId, Arc<GatherLog>>,
    extern_props: Option<Arc<IndexSet<JsString>>>,
    extern_props_bloom: Option<Arc<[u64; IP_BLOOM64K_WORDS]>>,
    extern_props_pool: Option<Arc<IpPoolBitSet>>,
}

#[derive(Debug, PartialEq)]
struct GatherLog {
    /// Whether this unit was recorded in global hoist scope (top-level script statement vs.
    /// inside a split IIFE or `MODULE_BODY`).
    in_global_hoist: bool,
    /// Enclosing non-constructor function for units inside a split giant IIFE.
    enclosing_non_ctor: Option<NodeId>,
    /// O(1) deep change stamp (structural + in-place flags/JSDoc) of the unit root, covering all
    /// descendants including nested functions.
    stamp: DeepFunctionStamp,
    /// Every color the traversal read, by node.
    colors: Vec<(NodeId, Option<Color>)>,
    /// Every static-member flag the traversal read, by node.
    statics: Vec<(NodeId, bool)>,
    /// Pre-reduced non-extern surviving candidate definitions in this unit.
    definitions: Box<[(JsString, Color, NodeId)]>,
    /// Pre-reduced non-extern invalidated property names in this unit with their 12-bit Bloom bit.
    invalidated: Box<[(JsString, u16)]>,
    /// Bloom mask over `invalidated` so Pass 2 skips units disjoint from surviving candidates.
    invalidated_bloom: IpBloom,
    /// All `GETPROP` nodes visited in this unit in exact post-order.
    get_props: Box<[NodeId]>,
    /// Bloom mask over `get_props` names so `ReplaceCandidates` skips non-matching units in O(1).
    get_props_bloom: IpBloom,
}

impl GatherLog {
    fn is_current(
        &self,
        compiler: &AbstractCompiler,
        unit: NodeId,
        in_global_hoist: bool,
        enclosing_fn: Option<NodeId>,
    ) -> bool {
        if self.in_global_hoist != in_global_hoist || self.enclosing_non_ctor != enclosing_fn {
            return false;
        }
        if let Some(f) = self.enclosing_non_ctor
            && is_constructor_without_type_registry(compiler, f)
        {
            return false;
        }
        compiler.syntactic_scope_cache.recorded_deep_stamp(unit) == self.stamp
            && self
                .colors
                .iter()
                .all(|(n, color)| n.get_color(compiler) == *color)
            && self
                .statics
                .iter()
                .all(|&(n, is_static)| n.is_static_member(compiler) == is_static)
    }
}

/// The log of the statement being traversed (see `InlinePropertiesCache`).
struct GatherRecording {
    unit: NodeId,
    in_global_hoist: bool,
    enclosing_non_ctor: Option<NodeId>,
    colors: Vec<(NodeId, Option<Color>)>,
    statics: Vec<(NodeId, bool)>,
    updates: Vec<(JsString, Option<(Color, NodeId)>)>,
    get_props: Vec<NodeId>,
}

/// Rust-only (performance divergence): ordered segment stream of visited `GETPROP`s so cached
/// units are referenced by `Arc<GatherLog>` with zero copying of ~36K `NodeId`s per run.
enum GetPropsSegment {
    Unit(Arc<GatherLog>),
    Inline(NodeId),
}

/// Rust-only (performance divergence): identifies giant IIFE/UMD wrapper statements under `root`
/// so `InlinePropertiesCache` caches their inner statements individually instead of invalidating
/// the whole bundle whenever one inner statement changes.
fn collect_cache_split_containers(
    ast: &Ast,
    root: NodeId,
) -> (LookupSet<NodeId>, LookupSet<NodeId>) {
    fn visit_stmt(
        ast: &Ast,
        stmt: NodeId,
        raw_unit_count: usize,
        total_chars: usize,
        depth: u8,
        split_stmts: &mut LookupSet<NodeId>,
        split_bodies: &mut LookupSet<NodeId>,
    ) {
        if depth >= IIFE_SPLIT_MAX_DEPTH {
            return;
        }
        let stmt_chars = stmt.get_length(ast).max(0) as usize;
        let should_split = if depth == 0 {
            should_split_cached_iife(stmt_chars, raw_unit_count, total_chars)
        } else {
            stmt_chars >= 64_000
        };
        if !should_split {
            return;
        }
        let Some((call, _)) = unwrap_iife_call(ast, stmt) else {
            return;
        };
        let Some(callee) = call.get_first_child(ast) else {
            return;
        };
        let mut bodies: Vec<NodeId> = Vec::new();
        if let Some(f) = callee_iife_function(ast, callee)
            && !is_constructor_without_type_registry(ast, f)
            && let Some(body) = splittable_iife_body(ast, f)
        {
            bodies.push(body);
        }
        let mut arg = callee.get_next(ast);
        while let Some(a) = arg {
            if a.is_function(ast)
                && !is_constructor_without_type_registry(ast, a)
                && let Some(body) = splittable_iife_body(ast, a)
            {
                bodies.push(body);
            }
            arg = a.get_next(ast);
        }
        if bodies.is_empty() {
            return;
        }
        split_stmts.insert(stmt);
        for body in bodies {
            split_bodies.insert(body);
            let mut c = body.get_first_child(ast);
            while let Some(child) = c {
                visit_stmt(
                    ast,
                    child,
                    raw_unit_count,
                    total_chars,
                    depth + 1,
                    split_stmts,
                    split_bodies,
                );
                c = child.get_next(ast);
            }
        }
    }

    fn push_script(
        ast: &Ast,
        script: NodeId,
        split_bodies: &mut LookupSet<NodeId>,
        top_stmts: &mut Vec<NodeId>,
    ) {
        match script.get_first_child(ast) {
            Some(body) if body.is_module_body(ast) => {
                split_bodies.insert(body);
                let mut c = body.get_first_child(ast);
                while let Some(child) = c {
                    top_stmts.push(child);
                    c = child.get_next(ast);
                }
            }
            _ => {
                let mut c = script.get_first_child(ast);
                while let Some(child) = c {
                    top_stmts.push(child);
                    c = child.get_next(ast);
                }
            }
        }
    }

    let mut split_stmts = LookupSet::default();
    let mut split_bodies = LookupSet::default();
    let total_chars = root_source_chars(ast, root);
    if total_chars < 64_000 {
        return (split_stmts, split_bodies);
    }
    let mut top_stmts = Vec::new();
    if root.is_root(ast) {
        let mut child = root.get_first_child(ast);
        while let Some(c) = child {
            if c.is_script(ast) {
                push_script(ast, c, &mut split_bodies, &mut top_stmts);
            } else {
                top_stmts.push(c);
            }
            child = c.get_next(ast);
        }
    } else if root.is_script(ast) {
        push_script(ast, root, &mut split_bodies, &mut top_stmts);
    }
    let raw_unit_count = top_stmts.len();
    for stmt in top_stmts {
        visit_stmt(
            ast,
            stmt,
            raw_unit_count,
            total_chars,
            0,
            &mut split_stmts,
            &mut split_bodies,
        );
    }
    (split_stmts, split_bodies)
}

impl CompilerPass for InlineProperties {
    // port: InlineProperties#process
    fn process(&mut self, compiler: &mut AbstractCompiler, _externs: NodeId, root: NodeId) {
        check_state!(compiler.get_life_cycle_stage().is_normalized());
        let mode = *DIRECT_REPLACE_MODE;
        let cache_mode = *GATHER_CACHE_MODE;
        let fast_mode = quick_pass_fast_mode();
        let (bloom, ext_pool) = {
            let same_externs = compiler
                .inline_properties_cache
                .extern_props
                .as_ref()
                .is_some_and(|prev| Arc::ptr_eq(prev, &self.extern_props));
            if same_externs
                && let (Some(b), Some(p)) = (
                    &compiler.inline_properties_cache.extern_props_bloom,
                    &compiler.inline_properties_cache.extern_props_pool,
                )
            {
                (Arc::clone(b), Arc::clone(p))
            } else {
                if !same_externs {
                    compiler.inline_properties_cache.units.clear();
                }
                let mut words = [0u64; IP_BLOOM64K_WORDS];
                let mut pool = IpPoolBitSet::default();
                for p in self.extern_props.iter() {
                    ip_bloom64k_insert(&mut words, p);
                    pool.insert(p);
                }
                let arc_b = Arc::new(words);
                let arc_p = Arc::new(pool);
                compiler.inline_properties_cache.extern_props =
                    Some(Arc::clone(&self.extern_props));
                compiler.inline_properties_cache.extern_props_bloom = Some(Arc::clone(&arc_b));
                compiler.inline_properties_cache.extern_props_pool = Some(Arc::clone(&arc_p));
                (arc_b, arc_p)
            }
        };
        self.extern_props_bloom = Some(Arc::clone(&bloom));
        self.extern_props_pool = Some(Arc::clone(&ext_pool));
        // The log keeps no JSType reads: with a registry, `inConstructor` reads them.
        let cache = (mode != DirectReplaceMode::Off
            && cache_mode != GatherCacheMode::Off
            && compiler.get_type_registry_field_and_ast().0.is_none())
        .then(|| {
            // Brings the change stamps up to date; the gathering traversal changes nothing.
            SyntacticScopeCache::drain_changes(compiler);
            std::mem::take(&mut compiler.inline_properties_cache)
        });
        let (split_stmts, split_bodies) = if cache.is_some() && fast_mode != QuickPassFastMode::Off
        {
            collect_cache_split_containers(&compiler.ast, root)
        } else {
            (LookupSet::default(), LookupSet::default())
        };
        let use_segments = mode == DirectReplaceMode::On && cache.is_some();
        let defer_unit_updates = cache.is_some();
        // Find and replace the properties in non-extern AST.
        let mut gather = GatherCandidates {
            outer: self,
            get_props: (mode != DirectReplaceMode::Off && !use_segments).then(Vec::new),
            segments: use_segments.then(Vec::new),
            replay_units: Vec::new(),
            defer_unit_updates,
            cache,
            fresh: LookupMap::default(),
            recording: None,
            split_stmts,
            split_bodies,
            verify: cache_mode == GatherCacheMode::Verify || fast_mode == QuickPassFastMode::Verify,
        };
        NodeTraversal::traverse(compiler, root, &mut gather);
        let get_props = gather.get_props.take();
        let segments = gather.segments.take();
        let replay_units = std::mem::take(&mut gather.replay_units);
        let fresh_units = gather
            .cache
            .take()
            .map(|_| std::mem::take(&mut gather.fresh));
        drop(gather);
        if defer_unit_updates && !replay_units.is_empty() {
            // Pass 1: apply only surviving candidate definitions across all units (typically ~90
            // entries) and build a sparse Bloom mask over all defined candidate names (including
            // any defined outside cached units).
            let mut cand_bloom = [0u64; 64];
            if self.candidate_count > 0 {
                for name in &self.candidate_keys {
                    if matches!(self.props.get(name), Some(Some(_))) {
                        let bit = ip_name_bloom_bit(name);
                        cand_bloom[(bit >> 6) as usize] |= 1u64 << (bit & 63);
                    }
                }
            }
            for log in &replay_units {
                for (name, color, value) in &log.definitions {
                    let prev_count = self.candidate_count;
                    self.apply_update_ref(name, Some(&(color.clone(), *value)));
                    if self.candidate_count > prev_count {
                        let bit = ip_name_bloom_bit(name);
                        cand_bloom[(bit >> 6) as usize] |= 1u64 << (bit & 63);
                    }
                }
            }
            // Pass 2: evict any candidate invalidated in any unit, skipping units whose
            // `invalidated_bloom` does not intersect `cand_bloom` and never inserting `None` for
            // non-candidate property names.
            if self.candidate_count > 0 {
                for log in &replay_units {
                    if !log.invalidated_bloom.intersects(&cand_bloom) {
                        continue;
                    }
                    for (name, bit) in &log.invalidated {
                        let bit = *bit;
                        if (cand_bloom[(bit >> 6) as usize] & (1u64 << (bit & 63))) != 0
                            && let Some(slot) = self.props.get_mut(name)
                            && slot.is_some()
                        {
                            *slot = None;
                            self.candidate_count -= 1;
                            if self.candidate_count == 0 {
                                break;
                            }
                        }
                    }
                    if self.candidate_count == 0 {
                        break;
                    }
                }
            }
        }
        if let Some(units) = fresh_units {
            compiler.inline_properties_cache = InlinePropertiesCache {
                units,
                extern_props: Some(Arc::clone(&self.extern_props)),
                extern_props_bloom: Some(bloom),
                extern_props_pool: Some(ext_pool),
            };
        }
        if fast_mode == QuickPassFastMode::Verify {
            let extern_set = compiler.get_extern_properties().unwrap();
            assert_eq!(
                self.extern_props.len(),
                extern_set.len(),
                "CLOSURE_RS_QUICK_PASSES_FAST=verify: InlineProperties extern_props size mismatch"
            );
            for ext in self.extern_props.iter() {
                assert!(
                    !matches!(self.props.get(ext), Some(Some(_))),
                    "CLOSURE_RS_QUICK_PASSES_FAST=verify: InlineProperties stored candidate for extern prop {ext}"
                );
            }
        }
        let mut replace = ReplaceCandidates {
            outer: self,
            has_in_supertypes_list_seen_set: IndexSet::<_>::default(),
            expected_get_props: None,
        };
        match (mode, segments, get_props) {
            (DirectReplaceMode::On, Some(segments), _) => {
                replace.replace_in_segments(compiler, &segments);
            }
            (DirectReplaceMode::On, None, Some(get_props)) => {
                replace.replace_in_traversal_order(compiler, &get_props);
            }
            (_, _, get_props) => {
                replace.expected_get_props = get_props.map(|nodes| (nodes, 0));
                NodeTraversal::traverse(compiler, root, &mut replace);
                if let Some((nodes, next)) = &replace.expected_get_props {
                    assert_eq!(
                        *next,
                        nodes.len(),
                        "CLOSURE_RS_INLINE_PROPERTIES_DIRECT=verify: the replacing traversal \
                         visited {next} GETPROPs, the gathering traversal {}",
                        nodes.len()
                    );
                }
            }
        }
    }
}

struct GatherCandidates<'a> {
    outer: &'a mut InlineProperties,
    /// Rust-only (performance divergence): every GETPROP the traversal visits, in order
    /// (used when `DirectReplaceMode::Verify` or uncached).
    get_props: Option<Vec<NodeId>>,
    /// Rust-only (performance divergence): zero-copy unit/inline segment stream of visited
    /// GETPROPs when `DirectReplaceMode::On && cache.is_some()`.
    segments: Option<Vec<GetPropsSegment>>,
    /// Rust-only (performance divergence): unit logs collected in this run for two-pass
    /// definition + Bloom-filtered invalidation merge.
    replay_units: Vec<Arc<GatherLog>>,
    defer_unit_updates: bool,
    /// Rust-only (performance divergence): the logs of the last run (`InlinePropertiesCache`),
    /// the logs of this run, and the log of the statement being traversed.
    cache: Option<InlinePropertiesCache>,
    fresh: LookupMap<NodeId, Arc<GatherLog>>,
    recording: Option<GatherRecording>,
    /// Giant IIFE statements split into per-inner-statement cache units.
    split_stmts: LookupSet<NodeId>,
    /// Bodies (`BLOCK` of split giant IIFEs, plus `MODULE_BODY`) whose direct child statements
    /// are cached individually.
    split_bodies: LookupSet<NodeId>,
    verify: bool,
}

/// Rust-only: a definition `maybeStoreCandidateValue` would store if the name were not in the
/// map yet (its color and value), or `None`.
type Definition = Option<(Color, NodeId)>;

/// Rust-only: what `GatherCandidates` asks of the traversal at a GETPROP it visits.
trait GatherPlace {
    fn compiler(&mut self) -> &AbstractCompiler;

    /// `NodeTraversal#inGlobalHoistScope`
    fn in_global_hoist_scope(&self, n: NodeId) -> bool;

    /// `NodeTraversal#getEnclosingFunction`
    fn enclosing_function(&self, n: NodeId) -> Option<NodeId>;

    /// `NodeUtil#isConstructor`, recorded for the log.
    fn is_constructor(&mut self, function: NodeId, recording: Option<&mut GatherRecording>)
    -> bool;
}

impl GatherPlace for NodeTraversal<'_> {
    fn compiler(&mut self) -> &AbstractCompiler {
        self.get_compiler()
    }

    fn in_global_hoist_scope(&self, _n: NodeId) -> bool {
        NodeTraversal::in_global_hoist_scope(self)
    }

    fn enclosing_function(&self, _n: NodeId) -> Option<NodeId> {
        self.get_enclosing_function()
    }

    fn is_constructor(
        &mut self,
        function: NodeId,
        recording: Option<&mut GatherRecording>,
    ) -> bool {
        let (types, ast) = self.get_compiler().get_type_registry_field_and_ast();
        match types {
            Some(types) => NodeUtil::is_constructor(ast, Some(function), types),
            None => is_recorded_constructor(ast, function, recording),
        }
    }
}

fn is_recorded_constructor(
    ast: &Ast,
    function: NodeId,
    recording: Option<&mut GatherRecording>,
) -> bool {
    if let Some(recording) = recording {
        recording.colors.push((function, function.get_color(ast)));
    }
    is_constructor_without_type_registry(ast, function)
}

/// Rust-only (performance divergence): a statement walked over the tree links, in place of the
/// `NodeTraversal` (`GatherCandidates::walk_unit`). What the traversal would keep track of on its
/// way to a node is read from the nodes around it, which only a GETPROP that is assigned needs.
struct UnitPlace<'a> {
    compiler: &'a AbstractCompiler,
    unit: NodeId,
    /// The state of the traversal at the statement.
    in_global_hoist: bool,
    enclosing_function: Option<NodeId>,
}

impl GatherPlace for UnitPlace<'_> {
    fn compiler(&mut self) -> &AbstractCompiler {
        self.compiler
    }

    fn in_global_hoist_scope(&self, n: NodeId) -> bool {
        self.in_global_hoist && !is_in_nested_hoist_scope(self.compiler, n, self.unit)
    }

    fn enclosing_function(&self, n: NodeId) -> Option<NodeId> {
        let ast: &Ast = self.compiler;
        let mut child = n;
        while child != self.unit {
            let parent = child.get_parent(ast).unwrap();
            // A traversal enters the function before its parameters and its body; its name has no
            // GETPROP.
            if parent.is_function(ast) {
                return Some(parent);
            }
            child = parent;
        }
        self.enclosing_function
    }

    fn is_constructor(
        &mut self,
        function: NodeId,
        recording: Option<&mut GatherRecording>,
    ) -> bool {
        is_recorded_constructor(self.compiler, function, recording)
    }
}

/// Whether a `NodeTraversal` at `n`, a node that is no function's or class's name, has entered a
/// hoist scope since it was at `unit`, a node around it: a function, a module, a field with its
/// value (the computed name of a field is outside of it) or a static block.
fn is_in_nested_hoist_scope(ast: &Ast, n: NodeId, unit: NodeId) -> bool {
    let mut child = n;
    while child != unit {
        let parent = child.get_parent(ast).unwrap();
        match parent.get_token(ast) {
            Token::FUNCTION | Token::MODULE_BODY | Token::MEMBER_FIELD_DEF => return true,
            Token::COMPUTED_FIELD_DEF if parent.get_first_child(ast) != Some(child) => {
                return true;
            }
            Token::CLASS_MEMBERS if child.is_block(ast) => return true,
            _ => {}
        }
        child = parent;
    }
    false
}

impl GatherCandidates<'_> {
    /// `InlineProperties#getColor`, recorded for the log.
    fn color(&mut self, ast: &Ast, n: NodeId) -> Color {
        let color = n.get_color(ast);
        if let Some(recording) = &mut self.recording {
            recording.colors.push((n, color.clone()));
        }
        color.unwrap_or_else(|| standard_colors::UNKNOWN.clone())
    }

    /// Returns whether this is a valid definition for a candidate class field.
    // port: InlineProperties.GatherCandidates#maybeRecordCandidateClassFieldDefinition
    /// Rust-only shape: returns the definition, which the caller stores or invalidates.
    fn maybe_record_candidate_class_field_definition(
        &mut self,
        ast: &Ast,
        n: NodeId,
    ) -> Definition {
        check_state!(n.is_member_field_def(ast), "%s", n.to_string(ast));
        let value = n.get_first_child(ast);
        let class_node = n.get_grandparent(ast).unwrap();
        let is_static = n.is_static_member(ast);
        if let Some(recording) = &mut self.recording {
            recording.statics.push((n, is_static));
        }
        let c: Color = if is_static {
            self.color(ast, class_node)
        } else {
            let class_color = self.color(ast, class_node);
            let possible_instances = class_color.get_instance_colors();
            if possible_instances.is_empty() {
                standard_colors::UNKNOWN.clone()
            } else {
                Color::create_union(possible_instances)
            }
        };

        Self::candidate_value(ast, c, value)
    }

    /// Returns whether this is a valid definition for a candidate property.
    // port: InlineProperties.GatherCandidates#maybeRecordCandidateGetpropDefinition
    /// Rust-only shape: returns the definition, which the caller stores or invalidates.
    fn maybe_record_candidate_getprop_definition(
        &mut self,
        place: &mut impl GatherPlace,
        n: NodeId,
        parent: NodeId,
    ) -> Definition {
        let ast: &Ast = place.compiler();
        check_state!(
            n.is_get_prop(ast) && parent.is_assign(ast),
            "%s",
            n.to_string(ast)
        );
        let src = n.get_first_child(ast).unwrap();
        let value = parent.get_last_child(ast);

        if src.is_this(ast) {
            // This is a simple assignment like:
            //    this.foo = 1;
            if self.in_constructor(place, n) {
                // This may be a valid assignment.
                let ast: &Ast = place.compiler();
                let color = self.color(ast, src);
                return Self::candidate_value(ast, color, value);
            }
            return None;
        }
        if !place.in_global_hoist_scope(n) {
            return None;
        }
        let ast: &Ast = place.compiler();
        if src.is_get_prop(ast) && src.get_string_ref(ast) == "prototype" {
            // This is a prototype assignment like:
            //    x.prototype.foo = 1;
            let instance_type = self.color(ast, src);
            return Self::candidate_value(ast, instance_type, value);
        }
        // This is a static assignment like:
        //    x.foo = 1;
        let target_type = self.color(ast, src);
        if target_type.is_constructor() {
            return Self::candidate_value(ast, target_type, value);
        }
        None
    }

    /// Rust-only: the map update of a visited node, as Java makes it: a definition is stored when
    /// the name is not in the map yet (`maybeStoreCandidateValue`), and anything else invalidates
    /// the name (`invalidateProperty`). It is recorded for the log.
    fn update(&mut self, prop_name: JsString, definition: Definition) {
        if let Some(recording) = &mut self.recording {
            if self.defer_unit_updates {
                if !self.outer.is_extern_prop(&prop_name) {
                    recording.updates.push((prop_name, definition));
                }
                return;
            }
            recording
                .updates
                .push((prop_name.clone(), definition.clone()));
        }
        self.outer.apply_update_owned(prop_name, definition);
    }

    /// Adds the candidate property to the map if it meets all constness and immutability
    /// criteria, and is not already present in the map. If the property was already present, it
    /// is invalidated. Returns true if the property was successfully added.
    // port: InlineProperties.GatherCandidates#maybeStoreCandidateValue
    /// Rust-only shape: the criteria that do not read the map; `update` reads it.
    fn candidate_value(ast: &Ast, color: Color, value: Option<NodeId>) -> Definition {
        let value = check_not_null!(value);
        (!color.is_invalidating()
            && NodeUtil::is_immutable_value(ast, value)
            && NodeUtil::is_executed_exactly_once(ast, value))
        .then_some((color, value))
    }

    /// Rust-only: ends the log of the statement just visited and keeps it.
    fn finish_recording(&mut self, compiler: &AbstractCompiler) {
        let recording = self.recording.take().unwrap();
        let stamp = compiler
            .syntactic_scope_cache
            .recorded_deep_stamp(recording.unit);
        // Pre-reduce per-unit updates: because `apply_update` is a commutative/associative
        // single-definition monoid (any duplicate write or invalidation permanently invalidates
        // the property name), collapsing duplicate entries per unit and separating definitions
        // from Bloom-indexed invalidations keeps `self.props` compact on replay.
        let mut definitions: Vec<(JsString, Color, NodeId)> = Vec::new();
        let mut invalidated: Vec<(JsString, u16)> = Vec::new();
        let mut invalidated_bloom = IpBloom::Empty;
        if recording.updates.len() == 1 {
            let (name, def) = recording.updates.into_iter().next().unwrap();
            if !self.outer.is_extern_prop(&name) {
                if let Some((color, value)) = def {
                    definitions.push((name, color, value));
                } else {
                    let bit = ip_name_bloom_bit(&name);
                    invalidated_bloom.insert(bit);
                    invalidated.push((name, bit));
                }
            }
        } else if !recording.updates.is_empty() {
            let mut reduced: IndexMap<JsString, Definition> = IndexMap::with_capacity_and_hasher(
                recording.updates.len().min(64),
                Default::default(),
            );
            for (name, def) in recording.updates {
                if self.outer.is_extern_prop(&name) {
                    continue;
                }
                match reduced.get_mut(&name) {
                    Some(slot) => *slot = None,
                    None => {
                        reduced.insert(name, def);
                    }
                }
            }
            for (name, def) in reduced {
                if let Some((color, value)) = def {
                    definitions.push((name, color, value));
                } else {
                    let bit = ip_name_bloom_bit(&name);
                    invalidated_bloom.insert(bit);
                    invalidated.push((name, bit));
                }
            }
        }
        let mut get_props_bloom = IpBloom::Empty;
        for &gp in &recording.get_props {
            get_props_bloom.insert(ip_name_bloom_bit(gp.get_string_ref(compiler)));
        }
        let log = GatherLog {
            in_global_hoist: recording.in_global_hoist,
            enclosing_non_ctor: recording.enclosing_non_ctor,
            stamp,
            colors: recording.colors,
            statics: recording.statics,
            definitions: definitions.into_boxed_slice(),
            invalidated: invalidated.into_boxed_slice(),
            invalidated_bloom,
            get_props: recording.get_props.into_boxed_slice(),
            get_props_bloom,
        };
        if self.verify
            && let Some(cached) = self.cache.as_ref().unwrap().units.get(&recording.unit)
            && cached.is_current(
                compiler,
                recording.unit,
                log.in_global_hoist,
                log.enclosing_non_ctor,
            )
        {
            assert!(
                cached.definitions == log.definitions
                    && cached.invalidated == log.invalidated
                    && cached.get_props == log.get_props,
                "CLOSURE_RS_INLINE_PROPERTIES_CACHE=verify: the kept log of {} differs from a \
                 traversal;\nkept defs: {:?}\nkept inv: {:?}\nkept GETPROPs: {:?}\nnew defs: {:?}\nnew inv: {:?}\nnew GETPROPs: {:?}",
                recording.unit.to_string(compiler),
                cached.definitions,
                cached.invalidated,
                cached.get_props,
                log.definitions,
                log.invalidated,
                log.get_props
            );
        }
        let log = Arc::new(log);
        if let Some(segments) = &mut self.segments {
            segments.push(GetPropsSegment::Unit(Arc::clone(&log)));
        } else if let Some(get_props) = &mut self.get_props {
            get_props.extend_from_slice(&log.get_props);
        }
        if self.defer_unit_updates {
            self.replay_units.push(Arc::clone(&log));
        }
        self.fresh.insert(recording.unit, log);
    }

    /// Returns whether the traversal is directly in an ES6 class constructor or an @constructor
    /// function
    ///
    /// This returns false for nested functions inside ctors, including arrow functions (even
    /// though the `this` is the same). This pass only cares about property definitions executed
    /// once per ctor invocation, and in general we don't know how many times an arrow fn will be
    /// executed. In the future, we could special case arrow fn IIFEs in this pass if it becomes
    /// useful.
    // port: InlineProperties.GatherCandidates#inConstructor
    fn in_constructor(&mut self, place: &mut impl GatherPlace, n: NodeId) -> bool {
        let Some(root) = place.enclosing_function(n) else {
            // we might be in the global scope
            return false;
        };
        place.is_constructor(root, self.recording.as_mut())
    }

    /// Rust-only (performance divergence): visits what a `NodeTraversal` of `place.unit` visits
    /// that `visit_node` acts on, in the same order, reading only the tree links of the other
    /// nodes. The statement's recording has begun, and is finished here.
    fn walk_unit(&mut self, mut place: UnitPlace<'_>) {
        static VISITED: TokenSet = TokenSet::of(&[
            Token::GETPROP,
            Token::STRING_KEY,
            Token::GETTER_DEF,
            Token::SETTER_DEF,
            Token::MEMBER_FUNCTION_DEF,
            Token::MEMBER_FIELD_DEF,
            Token::CALL,
        ]);
        let compiler = place.compiler;
        place
            .unit
            .skim_visits(compiler, &VISITED, &mut |n, _token| {
                self.visit_node(&mut place, n, n.get_parent(compiler));
            });
        self.finish_recording(compiler);
    }

    /// Rust-only: under `=verify`, checks that `walk_unit` makes the log the traversal just made.
    fn verify_walk(&mut self, compiler: &AbstractCompiler, unit: NodeId) {
        let log = self.fresh.get(&unit).unwrap().clone();
        let props = std::mem::take(&mut self.outer.props);
        let candidate_count = std::mem::take(&mut self.outer.candidate_count);
        let get_props_len = self.get_props.as_ref().map_or(0, Vec::len);
        let segments_len = self.segments.as_ref().map_or(0, Vec::len);
        let replay_len = self.replay_units.len();
        self.begin_recording(unit, log.in_global_hoist, log.enclosing_non_ctor);
        self.walk_unit(UnitPlace {
            compiler,
            unit,
            in_global_hoist: log.in_global_hoist,
            enclosing_function: log.enclosing_non_ctor,
        });
        if let Some(gp) = &mut self.get_props {
            gp.truncate(get_props_len);
        }
        if let Some(segs) = &mut self.segments {
            segs.truncate(segments_len);
        }
        self.replay_units.truncate(replay_len);
        self.outer.props = props;
        self.outer.candidate_count = candidate_count;
        let walked = self.fresh.insert(unit, log.clone()).unwrap();
        assert!(
            walked.definitions == log.definitions
                && walked.invalidated == log.invalidated
                && walked.get_props == log.get_props
                && walked.colors == log.colors
                && walked.statics == log.statics
                && walked.stamp == log.stamp,
            "CLOSURE_RS_INLINE_PROPERTIES_CACHE=verify: the walk of {} differs from a \
             traversal;\nwalk: {walked:?}\ntraversal: {log:?}",
            unit.to_string(compiler),
        );
    }

    fn begin_recording(
        &mut self,
        unit: NodeId,
        in_global_hoist: bool,
        enclosing_non_ctor: Option<NodeId>,
    ) {
        self.recording = Some(GatherRecording {
            unit,
            in_global_hoist,
            enclosing_non_ctor,
            colors: Vec::new(),
            statics: Vec::new(),
            updates: Vec::new(),
            get_props: Vec::new(),
        });
    }
}

impl Callback for GatherCandidates<'_> {
    // port: NodeTraversal.AbstractPostOrderCallback#shouldTraverse
    fn should_traverse(
        &mut self,
        t: &mut NodeTraversal<'_>,
        n: NodeId,
        parent: Option<NodeId>,
    ) -> bool {
        // Rust-only (performance divergence): a top-level statement of a script (or a direct
        // statement inside a split giant IIFE / `MODULE_BODY`) is replayed from its log or
        // traversed with one recorded (`InlinePropertiesCache`).
        if self.recording.is_none()
            && let Some(cache) = &self.cache
            && let Some(p) = parent
            && ((p.is_script(t) && !n.is_module_body(t)) || self.split_bodies.contains(&p))
            && !self.split_stmts.contains(&n)
        {
            let in_global_hoist = t.in_global_hoist_scope();
            let enclosing_fn = t.get_enclosing_function();
            let hit = if self.verify {
                None
            } else {
                cache
                    .units
                    .get(&n)
                    .filter(|log| {
                        log.is_current(t.get_compiler(), n, in_global_hoist, enclosing_fn)
                    })
                    .cloned()
            };
            if let Some(log) = hit {
                if let Some(segments) = &mut self.segments {
                    segments.push(GetPropsSegment::Unit(Arc::clone(&log)));
                } else if let Some(get_props) = &mut self.get_props {
                    get_props.extend_from_slice(&log.get_props);
                }
                if self.defer_unit_updates {
                    self.replay_units.push(Arc::clone(&log));
                }
                self.fresh.insert(n, log);
                return false;
            }
            self.begin_recording(n, in_global_hoist, enclosing_fn);
            // A synthetic block enters no scope, so that its place must come from the traversal.
            if !self.verify && !t.may_contain_synthetic_blocks() {
                self.walk_unit(UnitPlace {
                    compiler: t.get_compiler(),
                    unit: n,
                    in_global_hoist,
                    enclosing_function: enclosing_fn,
                });
                return false;
            }
        }
        true
    }

    // port: InlineProperties.GatherCandidates#visit
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, parent: Option<NodeId>) {
        self.visit_node(t, n, parent);
        if self
            .recording
            .as_ref()
            .is_some_and(|recording| recording.unit == n)
        {
            self.finish_recording(t.get_compiler());
            if self.verify && !t.may_contain_synthetic_blocks() {
                self.verify_walk(t.get_compiler(), n);
            }
        }
    }
}

impl GatherCandidates<'_> {
    // port: InlineProperties.GatherCandidates#visit
    fn visit_node(&mut self, place: &mut impl GatherPlace, n: NodeId, parent: Option<NodeId>) {
        let compiler = place.compiler();
        // These are assigned at most once in the branches below
        // Rust-only shape: a definition, or none for an invalidating reference, replaces Java's
        // `invalidatingPropRef` (`update` makes Java's map update of both).
        let definition: Definition;
        let prop_name: JsString;
        match n.get_token(compiler) {
            Token::GETPROP => {
                if let Some(recording) = &mut self.recording {
                    recording.get_props.push(n);
                } else if let Some(segments) = &mut self.segments {
                    segments.push(GetPropsSegment::Inline(n));
                } else if let Some(get_props) = &mut self.get_props {
                    get_props.push(n);
                }
                let parent = parent.unwrap();
                match parent.get_token(compiler) {
                    Token::ASSIGN => {
                        prop_name = n.get_string(compiler);
                        definition =
                            self.maybe_record_candidate_getprop_definition(place, n, parent);
                    }
                    Token::DELPROP => {
                        // Deletes invalidate
                        prop_name = n.get_string(compiler);
                        definition = None;
                    }
                    Token::INC
                    | Token::DEC
                    | Token::FOR_IN
                    | Token::FOR_OF
                    | Token::FOR_AWAIT_OF
                    | Token::ARRAY_PATTERN
                    | Token::OBJECT_PATTERN
                    | Token::ITER_REST
                    | Token::OBJECT_REST
                    | Token::DEFAULT_VALUE
                    | Token::STRING_KEY
                    | Token::COMPUTED_PROP
                    | Token::ASSIGN_BITOR
                    | Token::ASSIGN_BITXOR
                    | Token::ASSIGN_BITAND
                    | Token::ASSIGN_LSH
                    | Token::ASSIGN_RSH
                    | Token::ASSIGN_URSH
                    | Token::ASSIGN_ADD
                    | Token::ASSIGN_SUB
                    | Token::ASSIGN_MUL
                    | Token::ASSIGN_DIV
                    | Token::ASSIGN_MOD
                    | Token::ASSIGN_EXPONENT
                    | Token::ASSIGN_OR
                    | Token::ASSIGN_AND
                    | Token::ASSIGN_COALESCE
                        if NodeUtil::is_l_value(compiler, n) =>
                    {
                        // Other LValue references invalidate
                        // e.g. in an enhanced for loop or a destructuring statement
                        prop_name = n.get_string(compiler);
                        definition = None;
                    }
                    _ => {
                        // A property read doesn't invalidate
                        return;
                    }
                }
            }
            Token::STRING_KEY => {
                if n.get_parent(compiler).unwrap().is_object_pattern(compiler) {
                    return;
                }
                prop_name = n.get_string(compiler);
                // Note that string keys in destructuring patterns are fine, since they just access
                // the prop.
                definition = None;
            }
            Token::GETTER_DEF | Token::SETTER_DEF | Token::MEMBER_FUNCTION_DEF => {
                prop_name = n.get_string(compiler);
                definition = None;
            }
            Token::MEMBER_FIELD_DEF => {
                prop_name = n.get_string(compiler);
                if n.has_children(compiler) {
                    // class field with initialization
                    definition = self.maybe_record_candidate_class_field_definition(compiler, n);
                } else {
                    // class field with no initialization
                    definition = None;
                }
            }
            Token::CALL => {
                if !n.has_more_than_one_child(compiler) {
                    return;
                }
                let second = n.get_second_child(compiler).unwrap();
                if !second.is_string_lit(compiler) {
                    return;
                }
                if !compiler
                    .get_coding_convention()
                    .is_property_rename_function(compiler, n.get_first_child(compiler).unwrap())
                {
                    return;
                }
                // JSCompiler_renameProperty('foo', obj) and goog.reflect.objectProperty name `foo`
                // for reflective access, so `foo` may be written without a GETPROP, e.g. by
                // `obj[JSCompiler_renameProperty('foo', obj)] = value`.
                prop_name = second.get_string(compiler);
                definition = None;
            }
            _ => return,
        }

        // checkNotNull(propName): a JsString is never null.
        self.update(prop_name, definition);
    }
}

impl InlineProperties {
    #[inline]
    fn is_extern_prop(&self, prop_name: &JsString) -> bool {
        if let Some(pool) = &self.extern_props_pool
            && let Some(ans) = pool.contains_interned(prop_name)
        {
            return ans;
        }
        let may_hit = match &self.extern_props_bloom {
            Some(b) => ip_bloom64k_contains(b, prop_name),
            None => true,
        };
        may_hit && self.extern_props.contains(prop_name)
    }

    /// Rust-only: Java's update of the candidate map for one visited node: a definition is stored
    /// when its name is not in the map yet (`maybeStoreCandidateValue` returning true); otherwise
    /// the name is invalidated (`invalidateProperty`).
    fn apply_update_owned(&mut self, prop_name: JsString, definition: Definition) {
        if self.is_extern_prop(&prop_name) {
            return;
        }
        if let Some(slot) = self.props.get_mut(&prop_name) {
            if slot.is_some() {
                *slot = None;
                self.candidate_count -= 1;
            }
            return;
        }
        if let Some((color, value)) = definition {
            self.candidate_keys.push(prop_name.clone());
            self.props
                .insert(prop_name, Some(PropertyInfo { color, value }));
            self.candidate_count += 1;
        } else {
            self.props.insert(prop_name, None);
        }
    }

    /// Zero-clone replay variant used when replaying cached `GatherLog` updates.
    fn apply_update_ref(&mut self, prop_name: &JsString, definition: Option<&(Color, NodeId)>) {
        if self.is_extern_prop(prop_name) {
            return;
        }
        if let Some(slot) = self.props.get_mut(prop_name) {
            if slot.is_some() {
                *slot = None;
                self.candidate_count -= 1;
            }
            return;
        }
        if let Some((color, value)) = definition {
            let owned = prop_name.clone();
            self.candidate_keys.push(owned.clone());
            self.props.insert(
                owned,
                Some(PropertyInfo {
                    color: color.clone(),
                    value: *value,
                }),
            );
            self.candidate_count += 1;
        } else {
            self.props.insert(prop_name.clone(), None);
        }
    }
}

struct ReplaceCandidates<'a> {
    outer: &'a mut InlineProperties,
    has_in_supertypes_list_seen_set: IndexSet<Color>,
    /// Rust-only: under `CLOSURE_RS_INLINE_PROPERTIES_DIRECT=verify`, the GETPROPs the gathering
    /// traversal visited and how many of them this traversal has visited.
    expected_get_props: Option<(Vec<NodeId>, usize)>,
}

impl ReplaceCandidates<'_> {
    /// Rust-only (performance divergence): Java's second traversal of the sources, which acts
    /// only on GETPROPs, as a loop over the GETPROPs the first traversal visited, in its order.
    /// Nothing changes the tree between the two traversals, so they visit the same nodes in the
    /// same post-order; a replacement changes only the subtree of the GETPROP it replaces, whose
    /// nodes come before it in that order, and puts its replacement in the GETPROP's place, which
    /// the traversal does not visit (it moves on to the next sibling it read before descending).
    /// So the traversal visits exactly the recorded nodes, in order, each in the tree as the
    /// replacements before it left it, as this loop does; `visit` reads nothing of the traversal
    /// but the tree. A GETPROP whose name has no candidate is passed over without the rest of
    /// `visit`, which would do nothing for it.
    /// Rust-only (performance divergence): zero-copy segment replacement loop using per-unit
    /// Bloom masks and an exact `IpPoolBitSet` over the surviving candidate property names to
    /// skip non-matching units and `GETPROP`s in O(1) with zero `LookupMap` hashing.
    fn replace_in_segments(
        &mut self,
        compiler: &mut AbstractCompiler,
        segments: &[GetPropsSegment],
    ) {
        if self.outer.candidate_count == 0 {
            return;
        }
        let mut cand_bloom = [0u64; 64];
        let mut cand_pool = IpPoolBitSet::default();
        for name in &self.outer.candidate_keys {
            if matches!(self.outer.props.get(name), Some(Some(_))) {
                let bit = ip_name_bloom_bit(name);
                cand_bloom[(bit >> 6) as usize] |= 1u64 << (bit & 63);
                cand_pool.insert(name);
            }
        }
        for seg in segments {
            match seg {
                GetPropsSegment::Unit(log) => {
                    if !log.get_props_bloom.intersects(&cand_bloom) {
                        continue;
                    }
                    for &n in &log.get_props {
                        let name = n.get_string_ref(compiler);
                        match cand_pool.contains_interned(name) {
                            Some(false) => continue,
                            Some(true) => self.replace_if_candidate(compiler, n),
                            None => {
                                if matches!(self.outer.props.get(name), Some(Some(_))) {
                                    self.replace_if_candidate(compiler, n);
                                }
                            }
                        }
                    }
                }
                GetPropsSegment::Inline(n) => {
                    let n = *n;
                    let name = n.get_string_ref(compiler);
                    match cand_pool.contains_interned(name) {
                        Some(false) => continue,
                        Some(true) => self.replace_if_candidate(compiler, n),
                        None => {
                            if matches!(self.outer.props.get(name), Some(Some(_))) {
                                self.replace_if_candidate(compiler, n);
                            }
                        }
                    }
                }
            }
        }
    }

    fn replace_in_traversal_order(
        &mut self,
        compiler: &mut AbstractCompiler,
        get_props: &[NodeId],
    ) {
        if self.outer.candidate_count == 0 {
            return;
        }
        for &n in get_props {
            if matches!(
                self.outer.props.get(n.get_string_ref(compiler)),
                Some(Some(_))
            ) {
                self.replace_if_candidate(compiler, n);
            }
        }
    }

    // port: InlineProperties.ReplaceCandidates#visit
    fn replace_if_candidate(&mut self, compiler: &mut AbstractCompiler, n: NodeId) {
        // Property reads (public and #private when assumePrivateReadsArePure is true) are assumed
        // not to throw; see AstAnalyzer.
        if n.is_get_prop(compiler)
            && !NodeUtil::is_l_value(compiler, n)
            && (compiler.get_options().get_assume_private_reads_are_pure()
                || !n.is_private_identifier(compiler))
        {
            let info = match self.outer.props.get(n.get_string_ref(compiler)) {
                Some(Some(info)) => Some((info.color.clone(), info.value)),
                _ => None,
            };
            if let Some((info_color, info_value)) = info {
                let target = n.get_first_child(compiler).unwrap();
                if self.is_matching_type(compiler, target, info_color) {
                    let mut replacement = info_value.clone_tree(compiler);
                    if compiler
                        .get_ast_analyzer()
                        .may_have_side_effects(compiler, n.get_first_child(compiler).unwrap())
                    {
                        let first = n.remove_first_child(compiler).unwrap();
                        replacement = IR::comma(compiler, first, replacement).srcref(compiler, n);
                    }
                    n.replace_with(compiler, replacement);
                    compiler.report_change_to_enclosing_scope(replacement);
                }
            }
        }
    }

    // port: InlineProperties.ReplaceCandidates#isMatchingType
    fn is_matching_type(&mut self, ast: &Ast, n: NodeId, src: Color) -> bool {
        let src = InlineProperties::remove_null_and_undefined_if_union(src);
        let dest = InlineProperties::remove_null_and_undefined_if_union(
            InlineProperties::get_color(ast, n),
        );
        if dest.is_invalidating() {
            return false;
        }
        if dest.is_union() || src.is_union() {
            return false;
        }
        self.has_in_supertypes_list(&dest, &src)
    }

    // port: InlineProperties.ReplaceCandidates#hasInSupertypesList
    fn has_in_supertypes_list(&mut self, sub_ctor: &Color, super_ctor: &Color) -> bool {
        let result = (|| {
            if !self
                .has_in_supertypes_list_seen_set
                .insert(sub_ctor.clone())
            {
                return false;
            }
            // `subCtor == null || superCtor == null`: neither can be null here (callers pass
            // getColor results, PropertyInfo colors and registry supertypes).
            if sub_ctor == super_ctor {
                return true;
            }

            let registry = self.outer.registry.clone();
            for immediate_supertype in registry.get_disambiguation_supertypes(sub_ctor) {
                if !immediate_supertype.is_union()
                    && self.has_in_supertypes_list(immediate_supertype, super_ctor)
                {
                    return true;
                }
            }
            false
        })();
        // finally
        self.has_in_supertypes_list_seen_set.swap_remove(sub_ctor);
        result
    }
}

impl Callback for ReplaceCandidates<'_> {
    // port: NodeTraversal.AbstractPostOrderCallback#shouldTraverse
    fn should_traverse(
        &mut self,
        _t: &mut NodeTraversal<'_>,
        _n: NodeId,
        _parent: Option<NodeId>,
    ) -> bool {
        true
    }

    // port: InlineProperties.ReplaceCandidates#visit
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, _parent: Option<NodeId>) {
        if let Some((nodes, next)) = &mut self.expected_get_props
            && n.is_get_prop(t)
        {
            assert_eq!(
                nodes.get(*next).copied(),
                Some(n),
                "CLOSURE_RS_INLINE_PROPERTIES_DIRECT=verify: GETPROP {next} of the replacing \
                 traversal is {} ({}), the gathering traversal recorded {:?}",
                n.to_string(t),
                n.get_string_ref(t),
                nodes.get(*next).map(|m| m.to_string(t))
            );
            *next += 1;
        }
        self.replace_if_candidate(t.get_compiler(), n);
    }
}

/// Rust-only: `NodeUtil#isConstructor(Node)` when the compiler holds no `JSTypeRegistry` (never
/// created, or cleared after the types were converted to colors). The Rust port takes the registry
/// as an argument (DESIGN §4); Java reads it only through a JSType on the node, and a node carries a
/// JSType only while the registry exists, so the JSType clause is false here.
fn is_constructor_without_type_registry(ast: &closure_rhino::node::Ast, fn_node: NodeId) -> bool {
    if !fn_node.is_function(ast) {
        return false;
    }
    assert!(
        !fn_node.has_jstype(ast),
        "NodeUtil#isConstructor: a node has a JSType but the compiler has no JSTypeRegistry"
    );
    let js_doc_info = NodeUtil::get_best_jsdoc_info(ast, fn_node);
    let color = fn_node.get_color(ast);
    js_doc_info.is_some_and(|info| info.is_constructor())
        || color.is_some_and(|color| color.is_constructor())
        || NodeUtil::is_es6_constructor(ast, fn_node)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Compiler, compiler_options::CompilerOptions};

    /// Compares the place that is read from the tree with the state of a traversal, with every
    /// statement of a script, of a block and of a function as the unit.
    #[derive(Default)]
    struct ComparePlaces {
        /// The statements around the current node, and the state of the traversal at them.
        units: Vec<(NodeId, bool, Option<NodeId>)>,
        visited: Vec<NodeId>,
        nested: usize,
    }

    impl Callback for ComparePlaces {
        fn should_traverse(
            &mut self,
            t: &mut NodeTraversal<'_>,
            n: NodeId,
            parent: Option<NodeId>,
        ) -> bool {
            if parent.is_some_and(|parent| {
                parent.is_script(t) || parent.is_module_body(t) || parent.is_block(t)
            }) {
                self.units
                    .push((n, t.in_global_hoist_scope(), t.get_enclosing_function()));
            }
            true
        }

        fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, _parent: Option<NodeId>) {
            if n.is_get_prop(t) {
                self.visited.push(n);
                let state = (t.in_global_hoist_scope(), t.get_enclosing_function());
                for &(unit, in_global_hoist, enclosing_function) in &self.units {
                    let place = UnitPlace {
                        compiler: t.get_compiler(),
                        unit,
                        in_global_hoist,
                        enclosing_function,
                    };
                    assert_eq!(
                        (place.in_global_hoist_scope(n), place.enclosing_function(n)),
                        state,
                        "{} in {}",
                        n.get_string_ref(t),
                        unit.to_string(t)
                    );
                    self.nested += usize::from(in_global_hoist && !state.0);
                }
            }
            if self.units.last().is_some_and(|&(unit, ..)| unit == n) {
                self.units.pop();
            }
        }
    }

    #[test]
    fn the_place_of_a_node_is_that_of_a_traversal() {
        let mut nested = 0;
        for source in [
            "a.b = 1; { a.c; } x: for (const y of a.d) { a.e; }",
            "function f(p = a.b) { a.c = () => a.d; { a.e; } }",
            "var f = function() { a.b; }, g = (x = a.c) => a.d;",
            "class C extends a.b { static c = a.c; d = a.d; [a.e] = a.f; static [a.g] = a.h; }",
            "class C { e() { a.b; } get [a.c]() { return a.d; } [a.e](x = a.f) {} static g() {} }",
            "class C { static { a.b; { a.c; } (() => a.d)(); } e = () => a.f; [a.g]; h; }",
            "var C = class extends a.b { static c = class { d = a.d; [a.e] = a.f; }; };",
            "export {}; a.b = 1; function f() { a.c; }",
        ] {
            let mut compiler = Compiler::new();
            compiler.init_options(CompilerOptions::new());
            let script = compiler.parse_test_code(source);
            let mut callback = ComparePlaces::default();
            NodeTraversal::traverse(&mut compiler, script, &mut callback);
            assert!(callback.visited.len() > 1, "{source}");
            nested += callback.nested;

            // The order of the visits.
            static GETPROPS: TokenSet = TokenSet::of(&[Token::GETPROP]);
            let mut skimmed = Vec::new();
            script.skim_visits(&compiler, &GETPROPS, &mut |n, _| skimmed.push(n));
            assert_eq!(skimmed, callback.visited, "{source}");
        }
        assert!(nested > 15);
    }
}
