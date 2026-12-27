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
//   src/com/google/javascript/jscomp/serialization/ConvertTypesToColors.java.

//! Port of serialization/ConvertTypesToColors.java.
use super::color_pool::{ColorPool, ShardView};
use super::jsdoc_serializer::JSDocSerializer;
use super::serialization_options::SerializationOptions;
use super::serialize_types_to_pointers::{
    PROPERTY_TOKENS, SHADOW_PROP_MASK, SerializeTypesToPointers, collect_property,
    gathered_for_verification,
};
use super::string_pool::StringPool;
use crate::abstract_compiler::AbstractCompiler;
use crate::compiler_pass::CompilerPass;
use crate::node_util::NodeUtil;
use crate::source_file::bundled_script::BundledScript;
use closure_rhino::check_state;
use closure_rhino::fast_hash::{IndexMap, LookupMap, LookupSet};
use closure_rhino::jscomp_colors::color::Color;
use closure_rhino::jsdoc_info::{JSDocInfo, OptimizationTagsKey};
use closure_rhino::jstype::TypeId;
use closure_rhino::node::{Ast, DocConversion, NodeId, Prop, SnapshotUse, TokenSet};
use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FastTypesToColorsMode {
    On,
    Off,
    Verify,
}

/// Rust-only (performance divergence): `CLOSURE_RS_FAST_TYPES_TO_COLORS=off|verify` controls
/// lazy/cached `RuntimeLibraries`, fast `JSTypeColorIdHasher` hashing & extern caching, single-
/// bitmask `RemoveTypesAndApplyColors`, and parallel untyped `RemoveTypes` scanning.
static FAST_TYPES_TO_COLORS: std::sync::LazyLock<FastTypesToColorsMode> =
    std::sync::LazyLock::new(|| {
        match std::env::var("CLOSURE_RS_FAST_TYPES_TO_COLORS").as_deref() {
            Ok("off") => FastTypesToColorsMode::Off,
            Ok("verify") => FastTypesToColorsMode::Verify,
            _ => FastTypesToColorsMode::On,
        }
    });

#[inline]
pub(super) fn fast_types_to_colors_mode() -> FastTypesToColorsMode {
    *FAST_TYPES_TO_COLORS
}

const TYPE_DECL_MASK: u64 = (1 << Prop::TYPE_BEFORE_CAST as u8)
    | (1 << Prop::DECLARED_TYPE_EXPR as u8)
    | (1 << Prop::TYPEDEF_TYPE as u8);

const UNTYPED_RELEVANT_MASK: u64 = (1 << Prop::JSDOC_INFO as u8) | TYPE_DECL_MASK;

/// Minimum user-code source chars (excluding bundled externs) before parallelizing untyped
/// `RemoveTypes` scanning. Keeps small compiles strictly serial with zero thread overhead.
const PARALLEL_REMOVE_TYPES_MIN_USER_CHARS: usize = 200_000;

/// port: ConvertTypesToColors
///
/// Pass to convert JSType objects from TypeChecking that are attached to the AST into Color
/// objects whose sole use is to enable running optimizations and delete all other references to
/// JSTypes.
///
/// This pass is also responsible for logging debug information that needs to know about both
/// JSType objects and their corresponding colors, and for telling the compiler to prepare for
/// reading runtime libraries from precompiled TypedASTs instead of source.
pub struct ConvertTypesToColors {
    serialization_options: SerializationOptions,
}

