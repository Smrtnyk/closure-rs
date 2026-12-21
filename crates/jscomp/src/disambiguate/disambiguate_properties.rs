/*
 * Copyright 2019 The Closure Compiler Authors.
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
 * Copyright (C) 2008 Google Inc.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 * http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 9e36fe5:
//   src/com/google/javascript/jscomp/disambiguate/DisambiguateProperties.java.
// Ported from Gson 2.9.1 (https://github.com/google/gson): com/google/gson/Gson.java.

//! Port of `disambiguate/DisambiguateProperties.java`.

use super::{
    cluster_propagator::{ClusterPropagator, RenamePropagation},
    color_find_property_references::{
        ColorFindPropertyReferences, CompactExternCollector, JsPropStatus,
    },
    color_graph_builder::{ColorGraph, ColorGraphBuilder, EdgeReason},
    color_graph_node::{
        ColorGraphNodeId, DisambiguateArena, PropAssociation, PropertyClusteringId,
    },
    color_graph_node_factory::ColorGraphNodeFactory,
    invalidation::Invalidation,
    property_clustering::PropertyClustering,
    use_site_renamer::{RenameUsesResult, UseSiteRenamer},
};
use crate::{
    AbstractCompiler,
    colors::{Color, ColorId, color_registry::ColorRegistry, standard_colors},
    compiler_pass::CompilerPass,
    diagnostic::{log_file::StreamedJsonProducer, logs_gson::LogsGsonObject},
    diagnostic_type::DiagnosticType,
    gather_getter_and_setter_properties::GatherGetterAndSetterProperties,
    graph::{
        adjacency_graph::AdjacencyGraph,
        di_graph::{DiGraph, DiGraphEdge, DiGraphNode},
        fixed_point_graph_traversal::FixedPointGraphTraversal,
        graph::GraphEdge,
        graph_node::GraphNode,
        lowest_common_ancestor_finder::LowestCommonAncestorFinder,
        union_find::UnionFind,
    },
    js_error::JSError,
    node_util::NodeUtil,
    source_file::bundled_script::BundledScript,
};
use closure_rhino::check_state;
use closure_rhino::fast_hash::{IndexMap, IndexSet, LookupSet};
use closure_rhino::{
    check_argument,
    js_string::JsString,
    node::{NodeId, SnapshotUse},
    token::Token,
};
use closure_sourcemap::gson::stream::json_writer::JsonWriter;
use std::{
    cmp::Ordering,
    collections::VecDeque,
    sync::{Arc, LazyLock},
};

/// Rust-only (performance divergence): `CLOSURE_RS_FAST_DISAMBIGUATE=off` disables pre-graph
/// AST invalidation, targeted `ColorGraph` construction, and no-op `GatherGetterAndSetterProperties`
/// skipping; `=verify` runs both fast and full paths in `compact` mode and panics on any mismatch
/// in rename maps or `AccessorSummary`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FastDisambiguateMode {
    Off,
    On,
    Verify,
}

static FAST_DISAMBIGUATE_MODE: LazyLock<FastDisambiguateMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_FAST_DISAMBIGUATE").as_deref() {
            Ok("off") => FastDisambiguateMode::Off,
            Ok("verify") => FastDisambiguateMode::Verify,
            _ => FastDisambiguateMode::On,
        },
    );

// port: DisambiguateProperties#PROPERTY_INVALIDATION
pub static PROPERTY_INVALIDATION: DiagnosticType = DiagnosticType::error(
    "JSC_DISAMBIGUATE2_PROPERTY_INVALIDATION",
    "Property ''{0}'' was required to be disambiguated but was invalidated.{1}",
);

/// Assembles the various parts of the diambiguator to execute them as a compiler pass.
pub struct DisambiguateProperties {
    properties_that_must_disambiguate: IndexSet<JsString>,
    registry: Arc<ColorRegistry>,
    may_have_property_seen_set: Vec<ColorId>,
}

impl DisambiguateProperties {
    // port: DisambiguateProperties#DisambiguateProperties
    pub fn new(
        compiler: &AbstractCompiler,
        properties_that_must_disambiguate: IndexSet<JsString>,
    ) -> Self {
        Self {
            properties_that_must_disambiguate,
            registry: Arc::clone(compiler.get_color_registry()),
            may_have_property_seen_set: Vec::new(),
        }
    }
}

impl CompilerPass for DisambiguateProperties {
    // port: DisambiguateProperties#process
    fn process(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, root: NodeId) {
        check_state!(compiler.get_life_cycle_stage().is_normalized());
        check_argument!(externs.get_parent(compiler) == root.get_parent(compiler));

        let compact = !compiler.is_debug_logging_enabled()
            && !compiler.has_performance_tracker()
            && self.properties_that_must_disambiguate.is_empty();
        let mode = *FAST_DISAMBIGUATE_MODE;

        if compact && mode != FastDisambiguateMode::Off {
            if mode == FastDisambiguateMode::Verify {
                let (fast_renames, would_skip_accessors) =
                    self.run_fast_compact(compiler, externs, root, true);
                let before_accessor = compiler.get_accessor_summary().cloned();
                let full_renames = self.run_full_process(compiler, externs, root, compact, true);
                let mut fast_sorted = fast_renames;
                let mut full_sorted = full_renames;
                fast_sorted.sort_by_key(|(n, _)| n.arena_index());
                full_sorted.sort_by_key(|(n, _)| n.arena_index());
                assert_eq!(
                    fast_sorted,
                    full_sorted,
                    "CLOSURE_RS_FAST_DISAMBIGUATE=verify: rename mismatch (fast={}, full={})",
                    fast_sorted.len(),
                    full_sorted.len()
                );
                if would_skip_accessors {
                    assert_eq!(
                        before_accessor.as_deref(),
                        compiler.get_accessor_summary().map(Arc::as_ref),
                        "CLOSURE_RS_FAST_DISAMBIGUATE=verify: AccessorSummary changed when fast path would skip update"
                    );
                }
                return;
            }
            let _ = self.run_fast_compact(compiler, externs, root, false);
            return;
        }

        self.run_full_process(compiler, externs, root, compact, false);
    }
}

impl DisambiguateProperties {
    /// Returns `true` only when skipping `GatherGetterAndSetterProperties::update` is guaranteed
    /// to preserve an identical `AccessorSummary`:
    /// - renaming cannot synthesize an `Object.{defineProperty,defineProperties,create}` call
    ///   (`can_synthesize_accessor_call == false`, always true for `DisambiguateProperties` since
    ///   its renamed properties always contain `$`),
    /// - the live JS AST contains zero `GETTER_DEF` / `SETTER_DEF` / `Object.{defineProperty,
    ///   defineProperties,create}` nodes, and
    /// - the existing `AccessorSummary` is already empty (meaning earlier passes such as
    ///   `removeUnusedCode` could not have deleted any previously-recorded accessor and externs
    ///   also had no accessors).
    pub(super) fn can_skip_accessor_update(
        compiler: &AbstractCompiler,
        can_synthesize_accessor_call: bool,
        js_has_potential_accessor: bool,
    ) -> bool {
        let assume_always =
            crate::accessor_summary::AccessorSummary::create_assuming_always_getter_and_setter();
        if !compiler
            .get_options()
            .get_assume_properties_are_statically_analyzable()
        {
            return compiler
                .get_accessor_summary()
                .is_some_and(|s| **s == assume_always);
        }
        !can_synthesize_accessor_call
            && !js_has_potential_accessor
            && compiler
                .get_accessor_summary()
                .is_some_and(|s| s.get_accessors().is_empty() && **s != assume_always)
    }

    fn maybe_update_accessors(
        compiler: &mut AbstractCompiler,
        externs: NodeId,
        root: NodeId,
        can_synthesize_accessor_call: bool,
        js_has_potential_accessor: bool,
        allow_skip: bool,
    ) {
        if !allow_skip
            || !Self::can_skip_accessor_update(
                compiler,
                can_synthesize_accessor_call,
                js_has_potential_accessor,
            )
        {
            GatherGetterAndSetterProperties::update(compiler, externs, root);
        }
    }

    fn run_full_process(
        &mut self,
        compiler: &mut AbstractCompiler,
        externs: NodeId,
        root: NodeId,
        compact: bool,
        record_renames: bool,
    ) -> Vec<(NodeId, JsString)> {
        let mut arena = DisambiguateArena::new();
        let mut flattener =
            ColorGraphNodeFactory::create_factory(&mut arena, Arc::clone(&self.registry));
        // Java constructs `findRefs` here. Its constructor has no effects, and in Rust it borrows
        // the factory and the arena until the traversal ends, so it is created right before it.
        let mut graph_builder = ColorGraphBuilder::new(
            &mut flattener,
            &mut arena,
            |_graph| LowestCommonAncestorFinder::new(),
            Arc::clone(&self.registry),
        );
        let mut propagator = ClusterPropagator::new();

        let mut prop_index = {
            let mut find_refs = ColorFindPropertyReferences::new(
                &mut flattener,
                &mut arena,
                Box::new(|compiler: &AbstractCompiler, n: NodeId| {
                    compiler
                        .get_coding_convention()
                        .is_property_rename_function(compiler, n)
                }),
            );
            if compact {
                find_refs.defer_extern_only_renames();
            }
            // Rust-only (performance divergence): the property names of the externs and half as
            // many more, about how many names the traversal finds (the externs have most of
            // them).
            let extern_names = compiler
                .get_extern_property_set_js()
                .map_or(0, |names| names.len());
            find_refs.reserve_property_names(extern_names + extern_names / 2);
            let externs_parent = externs.get_parent(compiler).unwrap();
            find_refs.traverse_ast(compiler, externs_parent);
            find_refs.get_property_index()
        };

        Self::invalidate_well_known_properties(&mut arena, &mut prop_index);
        self.log_for_diagnostics_streamed(
            compiler,
            "prop_refs",
            // use a StreamedJsonProducer instead of building up the entire json string at once to
            // prevent OOMs for very large projects.
            &PropRefsStreamedJsonProducer {
                compiler,
                arena: &arena,
                prop_index: &prop_index,
            },
        );

        let has_non_extern_prop = !compact
            || prop_index
                .values()
                .any(|&p| !p.is_extern_only(&arena) && !p.is_invalidated(&arena));
        if has_non_extern_prop {
            let all_known_types = flattener.all_known_types_vec();
            graph_builder.add_all(&mut flattener, &mut arena, all_known_types);
            let mut graph = graph_builder.build(&mut flattener, &mut arena);

            // Model legacy behavior from the old (pre-January 2021) disambiguator.
            // TODO(b/177695515): delete this section.
            let mut own_scratch = Vec::new();
            for color_graph_node in flattener.all_known_types_vec() {
                if graph.get_out_edges(&color_graph_node).is_empty() {
                    // Skipping leaf types improves code size, especially as "namespace" types are all
                    // leaf types and will often have their declared properties collapsed into
                    // variables.
                    continue;
                }
                if color_graph_node.get_color(&arena).is_union() {
                    // Only need this step for SINGLE ColorGraphNodes because
                    // and we will add properties of each alternate elsewhere in this loop.
                    continue;
                }
                Self::register_own_declared_properties(
                    &mut arena,
                    color_graph_node,
                    &prop_index,
                    &mut own_scratch,
                );
            }

            self.log_for_diagnostics(compiler, "graph", &mut || {
                let mut nodes = graph
                    .get_nodes()
                    .into_iter()
                    .map(|n| TypeNodeJson::new(&graph, &arena, n))
                    .collect::<Vec<_>>();
                nodes.sort_by_key(|x| x.index);
                Some(Box::new(nodes))
            });

            self.invalidate_based_on_type(&flattener, &mut arena);
            if compact {
                let (mut rename_propagation, active_entries) =
                    RenamePropagation::new_for_graph(&mut arena, &graph);
                if !active_entries.is_empty() {
                    FixedPointGraphTraversal::new_traversal(
                        |_graph: &mut ColorGraph,
                         src: ColorGraphNodeId,
                         _e: EdgeReason,
                         dest: ColorGraphNodeId| {
                            rename_propagation.traverse_edge(&mut arena, src, dest)
                        },
                    )
                    .compute_fixed_point_from_set(&mut graph, active_entries);
                }
            } else {
                FixedPointGraphTraversal::new_traversal(
                    |_graph: &mut ColorGraph,
                     src: ColorGraphNodeId,
                     e: EdgeReason,
                     dest: ColorGraphNodeId| {
                        propagator.traverse_edge(&mut arena, src, Some(e), dest)
                    },
                )
                .compute_fixed_point(&mut graph);
            }
        }

        let mut recorded = Vec::new();
        if record_renames {
            for prop in prop_index.values().copied() {
                if prop.is_extern_only(&arena) {
                    continue;
                }
                UseSiteRenamer::<AbstractCompiler>::plan_renames(
                    compiler,
                    &mut arena,
                    prop,
                    &mut recorded,
                );
            }
        }

        let mut mutated_any = false;
        let mut tracker_summary_generator = TrackerSummaryGenerator::default();
        let renaming_index_opt = {
            let mut renamer: UseSiteRenamer<'_, AbstractCompiler> = UseSiteRenamer::new(Box::new(
                /* mutationCb= */
                |compiler: &mut AbstractCompiler, n: NodeId| {
                    mutated_any = true;
                    compiler.report_change_to_enclosing_scope(n)
                },
            ));
            for prop in prop_index.values().copied() {
                if prop.is_extern_only(&arena) {
                    continue;
                }
                let rename_uses_result = renamer.rename_uses(compiler, &mut arena, prop);
                tracker_summary_generator.add_rename_uses_result(rename_uses_result);
                if prop.is_invalidated(&arena)
                    && self
                        .properties_that_must_disambiguate
                        .contains(prop.get_name(&arena))
                {
                    compiler.report(self.create_invalidation_error(&arena, prop));
                }
            }
            if compiler.is_debug_logging_enabled() {
                Some(renamer.get_renaming_index())
            } else {
                None
            }
        };
        compiler.report_disambiguate_properties_summary(|| {
            tracker_summary_generator.build_summary_string()
        });

        if let Some(renaming_index) = renaming_index_opt {
            self.log_for_diagnostics(compiler, "renaming_index", &mut || {
                Some(Box::new(Self::build_renaming_index_from_map(
                    &arena,
                    &prop_index,
                    &renaming_index,
                )))
            });
        }
        let registry = Arc::clone(&self.registry);
        self.log_for_diagnostics(compiler, "mismatches", &mut || {
            Some(Box::new(mismatch_locations_inverse(&registry)))
        });

        let allow_skip = !record_renames && *FAST_DISAMBIGUATE_MODE == FastDisambiguateMode::On;
        Self::maybe_update_accessors(compiler, externs, root, mutated_any, true, allow_skip);
        recorded
    }

    /// Rust-only (performance divergence): checks whether any property name in `cand_names` can
    /// appear in `externs` (using build-time `BundledScript::properties` for unchanged clean
    /// bundled extern scripts and walking only suffixes / non-bundled externs).
    fn externs_may_contain_any_candidate(
        compiler: &AbstractCompiler,
        externs: NodeId,
        cand_names: &LookupSet<&JsString>,
        cand_utf8: &LookupSet<String>,
        all_candidates_utf8: bool,
        is_property_reflector: &dyn Fn(&AbstractCompiler, NodeId) -> bool,
    ) -> bool {
        fn subtree_contains_any(
            compiler: &AbstractCompiler,
            n: NodeId,
            cand_names: &LookupSet<&JsString>,
            is_property_reflector: &dyn Fn(&AbstractCompiler, NodeId) -> bool,
        ) -> bool {
            let mut child = n.get_first_child(compiler);
            while let Some(c) = child {
                if subtree_contains_any(compiler, c, cand_names, is_property_reflector) {
                    return true;
                }
                child = c.get_next(compiler);
            }
            match n.get_token(compiler) {
                Token::GETPROP | Token::OPTCHAIN_GETPROP => {
                    !n.is_private_identifier(compiler)
                        && cand_names.contains(&n.get_string_ref(compiler))
                }
                Token::OBJECTLIT | Token::OBJECT_PATTERN => {
                    let mut c = n.get_first_child(compiler);
                    while let Some(k) = c {
                        if matches!(
                            k.get_token(compiler),
                            Token::STRING_KEY
                                | Token::MEMBER_FUNCTION_DEF
                                | Token::MEMBER_FIELD_DEF
                                | Token::GETTER_DEF
                                | Token::SETTER_DEF
                        ) && !k.is_quoted_string_key(compiler)
                            && !k.is_private_identifier(compiler)
                            && cand_names.contains(&k.get_string_ref(compiler))
                        {
                            return true;
                        }
                        c = k.get_next(compiler);
                    }
                    false
                }
                Token::CLASS => {
                    let class_members = NodeUtil::get_class_members(compiler, n);
                    let mut c = class_members.get_first_child(compiler);
                    while let Some(k) = c {
                        if matches!(
                            k.get_token(compiler),
                            Token::STRING_KEY
                                | Token::MEMBER_FUNCTION_DEF
                                | Token::MEMBER_FIELD_DEF
                                | Token::GETTER_DEF
                                | Token::SETTER_DEF
                        ) && !k.is_quoted_string_key(compiler)
                            && !k.is_private_identifier(compiler)
                            && cand_names.contains(&k.get_string_ref(compiler))
                        {
                            return true;
                        }
                        c = k.get_next(compiler);
                    }
                    false
                }
                Token::CALL => {
                    let target = n.get_first_child(compiler).unwrap();
                    if !target.is_qualified_name(compiler) {
                        return false;
                    }
                    if is_property_reflector(compiler, target) {
                        return n
                            .get_second_child(compiler)
                            .filter(|name| name.is_string_lit(compiler))
                            .is_some_and(|name| {
                                !name.is_private_identifier(compiler)
                                    && cand_names.contains(&name.get_string_ref(compiler))
                            });
                    }
                    false
                }
                _ => false,
            }
        }

        let mut script = externs.get_first_child(compiler);
        while let Some(s) = script {
            if all_candidates_utf8
                && s.is_script(compiler)
                && let Some((facts, suffix)) = compiler
                    .ast
                    .parsed_script_record::<BundledScript>(s, SnapshotUse::Syntax)
                && facts.normalize_clean
                && !facts.may_have_calls
            {
                if facts.properties.iter().any(|&p| cand_utf8.contains(p)) {
                    return true;
                }
                let mut cur = suffix;
                while let Some(stmt) = cur {
                    if subtree_contains_any(compiler, stmt, cand_names, is_property_reflector) {
                        return true;
                    }
                    cur = stmt.get_next(compiler);
                }
            } else if subtree_contains_any(compiler, s, cand_names, is_property_reflector) {
                return true;
            }
            script = s.get_next(compiler);
        }
        false
    }

    /// Rust-only (performance divergence): returns `true` when every surviving JS `Candidate`
    /// property is provably confined to a single cluster (`<= 1` distinct simplified owner across
    /// JS, externs, and all non-leaf non-invalidating registry supertypes), so `UseSiteRenamer`
    /// is guaranteed to perform zero renames without walking externs or building a `ColorGraph`.
    fn all_candidates_single_cluster(
        &self,
        compiler: &AbstractCompiler,
        externs: NodeId,
        js_scan: &super::color_find_property_references::JsCandidateScan,
        is_property_reflector: &dyn Fn(&AbstractCompiler, NodeId) -> bool,
    ) -> bool {
        let mut cand_list: Vec<(&JsString, ColorId)> = Vec::new();
        for (name, info) in js_scan.prop_names.iter().zip(&js_scan.prop_info) {
            if info.status != JsPropStatus::Candidate {
                continue;
            }
            if info.multiple_js_owners {
                return false;
            }
            let Some(owner_id) = info.first_owner else {
                return false;
            };
            cand_list.push((name, owner_id));
        }
        if cand_list.is_empty() {
            return true;
        }

        // Check whether any non-union non-invalidating supertype in the registry (which are the
        // only non-leaf nodes eligible for `register_own_declared_properties`) declares a
        // candidate property on a different color than its sole JS owner.
        let (_, disambiguation_edges) = self.registry.replay_fields();
        let mut seen_supertypes: LookupSet<ColorId> = LookupSet::default();
        for sups in disambiguation_edges.values() {
            for sup in sups {
                if sup.is_union() || sup.is_invalidating() {
                    continue;
                }
                let sup_id = sup.get_id();
                if !seen_supertypes.insert(sup_id) {
                    continue;
                }
                let own = sup.get_own_properties();
                if own.is_empty() {
                    continue;
                }
                for &(name, owner_id) in &cand_list {
                    if sup_id != owner_id && own.contains(name) {
                        return false;
                    }
                }
            }
        }

        let mut cand_names: LookupSet<&JsString> = LookupSet::with_capacity(cand_list.len());
        let mut cand_utf8: LookupSet<String> = LookupSet::with_capacity(cand_list.len());
        let mut all_utf8 = true;
        for &(name, _) in &cand_list {
            cand_names.insert(name);
            if let Ok(s) = String::from_utf16(name.as_units()) {
                cand_utf8.insert(s);
            } else {
                all_utf8 = false;
            }
        }
        !Self::externs_may_contain_any_candidate(
            compiler,
            externs,
            &cand_names,
            &cand_utf8,
            all_utf8,
            is_property_reflector,
        )
    }

    /// Rust-only (performance divergence): `compact`-mode fast path combining:
    /// 1. Pre-graph JS-only candidate scan + single-cluster proof (returns immediately when 0
    ///    JS props can ever have >= 2 clusters, skipping extern walk, `ColorGraphBuilder`,
    ///    `ClusterPropagator`, and accessor rebuild).
    /// 2. Single-pass `root` event replay + lightweight `ExternOnlyTracker` for extern-only names
    ///    (never walks `root` twice and avoids ~8,600 `PropertyClustering` / `IndexMap` allocs).
    /// 3. Targeted `ColorGraph` restricted to surviving candidates + their transitive subtypes,
    ///    supertypes, and touching unions (preserving exact `ColorGraphNode::index` via flat DFS
    ///    discovery and exact FIFO propagation order including compact extern-only bits).
    /// 4. Skipping `GatherGetterAndSetterProperties::update` when 0 use sites were renamed and
    ///    `AccessorSummary` is provably unchanged.
    fn run_fast_compact(
        &mut self,
        compiler: &mut AbstractCompiler,
        externs: NodeId,
        root: NodeId,
        dry_run: bool,
    ) -> (Vec<(NodeId, JsString)>, bool) {
        let is_property_reflector = |compiler: &AbstractCompiler, n: NodeId| {
            compiler
                .get_coding_convention()
                .is_property_rename_function(compiler, n)
        };
        let js_scan = ColorFindPropertyReferences::scan_js_candidates(
            compiler,
            &self.registry,
            root,
            &is_property_reflector,
        );
        let js_has_potential_accessor = js_scan.js_has_potential_accessor;
        let externs_parent = externs.get_parent(compiler).unwrap();
        let standard_layout = externs_parent.get_first_child(compiler) == Some(externs)
            && externs.get_next(compiler) == Some(root)
            && root.get_next(compiler).is_none();
        if !js_scan.has_candidate
            || (standard_layout
                && self.all_candidates_single_cluster(
                    compiler,
                    externs,
                    &js_scan,
                    &is_property_reflector,
                ))
        {
            let would_skip =
                Self::can_skip_accessor_update(compiler, false, js_has_potential_accessor);
            if !dry_run {
                Self::maybe_update_accessors(
                    compiler,
                    externs,
                    root,
                    false,
                    js_has_potential_accessor,
                    true,
                );
            }
            return (Vec::new(), would_skip);
        }

        let mut arena = DisambiguateArena::new();
        let mut flattener =
            ColorGraphNodeFactory::create_factory(&mut arena, Arc::clone(&self.registry));
        let mut graph_builder = ColorGraphBuilder::new(
            &mut flattener,
            &mut arena,
            |_graph| LowestCommonAncestorFinder::new(),
            Arc::clone(&self.registry),
        );

        let extern_names = compiler
            .get_extern_property_set_js()
            .map_or(0, |names| names.len());
        let (prop_index, mut extern_tracker) = if standard_layout {
            let (mut collector, js_events) = CompactExternCollector::new(
                js_scan,
                extern_names + 256,
                &mut flattener,
                &mut arena,
                &is_property_reflector,
            );
            collector.traverse_externs(compiler, externs);
            collector.replay_js_events(js_events);
            collector.finish()
        } else {
            // Non-standard AST root layout fallback: run standard full traversal.
            let mut prop_index = {
                let mut find_refs = ColorFindPropertyReferences::new(
                    &mut flattener,
                    &mut arena,
                    Box::new(|compiler: &AbstractCompiler, n: NodeId| {
                        compiler
                            .get_coding_convention()
                            .is_property_rename_function(compiler, n)
                    }),
                );
                find_refs.defer_extern_only_renames();
                find_refs.reserve_property_names(extern_names + extern_names / 2);
                find_refs.traverse_ast(compiler, externs_parent);
                find_refs.get_property_index()
            };
            Self::invalidate_well_known_properties(&mut arena, &mut prop_index);
            (
                prop_index,
                super::color_find_property_references::ExternOnlyTracker::with_capacity(0, 0),
            )
        };

        let mut cand_props: Vec<PropertyClusteringId> = prop_index
            .values()
            .copied()
            .filter(|&p| !p.is_extern_only(&arena) && !p.is_invalidated(&arena))
            .collect();
        if cand_props.is_empty() {
            let would_skip =
                Self::can_skip_accessor_update(compiler, false, js_has_potential_accessor);
            if !dry_run {
                Self::maybe_update_accessors(
                    compiler,
                    externs,
                    root,
                    false,
                    js_has_potential_accessor,
                    true,
                );
            }
            return (Vec::new(), would_skip);
        }

        let all_known_types = flattener.all_known_types_vec();
        let discovery = ColorGraphBuilder::discover_full_graph(
            &mut flattener,
            &mut arena,
            &self.registry,
            &all_known_types,
        );

        // Pre-graph invalidation:
        // (1) Check `may_have_property` for surviving candidates on all AST owners (including
        //     extern AST owners not visited by `scan_js_candidates`).
        // (2) Invalidate any property declared as `own_properties` on an invalidating non-leaf
        //     non-union type (matching `register_own_declared_properties` + `invalidate_based_on_type`).
        let cand_set: LookupSet<PropertyClusteringId> = cand_props.iter().copied().collect();
        let mut props_scratch = Vec::new();
        for &v in &discovery.dfs_order {
            if !v.get_associated_props(&arena).is_empty() && !v.get_color(&arena).is_invalidating()
            {
                props_scratch.clear();
                for &prop in v.get_associated_props(&arena).keys() {
                    if !prop.is_invalidated(&arena) && cand_set.contains(&prop) {
                        props_scratch.push(prop);
                    }
                }
                if !props_scratch.is_empty() {
                    let color = v.get_color(&arena).clone();
                    let index = v.get_index(&arena);
                    for &prop in &props_scratch {
                        if prop.is_invalidated(&arena) {
                            continue;
                        }
                        if !Self::may_have_property_inner(
                            &self.registry,
                            &mut self.may_have_property_seen_set,
                            &color,
                            prop.get_name(&arena),
                        ) {
                            prop.invalidate(&mut arena, Invalidation::undeclared_access(index));
                        }
                    }
                }
            }
            if !v.get_color(&arena).is_union()
                && discovery.has_out_edge[v.0 as usize]
                && v.get_color(&arena).is_invalidating()
                && !v.get_color(&arena).get_own_properties().is_empty()
            {
                props_scratch.clear();
                for prop_name in v.get_color(&arena).get_own_properties() {
                    if let Some(&prop) = prop_index.get(prop_name)
                        && !prop.is_invalidated(&arena)
                    {
                        props_scratch.push(prop);
                    }
                    if let Some(&ext_id) = extern_tracker.name_to_id.get(prop_name) {
                        extern_tracker.invalidated[ext_id as usize] = true;
                    }
                }
                let index = v.get_index(&arena);
                for &prop in &props_scratch {
                    prop.invalidate(&mut arena, Invalidation::invalidating_type(index));
                }
            }
        }

        cand_props.retain(|&p| !p.is_invalidated(&arena));
        if cand_props.is_empty() {
            let would_skip =
                Self::can_skip_accessor_update(compiler, false, js_has_potential_accessor);
            if !dry_run {
                Self::maybe_update_accessors(
                    compiler,
                    externs,
                    root,
                    false,
                    js_has_potential_accessor,
                    true,
                );
            }
            return (Vec::new(), would_skip);
        }

        // Seed the targeted graph with every color owning or declaring a surviving candidate.
        let node_count = arena.nodes.len();
        let mut reach = vec![false; node_count];
        let mut queue = VecDeque::new();
        for &v in &discovery.dfs_order {
            let vi = v.0 as usize;
            let has_ast_cand = v
                .get_associated_props(&arena)
                .keys()
                .any(|&p| !p.is_invalidated(&arena) && !p.is_extern_only(&arena));
            let has_own_cand =
                !has_ast_cand && !v.get_color(&arena).is_union() && discovery.has_out_edge[vi] && {
                    let own = v.get_color(&arena).get_own_properties();
                    if own.is_empty() {
                        false
                    } else if own.len() <= cand_props.len() {
                        own.iter().any(|name| {
                            prop_index.get(name).is_some_and(|&p| {
                                !p.is_invalidated(&arena) && !p.is_extern_only(&arena)
                            })
                        })
                    } else {
                        cand_props.iter().any(|&p| own.contains(p.get_name(&arena)))
                    }
                };
            if has_ast_cand || has_own_cand {
                reach[vi] = true;
                queue.push_back(v);
            }
        }

        // Forward BFS: all transitive subtypes and union elements reachable from seeds.
        while let Some(v) = queue.pop_front() {
            if v.get_color(&arena).ptr_eq(&standard_colors::TOP_OBJECT) {
                continue;
            }
            let vi = v.0 as usize;
            for &sub in &discovery.subtypes[vi] {
                if !reach[sub.0 as usize] {
                    reach[sub.0 as usize] = true;
                    queue.push_back(sub);
                }
            }
            for &alt in &discovery.union_alts[vi] {
                if !reach[alt.0 as usize] {
                    reach[alt.0 as usize] = true;
                    queue.push_back(alt);
                }
            }
        }

        // Backward BFS: all transitive supertypes, touching unions, and union elements/ancestors
        // required so union LCAs and FIFO propagation match the full graph identically.
        let mut needed = reach;
        for (i, &is_needed) in needed.iter().enumerate() {
            if is_needed {
                queue.push_back(ColorGraphNodeId(i as u32));
            }
        }
        while let Some(v) = queue.pop_front() {
            let vi = v.0 as usize;
            for &sup in &discovery.supertypes[vi] {
                if !needed[sup.0 as usize] {
                    needed[sup.0 as usize] = true;
                    queue.push_back(sup);
                }
            }
            for &alt in &discovery.union_alts[vi] {
                if !needed[alt.0 as usize] {
                    needed[alt.0 as usize] = true;
                    queue.push_back(alt);
                }
            }
            if v != discovery.top_id && !v.get_color(&arena).ptr_eq(&standard_colors::TOP_OBJECT) {
                for &u in &discovery.unions_containing[vi] {
                    if !needed[u.0 as usize] {
                        needed[u.0 as usize] = true;
                        queue.push_back(u);
                    }
                }
            }
        }

        let mut graph =
            graph_builder.add_targeted_and_build(&mut flattener, &mut arena, &discovery, &needed);

        let mut own_scratch = Vec::new();
        for &v in &discovery.dfs_order {
            let vi = v.0 as usize;
            if needed[vi] && discovery.has_out_edge[vi] && !v.get_color(&arena).is_union() {
                Self::register_own_declared_properties(
                    &mut arena,
                    v,
                    &prop_index,
                    &mut own_scratch,
                );
                if !extern_tracker.name_to_id.is_empty() {
                    for prop_name in v.get_color(&arena).get_own_properties() {
                        if let Some(&ext_id) = extern_tracker.name_to_id.get(prop_name) {
                            extern_tracker.add_to_node(v, ext_id);
                        }
                    }
                }
            }
        }

        // Ensure extern-only / all-keep-original properties present on active graph nodes are
        // invalidated identically to full `invalidate_based_on_type` (for exact FIFO order).
        if !extern_tracker.names.is_empty() {
            let mut active_extern_mask = vec![false; extern_tracker.names.len()];
            let mut has_active_extern = false;
            for &v in &discovery.dfs_order {
                let vi = v.0 as usize;
                if needed[vi]
                    && let Some(ext_ids) = extern_tracker.node_props.get(vi)
                {
                    for &ext_id in ext_ids {
                        let ei = ext_id as usize;
                        if !extern_tracker.invalidated[ei] {
                            active_extern_mask[ei] = true;
                            has_active_extern = true;
                        }
                    }
                }
            }
            if has_active_extern {
                let mut ext_scratch = Vec::new();
                for &v in &discovery.dfs_order {
                    let vi = v.0 as usize;
                    let Some(ext_ids) = extern_tracker.node_props.get(vi) else {
                        continue;
                    };
                    if ext_ids.is_empty() || v.get_color(&arena).is_invalidating() {
                        continue;
                    }
                    ext_scratch.clear();
                    for &ext_id in ext_ids {
                        let ei = ext_id as usize;
                        if active_extern_mask[ei] && !extern_tracker.invalidated[ei] {
                            ext_scratch.push(ext_id);
                        }
                    }
                    if !ext_scratch.is_empty() {
                        let color = v.get_color(&arena).clone();
                        for &ext_id in &ext_scratch {
                            let ei = ext_id as usize;
                            if extern_tracker.invalidated[ei] {
                                continue;
                            }
                            if !Self::may_have_property_inner(
                                &self.registry,
                                &mut self.may_have_property_seen_set,
                                &color,
                                &extern_tracker.names[ei],
                            ) {
                                extern_tracker.invalidated[ei] = true;
                            }
                        }
                    }
                }
            }
        } else {
            let mut active_extern_props: LookupSet<PropertyClusteringId> = LookupSet::default();
            for &v in &discovery.dfs_order {
                if needed[v.0 as usize] {
                    for &prop in v.get_associated_props(&arena).keys() {
                        if !prop.is_invalidated(&arena) && prop.is_extern_only(&arena) {
                            active_extern_props.insert(prop);
                        }
                    }
                }
            }
            if !active_extern_props.is_empty() {
                for &v in &discovery.dfs_order {
                    if !v.get_associated_props(&arena).is_empty()
                        && !v.get_color(&arena).is_invalidating()
                    {
                        props_scratch.clear();
                        for &prop in v.get_associated_props(&arena).keys() {
                            if !prop.is_invalidated(&arena) && active_extern_props.contains(&prop) {
                                props_scratch.push(prop);
                            }
                        }
                        if !props_scratch.is_empty() {
                            let color = v.get_color(&arena).clone();
                            let index = v.get_index(&arena);
                            for &prop in &props_scratch {
                                if prop.is_invalidated(&arena) {
                                    continue;
                                }
                                if !Self::may_have_property_inner(
                                    &self.registry,
                                    &mut self.may_have_property_seen_set,
                                    &color,
                                    prop.get_name(&arena),
                                ) {
                                    prop.invalidate(
                                        &mut arena,
                                        Invalidation::undeclared_access(index),
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }

        let (mut rename_propagation, active_entries) = if extern_tracker.names.is_empty() {
            RenamePropagation::new_for_graph(&mut arena, &graph)
        } else {
            RenamePropagation::new_for_graph_with_externs(
                &mut arena,
                &graph,
                &extern_tracker.node_props,
                &extern_tracker.invalidated,
            )
        };
        if !active_entries.is_empty() {
            FixedPointGraphTraversal::new_traversal(
                |_graph: &mut ColorGraph,
                 src: ColorGraphNodeId,
                 _e: EdgeReason,
                 dest: ColorGraphNodeId| {
                    rename_propagation.traverse_edge(&mut arena, src, dest)
                },
            )
            .compute_fixed_point_from_set(&mut graph, active_entries);
        }

        if dry_run {
            let mut planned = Vec::new();
            for prop in prop_index.values().copied() {
                if prop.is_extern_only(&arena) {
                    continue;
                }
                UseSiteRenamer::<AbstractCompiler>::plan_renames(
                    compiler,
                    &mut arena,
                    prop,
                    &mut planned,
                );
            }
            let would_skip =
                Self::can_skip_accessor_update(compiler, false, js_has_potential_accessor);
            return (planned, would_skip);
        }

        {
            let mut renamer: UseSiteRenamer<'_, AbstractCompiler> =
                UseSiteRenamer::new(Box::new(|compiler: &mut AbstractCompiler, n: NodeId| {
                    compiler.report_change_to_enclosing_scope(n)
                }));
            for prop in prop_index.values().copied() {
                if prop.is_extern_only(&arena) {
                    continue;
                }
                renamer.rename_uses(compiler, &mut arena, prop);
            }
        }

        let would_skip = Self::can_skip_accessor_update(compiler, false, js_has_potential_accessor);
        Self::maybe_update_accessors(
            compiler,
            externs,
            root,
            false,
            js_has_potential_accessor,
            true,
        );
        (Vec::new(), would_skip)
    }
}

/// No-op class to use when tracer mode is not enabled.
#[derive(Default)]
struct TrackerSummaryGenerator {
    total: i32,
    num_invalidated: i32,
    num_disambiguated: i32,
    num_only_one_cluster: i32,
}

impl TrackerSummaryGenerator {
    // port: DisambiguateProperties.TrackerSummaryGenerator#addRenameUsesResult
    fn add_rename_uses_result(&mut self, rename_uses_result: RenameUsesResult) {
        self.total += 1;
        match rename_uses_result {
            RenameUsesResult::INVALIDATED => self.num_invalidated += 1,
            RenameUsesResult::ONLY_ONE_CLUSTER => self.num_only_one_cluster += 1,
            RenameUsesResult::DISAMBIGUATED => self.num_disambiguated += 1,
        }
    }

    // port: DisambiguateProperties.TrackerSummaryGenerator#buildSummaryString
    fn build_summary_string(&self) -> String {
        format!(
            "{} property names, {} disambiguated, {} invalidated, {} had a single cluster",
            self.total, self.num_disambiguated, self.num_invalidated, self.num_only_one_cluster
        )
    }
}

impl DisambiguateProperties {
    // port: DisambiguateProperties#createInvalidationError
    fn create_invalidation_error(
        &self,
        arena: &DisambiguateArena,
        prop: PropertyClusteringId,
    ) -> JSError {
        let additional_context = "";

        // Java: JSError.make(null, -1, -1, ...): no source name, line -1 and column -1, which are
        // the builder's defaults.
        JSError::make_without_location(
            &PROPERTY_INVALIDATION,
            &[&prop.get_name(arena).to_string(), additional_context],
        )
    }

    // port: DisambiguateProperties#buildRenamingIndex
    fn build_renaming_index_from_map(
        arena: &DisambiguateArena,
        props: &IndexMap<JsString, PropertyClusteringId>,
        new_names: &super::use_site_renamer::RenamingIndex,
    ) -> RenamingIndexJson {
        // toImmutableSortedMap(naturalOrder(), PropertyClustering::getName, ...)
        let entries = to_sorted_set(props.values().copied().collect(), |a, b| {
            a.get_name(arena).cmp(b.get_name(arena))
        });
        RenamingIndexJson(
            entries
                .into_iter()
                .map(|prop| {
                    let value = if prop.is_invalidated(arena) {
                        RenamingIndexValue::Invalidation(prop.get_last_invalidation(arena))
                    } else {
                        RenamingIndexValue::NewNames(to_sorted_set(
                            new_names
                                .get(prop.get_name(arena))
                                .map(|s| s.iter().cloned().collect())
                                .unwrap_or_default(),
                            JsString::cmp,
                        ))
                    };
                    (prop.get_name(arena).clone(), value)
                })
                .collect(),
        )
    }

    // port: DisambiguateProperties#invalidateWellKnownProperties
    fn invalidate_well_known_properties(
        arena: &mut DisambiguateArena,
        prop_index: &mut IndexMap<JsString, PropertyClusteringId>,
    ) {
        /*
         * Expand this list as needed; it wasn't created exhaustively.
         *
         * <p>Good candidates are: props accessed by builtin functions, props accessed by syntax
         * sugar, props used in strange ways by the language spec, etc.
         *
         * <p>TODO(b/169899789): consider instead omitting these properties entirely from the
         * serialized colors format.
         */
        let names = ["prototype", "constructor", "then"];
        for name in names {
            let name = JsString::from(name);
            let prop = match prop_index.get(&name) {
                Some(prop) => *prop,
                None => {
                    let prop = PropertyClustering::new(arena, name.clone());
                    prop_index.insert(name, prop);
                    prop
                }
            };
            prop.invalidate(arena, Invalidation::well_known_property());
        }
    }

    // port: DisambiguateProperties#invalidateBasedOnType
    fn invalidate_based_on_type(
        &mut self,
        flattener: &ColorGraphNodeFactory,
        arena: &mut DisambiguateArena,
    ) {
        let mut props_scratch = Vec::new();
        for r#type in flattener.get_all_known_types() {
            if r#type.get_associated_props(arena).is_empty() {
                continue;
            }
            if r#type.get_color(arena).is_invalidating() {
                props_scratch.clear();
                props_scratch.extend(r#type.get_associated_props(arena).keys().copied());
                let index = r#type.get_index(arena);
                for &prop in &props_scratch {
                    prop.invalidate(arena, Invalidation::invalidating_type(index));
                }
            } else {
                self.invalidate_non_declared_property_accesses(arena, r#type, &mut props_scratch);
            }
        }
    }

    /// Invalidate all property accesses that cause "missing property" warnings.
    ///
    /// This behavior is not inherently necessary for correctness. It only exists because the
    /// older version of the disambiguator invalidated these properties and some projects began to
    /// rely on this.
    ///
    /// TODO(b/177695515): delete this method
    // port: DisambiguateProperties#invalidateNonDeclaredPropertyAccesses
    fn invalidate_non_declared_property_accesses(
        &mut self,
        arena: &mut DisambiguateArena,
        color_graph_node: ColorGraphNodeId,
        props_scratch: &mut Vec<PropertyClusteringId>,
    ) {
        let color = color_graph_node.get_color(arena).clone();
        check_argument!(
            !color.is_invalidating(),
            "Not applicable to invalidating types. All their properties are invalidated"
        );

        props_scratch.clear();
        props_scratch.extend(color_graph_node.get_associated_props(arena).keys().copied());
        let index = color_graph_node.get_index(arena);
        for &prop in props_scratch.iter() {
            if prop.is_invalidated(arena) {
                continue; // Skip unnecessary `hasProperty` lookups which can be expensive.
            }

            let name = prop.get_name(arena);
            let registry = &*self.registry;
            let seen = &mut self.may_have_property_seen_set;
            if !Self::may_have_property_inner(registry, seen, &color, name) {
                prop.invalidate(arena, Invalidation::undeclared_access(index));
            }
        }
    }

    /// Returns true if the color or any of its ancestors has the given property
    ///
    /// If this is a union, returns true if /any/ union alternate has the property.
    ///
    /// TODO(b/177695515): delete this method
    // port: DisambiguateProperties#mayHaveProperty
    fn may_have_property_inner(
        registry: &ColorRegistry,
        seen: &mut Vec<ColorId>,
        color: &Color,
        property_name: &JsString,
    ) -> bool {
        may_have_property_in_registry(registry, seen, color, property_name)
    }

    // port: DisambiguateProperties#registerOwnDeclaredProperties
    fn register_own_declared_properties(
        arena: &mut DisambiguateArena,
        color_graph_node: ColorGraphNodeId,
        prop_index: &IndexMap<JsString, PropertyClusteringId>,
        scratch: &mut Vec<PropertyClusteringId>,
    ) {
        check_argument!(!color_graph_node.get_color(arena).is_union());

        // For each type, get the list of its "own properties" and add them to its clustering.
        // This is only to mimic the behavior of the old disambiguator and could be removed if we
        // were confident we could update all existing code to be compatible.
        scratch.clear();
        for prop_name in color_graph_node.get_color(arena).get_own_properties() {
            let Some(&prop) = prop_index.get(prop_name) else {
                // Ignore declared properties without any visible references to rename.
                continue;
            };
            if prop.is_invalidated(arena) {
                continue;
            }
            scratch.push(prop);
        }
        for &prop in scratch.iter() {
            if !prop.is_extern_only(arena) {
                prop.get_clusters_mut(arena).add(color_graph_node);
            }
            color_graph_node
                .get_associated_props_mut(arena)
                .insert(prop, PropAssociation::TYPE_SYSTEM);
        }
    }

    // port: DisambiguateProperties#logForDiagnostics(String,Supplier)
    fn log_for_diagnostics(
        &self,
        compiler: &AbstractCompiler,
        name: &str,
        data: &mut dyn FnMut() -> Option<Box<dyn LogsGsonObject>>,
    ) {
        // try (LogFile log = ...): the log closes when the scope ends.
        let mut log =
            compiler.create_or_reopen_log("DisambiguateProperties", &format!("{name}.log"), &[]);
        log.log_json_supplier(data);
        log.close();
    }

    // port: DisambiguateProperties#logForDiagnostics(String,LogFile.StreamedJsonProducer)
    fn log_for_diagnostics_streamed(
        &self,
        compiler: &AbstractCompiler,
        name: &str,
        data: &dyn StreamedJsonProducer,
    ) {
        // try (LogFile log = ...): the log closes when the scope ends.
        let mut log =
            compiler.create_or_reopen_log("DisambiguateProperties", &format!("{name}.log"), &[]);
        log.log_json(data);
        log.close();
    }
}

/// Shared implementation of `DisambiguateProperties#mayHaveProperty` for pre-graph JS scanning
/// and `invalidate_non_declared_property_accesses`.
pub(super) fn may_have_property_in_registry(
    registry: &ColorRegistry,
    seen: &mut Vec<ColorId>,
    color: &Color,
    property_name: &JsString,
) -> bool {
    // Rust-only (performance divergence): borrow `ColorRegistry` and track visited colors by
    // `ColorId` in a small stack instead of cloning `Arc<ColorRegistry>` and `Color`.
    let id = color.get_id();
    if seen.contains(&id) {
        return false;
    }
    seen.push(id);
    let result = if color.is_union() {
        color
            .get_union_elements()
            .iter()
            .any(|element| may_have_property_in_registry(registry, seen, element, property_name))
    } else if color.get_own_properties().contains(property_name) {
        true
    } else {
        registry
            .get_disambiguation_supertypes(color)
            .iter()
            .any(|element| may_have_property_in_registry(registry, seen, element, property_name))
    };
    seen.pop();
    result
}

/// Guava `toImmutableSortedSet(comparator)`: sorted by the comparator, and of elements comparing
/// equal only the first is kept.
fn to_sorted_set<T>(mut elements: Vec<T>, compare: impl Fn(&T, &T) -> Ordering) -> Vec<T> {
    elements.sort_by(&compare);
    elements.dedup_by(|a, b| compare(b, a) == Ordering::Equal);
    elements
}

/// `registry.getMismatchLocationsForDebugging()::inverse`.
fn mismatch_locations_inverse(registry: &ColorRegistry) -> MismatchLocationsInverseJson {
    let mut inverse: IndexMap<String, IndexSet<String>> = IndexMap::<_, _>::default();
    for (id, locations) in registry.get_mismatch_locations_for_debugging() {
        for location in locations {
            inverse
                .entry(location.clone())
                .or_default()
                .insert(id.to_logs_gson());
        }
    }
    MismatchLocationsInverseJson(inverse)
}

/// The inverted SetMultimap<String, ColorId> as LogsGson writes it.
struct MismatchLocationsInverseJson(IndexMap<String, IndexSet<String>>);

impl LogsGsonObject for MismatchLocationsInverseJson {
    /// LogsGson's `Multimap` adapter (`asMap()`; ColorIds through `LogsGson.Able#toLogsGson`).
    fn write(&self, writer: &mut JsonWriter) {
        writer.begin_object();
        for (location, ids) in &self.0 {
            writer.name(location.as_str());
            writer.begin_array();
            for id in ids {
                id.write(writer);
            }
            writer.end_array();
        }
        writer.end_object();
    }
}

/// `buildRenamingIndex`'s `ImmutableMap<String, Object>`.
struct RenamingIndexJson(Vec<(JsString, RenamingIndexValue)>);

/// A renaming index value: the last Invalidation, or the sorted new names.
enum RenamingIndexValue {
    Invalidation(Invalidation),
    NewNames(Vec<JsString>),
}

impl LogsGsonObject for RenamingIndexJson {
    /// Gson's map adapter over Invalidation (reflective) and ImmutableSortedSet<String> values.
    fn write(&self, writer: &mut JsonWriter) {
        writer.begin_object();
        for (name, value) in &self.0 {
            writer.name(name.clone());
            match value {
                RenamingIndexValue::Invalidation(invalidation) => invalidation.write_gson(writer),
                RenamingIndexValue::NewNames(names) => {
                    writer.begin_array();
                    for name in names {
                        writer.value(Some(name.clone()));
                    }
                    writer.end_array();
                }
            }
        }
        writer.end_object();
    }
}

/// The anonymous `LogFile.StreamedJsonProducer` of `process` for "prop_refs".
struct PropRefsStreamedJsonProducer<'a> {
    compiler: &'a AbstractCompiler,
    arena: &'a DisambiguateArena,
    prop_index: &'a IndexMap<JsString, PropertyClusteringId>,
}

impl StreamedJsonProducer for PropRefsStreamedJsonProducer<'_> {
    // port: DisambiguateProperties#process.StreamedJsonProducer#writeJson
    fn write_json(&self, writer: &mut JsonWriter) -> std::io::Result<()> {
        let prop_refs_json = to_sorted_set(
            self.prop_index
                .values()
                .map(|prop| PropertyReferenceIndexJson::new(self.compiler, self.arena, *prop))
                .collect(),
            PropertyReferenceIndexJson::compare_to,
        );

        writer.begin_object();
        for prop_ref in &prop_refs_json {
            prop_ref.write_json(writer);
        }
        writer.end_object();
        Ok(())
    }
}

/// `GSON.toJson(src, typeOfSrc, writer)` with `GSON = new Gson()`: lenient, HTML-safe, nulls
/// omitted around the adapter's write; the writer's settings are restored afterwards.
// port: com.google.gson.Gson#toJson(Object,Type,JsonWriter)
fn gson_to_json(writer: &mut JsonWriter, write: impl FnOnce(&mut JsonWriter)) {
    let old_lenient = writer.is_lenient();
    writer.set_lenient(true);
    let old_html_safe = writer.is_html_safe();
    writer.set_html_safe(true);
    let old_serialize_nulls = writer.get_serialize_nulls();
    writer.set_serialize_nulls(false);
    write(writer);
    writer.set_lenient(old_lenient);
    writer.set_html_safe(old_html_safe);
    writer.set_serialize_nulls(old_serialize_nulls);
}

// port: DisambiguateProperties.PropertyReferenceIndexJson
struct PropertyReferenceIndexJson {
    name: JsString,
    refs: Vec<PropertyReferenceJson>,
}

impl PropertyReferenceIndexJson {
    // port: DisambiguateProperties.PropertyReferenceIndexJson#PropertyReferenceIndexJson
    fn new(
        compiler: &AbstractCompiler,
        arena: &DisambiguateArena,
        prop: PropertyClusteringId,
    ) -> Self {
        let name = prop.get_name(arena).clone();
        let refs = if prop.is_invalidated(arena) {
            Vec::new()
        } else {
            to_sorted_set(
                prop.get_use_sites(arena)
                    .iter()
                    .map(|(k, v)| PropertyReferenceJson::new(compiler, arena, *k, *v))
                    .collect(),
                PropertyReferenceJson::compare_to,
            )
        };
        Self { name, refs }
    }

    // port: DisambiguateProperties.PropertyReferenceIndexJson#compareTo
    fn compare_to(&self, x: &Self) -> Ordering {
        self.name.cmp(&x.name)
    }

    // port: DisambiguateProperties.PropertyReferenceIndexJson#writeJson
    fn write_json(&self, writer: &mut JsonWriter) {
        // creates an entry such as:
        //   foo: {name: 'foo', refs: [{location: 'bar.js:3:4', receiverIndex: 2}]}
        writer.name(self.name.clone());

        writer.begin_object();
        writer.name("name");
        writer.value(Some(self.name.clone()));
        writer.name("refs").begin_array();
        for r in &self.refs {
            // GSON.toJson(ref, PropertyReferenceJson.class, writer)
            gson_to_json(writer, |writer| r.write_gson(writer));
        }
        writer.end_array();
        writer.end_object();
    }
}

// port: DisambiguateProperties.PropertyReferenceJson
struct PropertyReferenceJson {
    location: String,
    receiver_index: i32,
}

impl PropertyReferenceJson {
    // port: DisambiguateProperties.PropertyReferenceJson#PropertyReferenceJson
    fn new(
        compiler: &AbstractCompiler,
        arena: &DisambiguateArena,
        location: NodeId,
        receiver: ColorGraphNodeId,
    ) -> Self {
        Self {
            location: location.get_location(compiler),
            receiver_index: receiver.get_index(arena),
        }
    }

    // port: DisambiguateProperties.PropertyReferenceJson#compareTo
    fn compare_to(&self, x: &Self) -> Ordering {
        self.receiver_index.cmp(&x.receiver_index).then_with(|| {
            JsString::from(self.location.as_str()).cmp(&JsString::from(x.location.as_str()))
        })
    }

    /// Gson's reflective adapter: the declared fields in order.
    fn write_gson(&self, writer: &mut JsonWriter) {
        writer.begin_object();
        writer.name("location");
        self.location.write(writer);
        writer.name("receiverIndex");
        self.receiver_index.write(writer);
        writer.end_object();
    }
}

// port: DisambiguateProperties.TypeNodeJson
struct TypeNodeJson {
    index: i32,
    // These fields are used reflectively via GSON.
    invalidating: bool,
    color_id: String,
    edges: Vec<TypeEdgeJson>,
    props: Vec<(JsString, PropAssociation)>,
}

impl TypeNodeJson {
    // port: DisambiguateProperties.TypeNodeJson#TypeNodeJson
    fn new(graph: &ColorGraph, arena: &DisambiguateArena, n: DiGraphNode) -> Self {
        let t = *n.get_value(graph);

        let index = t.get_index(arena);
        let color_id = t.get_color(arena).get_id().to_string();
        let invalidating = t.get_color(arena).is_invalidating();
        let edges = to_sorted_set(
            n.get_out_edges(graph)
                .iter()
                .map(|e| TypeEdgeJson::new(graph, arena, *e))
                .collect(),
            TypeEdgeJson::compare_to,
        );
        // toImmutableSortedMap(naturalOrder(), e -> e.getKey().getName(), Map.Entry::getValue)
        let props = to_sorted_set(
            t.get_associated_props(arena)
                .iter()
                .map(|(k, v)| (k.get_name(arena).clone(), *v))
                .collect(),
            |a, b| a.0.cmp(&b.0),
        );
        Self {
            index,
            invalidating,
            color_id,
            edges,
            props,
        }
    }
}

impl LogsGsonObject for TypeNodeJson {
    /// Gson's reflective adapter: the declared fields in order.
    fn write(&self, writer: &mut JsonWriter) {
        writer.begin_object();
        writer.name("index");
        self.index.write(writer);
        writer.name("invalidating");
        writer.value_boolean(self.invalidating);
        writer.name("colorId");
        self.color_id.write(writer);
        writer.name("edges");
        writer.begin_array();
        for edge in &self.edges {
            edge.write(writer);
        }
        writer.end_array();
        writer.name("props");
        writer.begin_object();
        for (name, association) in &self.props {
            writer.name(name.clone());
            association.name().write(writer);
        }
        writer.end_object();
        writer.end_object();
    }
}

// port: DisambiguateProperties.TypeEdgeJson
struct TypeEdgeJson {
    dest: i32,
    // This field is used reflectively via GSON.
    value: EdgeReason,
}

impl TypeEdgeJson {
    // port: DisambiguateProperties.TypeEdgeJson#TypeEdgeJson
    fn new(graph: &ColorGraph, arena: &DisambiguateArena, e: DiGraphEdge) -> Self {
        Self {
            dest: e.get_destination(graph).get_value(graph).get_index(arena),
            value: *e.get_value(graph),
        }
    }

    // port: DisambiguateProperties.TypeEdgeJson#compareTo
    fn compare_to(&self, x: &Self) -> Ordering {
        check_argument!(self.dest != x.dest);
        self.dest.wrapping_sub(x.dest).cmp(&0)
    }
}

impl LogsGsonObject for TypeEdgeJson {
    /// Gson's reflective adapter: the declared fields in order.
    fn write(&self, writer: &mut JsonWriter) {
        writer.begin_object();
        writer.name("dest");
        self.dest.write(writer);
        writer.name("value");
        self.value.name().write(writer);
        writer.end_object();
    }
}