impl ConvertTypesToColors {
    // port: ConvertTypesToColors#<init>
    pub fn new(serialization_options: SerializationOptions) -> Self {
        Self {
            serialization_options,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum UntypedHitKind {
    None,
    ClearTypeDeclOnly,
    DropJsdoc { clear_type_decl: bool },
    TagsOnly { mask: u32, clear_type_decl: bool },
    HasPayload { clear_type_decl: bool },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct UntypedHit {
    node: NodeId,
    clear_jstype: bool,
    kind: UntypedHitKind,
}

#[inline]
fn classify_untyped_hit(ast: &Ast, n: NodeId, clear_jstype: bool, has_prop: bool) -> UntypedHit {
    if !has_prop {
        return UntypedHit {
            node: n,
            clear_jstype,
            kind: UntypedHitKind::None,
        };
    }
    let clear_type_decl = ast.node_has_any_prop(n, TYPE_DECL_MASK);
    let kind = if ast.node_has_any_prop(n, 1 << Prop::JSDOC_INFO as u8) {
        match n.get_jsdoc_info_ref(ast) {
            None => UntypedHitKind::ClearTypeDeclOnly,
            Some(jsdoc) => match jsdoc.optimization_tags_key() {
                OptimizationTagsKey::Empty => UntypedHitKind::DropJsdoc { clear_type_decl },
                OptimizationTagsKey::TagsOnly(mask) => UntypedHitKind::TagsOnly {
                    mask,
                    clear_type_decl,
                },
                OptimizationTagsKey::HasPayload => UntypedHitKind::HasPayload { clear_type_decl },
            },
        }
    } else {
        UntypedHitKind::ClearTypeDeclOnly
    };
    UntypedHit {
        node: n,
        clear_jstype,
        kind,
    }
}

/// Rust-only (performance divergence): read-only work plan for parallel untyped `RemoveTypes`
/// scanning that preserves exact post-order of `externs_and_js_root` while scheduling largest
/// units first (LPT) to prevent tail stragglers on large scripts.
struct UntypedScanPlan {
    flat_roots: Vec<NodeId>,
    /// `(range_in_flat_roots, weight_chars)` in original tree order.
    unit_ranges: Vec<(Range<usize>, usize)>,
    /// Container nodes `(after_unit, node)` whose own `UNTYPED_RELEVANT_MASK` check runs in
    /// post-order immediately after `unit_ranges[..after_unit]`.
    post_nodes: Vec<(usize, NodeId)>,
    /// The nodes that are in no unit because they are converted by position
    /// (`loaded_script_nodes`).
    loaded_nodes: Vec<(u32, u32)>,
}

impl UntypedScanPlan {
    /// `by_position`: whether to leave the nodes of loaded scripts out.
    fn build(ast: &Ast, externs_and_js_root: NodeId, js_root: NodeId, by_position: bool) -> Self {
        let mut js_script_count = 0usize;
        let mut s = js_root.get_first_child(ast);
        while let Some(c) = s {
            js_script_count += 1;
            s = c.get_next(ast);
        }
        let split_all_js = js_script_count < 16;

        let mut flat_roots = Vec::new();
        let mut unit_ranges = Vec::new();
        let mut post_nodes = Vec::new();
        let mut loaded_nodes = Vec::new();

        let push_chunked_children =
            |container: NodeId,
             flat_roots: &mut Vec<NodeId>,
             unit_ranges: &mut Vec<(Range<usize>, usize)>| {
                let start = flat_roots.len();
                let mut ch = container.get_first_child(ast);
                while let Some(c) = ch {
                    flat_roots.push(c);
                    ch = c.get_next(ast);
                }
                let count = flat_roots.len() - start;
                if count > 0 {
                    let chunk_size = count.div_ceil(32).max(1);
                    let mut pos = start;
                    while pos < start + count {
                        let end = (pos + chunk_size).min(start + count);
                        let weight: usize = flat_roots[pos..end]
                            .iter()
                            .map(|n| n.get_length(ast).max(1) as usize)
                            .sum();
                        unit_ranges.push((pos..end, weight));
                        pos = end;
                    }
                }
            };

        let mut top = externs_and_js_root.get_first_child(ast);
        while let Some(root_child) = top {
            if root_child.is_root(ast) || root_child == js_root {
                let mut sc = root_child.get_first_child(ast);
                while let Some(script) = sc {
                    if by_position
                        && let Some((nodes, mut added)) = loaded_script_nodes(ast, script)
                    {
                        loaded_nodes.push(nodes);
                        let start = flat_roots.len();
                        while let Some(statement) = added {
                            flat_roots.push(statement);
                            added = statement.get_next(ast);
                        }
                        if flat_roots.len() > start {
                            unit_ranges.push((start..flat_roots.len(), flat_roots.len() - start));
                        }
                        sc = script.get_next(ast);
                        continue;
                    }
                    let script_len = script.get_length(ast).max(0) as usize;
                    let should_split = root_child == js_root
                        && script.is_script(ast)
                        && (split_all_js || script_len >= 100_000);
                    if should_split {
                        if let Some(first) = script.get_first_child(ast)
                            && first.is_module_body(ast)
                            && first.get_next(ast).is_none()
                        {
                            push_chunked_children(first, &mut flat_roots, &mut unit_ranges);
                            post_nodes.push((unit_ranges.len(), first));
                            post_nodes.push((unit_ranges.len(), script));
                        } else {
                            push_chunked_children(script, &mut flat_roots, &mut unit_ranges);
                            post_nodes.push((unit_ranges.len(), script));
                        }
                    } else {
                        let idx = flat_roots.len();
                        flat_roots.push(script);
                        unit_ranges.push((idx..idx + 1, script_len.max(1)));
                    }
                    sc = script.get_next(ast);
                }
                post_nodes.push((unit_ranges.len(), root_child));
            } else {
                let idx = flat_roots.len();
                let len = root_child.get_length(ast).max(1) as usize;
                flat_roots.push(root_child);
                unit_ranges.push((idx..idx + 1, len));
            }
            top = root_child.get_next(ast);
        }
        post_nodes.push((unit_ranges.len(), externs_and_js_root));

        Self {
            flat_roots,
            unit_ranges,
            post_nodes,
            loaded_nodes,
        }
    }

    fn collect_parallel<const HAS_TYPES: bool>(
        &self,
        ast: &Ast,
        threads: usize,
    ) -> Vec<UntypedHit> {
        let flat_roots = &self.flat_roots;
        let unit_ranges = &self.unit_ranges;
        // Dispatch largest units first (LPT) so huge scripts start immediately at t=0, then
        // scatter back by original `unit_idx` to preserve exact post-order.
        let mut dispatch_order: Vec<usize> = (0..unit_ranges.len()).collect();
        dispatch_order.sort_unstable_by(|&a, &b| unit_ranges[b].1.cmp(&unit_ranges[a].1));

        let worker_results = crate::parallel_parse::run_scoped_indexed(
            "closure-remove-types",
            threads,
            &dispatch_order,
            |_dispatch_pos, &orig_idx| {
                let range = &unit_ranges[orig_idx].0;
                let mut local = Vec::new();
                for &root in &flat_roots[range.clone()] {
                    collect_relevant_postorder::<HAS_TYPES>(ast, root, &mut local);
                }
                if local.is_empty() {
                    None
                } else {
                    Some((orig_idx, local))
                }
            },
        );
        let mut by_unit: Vec<Vec<UntypedHit>> = vec![Vec::new(); unit_ranges.len()];
        let mut total_hits = 0usize;
        for chunk in worker_results {
            for (_dispatch_pos, (orig_idx, hits)) in chunk {
                total_hits += hits.len();
                by_unit[orig_idx] = hits;
            }
        }
        let mut ordered = Vec::with_capacity(total_hits + self.post_nodes.len());
        let mut post_idx = 0usize;
        for (unit_idx, hits) in by_unit.into_iter().enumerate() {
            while post_idx < self.post_nodes.len() && self.post_nodes[post_idx].0 == unit_idx {
                let node = self.post_nodes[post_idx].1;
                let clear_jstype = HAS_TYPES && node.get_jstype(ast).is_some();
                let has_prop = ast.node_has_any_prop(node, UNTYPED_RELEVANT_MASK);
                if clear_jstype || has_prop {
                    ordered.push(classify_untyped_hit(ast, node, clear_jstype, has_prop));
                }
                post_idx += 1;
            }
            ordered.extend(hits);
        }
        while post_idx < self.post_nodes.len() {
            let node = self.post_nodes[post_idx].1;
            let clear_jstype = HAS_TYPES && node.get_jstype(ast).is_some();
            let has_prop = ast.node_has_any_prop(node, UNTYPED_RELEVANT_MASK);
            if clear_jstype || has_prop {
                ordered.push(classify_untyped_hit(ast, node, clear_jstype, has_prop));
            }
            post_idx += 1;
        }
        ordered
    }
}

fn collect_relevant_postorder<const HAS_TYPES: bool>(
    ast: &Ast,
    n: NodeId,
    out: &mut Vec<UntypedHit>,
) {
    let mut child = n.get_first_child(ast);
    while let Some(c) = child {
        collect_relevant_postorder::<HAS_TYPES>(ast, c, out);
        child = c.get_next(ast);
    }
    let clear_jstype = HAS_TYPES && n.get_jstype(ast).is_some();
    let has_prop = ast.node_has_any_prop(n, UNTYPED_RELEVANT_MASK);
    if clear_jstype || has_prop {
        out.push(classify_untyped_hit(ast, n, clear_jstype, has_prop));
    }
}

/// port: ConvertTypesToColors.RemoveTypes
struct RemoveTypes;

impl RemoveTypes {
    #[inline]
    fn convert_jsdoc(ast: &mut Ast, n: NodeId, jsdoc_cache: &mut LookupMap<u32, Arc<JSDocInfo>>) {
        if let Some(jsdoc) = n.get_jsdoc_info_ref(ast) {
            // Rust-only (performance divergence): drop JSDocs with no optimization-relevant
            // fields without cloning or round-tripping, and share identical immutable
            // optimization-only `Arc<JSDocInfo>` instances by their tag bitmask.
            match jsdoc.optimization_tags_key() {
                OptimizationTagsKey::Empty => {
                    n.set_jsdoc_info(ast, None);
                }
                OptimizationTagsKey::TagsOnly(mask) => {
                    let converted = if let Some(cached) = jsdoc_cache.get(&mask) {
                        Some(Arc::clone(cached))
                    } else {
                        let jsdoc = n.get_jsdoc_info(ast);
                        let converted = JSDocSerializer::convert_jsdoc_info_for_optimizations(
                            ast,
                            jsdoc.as_deref(),
                        );
                        if let Some(ref info) = converted {
                            jsdoc_cache.insert(mask, Arc::clone(info));
                        }
                        converted
                    };
                    n.set_jsdoc_info(ast, converted);
                }
                OptimizationTagsKey::HasPayload => {
                    let jsdoc = n.get_jsdoc_info(ast);
                    let converted = JSDocSerializer::convert_jsdoc_info_for_optimizations(
                        ast,
                        jsdoc.as_deref(),
                    );
                    n.set_jsdoc_info(ast, converted);
                }
            }
        }
    }

    #[inline]
    fn apply_untyped_hit(
        ast: &mut Ast,
        hit: UntypedHit,
        jsdoc_cache: &mut LookupMap<u32, Arc<JSDocInfo>>,
    ) {
        if hit.clear_jstype {
            hit.node.set_jstype(ast, None);
        }
        match hit.kind {
            UntypedHitKind::None => {}
            UntypedHitKind::ClearTypeDeclOnly => {
                hit.node.clear_type_declaration_props(ast);
            }
            UntypedHitKind::DropJsdoc { clear_type_decl } => {
                if clear_type_decl {
                    hit.node.clear_type_declaration_props(ast);
                }
                hit.node.set_jsdoc_info(ast, None);
            }
            UntypedHitKind::TagsOnly {
                mask,
                clear_type_decl,
            } => {
                if clear_type_decl {
                    hit.node.clear_type_declaration_props(ast);
                }
                let converted = if let Some(cached) = jsdoc_cache.get(&mask) {
                    Some(Arc::clone(cached))
                } else {
                    let jsdoc = hit.node.get_jsdoc_info(ast);
                    let converted = JSDocSerializer::convert_jsdoc_info_for_optimizations(
                        ast,
                        jsdoc.as_deref(),
                    );
                    if let Some(ref info) = converted {
                        jsdoc_cache.insert(mask, Arc::clone(info));
                    }
                    converted
                };
                hit.node.set_jsdoc_info(ast, converted);
            }
            UntypedHitKind::HasPayload { clear_type_decl } => {
                if clear_type_decl {
                    hit.node.clear_type_declaration_props(ast);
                }
                let jsdoc = hit.node.get_jsdoc_info(ast);
                let converted =
                    JSDocSerializer::convert_jsdoc_info_for_optimizations(ast, jsdoc.as_deref());
                hit.node.set_jsdoc_info(ast, converted);
            }
        }
    }

    // port: ConvertTypesToColors.RemoveTypes#visit
    #[inline]
    fn visit_node(ast: &mut Ast, n: NodeId, jsdoc_cache: &mut LookupMap<u32, Arc<JSDocInfo>>) {
        n.set_jstype(ast, None);
        if ast.node_has_any_prop(n, TYPE_DECL_MASK) {
            n.clear_type_declaration_props(ast);
        }
        if ast.node_has_any_prop(n, 1 << Prop::JSDOC_INFO as u8) {
            Self::convert_jsdoc(ast, n, jsdoc_cache);
        }
    }

    /// Rust-only (performance divergence): walk `n` directly in post-order without building a
    /// `NodeTraversal`, skipping nodes with no types, type-declaration props, or JSDoc via dense
    /// checks, and parallelizing the read-only scan on large untyped ASTs (`>= 200_000` user-code
    /// chars) even when earlier passes attached sparse `JSType`s to a few nodes.
    fn traverse(ast: &mut Ast, externs_and_js_root: NodeId, js_root: NodeId) {
        let mut jsdoc_cache = LookupMap::default();
        let has_types = ast.has_types();
        match fast_types_to_colors_mode() {
            FastTypesToColorsMode::Off => {
                if has_types {
                    Self::traverse_with_cache(ast, externs_and_js_root, &mut jsdoc_cache);
                } else {
                    Self::traverse_untyped_with_cache::<false>(
                        ast,
                        externs_and_js_root,
                        &mut jsdoc_cache,
                    );
                }
            }
            FastTypesToColorsMode::Verify => {
                if has_types {
                    Self::traverse_untyped_verified::<true>(
                        ast,
                        externs_and_js_root,
                        js_root,
                        &mut jsdoc_cache,
                    );
                } else {
                    Self::traverse_untyped_verified::<false>(
                        ast,
                        externs_and_js_root,
                        js_root,
                        &mut jsdoc_cache,
                    );
                }
            }
            FastTypesToColorsMode::On => {
                let user_chars = crate::parallel_parse::root_source_chars(ast, js_root);
                if user_chars >= PARALLEL_REMOVE_TYPES_MIN_USER_CHARS {
                    let plan = UntypedScanPlan::build(ast, externs_and_js_root, js_root, true);
                    let threads = crate::parallel_parse::parallel_thread_count_for_chars(
                        plan.unit_ranges.len(),
                        2,
                        user_chars,
                        100_000,
                        8,
                    );
                    if threads >= 2 {
                        let hits = if has_types {
                            plan.collect_parallel::<true>(ast, threads)
                        } else {
                            plan.collect_parallel::<false>(ast, threads)
                        };
                        for nodes in plan.loaded_nodes {
                            if has_types {
                                Self::convert_loaded_nodes::<true>(ast, nodes, &mut jsdoc_cache);
                            } else {
                                Self::convert_loaded_nodes::<false>(ast, nodes, &mut jsdoc_cache);
                            }
                        }
                        for hit in hits {
                            Self::apply_untyped_hit(ast, hit, &mut jsdoc_cache);
                        }
                        return;
                    }
                }
                if has_types {
                    Self::traverse_untyped::<true>(ast, externs_and_js_root, &mut jsdoc_cache);
                } else {
                    Self::traverse_untyped::<false>(ast, externs_and_js_root, &mut jsdoc_cache);
                }
            }
        }
    }

    fn traverse_untyped_verified<const HAS_TYPES: bool>(
        ast: &mut Ast,
        externs_and_js_root: NodeId,
        js_root: NodeId,
        jsdoc_cache: &mut LookupMap<u32, Arc<JSDocInfo>>,
    ) {
        // The conversion by position, against the conversion of each node.
        for root in externs_and_js_root.children(ast).collect::<Vec<_>>() {
            for script in root.children(ast).collect::<Vec<_>>() {
                let Some((nodes, added)) = loaded_script_nodes(ast, script) else {
                    continue;
                };
                let mut before = vec![(script, script.get_jsdoc_info(ast))];
                for statement in script.children(ast).take_while(|&n| Some(n) != added) {
                    collect_docs(ast, statement, &mut before);
                }
                Self::convert_loaded_nodes::<HAS_TYPES>(ast, nodes, jsdoc_cache);
                for (n, doc) in before {
                    let expected =
                        JSDocSerializer::convert_jsdoc_info_for_optimizations(ast, doc.as_deref());
                    assert_opt_jsdoc_eq(
                        n.get_jsdoc_info_ref(ast).map(Arc::as_ref),
                        expected.as_deref(),
                        "untyped JSDoc of a loaded script",
                        n,
                    );
                }
            }
        }

        let plan = UntypedScanPlan::build(ast, externs_and_js_root, js_root, false);
        let user_chars = crate::parallel_parse::root_source_chars(ast, js_root);
        let threads = crate::parallel_parse::parallel_thread_count_for_chars(
            plan.unit_ranges.len(),
            2,
            user_chars.max(PARALLEL_REMOVE_TYPES_MIN_USER_CHARS),
            100_000,
            8,
        )
        .max(2);
        let parallel_hits = plan.collect_parallel::<HAS_TYPES>(ast, threads);
        let mut serial_hits = Vec::new();
        collect_relevant_postorder::<HAS_TYPES>(ast, externs_and_js_root, &mut serial_hits);
        assert_eq!(
            parallel_hits, serial_hits,
            "CLOSURE_RS_FAST_TYPES_TO_COLORS=verify: untyped parallel hit list mismatch"
        );
        for hit in parallel_hits {
            let orig_jsdoc = hit.node.get_jsdoc_info(ast);
            Self::apply_untyped_hit(ast, hit, jsdoc_cache);
            let ref_jsdoc =
                JSDocSerializer::convert_jsdoc_info_for_optimizations(ast, orig_jsdoc.as_deref());
            assert_opt_jsdoc_eq(
                hit.node.get_jsdoc_info_ref(ast).map(Arc::as_ref),
                ref_jsdoc.as_deref(),
                "untyped JSDoc",
                hit.node,
            );
        }
        fn assert_clean(ast: &Ast, n: NodeId) {
            assert!(
                !n.has_jstype(ast),
                "CLOSURE_RS_FAST_TYPES_TO_COLORS=verify: leftover jstype on {n:?}"
            );
            assert!(
                !ast.node_has_any_prop(n, TYPE_DECL_MASK),
                "CLOSURE_RS_FAST_TYPES_TO_COLORS=verify: leftover type decl prop on {n:?}"
            );
            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                assert_clean(ast, c);
                child = c.get_next(ast);
            }
        }
        assert_clean(ast, externs_and_js_root);
    }

    fn traverse_untyped_with_cache<const HAS_TYPES: bool>(
        ast: &mut Ast,
        n: NodeId,
        jsdoc_cache: &mut LookupMap<u32, Arc<JSDocInfo>>,
    ) {
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            let next = c.get_next(ast);
            Self::traverse_untyped_with_cache::<HAS_TYPES>(ast, c, jsdoc_cache);
            child = next;
        }
        if HAS_TYPES && n.get_jstype(ast).is_some() {
            n.set_jstype(ast, None);
        }
        if ast.node_has_any_prop(n, UNTYPED_RELEVANT_MASK) {
            Self::convert_props(ast, n, jsdoc_cache);
        }
    }

    fn convert_props(ast: &mut Ast, n: NodeId, jsdoc_cache: &mut LookupMap<u32, Arc<JSDocInfo>>) {
        if ast.node_has_any_prop(n, TYPE_DECL_MASK) {
            n.clear_type_declaration_props(ast);
        }
        if ast.node_has_any_prop(n, 1 << Prop::JSDOC_INFO as u8) {
            Self::convert_jsdoc(ast, n, jsdoc_cache);
        }
    }

    /// `traverse_untyped_with_cache` with the nodes of loaded scripts converted by position.
    fn traverse_untyped<const HAS_TYPES: bool>(
        ast: &mut Ast,
        externs_and_js_root: NodeId,
        jsdoc_cache: &mut LookupMap<u32, Arc<JSDocInfo>>,
    ) {
        for root in externs_and_js_root.children(ast).collect::<Vec<_>>() {
            for script in root.children(ast).collect::<Vec<_>>() {
                let Some((nodes, mut added)) = loaded_script_nodes(ast, script) else {
                    Self::traverse_untyped_with_cache::<HAS_TYPES>(ast, script, jsdoc_cache);
                    continue;
                };
                Self::convert_loaded_nodes::<HAS_TYPES>(ast, nodes, jsdoc_cache);
                while let Some(statement) = added {
                    added = statement.get_next(ast);
                    Self::traverse_untyped_with_cache::<HAS_TYPES>(ast, statement, jsdoc_cache);
                }
            }
            Self::visit_node(ast, root, jsdoc_cache);
        }
        Self::visit_node(ast, externs_and_js_root, jsdoc_cache);
    }

    /// Rust-only (performance divergence): Java visits every node. This goes through the nodes in
    /// these slots (`loaded_script_nodes`) by position and gives those with the same tags one
    /// property list.
    fn convert_loaded_nodes<const HAS_TYPES: bool>(
        ast: &mut Ast,
        (start, end): (u32, u32),
        jsdoc_cache: &mut LookupMap<u32, Arc<JSDocInfo>>,
    ) {
        if HAS_TYPES {
            ast.replace_jstypes_in_range(start, end, |_, _| None);
        }
        ast.convert_props_in_range(
            (start, end),
            UNTYPED_RELEVANT_MASK,
            doc_conversion,
            |ast, n| Self::convert_props(ast, n, jsdoc_cache),
        );
    }

    fn traverse_with_cache(
        ast: &mut Ast,
        n: NodeId,
        jsdoc_cache: &mut LookupMap<u32, Arc<JSDocInfo>>,
    ) {
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            let next = c.get_next(ast);
            Self::traverse_with_cache(ast, c, jsdoc_cache);
            child = next;
        }
        Self::visit_node(ast, n, jsdoc_cache);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MemoMode {
    On,
    Off,
    Verify,
}

/// Rust-only: `CLOSURE_RS_COLOR_SLOT_MEMO` (`RemoveTypesAndApplyColors::slots`).
static COLOR_SLOT_MEMO: std::sync::LazyLock<MemoMode> =
    std::sync::LazyLock::new(
        || match std::env::var("CLOSURE_RS_COLOR_SLOT_MEMO").as_deref() {
            Ok("off") => MemoMode::Off,
            Ok("verify") => MemoMode::Verify,
            _ => MemoMode::On,
        },
    );

/// Rust-only (performance divergence): `CLOSURE_RS_DIRECT_COLOR_POOL=off|verify` controls direct
/// in-memory `JSType -> Color` lowering without intermediate `TypePool` protobuf serialization.
static DIRECT_COLOR_POOL: std::sync::LazyLock<MemoMode> =
    std::sync::LazyLock::new(
        || match std::env::var("CLOSURE_RS_DIRECT_COLOR_POOL").as_deref() {
            Ok("off") => MemoMode::Off,
            Ok("verify") => MemoMode::Verify,
            _ => MemoMode::On,
        },
    );

/// Rust-only (performance divergence): `CLOSURE_RS_ONE_COLOR_WALK=off|verify` controls
/// `ConvertTypesToColors::gather_and_convert`.
static ONE_COLOR_WALK: std::sync::LazyLock<MemoMode> =
    std::sync::LazyLock::new(
        || match std::env::var("CLOSURE_RS_ONE_COLOR_WALK").as_deref() {
            Ok("off") => MemoMode::Off,
            Ok("verify") => MemoMode::Verify,
            _ => MemoMode::On,
        },
    );

const SLOT_UNCACHED: u32 = u32::MAX;
const SLOT_NONE: u32 = u32::MAX - 1;

/// Rust-only (performance divergence): the slots of the nodes of a bundled script whose tree is the
/// one that was loaded, and its first statement added since. Besides the nodes of the tree, only
/// those of its JSDoc type expressions are in these slots: they have neither types nor properties
/// that a reader of the converted tree could reach, so all can be converted alike.
fn loaded_script_nodes(ast: &Ast, script: NodeId) -> Option<((u32, u32), Option<NodeId>)> {
    if !script.is_script(ast) {
        return None;
    }
    let (_, added) = ast.parsed_script_record::<BundledScript>(script, SnapshotUse::Syntax)?;
    Some((ast.parsed_script_range(script)?, added))
}

/// What `RemoveTypes::convert_jsdoc` makes of a JSDoc.
fn doc_conversion(doc: &JSDocInfo) -> DocConversion {
    match doc.optimization_tags_key() {
        OptimizationTagsKey::Empty => DocConversion::Drop,
        OptimizationTagsKey::TagsOnly(mask) => DocConversion::ByKey(mask),
        OptimizationTagsKey::HasPayload => DocConversion::Other,
    }
}

/// Rust-only (verification): the nodes of the subtree `n` with their JSDoc.
fn collect_docs(ast: &Ast, n: NodeId, into: &mut Vec<(NodeId, Option<Arc<JSDocInfo>>)>) {
    for child in n.children(ast) {
        collect_docs(ast, child, into);
    }
    into.push((n, n.get_jsdoc_info(ast)));
}

/// Rust-only (verification): what `RemoveTypesAndApplyColors` reads of a node.
struct NodeBeforeConversion {
    node: NodeId,
    jstype: Option<TypeId>,
    color: Option<Color>,
    jsdoc: Option<Arc<JSDocInfo>>,
    has_type_before_cast: bool,
    is_color_from_type_cast: bool,
    other_props: u64,
}

impl NodeBeforeConversion {
    fn of(ast: &Ast, n: NodeId) -> Self {
        Self {
            node: n,
            jstype: n.has_jstype(ast).then(|| n.get_jstype_required(ast)),
            color: n.has_color(ast).then(|| n.get_color(ast).unwrap()),
            jsdoc: n.get_jsdoc_info(ast),
            has_type_before_cast: n.get_jstype_before_cast(ast).is_some(),
            is_color_from_type_cast: n.is_color_from_type_cast(ast),
            other_props: ast.prop_state(n).0 & !UNTYPED_RELEVANT_MASK,
        }
    }
    fn collect(ast: &Ast, n: NodeId, into: &mut Vec<Self>) {
        for child in n.children(ast) {
            Self::collect(ast, child, into);
        }
        into.push(Self::of(ast, n));
    }
}

/// port: ConvertTypesToColors.RemoveTypesAndApplyColors
struct RemoveTypesAndApplyColors {
    // TypeId is an index in this compiler's type registry. Resolve the immutable shard
    // once per observed type, including colors shared by many nodes.
    colors: Vec<Option<Color>>,
    /// Rust-only (performance divergence): the node color slot of each type's color once a node
    /// got it (`Ast::color_slot_of`), so later nodes of the type skip finding the slot by the
    /// color's address. `CLOSURE_RS_COLOR_SLOT_MEMO=off` finds it every time, `=verify` finds it
    /// on a hit too and compares.
    slots: Vec<u32>,
    slot_memo_mode: MemoMode,
    jsdoc_cache: LookupMap<u32, Arc<JSDocInfo>>,
}

impl RemoveTypesAndApplyColors {
    fn new(shard: &ShardView, pointers: &IndexMap<TypeId, i32>) -> Self {
        let len = pointers
            .keys()
            .map(|id| id.0 as usize + 1)
            .max()
            .unwrap_or(0);
        let mut colors = vec![None; len];
        for (id, &pointer) in pointers {
            colors[id.0 as usize] = Some(shard.get_color(pointer));
        }
        Self::from_colors(colors)
    }

    fn from_colors(colors: Vec<Option<Color>>) -> Self {
        let slots = colors
            .iter()
            .map(|c| {
                if c.is_some() {
                    SLOT_UNCACHED
                } else {
                    SLOT_NONE
                }
            })
            .collect();
        Self {
            slots,
            colors,
            slot_memo_mode: *COLOR_SLOT_MEMO,
            jsdoc_cache: LookupMap::default(),
        }
    }

    #[inline]
    fn apply_color(&mut self, ast: &mut Ast, n: NodeId, old_type: TypeId) {
        let id = old_type.0 as usize;
        let Some(&slot) = self.slots.get(id) else {
            return;
        };
        if slot == SLOT_NONE {
            return;
        }
        if self.slot_memo_mode == MemoMode::On && slot != SLOT_UNCACHED {
            n.set_color_slot(ast, slot);
            return;
        }
        self.apply_color_slow(ast, n, id, slot);
    }

    #[cold]
    fn apply_color_slow(&mut self, ast: &mut Ast, n: NodeId, id: usize, slot: u32) {
        let Some(color) = self.colors[id].as_ref() else {
            return;
        };
        match (self.slot_memo_mode, slot) {
            (MemoMode::Off, _) => {
                n.set_color_ref(ast, Some(color));
            }
            (MemoMode::Verify, s) if s != SLOT_UNCACHED => {
                assert_eq!(
                    s,
                    ast.color_slot_of(color),
                    "CLOSURE_RS_COLOR_SLOT_MEMO=verify"
                );
                n.set_color_slot(ast, s);
            }
            _ => {
                let s = ast.color_slot_of(color);
                self.slots[id] = s;
                n.set_color_slot(ast, s);
            }
        }
    }

    #[inline]
    fn visit_fast(&mut self, ast: &mut Ast, n: NodeId) {
        if let Some(old_type) = n.get_jstype(ast) {
            n.set_jstype(ast, None);
            self.apply_color(ast, n, old_type);
        }
        self.convert_props(ast, n);
    }

    #[inline]
    fn convert_props(&mut self, ast: &mut Ast, n: NodeId) {
        if ast.node_has_any_prop(n, UNTYPED_RELEVANT_MASK) {
            let old_type_before_cast = ast.node_has_any_prop(n, 1 << Prop::TYPE_BEFORE_CAST as u8);
            if ast.node_has_any_prop(n, TYPE_DECL_MASK) {
                n.clear_type_declaration_props(ast);
            }
            if ast.node_has_any_prop(n, 1 << Prop::JSDOC_INFO as u8) {
                RemoveTypes::convert_jsdoc(ast, n, &mut self.jsdoc_cache);
            }
            if old_type_before_cast {
                // used by FunctionInjector and InlineVariables when inlining as a hint that a
                // node has a more specific color
                n.set_color_from_type_cast(ast);
            }
        }
    }

    // port: ConvertTypesToColors.RemoveTypesAndApplyColors#visit
    /// Rust-only (performance divergence): walk `n` directly in post-order without building a
    /// `NodeTraversal`.
    fn traverse(&mut self, ast: &mut Ast, n: NodeId) {
        match fast_types_to_colors_mode() {
            FastTypesToColorsMode::Off => self.traverse_reference(ast, n),
            FastTypesToColorsMode::On => self.traverse_fast(ast, n),
            FastTypesToColorsMode::Verify => self.traverse_verified(ast, n, None),
        }
    }

    fn traverse_fast(&mut self, ast: &mut Ast, n: NodeId) {
        let loaded = n
            .is_script(ast)
            .then(|| loaded_script_nodes(ast, n))
            .flatten();
        let mut child = match loaded {
            Some((nodes, added)) => {
                self.convert_loaded_nodes(ast, nodes);
                added
            }
            None => n.get_first_child(ast),
        };
        while let Some(c) = child {
            let next = c.get_next(ast);
            self.traverse_fast(ast, c);
            child = next;
        }
        if loaded.is_none() {
            self.visit_fast(ast, n);
        }
    }

    /// Rust-only (performance divergence): `visit_fast` for the nodes in these slots
    /// (`loaded_script_nodes`), by position.
    fn convert_loaded_nodes(&mut self, ast: &mut Ast, (start, end): (u32, u32)) {
        ast.replace_jstypes_in_range(start, end, |ast, old_type| {
            let id = old_type.0 as usize;
            let slot = self.slots.get_mut(id)?;
            if *slot == SLOT_NONE {
                return None;
            }
            if *slot == SLOT_UNCACHED || self.slot_memo_mode != MemoMode::On {
                let found = ast.color_slot_of(self.colors[id].as_ref().unwrap());
                assert!(*slot == SLOT_UNCACHED || *slot == found);
                *slot = found;
            }
            Some(*slot)
        });
        self.convert_loaded_props(ast, (start, end));
    }

    /// `convert_props` for the nodes in these slots (`loaded_script_nodes`).
    fn convert_loaded_props(&mut self, ast: &mut Ast, nodes: (u32, u32)) {
        ast.convert_props_in_range(nodes, UNTYPED_RELEVANT_MASK, doc_conversion, |ast, n| {
            self.convert_props(ast, n)
        });
    }

    fn traverse_verified(
        &mut self,
        ast: &mut Ast,
        n: NodeId,
        ref_lookup: Option<(&ShardView, &[i32])>,
    ) {
        if n.is_script(ast)
            && let Some((nodes, added)) = loaded_script_nodes(ast, n)
        {
            let mut before = Vec::new();
            let mut child = n.get_first_child(ast);
            while child != added {
                let c = child.unwrap();
                NodeBeforeConversion::collect(ast, c, &mut before);
                child = c.get_next(ast);
            }
            before.push(NodeBeforeConversion::of(ast, n));
            self.convert_loaded_nodes(ast, nodes);
            while let Some(c) = child {
                child = c.get_next(ast);
                self.traverse_verified(ast, c, ref_lookup);
            }
            for node in before {
                self.check_converted(ast, &node, ref_lookup);
            }
            return;
        }
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            let next = c.get_next(ast);
            self.traverse_verified(ast, c, ref_lookup);
            child = next;
        }
        let before = NodeBeforeConversion::of(ast, n);
        self.visit_fast(ast, n);
        self.check_converted(ast, &before, ref_lookup);
    }

    fn check_converted(
        &self,
        ast: &mut Ast,
        before: &NodeBeforeConversion,
        ref_lookup: Option<(&ShardView, &[i32])>,
    ) {
        let n = before.node;
        assert!(
            !n.has_jstype(ast),
            "CLOSURE_RS_FAST_TYPES_TO_COLORS=verify: jstype not cleared on {n:?}"
        );
        assert!(
            !ast.node_has_any_prop(n, TYPE_DECL_MASK),
            "CLOSURE_RS_FAST_TYPES_TO_COLORS=verify: type decl props not cleared on {n:?}"
        );
        let ref_jsdoc =
            JSDocSerializer::convert_jsdoc_info_for_optimizations(ast, before.jsdoc.as_deref());
        assert_opt_jsdoc_eq(
            n.get_jsdoc_info_ref(ast).map(Arc::as_ref),
            ref_jsdoc.as_deref(),
            "typed JSDoc",
            n,
        );
        let expected_color = before
            .jstype
            .and_then(|id| {
                let idx = id.0 as usize;
                if let Some((ref_shard, seen_pointers)) = ref_lookup {
                    seen_pointers
                        .get(idx)
                        .copied()
                        .filter(|&p| p >= 0)
                        .map(|p| ref_shard.get_color(p))
                } else {
                    self.colors.get(idx).and_then(Clone::clone)
                }
            })
            .or_else(|| before.color.clone());
        assert_eq!(
            n.get_color(ast),
            expected_color,
            "CLOSURE_RS_FAST_TYPES_TO_COLORS=verify: node color mismatch on {n:?}"
        );
        assert_eq!(
            n.is_color_from_type_cast(ast),
            before.is_color_from_type_cast || before.has_type_before_cast,
            "CLOSURE_RS_FAST_TYPES_TO_COLORS=verify: color_from_type_cast mismatch on {n:?}"
        );
        let mut unrelated = before.other_props;
        if before.has_type_before_cast {
            unrelated |= 1 << Prop::COLOR_FROM_CAST as u8;
        }
        assert_eq!(
            ast.prop_state(n).0 & !UNTYPED_RELEVANT_MASK,
            unrelated,
            "CLOSURE_RS_FAST_TYPES_TO_COLORS=verify: other properties changed on {n:?}"
        );
    }

    fn traverse_reference(&mut self, ast: &mut Ast, n: NodeId) {
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            let next = c.get_next(ast);
            self.traverse_reference(ast, c);
            child = next;
        }
        let old_type = n.get_jstype(ast);
        let old_type_before_cast = n.get_jstype_before_cast(ast);

        RemoveTypes::visit_node(ast, n, &mut self.jsdoc_cache);

        if let Some(old_type) = old_type {
            self.apply_color(ast, n, old_type);
        }

        if old_type_before_cast.is_some() {
            // used by FunctionInjector and InlineVariables when inlining as a hint that a node has
            // a more specific color
            n.set_color_from_type_cast(ast);
        }
    }
}

impl ConvertTypesToColors {
    /// Rust-only (performance divergence): Java walks the tree to gather its types and properties
    /// and again to give the nodes the colors of their types. A node's color is an index into a
    /// table here, so the first walk can already store the indices; the colors are put into the
    /// table when the types are known. Nothing reads the types of nodes in between. The properties
    /// of the nodes are converted after that, as in Java. Returns false, with nothing done, for a
    /// tree with parts that only one of the two walks visits.
    fn gather_and_convert(
        &self,
        compiler: &mut AbstractCompiler,
        externs_and_js_root: NodeId,
        color_pool_builder: &mut super::color_pool::Builder,
    ) -> bool {
        let mode = *ONE_COLOR_WALK;
        if mode == MemoMode::Off
            || fast_types_to_colors_mode() != FastTypesToColorsMode::On
            || *DIRECT_COLOR_POOL != MemoMode::On
            || compiler.any_node_has_prop(SHADOW_PROP_MASK)
        {
            return false;
        }
        let roots: Vec<NodeId> = externs_and_js_root.children(compiler).collect();
        let mut scripts = Vec::new();
        for &root in &roots {
            for script in root.children(compiler) {
                if !root.is_root(compiler)
                    || !script.is_script(compiler)
                    || NodeUtil::is_from_type_summary(compiler, script)
                {
                    return false;
                }
                scripts.push((script, loaded_script_nodes(compiler, script)));
            }
        }

        let expected = (mode == MemoMode::Verify).then(|| {
            let mut before = Vec::new();
            NodeBeforeConversion::collect(compiler, externs_and_js_root, &mut before);
            (
                before,
                gathered_for_verification(compiler, externs_and_js_root),
            )
        });

        let type_count = compiler.get_type_registry().type_count();
        let ast = &mut compiler.ast;

        // Rust-only (performance divergence): if the extern scripts contain the exact 128
        // unchanged bundled externs (with syntax+names+jsdoc intact), skip pushing their ~26,500
        // property tokens during `replace_jstypes_in_postorder` and load the precomputed ~8,491
        // unique property names directly from `typed_externs.bin` instead.
        let precomputed_extern_props =
            crate::typed_scope_creator::extern_ast_props().and_then(|ext_props| {
                let recorded = ext_props.layout;
                let expected_len = recorded.names.len();
                let first_loaded = scripts.iter().position(|(_, l)| l.is_some())?;
                if first_loaded + expected_len > scripts.len() {
                    return None;
                }
                let mut starts = Vec::with_capacity(expected_len);
                for i in 0..expected_len {
                    let (script, loaded) = scripts[first_loaded + i];
                    let ((start, end), _) = loaded?;
                    if end - start != recorded.range_lens[i] {
                        return None;
                    }
                    ast.parsed_script_record::<BundledScript>(
                        script,
                        SnapshotUse::SyntaxNamesAndJsDoc,
                    )?;
                    if script.get_source_file_name(ast).as_deref() != Some(&*recorded.names[i]) {
                        return None;
                    }
                    starts.push(start);
                }
                Some((ext_props, first_loaded..first_loaded + expected_len, starts))
            });

        let mut pending = ast.pending_colors(type_count);
        for (idx, &(script, loaded)) in scripts.iter().enumerate() {
            let nodes = loaded.map_or(0..0, |((start, end), _)| start..end);
            let skip_loaded_props = precomputed_extern_props
                .as_ref()
                .is_some_and(|(_, range, _)| range.contains(&idx));
            if skip_loaded_props {
                static EMPTY_TOKENS: TokenSet = TokenSet::of(&[]);
                ast.replace_jstypes_in_postorder(
                    script,
                    &EMPTY_TOKENS,
                    UNTYPED_RELEVANT_MASK,
                    nodes,
                    &mut pending,
                );
                if let Some((_, mut added)) = loaded {
                    let mut stack = Vec::new();
                    while let Some(st) = added {
                        stack.push(st);
                        while let Some(n) = stack.pop() {
                            if PROPERTY_TOKENS.contains(n.get_token(ast)) {
                                pending.found.push(n);
                            }
                            let mut child = n.get_last_child(ast);
                            while let Some(c) = child {
                                stack.push(c);
                                child = c.get_previous(ast);
                            }
                        }
                        added = st.get_next(ast);
                    }
                }
            } else {
                ast.replace_jstypes_in_postorder(
                    script,
                    &PROPERTY_TOKENS,
                    UNTYPED_RELEVANT_MASK,
                    nodes,
                    &mut pending,
                );
            }
        }
        let extra_cap = (pending.found.len() / 3).clamp(256, 8192);
        let mut properties = LookupSet::with_capacity(if precomputed_extern_props.is_some() {
            9000 + extra_cap
        } else {
            (ast.node_count() as usize / 16).clamp(256, 8192)
        });
        if let Some((ext_props, _, starts)) = &precomputed_extern_props {
            ext_props.collect_into(ast, starts, &mut properties);
        }
        for &n in &pending.found {
            collect_property(&mut properties, ast, n);
        }
        if let Some((_, (types, names))) = &expected {
            assert_eq!(&pending.types, types, "CLOSURE_RS_ONE_COLOR_WALK=verify");
            let mut extern_ok = true;
            if let Some((ext_props, _, starts)) = &precomputed_extern_props {
                ext_props.for_each_name(ast, starts, |name| {
                    extern_ok &= names.contains(name) && properties.contains(name);
                });
            }
            let is_same = extern_ok
                && names.len() == properties.len()
                && pending.found.iter().all(|n| {
                    let name = n.get_string_ref(ast);
                    names.contains(name) == properties.contains(name)
                });
            assert!(is_same, "CLOSURE_RS_ONE_COLOR_WALK=verify: properties");
        }

        let (color_pool, colors) = SerializeTypesToPointers::lower_gathered(
            compiler,
            &pending.types,
            properties,
            self.serialization_options.clone(),
            color_pool_builder,
        );
        let ast = &mut compiler.ast;
        ast.set_pending_colors(&pending, colors.iter());
        // Rust-only (performance divergence): all script nodes already received their color slots
        // via `set_pending_colors`; skip allocating `colors_by_type_id` and `slots` when neither
        // verification nor any `ROOT` node needs them.
        let need_colors_table = expected.is_some()
            || externs_and_js_root.get_jstype(ast).is_some()
            || roots.iter().any(|&r| r.get_jstype(ast).is_some());
        let mut callback = if need_colors_table {
            let len = pending.types.iter().map(|t| t.0 as usize + 1).max();
            let mut colors_by_type_id = vec![None; len.unwrap_or(0)];
            for (t, color) in pending.types.iter().zip(colors) {
                colors_by_type_id[t.0 as usize] = Some(color);
            }
            RemoveTypesAndApplyColors::from_colors(colors_by_type_id)
        } else {
            drop(colors);
            RemoveTypesAndApplyColors::from_colors(Vec::new())
        };
        for (_, loaded) in scripts {
            if let Some((nodes, _)) = loaded {
                callback.convert_loaded_props(ast, nodes);
            }
        }
        for &n in &pending.with_props {
            callback.convert_props(ast, n);
        }
        for root in roots {
            callback.visit_fast(ast, root);
        }
        callback.visit_fast(ast, externs_and_js_root);
        if let Some((before, _)) = expected {
            for node in before {
                callback.check_converted(ast, &node, None);
            }
        }

        compiler.clear_js_type_registry();
        compiler.set_color_registry(Arc::clone(color_pool.get_registry()));
        true
    }
}

impl CompilerPass for ConvertTypesToColors {
    // port: ConvertTypesToColors#process
    fn process(&mut self, compiler: &mut AbstractCompiler, _externs: NodeId, root: NodeId) {
        if compiler
            .get_life_cycle_stage()
            .has_color_and_simplified_jsdoc()
        {
            // Pass is a no-op if we already have optimization colors or have finished the checks
            // phase
            return;
        }
        // NOTE(lharker): this pass could probably safely run after normalization, except that the
        // LifeCycleStage enum assumes that normalization implies "colors + simplified JSDoc"
        check_state!(
            !compiler.get_life_cycle_stage().is_normalized(),
            "Not expected to run after normalization"
        );

        let externs_and_js_root = root.get_parent(compiler).unwrap();

        if !compiler.has_type_checking_run() {
            RemoveTypes::traverse(compiler, externs_and_js_root, root);
            compiler.clear_js_type_registry();
            compiler.init_runtime_library_typed_asts(None);
            return;
        }

        let direct_mode = *DIRECT_COLOR_POOL;
        let fast_mode = fast_types_to_colors_mode();
        if direct_mode != MemoMode::Off && !compiler.is_debug_logging_enabled() {
            let mut color_pool_builder = ColorPool::builder();
            compiler.init_runtime_library_typed_asts(Some(&mut color_pool_builder));

            if self.gather_and_convert(compiler, externs_and_js_root, &mut color_pool_builder) {
                return;
            }

            if direct_mode == MemoMode::Verify || fast_mode == FastTypesToColorsMode::Verify {
                let mut ref_builder = color_pool_builder.clone_registered_shards_for_verify();
                let (direct_pool, direct_colors, (type_pool, color_ids, strings, seen_pointers)) =
                    SerializeTypesToPointers::gather_and_lower_direct_with_verify(
                        compiler,
                        externs_and_js_root,
                        root,
                        self.serialization_options.clone(),
                        &mut color_pool_builder,
                    );
                let ref_shard = ref_builder.add_optimization_shard(type_pool, color_ids, strings);
                let ref_pool = ref_builder.build();
                verify_direct_matches_reference(
                    &direct_pool,
                    &direct_colors,
                    &ref_pool,
                    &ref_shard,
                    &seen_pointers,
                );

                let mut callback = RemoveTypesAndApplyColors::from_colors(direct_colors);
                if fast_mode == FastTypesToColorsMode::Verify {
                    callback.traverse_verified(
                        compiler,
                        externs_and_js_root,
                        Some((&ref_shard, &seen_pointers)),
                    );
                } else {
                    callback.traverse(compiler, externs_and_js_root);
                }

                compiler.clear_js_type_registry();
                compiler.set_color_registry(Arc::clone(direct_pool.get_registry()));
                return;
            }

            let (color_pool, colors) = SerializeTypesToPointers::gather_and_lower_direct(
                compiler,
                externs_and_js_root,
                root,
                self.serialization_options.clone(),
                &mut color_pool_builder,
            );
            let mut callback = RemoveTypesAndApplyColors::from_colors(colors);
            callback.traverse(compiler, externs_and_js_root);

            compiler.clear_js_type_registry();
            compiler.set_color_registry(Arc::clone(color_pool.get_registry()));
            return;
        }

        let string_pool_builder = Rc::new(RefCell::new(StringPool::builder()));
        let mut serialize_jstypes = SerializeTypesToPointers::create(
            compiler,
            &string_pool_builder,
            self.serialization_options.clone(),
        );
        serialize_jstypes.gather_types_on_ast(compiler, externs_and_js_root);

        let (type_pool, color_ids, pointers) = serialize_jstypes.into_optimization_shard();
        let strings = Rc::into_inner(string_pool_builder)
            .expect("the completed serializer released the string pool")
            .into_inner()
            .into_interned_strings();

        let mut color_pool_builder = ColorPool::builder();
        compiler.init_runtime_library_typed_asts(Some(&mut color_pool_builder));

        let shard = color_pool_builder.add_optimization_shard(type_pool, color_ids, strings);
        let color_pool = color_pool_builder.build();
        let mut callback = RemoveTypesAndApplyColors::new(&shard, &pointers);
        callback.traverse(compiler, externs_and_js_root);

        compiler.clear_js_type_registry();
        compiler.set_color_registry(Arc::clone(color_pool.get_registry()));
    }
}

/// Rust-only (verification): compares two optimization-converted `JSDocInfo` values by
/// serializing both through `JSDocSerializer::serialize_jsdoc` and comparing wire bytes + strings.
fn assert_opt_jsdoc_eq(
    actual: Option<&JSDocInfo>,
    expected: Option<&JSDocInfo>,
    ctx: &str,
    node: NodeId,
) {
    use super::protobuf::Message;
    let encode = |doc: Option<&JSDocInfo>| {
        let mut pool = StringPool::builder();
        let bytes = JSDocSerializer::serialize_jsdoc(doc, &mut pool).map(|p| p.to_byte_array());
        let strings: Vec<_> = pool.pool().keys().cloned().collect();
        (bytes, strings)
    };
    assert_eq!(
        actual.is_some(),
        expected.is_some(),
        "CLOSURE_RS_FAST_TYPES_TO_COLORS=verify: {ctx} presence mismatch on {node:?}"
    );
    if actual.is_some() {
        assert_eq!(
            encode(actual),
            encode(expected),
            "CLOSURE_RS_FAST_TYPES_TO_COLORS=verify: {ctx} content mismatch on {node:?}"
        );
    }
}

/// Rust-only: asserts exact equivalence (including `IndexMap`/`IndexSet` element order) between
/// direct single-shard lowering and the reference `TypePool` protobuf round-trip.
fn verify_direct_matches_reference(
    direct_pool: &ColorPool,
    direct_colors: &[Option<Color>],
    ref_pool: &ColorPool,
    ref_shard: &ShardView,
    seen_pointers: &[i32],
) {
    let assert_color_exact = |a: &Color, b: &Color, ctx: &str| {
        assert_eq!(
            a, b,
            "CLOSURE_RS_DIRECT_COLOR_POOL=verify: Color eq mismatch ({ctx})"
        );
        assert_eq!(
            a.get_own_properties().iter().collect::<Vec<_>>(),
            b.get_own_properties().iter().collect::<Vec<_>>(),
            "CLOSURE_RS_DIRECT_COLOR_POOL=verify: own_properties order mismatch ({ctx})"
        );
        assert_eq!(
            a.get_prototypes().iter().collect::<Vec<_>>(),
            b.get_prototypes().iter().collect::<Vec<_>>(),
            "CLOSURE_RS_DIRECT_COLOR_POOL=verify: prototypes order mismatch ({ctx})"
        );
        assert_eq!(
            a.get_instance_colors().iter().collect::<Vec<_>>(),
            b.get_instance_colors().iter().collect::<Vec<_>>(),
            "CLOSURE_RS_DIRECT_COLOR_POOL=verify: instance_colors order mismatch ({ctx})"
        );
        assert_eq!(
            a.get_union_elements().iter().collect::<Vec<_>>(),
            b.get_union_elements().iter().collect::<Vec<_>>(),
            "CLOSURE_RS_DIRECT_COLOR_POOL=verify: union_elements order mismatch ({ctx})"
        );
    };

    let (d_native, d_graph) = direct_pool.get_registry().replay_fields();
    let (r_native, r_graph) = ref_pool.get_registry().replay_fields();
    assert_eq!(
        d_native.keys().collect::<Vec<_>>(),
        r_native.keys().collect::<Vec<_>>(),
        "CLOSURE_RS_DIRECT_COLOR_POOL=verify: native_colors key order mismatch"
    );
    for (id, dc) in d_native {
        assert_color_exact(dc, &r_native[id], "native_color");
    }
    assert_eq!(
        d_graph.len(),
        r_graph.len(),
        "CLOSURE_RS_DIRECT_COLOR_POOL=verify: disambiguation graph len mismatch"
    );
    for ((dk, dv), (rk, rv)) in d_graph.iter().zip(r_graph.iter()) {
        assert_color_exact(dk, rk, "disambiguation_graph key");
        assert_eq!(
            dv, rv,
            "CLOSURE_RS_DIRECT_COLOR_POOL=verify: disambiguation_graph value order mismatch"
        );
    }
    assert_eq!(
        direct_pool
            .get_registry()
            .get_mismatch_locations_for_debugging(),
        ref_pool
            .get_registry()
            .get_mismatch_locations_for_debugging(),
        "CLOSURE_RS_DIRECT_COLOR_POOL=verify: mismatch_locations mismatch"
    );
    for (idx, &ptr) in seen_pointers.iter().enumerate() {
        if ptr < 0 {
            continue;
        }
        let rc = ref_shard.get_color(ptr);
        let dc = direct_colors
            .get(idx)
            .and_then(Option::as_ref)
            .expect("CLOSURE_RS_DIRECT_COLOR_POOL=verify: missing direct color for TypeId");
        assert_color_exact(dc, &rc, "ast TypeId");
    }
    for rt_id in direct_pool.lazy_runtime_color_ids() {
        let dc = direct_pool
            .get_color(rt_id)
            .expect("CLOSURE_RS_DIRECT_COLOR_POOL=verify: missing lazy runtime color");
        let rc = ref_pool
            .get_color(rt_id)
            .expect("CLOSURE_RS_DIRECT_COLOR_POOL=verify: missing ref runtime color");
        assert_color_exact(&dc, &rc, "lazy runtime color");
    }
}
