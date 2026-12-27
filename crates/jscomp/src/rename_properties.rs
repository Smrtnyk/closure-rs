/*
 * Copyright 2004 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/RenameProperties.java.

//! Port of RenameProperties.java.
//!
//! RenameProperties renames properties (including methods) of all JavaScript objects. This
//! includes prototypes, functions, object literals, etc.
//!
//! If provided a VariableMap of previously used names, it tries to reuse those names.
//!
//! To prevent a property from getting renamed you may extern it (add it to your externs file) or
//! put it in quotes.
//!
//! To avoid run-time JavaScript errors, use quotes when accessing properties that are defined
//! using quotes.
//!
//! ```text
//!   var a = {'myprop': 0}, b = a['myprop'];  // correct
//!   var x = {'myprop': 0}, y = x.myprop;     // incorrect
//! ```
//!
//! This pass also recognizes and replaces special renaming functions. They supply a property name
//! as the string literal for the first argument. This pass will replace them as though they were
//! JS property references. Here are two examples: JSCompiler_renameProperty('propertyName') ->
//! 'jYq' JSCompiler_renameProperty('myProp.nestedProp.innerProp') -> 'e4.sW.C$'
//!
//! This class is not thread-safe.
use crate::{
    AbstractCompiler,
    abstract_compiler::LifeCycleStage,
    accessor_summary::PropertyAccessKind,
    change_tracker::ChangeTracker,
    coding_convention::CodingConvention,
    compiler_pass::CompilerPass,
    default_name_generator::DefaultNameGenerator,
    diagnostic_type::DiagnosticType,
    function_vars,
    gather_getter_and_setter_properties::GatherGetterAndSetterProperties,
    js_error::JSError,
    name_generator::{NameGenerator, ReservedNames},
    node_traversal::{Callback, NodeTraversal},
    node_util::NodeUtil,
    parallel_parse,
    variable_map::VariableMap,
};
use closure_rhino::fast_hash::{IndexMap, IndexSet, LookupMap, LookupSet};
use closure_rhino::{
    check_not_null, check_state,
    ir::IR,
    js_string::JsString,
    node::{Ast, NodeId},
    rhino_string_pool::RhinoStringPool,
    token::Token,
    token_stream::TokenStream,
};
use std::sync::{Arc, LazyLock, RwLock};

/// Rust-only (performance divergence): controls parallel `ProcessProperties` on `&Ast` worker
/// threads (`CLOSURE_RS_RENAME_PROPS_PARALLEL=off|verify`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum RenamePropsParallelMode {
    Off,
    On,
    Verify,
}

static RENAME_PROPS_PARALLEL_MODE: LazyLock<RenamePropsParallelMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_RENAME_PROPS_PARALLEL").as_deref() {
            Ok("off") => RenamePropsParallelMode::Off,
            Ok("verify") => RenamePropsParallelMode::Verify,
            _ => RenamePropsParallelMode::On,
        },
    );

/// Filter function for property names. The function takes a node as input and returns true if the
/// node should be renamed.
pub type PropertyRenameEligibilityFilter = Box<dyn Fn(&Ast, NodeId) -> bool>;

// port: RenameProperties#BAD_CALL
pub static BAD_CALL: DiagnosticType = DiagnosticType::error(
    "JSC_BAD_RENAME_PROPERTY_FUNCTION_NAME_CALL",
    "Bad {0} call - the first argument must be a string literal",
);

// port: RenameProperties#BAD_ARG
pub static BAD_ARG: DiagnosticType = DiagnosticType::error(
    "JSC_BAD_RENAME_PROPERTY_FUNCTION_NAME_ARG",
    "Bad {0} argument - ''{1}'' is not a valid JavaScript identifier",
);

/// Rust-only: the field values the test harness reads reflectively (UnitRecorder walks the pass
/// object's fields; see RenameVars#replay_fields).
pub struct RenamePropertiesReplayFields<'a> {
    pub generate_pseudo_names: bool,
    pub prev_used_property_map: Option<&'a Arc<VariableMap>>,
    pub reserved_first_characters: &'a IndexSet<u16>,
    pub reserved_non_first_characters: &'a IndexSet<u16>,
    pub externed_names: &'a IndexSet<JsString>,
    pub quoted_names: &'a IndexSet<JsString>,
    pub name_generator: &'a dyn NameGenerator,
}

pub struct RenameProperties {
    generate_pseudo_names: bool,
    /// Property renaming map from a previous compilation.
    prev_used_property_map: Option<Arc<VariableMap>>,
    to_remove: Vec<NodeId>,
    /// Rust-only (performance divergence): pair each candidate node with its `property_map` index
    /// and enclosing change scope (Java keeps only the node and re-looks up the property name in
    /// `propertyMap` and walks parent/externs chains on every renamed node).
    string_nodes_to_rename: Vec<(NodeId, usize, Option<NodeId>)>,
    call_node_to_parent_map: IndexMap<NodeId, NodeId>,
    reserved_first_characters: IndexSet<u16>,
    reserved_non_first_characters: IndexSet<u16>,
    // Ordered list of Property objects (`property_map_index` is populated lazily when lookup by
    // name is needed, avoiding building a 39K-entry `IndexMap` during parallel merge).
    properties: Vec<Property>,
    property_map_index: LookupMap<JsString, usize>,
    // Per-class scopes for `#private` properties, which have their own `#` namespace per class.
    private_scopes_in_pre_order: Vec<PrivateClassScope>,
    // Property names that don't get renamed
    externed_names: IndexSet<JsString>,
    // Names to which properties shouldn't be renamed, to avoid name conflicts
    quoted_names: IndexSet<JsString>,
    // Shared name generator
    name_generator: Box<dyn NameGenerator>,
    // Filter function for property names. The function takes a node as input and returns true if
    // the node should be renamed.
    property_rename_eligibility_filter: PropertyRenameEligibilityFilter,
    /// Rust-only (performance divergence): false when constructed via `RenameProperties::new`
    /// (the default always-true filter), enabling lock-free parallel `ProcessProperties` on `&Ast`.
    has_custom_filter: bool,
    // Property names that should not be renamed, based on the propertyNameFilter. Unlike
    // externedNames, this set is dynamically constructed during the pass.
    // Rust-only (performance divergence): `LookupSet` instead of `IndexSet` (lookup-only set).
    filtered_out_names: LookupSet<JsString>,
}

/// `Splitter.on('.').split(s)`: every '.' separates, empty strings are kept.
// port: RenameProperties#DOT_SPLITTER
fn dot_splitter_split(s: &JsString) -> Vec<JsString> {
    s.as_units()
        .split(|&c| c == u16::from(b'.'))
        .map(JsString::from_units)
        .collect()
}

impl RenameProperties {
    /// Creates an instance.
    ///
    /// * `compiler` The JSCompiler.
    /// * `generate_pseudo_names` Generate pseudo names. e.g foo -> $foo$ instead of compact
    ///   obfuscated names. This is used for debugging.
    /// * `prev_used_property_map` The property renaming map used in a previous compilation.
    /// * `reserved_first_characters` If specified these characters won't be used in generated
    ///   names for the first character
    /// * `reserved_non_first_characters` If specified these characters won't be used in generated
    ///   names for characters after the first
    /// * `name_generator` a shared NameGenerator that this instance can use; the instance may
    ///   reset or reconfigure it, so the caller should not expect any state to be preserved
    // port: RenameProperties#RenameProperties(AbstractCompiler,boolean,VariableMap,Set,Set,NameGenerator)
    pub fn new(
        compiler: &AbstractCompiler,
        generate_pseudo_names: bool,
        prev_used_property_map: Option<Arc<VariableMap>>,
        reserved_first_characters: IndexSet<u16>,
        reserved_non_first_characters: IndexSet<u16>,
        name_generator: Box<dyn NameGenerator>,
    ) -> Self {
        let mut this = Self::new_with_filter(
            compiler,
            generate_pseudo_names,
            prev_used_property_map,
            reserved_first_characters,
            reserved_non_first_characters,
            name_generator,
            Box::new(|_: &Ast, _: NodeId| true),
        );
        this.has_custom_filter = false;
        this
    }

    /// Creates an instance.
    ///
    /// `property_rename_eligibility_filter` limits the nodes that are renamed using a predicate
    /// function. When this returns true, the property name is renamed if and only if all other
    /// property references for the same name match the predicate. If this returns false for any
    /// instance of a property, then no property references anywhere in the AST to that property
    /// are renamed
    // port: RenameProperties#RenameProperties(AbstractCompiler,boolean,VariableMap,Set,Set,NameGenerator,Predicate)
    pub fn new_with_filter(
        compiler: &AbstractCompiler,
        generate_pseudo_names: bool,
        prev_used_property_map: Option<Arc<VariableMap>>,
        reserved_first_characters: IndexSet<u16>,
        reserved_non_first_characters: IndexSet<u16>,
        name_generator: Box<dyn NameGenerator>,
        property_rename_eligibility_filter: PropertyRenameEligibilityFilter,
    ) -> Self {
        // Rust-only (performance divergence): reuse the compiler's shared JsString extern property
        // set instead of converting every String to JsString again.
        let extern_props = check_not_null!(compiler.get_extern_property_set_js());
        let mut externed_names =
            IndexSet::with_capacity_and_hasher(extern_props.len() + 1, Default::default());
        externed_names.insert(RhinoStringPool::add_or_get("prototype"));
        externed_names.extend(extern_props.iter().cloned());
        Self {
            generate_pseudo_names,
            prev_used_property_map,
            to_remove: Vec::new(),
            string_nodes_to_rename: Vec::new(),
            call_node_to_parent_map: IndexMap::<_, _>::default(),
            reserved_first_characters,
            reserved_non_first_characters,
            properties: Vec::new(),
            property_map_index: LookupMap::default(),
            private_scopes_in_pre_order: Vec::new(),
            externed_names,
            quoted_names: IndexSet::<_>::default(),
            name_generator,
            property_rename_eligibility_filter,
            has_custom_filter: true,
            filtered_out_names: LookupSet::<_>::default(),
        }
    }

    // port: RenameProperties#process
    pub fn process(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, root: NodeId) {
        check_state!(compiler.get_life_cycle_stage().is_normalized());

        // Rust-only (performance divergence): run `ProcessProperties` in parallel across top-level
        // statement units on `&Ast` workers and merge in strict source order.
        let mode = *RENAME_PROPS_PARALLEL_MODE;
        let can_parallel = mode != RenamePropsParallelMode::Off
            && !self.has_custom_filter
            && (root.is_root(compiler)
                || root.is_script(compiler)
                || root.is_module_body(compiler));
        let mut ran_parallel = false;
        type ParallelStringBatch = (Vec<(NodeId, u32, Option<NodeId>)>, Vec<u32>);
        let mut parallel_string_batches: Vec<ParallelStringBatch> = Vec::new();
        let mut parallel_accessor_nodes: Vec<NodeId> = Vec::new();
        if can_parallel {
            let root_chars = parallel_parse::root_source_chars(&compiler.ast, root);
            let raw_units = parallel_parse::statement_units(&compiler.ast, root);
            let split_iifes = root_chars >= 250_000
                && (raw_units.len() < 64
                    || raw_units.iter().any(|&u| {
                        (u.get_length(&compiler.ast).max(0) as usize).saturating_mul(12)
                            >= root_chars
                    }));
            let units = expand_rename_props_units(&compiler.ast, &raw_units, split_iifes);
            let total_weight: u64 = units.iter().map(|u| u.weight(&compiler.ast)).sum();
            let approx_batches = ((total_weight / 4096) as usize).max(1).min(units.len());
            let threads = parallel_parse::parallel_thread_count_for_chars(
                approx_batches,
                1,
                root_chars,
                500_000,
                8,
            );
            let batches = pack_rename_props_batches(&compiler.ast, &units, total_weight, threads);
            if mode == RenamePropsParallelMode::Verify {
                let (constructor_externed, parallel_batches) = {
                    let externed_filter = ExternedNameFilter::new(&self.externed_names);
                    let constructor_externed =
                        externed_filter.contains(&JsString::from("constructor"));
                    let parallel_batches = run_parallel_process_properties(
                        &compiler.ast,
                        compiler.get_coding_convention(),
                        &externed_filter,
                        &batches,
                        threads.max(2),
                    );
                    (constructor_externed, parallel_batches)
                };
                // Run authoritative serial traversal on `self`.
                NodeTraversal::traverse(
                    compiler,
                    root,
                    &mut ProcessProperties {
                        this: self,
                        current_private_scope: None,
                    },
                );
                if let Some(p_batches) = parallel_batches {
                    let saw_ctor = p_batches.iter().any(|b| b.saw_es6_constructor);
                    if constructor_externed || !saw_ctor {
                        let mut p_properties = Vec::<Property>::new();
                        let mut p_quoted = IndexSet::<JsString>::default();
                        let mut p_calls = IndexMap::<NodeId, NodeId>::default();
                        let mut p_to_remove = Vec::new();
                        let mut p_private_scopes = Vec::new();
                        let (p_node_batches, p_accessors) = merge_parallel_props(
                            p_batches,
                            &mut p_properties,
                            &mut p_quoted,
                            &mut p_calls,
                            &mut p_to_remove,
                            &mut p_private_scopes,
                            None,
                        );
                        parallel_accessor_nodes = p_accessors;
                        let mut p_string_nodes = Vec::new();
                        for (nodes, remap) in p_node_batches {
                            for (n, local_idx, cs) in nodes {
                                p_string_nodes.push((n, remap[local_idx as usize] as usize, cs));
                            }
                        }
                        assert_eq!(
                            p_properties.len(),
                            self.properties.len(),
                            "CLOSURE_RS_RENAME_PROPS_PARALLEL=verify: property_map len mismatch"
                        );
                        for (i, (pp, sp)) in
                            p_properties.iter().zip(self.properties.iter()).enumerate()
                        {
                            assert_eq!(
                                (&pp.old_name, pp.num_occurrences),
                                (&sp.old_name, sp.num_occurrences),
                                "CLOSURE_RS_RENAME_PROPS_PARALLEL=verify: property_map[{i}] mismatch"
                            );
                        }
                        assert_eq!(
                            p_string_nodes.len(),
                            self.string_nodes_to_rename.len(),
                            "CLOSURE_RS_RENAME_PROPS_PARALLEL=verify: string_nodes_to_rename len mismatch"
                        );
                        for (&(pn, pidx, pcs), &(sn, sidx, _)) in p_string_nodes
                            .iter()
                            .zip(self.string_nodes_to_rename.iter())
                        {
                            assert_eq!(
                                (pn, pidx),
                                (sn, sidx),
                                "CLOSURE_RS_RENAME_PROPS_PARALLEL=verify: string_nodes_to_rename mismatch"
                            );
                            if pcs.is_some() {
                                let expected_cs = ChangeTracker::get_enclosing_change_scope_root(
                                    &compiler.ast,
                                    pn.get_parent(&compiler.ast),
                                );
                                assert_eq!(
                                    pcs, expected_cs,
                                    "CLOSURE_RS_RENAME_PROPS_PARALLEL=verify: change_scope mismatch"
                                );
                            }
                        }
                        assert_eq!(
                            p_quoted, self.quoted_names,
                            "CLOSURE_RS_RENAME_PROPS_PARALLEL=verify: quoted_names mismatch"
                        );
                        assert_eq!(
                            p_calls, self.call_node_to_parent_map,
                            "CLOSURE_RS_RENAME_PROPS_PARALLEL=verify: call_node_to_parent_map mismatch"
                        );
                        assert_eq!(
                            p_to_remove, self.to_remove,
                            "CLOSURE_RS_RENAME_PROPS_PARALLEL=verify: to_remove mismatch"
                        );
                        assert_eq!(
                            p_private_scopes.len(),
                            self.private_scopes_in_pre_order.len(),
                            "CLOSURE_RS_RENAME_PROPS_PARALLEL=verify: private_scopes len mismatch"
                        );
                        for (i, (ps, ss)) in p_private_scopes
                            .iter()
                            .zip(self.private_scopes_in_pre_order.iter())
                            .enumerate()
                        {
                            assert_eq!(
                                ps.enclosing, ss.enclosing,
                                "CLOSURE_RS_RENAME_PROPS_PARALLEL=verify: private_scope[{i}].enclosing mismatch"
                            );
                            assert_eq!(
                                ps.declared_properties.len(),
                                ss.declared_properties.len(),
                                "CLOSURE_RS_RENAME_PROPS_PARALLEL=verify: private_scope[{i}] len mismatch"
                            );
                            for ((pk, pp), (sk, sp)) in ps
                                .declared_properties
                                .iter()
                                .zip(ss.declared_properties.iter())
                            {
                                assert_eq!(
                                    (pk, &pp.old_name, &pp.nodes_to_rename, pp.filtered_out),
                                    (sk, &sp.old_name, &sp.nodes_to_rename, sp.filtered_out),
                                    "CLOSURE_RS_RENAME_PROPS_PARALLEL=verify: private_scope[{i}] prop mismatch"
                                );
                            }
                        }
                    }
                }
            } else {
                let (constructor_externed, parallel_batches) = {
                    let externed_filter = ExternedNameFilter::new(&self.externed_names);
                    let constructor_externed =
                        externed_filter.contains(&JsString::from("constructor"));
                    let parallel_batches = if threads >= 2 {
                        run_parallel_process_properties(
                            &compiler.ast,
                            compiler.get_coding_convention(),
                            &externed_filter,
                            &batches,
                            threads,
                        )
                    } else {
                        Some(vec![run_worker_props_batch(
                            &compiler.ast,
                            compiler.get_coding_convention(),
                            &externed_filter,
                            &units,
                        )])
                    };
                    (constructor_externed, parallel_batches)
                };
                if let Some(p_batches) = parallel_batches {
                    let saw_ctor = p_batches.iter().any(|b| b.saw_es6_constructor);
                    if constructor_externed || !saw_ctor {
                        let (node_batches, accessors) = merge_parallel_props(
                            p_batches,
                            &mut self.properties,
                            &mut self.quoted_names,
                            &mut self.call_node_to_parent_map,
                            &mut self.to_remove,
                            &mut self.private_scopes_in_pre_order,
                            Some(compiler),
                        );
                        parallel_string_batches = node_batches;
                        parallel_accessor_nodes = accessors;
                        ran_parallel = true;
                    }
                }
            }
        }
        if !ran_parallel && mode != RenamePropsParallelMode::Verify {
            NodeTraversal::traverse(
                compiler,
                root,
                &mut ProcessProperties {
                    this: self,
                    current_private_scope: None,
                },
            );
        }

        // Rust-only (performance divergence): clone `externed_names`'s hash table directly instead
        // of re-hashing every extern property name into a fresh `IndexSet`.
        let mut reserved_names: IndexSet<JsString> = self.externed_names.clone();
        reserved_names.reserve(self.quoted_names.len());
        reserved_names.extend(self.quoted_names.iter().cloned());
        let reserved_names: ReservedNames = Arc::new(RwLock::new(reserved_names));

        // Assign names, sorted by descending frequency to minimize code size.
        // Rust-only (performance divergence): pack `(Reverse(freq), prefix8_u64, idx)` into a
        // cache-resident 16-byte key array so >99% of sort comparisons avoid chasing `JsString`
        // pointers; ties fall back to `old_name.compare_to` for a strict total order.
        let properties = &self.properties;
        let mut sort_keys: Vec<(std::cmp::Reverse<i32>, u64, u32)> = properties
            .iter()
            .enumerate()
            .map(|(i, p)| {
                (
                    std::cmp::Reverse(p.num_occurrences),
                    pack_ascii_prefix8_u64(&p.old_name),
                    i as u32,
                )
            })
            .collect();
        sort_keys.sort_unstable_by(|a, b| {
            a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)).then_with(|| {
                properties[a.2 as usize]
                    .old_name
                    .compare_to(&properties[b.2 as usize].old_name)
                    .cmp(&0)
            })
        });
        let props_by_freq: Vec<usize> = sort_keys.into_iter().map(|(_, _, i)| i as usize).collect();

        // First, try and reuse as many property names from the previous compilation
        // as possible.
        if self.prev_used_property_map.is_some() {
            self.reuse_property_names(&reserved_names, &props_by_freq);
        }

        self.generate_names(&props_by_freq, &reserved_names);

        // Update the string nodes.
        // Rust-only (performance divergence): deduplicate change-scope reports via pre-captured
        // enclosing change scopes instead of walking parent/externs chains on every renamed node,
        // and use compact L1-resident per-batch new-name slices instead of probing `properties`.
        let has_filtered = !self.filtered_out_names.is_empty();
        let report_each = compiler.get_change_tracker_ref().change_times_are_shown();
        let mut last_cs: Option<NodeId> = None;
        let mut reported_cs: LookupSet<NodeId> = LookupSet::default();
        if ran_parallel && !has_filtered {
            let global_new_names: Vec<Option<JsString>> = self
                .properties
                .iter()
                .map(|p| {
                    p.new_name
                        .as_ref()
                        .filter(|new_name| **new_name != p.old_name)
                        .cloned()
                })
                .collect();
            let mut batch_new: Vec<Option<&JsString>> = Vec::new();
            for (nodes, remap) in parallel_string_batches {
                batch_new.clear();
                batch_new.extend(
                    remap
                        .iter()
                        .map(|&g_idx| global_new_names[g_idx as usize].as_ref()),
                );
                for (n, local_idx, change_scope) in nodes {
                    if let Some(new_name) = batch_new[local_idx as usize] {
                        n.set_string(compiler, new_name.clone());
                        if let Some(cs) = change_scope {
                            if last_cs != Some(cs) || report_each {
                                last_cs = Some(cs);
                                if reported_cs.insert(cs) || report_each {
                                    compiler.report_change_to_change_scope(cs);
                                }
                            }
                        } else {
                            compiler.report_change_to_enclosing_scope(n);
                        }
                    }
                }
            }
        } else {
            for &(n, prop_idx, change_scope) in &self.string_nodes_to_rename {
                let p = &self.properties[prop_idx];
                if let Some(new_name) = &p.new_name {
                    let old_name = n.get_string_ref(compiler);
                    if has_filtered && self.filtered_out_names.contains(old_name) {
                        continue;
                    }
                    check_state!(*old_name == p.old_name);
                    let changed = *new_name != *old_name;
                    n.set_string(compiler, new_name.clone());
                    if changed {
                        if let Some(cs) = change_scope {
                            if last_cs != Some(cs) || report_each {
                                last_cs = Some(cs);
                                if reported_cs.insert(cs) || report_each {
                                    compiler.report_change_to_change_scope(cs);
                                }
                            }
                        } else {
                            compiler.report_change_to_enclosing_scope(n);
                        }
                    }
                }
            }
        }

        self.rename_private_properties(compiler);

        // Update the call nodes.
        if !self.call_node_to_parent_map.is_empty() {
            self.ensure_property_map_index();
            for (call, parent) in self.call_node_to_parent_map.clone() {
                let first_arg = call.get_second_child(compiler).unwrap();
                let mut sb: Vec<u16> = Vec::new();
                for old_name in dot_splitter_split(&first_arg.get_string(compiler)) {
                    let p = self
                        .property_map_index
                        .get(&old_name)
                        .map(|&idx| &self.properties[idx]);
                    let replacement;
                    if let Some(p) = p
                        && let Some(new_name) = &p.new_name
                    {
                        check_state!(old_name == p.old_name);
                        if self.filtered_out_names.contains(&old_name) {
                            replacement = old_name;
                        } else {
                            replacement = new_name.clone();
                        }
                    } else {
                        replacement = old_name;
                    }
                    if !sb.is_empty() {
                        sb.push(u16::from(b'.'));
                    }
                    sb.extend_from_slice(replacement.as_units());
                }
                let string = IR::string(compiler, JsString::from_units(sb));
                call.replace_with(compiler, string);
                compiler.report_change_to_enclosing_scope(parent);
            }
        }

        // Complete queued removals.
        for n in self.to_remove.clone() {
            let parent = n.get_parent(compiler).unwrap();
            compiler.report_change_to_enclosing_scope(n);
            n.detach(compiler);
            NodeUtil::mark_functions_deleted(compiler, n);
            if !parent.has_children(compiler) && !parent.is_script(compiler) {
                parent.detach(compiler);
            }
        }

        compiler.set_life_cycle_stage(LifeCycleStage::NORMALIZED_OBFUSCATED);
        // This pass may rename getter or setter properties.
        // Rust-only (performance divergence): when all 5 descriptor keywords (`get`, `set`,
        // `create`, `defineProperty`, `defineProperties`) are externed and no AST structure changed,
        // no new accessor sites can appear or disappear, so resolve the post-rename names of the
        // accessor sites recorded during our parallel walk instead of re-walking the entire JS AST.
        let can_precompute_accessors = (ran_parallel || mode == RenamePropsParallelMode::Verify)
            && self.call_node_to_parent_map.is_empty()
            && self.to_remove.is_empty()
            && compiler
                .get_options()
                .get_assume_properties_are_statically_analyzable()
            && ["get", "set", "create", "defineProperty", "defineProperties"]
                .iter()
                .all(|&s| self.externed_names.contains(&JsString::from(s)));
        if can_precompute_accessors {
            let mut js_accessors: Vec<(JsString, PropertyAccessKind)> = Vec::new();
            {
                let ast = &compiler.ast;
                for &n in &parallel_accessor_nodes {
                    match n.get_token(ast) {
                        Token::GETTER_DEF => {
                            js_accessors.push((n.get_string(ast), PropertyAccessKind::GETTER_ONLY));
                        }
                        Token::SETTER_DEF => {
                            js_accessors.push((n.get_string(ast), PropertyAccessKind::SETTER_ONLY));
                        }
                        Token::CALL => {
                            GatherGetterAndSetterProperties::collect_accessors_from_call(
                                ast,
                                n,
                                &mut |k, v| js_accessors.push((k, v)),
                            );
                        }
                        _ => {}
                    }
                }
            }
            if mode == RenamePropsParallelMode::Verify {
                let expected = GatherGetterAndSetterProperties::gather(compiler, root);
                let mut actual = IndexMap::<JsString, PropertyAccessKind>::default();
                for (name, kind) in &js_accessors {
                    match actual.get_mut(name) {
                        Some(existing) => *existing = existing.union_with(*kind),
                        None => {
                            actual.insert(name.clone(), *kind);
                        }
                    }
                }
                assert!(
                    actual.iter().eq(expected.iter()),
                    "CLOSURE_RS_RENAME_PROPS_PARALLEL=verify: precomputed JS accessors mismatch"
                );
                GatherGetterAndSetterProperties::update(compiler, externs, root);
            } else {
                GatherGetterAndSetterProperties::update_with_precomputed_js(
                    compiler,
                    externs,
                    root,
                    js_accessors,
                );
            }
        } else {
            GatherGetterAndSetterProperties::update(compiler, externs, root);
        }
    }

    /// Runs through the list of properties and renames as many as possible with names from the
    /// previous compilation. Also, updates reservedNames with the set of reused names.
    // port: RenameProperties#reusePropertyNames
    fn reuse_property_names(&mut self, reserved_names: &ReservedNames, all_props: &[usize]) {
        let prev_used_property_map = self.prev_used_property_map.clone().unwrap();
        for &prop in all_props {
            // Check if this node can reuse a name from a previous compilation - if
            // it can set the newName for the property too.
            let prev_name = prev_used_property_map.lookup_new_name(&self.properties[prop].old_name);
            if !self.generate_pseudo_names
                && let Some(prev_name) = prev_name
            {
                // We can reuse prevName if it's not reserved.
                if reserved_names.read().unwrap().contains(&prev_name) {
                    continue;
                }

                let interned = RhinoStringPool::add_or_get(prev_name);
                self.properties[prop].new_name = Some(interned.clone());
                reserved_names.write().unwrap().insert(interned);
            }
        }
    }

    /// Generates new names for properties.
    // port: RenameProperties#generateNames
    fn generate_names(&mut self, props: &[usize], reserved_names: &ReservedNames) {
        self.name_generator
            .reset_with_first_and_non_first_characters(
                reserved_names.clone(),
                JsString::from(""),
                &self.reserved_first_characters,
                &self.reserved_non_first_characters,
            );
        if !self.generate_pseudo_names
            && let Some(dng) = (&mut *self.name_generator as &mut dyn std::any::Any)
                .downcast_mut::<DefaultNameGenerator>()
        {
            let needed = props
                .iter()
                .filter(|&&p| self.properties[p].new_name.is_none())
                .count();
            let mut generated = Vec::with_capacity(needed);
            // `reserved_names` is a local Arc dropped after `process` unless inspected via
            // `replay_fields()` on `new_with_filter` test instances.
            dng.generate_next_names_interned(needed, &mut generated, self.has_custom_filter);
            let mut gen_iter = generated.into_iter();
            for &p in props {
                if self.properties[p].new_name.is_none() {
                    self.properties[p].new_name = gen_iter.next();
                }
            }
            return;
        }
        for &p in props {
            if self.generate_pseudo_names {
                let new_name = RhinoStringPool::add_or_get(
                    JsString::from("$")
                        .concat(&self.properties[p].old_name)
                        .concat(&JsString::from("$")),
                );
                self.properties[p].new_name = Some(new_name);
            } else {
                // If we haven't already given this property a reusable name.
                if self.properties[p].new_name.is_none() {
                    let generated =
                        RhinoStringPool::add_or_get(self.name_generator.generate_next_name());
                    self.properties[p].new_name = Some(generated);
                }
            }
            reserved_names
                .write()
                .unwrap()
                .insert(self.properties[p].new_name.clone().unwrap());
        }
    }

    /// Renames `#private` properties per declaring class in a separate `#` namespace (`#a`, `#b`,
    /// ...), reserving names used by enclosing classes so nested classes do not shadow outer `#`
    /// names.
    // port: RenameProperties#renamePrivateProperties
    fn rename_private_properties(&mut self, compiler: &mut AbstractCompiler) {
        // Propagate filtered-out private names up to enclosing classes so an outer class never picks
        // a name that an inner class kept verbatim (which would shadow outer references inside inner).
        for scope in 0..self.private_scopes_in_pre_order.len() {
            let filtered_base_names: Vec<JsString> = self.private_scopes_in_pre_order[scope]
                .declared_properties
                .values()
                .filter(|prop| prop.filtered_out)
                .map(|prop| prop.old_name.substring_from(1))
                .collect();
            for base_name in filtered_base_names {
                let mut anc = Some(scope);
                while let Some(a) = anc {
                    let ancestor = &mut self.private_scopes_in_pre_order[a];
                    ancestor.used_base_names.insert(base_name.clone());
                    anc = ancestor.enclosing;
                }
            }
        }

        // byFreq: the number of nodes to rename, descending, then the old name.
        let by_freq = |p1: &PrivateProperty, p2: &PrivateProperty| {
            p2.nodes_to_rename
                .len()
                .cmp(&p1.nodes_to_rename.len())
                .then_with(|| p1.old_name.compare_to(&p2.old_name).cmp(&0))
        };

        for scope in 0..self.private_scopes_in_pre_order.len() {
            if self.private_scopes_in_pre_order[scope]
                .declared_properties
                .is_empty()
            {
                continue;
            }
            // The declared names of a scope are distinct, so `byFreq` orders them strictly (Java
            // adds them to a TreeSet).
            let mut props_by_freq: Vec<usize> = (0..self.private_scopes_in_pre_order[scope]
                .declared_properties
                .len())
                .filter(|&i| {
                    let prop = &self.private_scopes_in_pre_order[scope].declared_properties[i];
                    !prop.filtered_out && !prop.nodes_to_rename.is_empty()
                })
                .collect();
            {
                let declared = &self.private_scopes_in_pre_order[scope].declared_properties;
                props_by_freq.sort_by(|&a, &b| by_freq(&declared[a], &declared[b]));
            }

            if !self.generate_pseudo_names {
                let mut reserved_base_names: IndexSet<JsString> = self.private_scopes_in_pre_order
                    [scope]
                    .used_base_names
                    .clone();
                let mut anc = self.private_scopes_in_pre_order[scope].enclosing;
                while let Some(a) = anc {
                    let ancestor = &self.private_scopes_in_pre_order[a];
                    reserved_base_names.extend(ancestor.used_base_names.iter().cloned());
                    anc = ancestor.enclosing;
                }
                self.name_generator
                    .reset_with_first_and_non_first_characters(
                        Arc::new(RwLock::new(reserved_base_names)),
                        JsString::from(""),
                        &self.reserved_first_characters,
                        &self.reserved_non_first_characters,
                    );
            }

            for prop in props_by_freq {
                let old_name = self.private_scopes_in_pre_order[scope].declared_properties[prop]
                    .old_name
                    .clone();
                let new_name = if self.generate_pseudo_names {
                    RhinoStringPool::add_or_get(
                        JsString::from("#$")
                            .concat(&old_name.substring_from(1))
                            .concat(&JsString::from("$")),
                    )
                } else {
                    let base_name = self.name_generator.generate_next_name();
                    let new_name =
                        RhinoStringPool::add_or_get(JsString::from("#").concat(&base_name));
                    self.private_scopes_in_pre_order[scope]
                        .used_base_names
                        .insert(base_name);
                    new_name
                };
                let changed = new_name != old_name;
                for &n in &self.private_scopes_in_pre_order[scope].declared_properties[prop]
                    .nodes_to_rename
                {
                    n.set_string(compiler, new_name.clone());
                    if changed {
                        compiler.report_change_to_enclosing_scope(n);
                    }
                }
            }
        }
    }

    /// Rust-only: the field values the test harness reads reflectively.
    pub fn replay_fields(&self) -> RenamePropertiesReplayFields<'_> {
        RenamePropertiesReplayFields {
            generate_pseudo_names: self.generate_pseudo_names,
            prev_used_property_map: self.prev_used_property_map.as_ref(),
            reserved_first_characters: &self.reserved_first_characters,
            reserved_non_first_characters: &self.reserved_non_first_characters,
            externed_names: &self.externed_names,
            quoted_names: &self.quoted_names,
            name_generator: &*self.name_generator,
        }
    }

    /// Gets the property renaming map (the "answer key").
    ///
    /// Returns a mapping from original names to new names
    // port: RenameProperties#getPropertyMap
    pub fn get_property_map(&self) -> VariableMap {
        let mut map: IndexMap<JsString, JsString> =
            IndexMap::with_capacity_and_hasher(self.properties.len(), Default::default());
        for p in &self.properties {
            if let Some(new_name) = &p.new_name {
                // ImmutableMap.Builder#buildOrThrow: duplicate keys throw; property names are
                // unique keys of propertyMap.
                map.insert(p.old_name.clone(), new_name.clone());
            }
        }
        VariableMap::new(&map)
    }

    fn ensure_property_map_index(&mut self) {
        if self.property_map_index.len() != self.properties.len() {
            self.property_map_index.clear();
            self.property_map_index.reserve(self.properties.len());
            for (idx, p) in self.properties.iter().enumerate() {
                self.property_map_index.insert(p.old_name.clone(), idx);
            }
        }
    }

    /// If a property node is eligible for renaming, stashes a reference to it and increments the
    /// property name's access count.
    // port: RenameProperties.ProcessProperties#maybeMarkCandidate
    fn maybe_mark_candidate(&mut self, ast: &Ast, n: NodeId, current_private_scope: Option<usize>) {
        let name = n.get_string_ref(ast);
        if n.is_private_identifier(ast) {
            // Private names are scoped to their class, so they can't collide with extern names.
            let Some((scope, index)) = self.resolve_private_property(current_private_scope, name)
            else {
                return;
            };
            let filtered_out = !(self.property_rename_eligibility_filter)(ast, n);
            let prop = &mut self.private_scopes_in_pre_order[scope].declared_properties[index];
            if filtered_out {
                prop.filtered_out = true;
            }
            prop.nodes_to_rename.push(n);
            return;
        }
        if self.externed_names.contains(name) {
            return;
        }
        if !(self.property_rename_eligibility_filter)(ast, n) {
            self.filtered_out_names.insert(name.clone());
        }
        let prop_idx = self.count_property_occurrence_ref(name);
        self.string_nodes_to_rename.push((n, prop_idx, None));
    }

    /// The scope and the index in its declared properties of the `#private` property `name`
    /// refers to: the innermost enclosing class that declares it.
    // port: RenameProperties.ProcessProperties#resolvePrivateProperty
    fn resolve_private_property(
        &self,
        current_private_scope: Option<usize>,
        name: &JsString,
    ) -> Option<(usize, usize)> {
        let mut s = current_private_scope;
        while let Some(scope) = s {
            let private_scope = &self.private_scopes_in_pre_order[scope];
            if let Some(index) = private_scope.declared_properties.get_index_of(name) {
                return Some((scope, index));
            }
            s = private_scope.enclosing;
        }
        None
    }

    /// Counts references to property names that occur in a special function call.
    // port: RenameProperties.ProcessProperties#countCallCandidates
    fn count_call_candidates(&mut self, t: &mut NodeTraversal<'_>, call_node: NodeId) {
        let fn_name = call_node.get_first_child(t).unwrap().get_string(t);
        let first_arg = call_node.get_second_child(t).unwrap();
        if !first_arg.is_string_lit(t) {
            t.report(call_node, &BAD_CALL, &[&fn_name.to_string()]);
            return;
        }

        for name in dot_splitter_split(&first_arg.get_string(t)) {
            if !TokenStream::is_js_identifier(&name) {
                t.report(call_node, &BAD_ARG, &[&fn_name.to_string()]);
                continue;
            }
            if !self.externed_names.contains(&name) {
                self.count_property_occurrence_ref(&name);
            }
        }
    }

    /// Increments the occurrence count for a property name.
    /// Rust-only (performance divergence): avoids cloning `JsString` when the property is already
    /// in `properties`.
    // port: RenameProperties.ProcessProperties#countPropertyOccurrence
    fn count_property_occurrence_ref(&mut self, name: &JsString) -> usize {
        if let Some(&idx) = self.property_map_index.get(name) {
            self.properties[idx].num_occurrences += 1;
            return idx;
        }
        let owned = name.clone();
        let idx = self.properties.len();
        let mut prop = Property::new(owned.clone());
        prop.num_occurrences = 1;
        self.properties.push(prop);
        self.property_map_index.insert(owned, idx);
        idx
    }
}

impl CompilerPass for RenameProperties {
    fn process(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, root: NodeId) {
        RenameProperties::process(self, compiler, externs, root);
    }
}

/// A traversal callback that collects property names and counts how frequently each property name
/// occurs.
struct ProcessProperties<'a> {
    this: &'a mut RenameProperties,
    /// The innermost class around the visited node, as an index into
    /// `privateScopesInPreOrder`.
    current_private_scope: Option<usize>,
}

impl ProcessProperties<'_> {
    /// `compiler.getCodingConvention().isPropertyRenameFunction(n)`.
    fn is_property_rename_function(t: &mut NodeTraversal<'_>, n: NodeId) -> bool {
        let compiler = t.get_compiler();
        compiler
            .get_coding_convention()
            .is_property_rename_function(compiler, n)
    }
}

impl Callback for ProcessProperties<'_> {
    // port: RenameProperties.ProcessProperties#shouldTraverse
    fn should_traverse(
        &mut self,
        t: &mut NodeTraversal<'_>,
        n: NodeId,
        _parent: Option<NodeId>,
    ) -> bool {
        if n.is_class_members(t) {
            let scope = self.this.private_scopes_in_pre_order.len();
            self.this
                .private_scopes_in_pre_order
                .push(PrivateClassScope::new(self.current_private_scope));
            self.current_private_scope = Some(scope);
            let mut member = n.get_first_child(t);
            while let Some(m) = member {
                // Private names are scoped to their class, so they can't collide with extern names.
                if m.is_private_identifier(t) {
                    let name = m.get_string_ref(t);
                    if !self.this.private_scopes_in_pre_order[scope]
                        .declared_properties
                        .contains_key(name)
                    {
                        let owned = name.clone();
                        self.this.private_scopes_in_pre_order[scope]
                            .declared_properties
                            .insert(owned.clone(), PrivateProperty::new(owned));
                    }
                }
                member = m.get_next(t);
            }
        }
        true
    }

    // port: RenameProperties.ProcessProperties#visit
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, parent: Option<NodeId>) {
        let current_private_scope = self.current_private_scope;
        match n.get_token(t) {
            Token::CLASS_MEMBERS => {
                let scope = check_not_null!(self.current_private_scope);
                self.current_private_scope = self.this.private_scopes_in_pre_order[scope].enclosing;
            }
            Token::GETPROP | Token::OPTCHAIN_GETPROP | Token::MEMBER_FIELD_DEF => {
                self.this.maybe_mark_candidate(t, n, current_private_scope)
            }
            Token::IN => {
                // In `#field in obj`, the LHS is a NAME node with a private identifier that must be
                // renamed together with the class's `#field` declaration and accesses. The LHS of
                // `this.#field in obj` is a GETPROP, which was already visited.
                let lhs = n.get_first_child(t).unwrap();
                if lhs.is_name(t) && lhs.is_private_identifier(t) {
                    self.this
                        .maybe_mark_candidate(t, lhs, current_private_scope);
                }
            }
            Token::GETELEM | Token::OPTCHAIN_GETELEM => {
                // If this is a quoted property access (e.g. x['myprop']), we need to
                // ensure that we never rename some other property in a way that
                // could conflict with this quoted name.
                let child = n.get_last_child(t);
                if let Some(child) = child
                    && child.is_string_lit(t)
                {
                    let name = child.get_string_ref(t);
                    if !self.this.quoted_names.contains(name) {
                        self.this.quoted_names.insert(name.clone());
                    }
                }
            }
            Token::CALL => {
                // We replace property renaming function calls with a string
                // containing the renamed property.
                let fn_name = n.get_first_child(t).unwrap();

                if Self::is_property_rename_function(t, fn_name) {
                    self.this.call_node_to_parent_map.insert(n, parent.unwrap());
                    self.this.count_call_candidates(t, n);
                    let string_argument = n.get_second_child(t).unwrap();
                    if !(self.this.property_rename_eligibility_filter)(t, n) {
                        for name in dot_splitter_split(&string_argument.get_string(t)) {
                            self.this.filtered_out_names.insert(name);
                        }
                    }
                }
            }
            Token::MEMBER_FUNCTION_DEF => {
                check_state!(!n.is_quoted_string_key(t));
                if NodeUtil::is_es6_constructor_member_function_def(t, n) {
                    let name = n.get_string_ref(t);
                    if !self.this.externed_names.contains(name) {
                        self.this.externed_names.insert(name.clone());
                    }
                } else {
                    self.this.maybe_mark_candidate(t, n, current_private_scope);
                }
            }
            Token::GETTER_DEF | Token::SETTER_DEF | Token::STRING_KEY => {
                if n.is_quoted_string_key(t) {
                    // Ensure that we never rename some other property in a way
                    // that could conflict with this quoted key.
                    let name = n.get_string_ref(t);
                    if !self.this.quoted_names.contains(name) {
                        self.this.quoted_names.insert(name.clone());
                    }
                } else {
                    self.this.maybe_mark_candidate(t, n, current_private_scope);
                }
            }
            Token::FUNCTION => {
                let parent = parent.unwrap();
                // We eliminate any stub implementations of JSCompiler_renameProperty
                // that we encounter.
                if NodeUtil::is_function_declaration(t, n) {
                    let name = n.get_first_child(t).unwrap().get_string_ref(t);
                    if *name == NodeUtil::JSC_PROPERTY_NAME_FN {
                        self.this.to_remove.push(n);
                    }
                } else if parent.is_name(t)
                    && *parent.get_string_ref(t) == NodeUtil::JSC_PROPERTY_NAME_FN
                {
                    let var_node = parent.get_parent(t).unwrap();
                    if var_node.is_var(t) {
                        self.this.to_remove.push(parent);
                    }
                } else if NodeUtil::is_function_expression(t, n)
                    && parent.is_assign(t)
                    && parent.get_first_child(t).unwrap().is_get_prop(t) // JSCompiler does not handle optional calls to property rename
                    // function
                    && Self::is_property_rename_function(t, parent.get_first_child(t).unwrap())
                {
                    let expr_result = parent.get_parent(t).unwrap();
                    if expr_result.is_expr_result(t)
                        && NodeUtil::is_statement_block(t, expr_result.get_parent(t).unwrap())
                        && expr_result.get_first_child(t).unwrap().is_assign(t)
                    {
                        self.this.to_remove.push(expr_result);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Encapsulates the information needed for renaming a property.
struct Property {
    old_name: JsString,
    new_name: Option<JsString>,
    num_occurrences: i32,
}

impl Property {
    // port: RenameProperties.Property#Property
    fn new(name: JsString) -> Self {
        Self {
            old_name: name,
            new_name: None,
            num_occurrences: 0,
        }
    }
}

/// Lexical scope of `#private` properties declared on a single `class`.
struct PrivateClassScope {
    /// The scope of the class around this one, as an index into `privateScopesInPreOrder`.
    enclosing: Option<usize>,
    declared_properties: IndexMap<JsString, PrivateProperty>,
    used_base_names: IndexSet<JsString>,
}

impl PrivateClassScope {
    // port: RenameProperties.PrivateClassScope#PrivateClassScope
    fn new(enclosing: Option<usize>) -> Self {
        Self {
            enclosing,
            declared_properties: IndexMap::default(),
            used_base_names: IndexSet::default(),
        }
    }
}

/// Encapsulates a `#private` property within its declaring `class`.
struct PrivateProperty {
    old_name: JsString,
    nodes_to_rename: Vec<NodeId>,
    filtered_out: bool,
}

impl PrivateProperty {
    // port: RenameProperties.PrivateProperty#PrivateProperty
    fn new(old_name: JsString) -> Self {
        Self {
            old_name,
            nodes_to_rename: Vec::new(),
            filtered_out: false,
        }
    }
}

// ---------------------------------------------------------------------------
// Rust-only (performance divergence): parallel ProcessProperties on `&Ast` workers.
// ---------------------------------------------------------------------------

#[inline]
fn pack_ascii_prefix8_u64(s: &JsString) -> u64 {
    let u = s.as_units();
    let mut key = 0u64;
    let n = u.len().min(8);
    let mut i = 0;
    while i < n {
        let c = u[i];
        let b = if c < 128 { c as u64 } else { 128 };
        key |= b << ((7 - i) * 8);
        i += 1;
    }
    key
}

const MAX_EXTERN_POOL_BIT_ID: u32 = 1 << 20;

struct ExternedNameFilter<'a> {
    pool_bits: Vec<u64>,
    max_bit_id: u32,
    all_in_bits: bool,
    fallback: &'a IndexSet<JsString>,
}

impl<'a> ExternedNameFilter<'a> {
    fn new(externed_names: &'a IndexSet<JsString>) -> Self {
        let mut max_id = 0u32;
        let mut has_any = false;
        let mut all_in_bits = true;
        for name in externed_names {
            if let Some(id) = name.interned_pool_id()
                && id < MAX_EXTERN_POOL_BIT_ID
            {
                has_any = true;
                if id > max_id {
                    max_id = id;
                }
            } else {
                all_in_bits = false;
            }
        }
        let (pool_bits, max_bit_id) = if has_any {
            let limit = max_id + 1;
            let mut bits = vec![0u64; ((limit as usize) + 63) >> 6];
            for name in externed_names {
                if let Some(id) = name.interned_pool_id()
                    && id < limit
                {
                    bits[(id >> 6) as usize] |= 1u64 << (id & 63);
                }
            }
            (bits, limit)
        } else {
            (Vec::new(), 0)
        };
        Self {
            pool_bits,
            max_bit_id,
            all_in_bits,
            fallback: externed_names,
        }
    }

    #[inline]
    fn contains(&self, name: &JsString) -> bool {
        if let Some(id) = name.interned_pool_id() {
            if id < self.max_bit_id {
                let hit = (self.pool_bits[(id >> 6) as usize] & (1u64 << (id & 63))) != 0;
                if hit || self.all_in_bits {
                    return hit;
                }
            } else if self.all_in_bits {
                return false;
            }
        }
        self.fallback.contains(name)
    }
}

#[derive(Clone, Copy)]
enum PropsWorkUnit {
    Subtree {
        node: NodeId,
        change_scope: Option<NodeId>,
    },
    VisitOnly {
        node: NodeId,
        parent: Option<NodeId>,
        change_scope: Option<NodeId>,
    },
}

impl PropsWorkUnit {
    #[inline]
    fn weight(&self, ast: &Ast) -> u64 {
        match *self {
            Self::Subtree { node, .. } => (node.get_length(ast).max(64)) as u64,
            Self::VisitOnly { .. } => 64,
        }
    }
}

fn push_split_iife_fn(
    ast: &Ast,
    f: NodeId,
    parent: Option<NodeId>,
    outer_cs: Option<NodeId>,
    out: &mut Vec<PropsWorkUnit>,
) {
    let fn_name = f.get_first_child(ast).unwrap();
    let params = fn_name.get_next(ast).unwrap();
    let body = params.get_next(ast).unwrap();
    out.push(PropsWorkUnit::Subtree {
        node: fn_name,
        change_scope: Some(f),
    });
    out.push(PropsWorkUnit::Subtree {
        node: params,
        change_scope: Some(f),
    });
    let mut stmt = body.get_first_child(ast);
    while let Some(s) = stmt {
        out.push(PropsWorkUnit::Subtree {
            node: s,
            change_scope: Some(f),
        });
        stmt = s.get_next(ast);
    }
    out.push(PropsWorkUnit::VisitOnly {
        node: f,
        parent,
        change_scope: outer_cs,
    });
}

fn expand_rename_props_units(
    ast: &Ast,
    raw_units: &[NodeId],
    split_iifes: bool,
) -> Vec<PropsWorkUnit> {
    let mut out = Vec::with_capacity(raw_units.len());
    let fast_enclosing_cs = |node: NodeId| -> Option<NodeId> {
        let p = node.get_parent(ast)?;
        if p.is_script(ast) {
            Some(p)
        } else {
            ChangeTracker::get_enclosing_change_scope_root(ast, Some(p))
        }
    };
    if !split_iifes {
        for &unit in raw_units {
            out.push(PropsWorkUnit::Subtree {
                node: unit,
                change_scope: fast_enclosing_cs(unit),
            });
        }
        return out;
    }
    for &unit in raw_units {
        let outer_cs = fast_enclosing_cs(unit);
        if unit.get_length(ast) >= 32_768
            && let Some((call, assign_lhs)) = function_vars::unwrap_iife_call(ast, unit)
        {
            let callee = call.get_first_child(ast).unwrap();
            let callee_fn = function_vars::callee_iife_function(ast, callee)
                .filter(|&f| function_vars::splittable_iife_body(ast, f).is_some());
            let any_arg_splittable = {
                let mut a = callee.get_next(ast);
                let mut found = false;
                while let Some(arg) = a {
                    if arg.is_function(ast)
                        && function_vars::splittable_iife_body(ast, arg).is_some()
                    {
                        found = true;
                        break;
                    }
                    a = arg.get_next(ast);
                }
                found
            };
            if callee_fn.is_some() || any_arg_splittable {
                if let Some(lhs) = assign_lhs {
                    out.push(PropsWorkUnit::Subtree {
                        node: lhs,
                        change_scope: outer_cs,
                    });
                }
                if let Some(f) = callee_fn {
                    if callee == f {
                        push_split_iife_fn(ast, f, Some(call), outer_cs, &mut out);
                    } else {
                        push_split_iife_fn(ast, f, Some(callee), outer_cs, &mut out);
                        out.push(PropsWorkUnit::VisitOnly {
                            node: callee,
                            parent: Some(call),
                            change_scope: outer_cs,
                        });
                    }
                } else {
                    out.push(PropsWorkUnit::Subtree {
                        node: callee,
                        change_scope: outer_cs,
                    });
                }
                let mut a = callee.get_next(ast);
                while let Some(arg) = a {
                    if arg.is_function(ast)
                        && function_vars::splittable_iife_body(ast, arg).is_some()
                    {
                        push_split_iife_fn(ast, arg, Some(call), outer_cs, &mut out);
                    } else {
                        out.push(PropsWorkUnit::Subtree {
                            node: arg,
                            change_scope: outer_cs,
                        });
                    }
                    a = arg.get_next(ast);
                }
                out.push(PropsWorkUnit::VisitOnly {
                    node: call,
                    parent: call.get_parent(ast),
                    change_scope: outer_cs,
                });
                continue;
            }
        }
        out.push(PropsWorkUnit::Subtree {
            node: unit,
            change_scope: outer_cs,
        });
    }
    out
}

struct RenamePropsBatch {
    units: Vec<PropsWorkUnit>,
    weight: u64,
}

struct DeferredPropDiag {
    call_node: NodeId,
    is_bad_arg: bool,
    fn_name: String,
}

struct WorkerPropsResult {
    local_props: Vec<(JsString, u32, i32)>,
    string_nodes: Vec<(NodeId, u32, Option<NodeId>)>,
    quoted_names: IndexSet<JsString>,
    call_nodes: Vec<(NodeId, NodeId)>,
    call_diags: Vec<DeferredPropDiag>,
    to_remove: Vec<NodeId>,
    private_scopes: Vec<PrivateClassScope>,
    accessor_nodes: Vec<NodeId>,
    saw_es6_constructor: bool,
}

fn pack_rename_props_batches(
    ast: &Ast,
    units: &[PropsWorkUnit],
    total_weight: u64,
    threads: usize,
) -> Vec<RenamePropsBatch> {
    let target_batches = (threads.max(1) * 8) as u64;
    let target_weight = (total_weight / target_batches).max(4096);
    let max_units_per_batch = (units.len() / target_batches as usize).max(64);
    let mut batches = Vec::new();
    let mut current_units = Vec::new();
    let mut current_weight = 0u64;
    for &unit in units {
        let w = unit.weight(ast);
        if !current_units.is_empty()
            && (current_weight + w > target_weight || current_units.len() >= max_units_per_batch)
        {
            batches.push(RenamePropsBatch {
                units: std::mem::take(&mut current_units),
                weight: current_weight,
            });
            current_weight = 0;
        }
        current_units.push(unit);
        current_weight += w;
        if current_weight >= target_weight {
            batches.push(RenamePropsBatch {
                units: std::mem::take(&mut current_units),
                weight: current_weight,
            });
            current_weight = 0;
        }
    }
    if !current_units.is_empty() {
        batches.push(RenamePropsBatch {
            units: current_units,
            weight: current_weight,
        });
    }
    batches
}

fn run_worker_props_batch(
    ast: &Ast,
    coding_convention: &dyn CodingConvention,
    externed_names: &ExternedNameFilter<'_>,
    units: &[PropsWorkUnit],
) -> WorkerPropsResult {
    let mut worker = WorkerProcessProperties {
        ast,
        coding_convention,
        externed_names,
        current_private_scope: None,
        current_change_scope: None,
        local_pool_map: LookupMap::default(),
        local_other_map: LookupMap::default(),
        out: WorkerPropsResult {
            local_props: Vec::new(),
            string_nodes: Vec::new(),
            quoted_names: IndexSet::default(),
            call_nodes: Vec::new(),
            call_diags: Vec::new(),
            to_remove: Vec::new(),
            private_scopes: Vec::new(),
            accessor_nodes: Vec::new(),
            saw_es6_constructor: false,
        },
    };
    for &unit in units {
        match unit {
            PropsWorkUnit::Subtree { node, change_scope } => {
                worker.current_change_scope = change_scope;
                worker.traverse_node(node, node.get_parent(ast));
            }
            PropsWorkUnit::VisitOnly {
                node,
                parent,
                change_scope,
            } => {
                worker.current_change_scope = change_scope;
                worker.visit_node(node, parent);
            }
        }
    }
    worker.out
}

fn run_parallel_process_properties(
    ast: &Ast,
    coding_convention: &dyn CodingConvention,
    externed_names: &ExternedNameFilter<'_>,
    batches: &[RenamePropsBatch],
    threads: usize,
) -> Option<Vec<WorkerPropsResult>> {
    if batches.is_empty() {
        return Some(Vec::new());
    }
    let mut order: Vec<usize> = (0..batches.len()).collect();
    order.sort_by(|&a, &b| batches[b].weight.cmp(&batches[a].weight));

    let results = parallel_parse::run_scoped_indexed(
        "closure-rename-props",
        threads,
        &order,
        |_, &batch_idx| {
            let batch = &batches[batch_idx];
            Some((
                batch_idx,
                parallel_parse::catch_unwind_quietly(|| {
                    run_worker_props_batch(ast, coding_convention, externed_names, &batch.units)
                }),
            ))
        },
    );

    let mut ordered: Vec<Option<WorkerPropsResult>> = (0..batches.len()).map(|_| None).collect();
    for (_, (batch_idx, res)) in results.into_iter().flatten() {
        ordered[batch_idx] = Some(res?);
    }
    ordered.into_iter().collect()
}

const MAX_PROP_MERGE_POOL_ID: u32 = 1 << 20;

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn merge_parallel_props(
    batches: Vec<WorkerPropsResult>,
    properties: &mut Vec<Property>,
    quoted_names: &mut IndexSet<JsString>,
    call_node_to_parent_map: &mut IndexMap<NodeId, NodeId>,
    to_remove: &mut Vec<NodeId>,
    private_scopes_in_pre_order: &mut Vec<PrivateClassScope>,
    mut compiler_for_diags: Option<&mut AbstractCompiler>,
) -> (
    Vec<(Vec<(NodeId, u32, Option<NodeId>)>, Vec<u32>)>,
    Vec<NodeId>,
) {
    let mut max_pool_id = 0u32;
    let mut has_pool_id = false;
    let mut has_fallback = false;
    for batch in &batches {
        for &(_, pool_id, _) in &batch.local_props {
            if pool_id < MAX_PROP_MERGE_POOL_ID {
                has_pool_id = true;
                if pool_id > max_pool_id {
                    max_pool_id = pool_id;
                }
            } else {
                has_fallback = true;
            }
        }
    }
    let mut pool_to_prop_idx: Vec<u32> = if has_pool_id {
        let mut table = vec![u32::MAX; (max_pool_id as usize) + 1];
        for (idx, p) in properties.iter().enumerate() {
            if let Some(id) = p.old_name.interned_pool_id()
                && (id as usize) < table.len()
            {
                table[id as usize] = idx as u32;
            }
        }
        table
    } else {
        Vec::new()
    };
    let mut fallback_map: LookupMap<JsString, u32> = LookupMap::default();
    if has_fallback {
        for (idx, p) in properties.iter().enumerate() {
            fallback_map.insert(p.old_name.clone(), idx as u32);
        }
    }

    let mut node_batches = Vec::with_capacity(batches.len());
    let mut accessor_nodes = Vec::new();
    for batch in batches {
        let mut remap: Vec<u32> = Vec::with_capacity(batch.local_props.len());
        for (name, pool_id, count) in batch.local_props {
            let idx = if (pool_id as usize) < pool_to_prop_idx.len() {
                let existing = pool_to_prop_idx[pool_id as usize];
                if existing != u32::MAX {
                    properties[existing as usize].num_occurrences += count;
                    existing
                } else if has_fallback && let Some(&existing) = fallback_map.get(&name) {
                    properties[existing as usize].num_occurrences += count;
                    pool_to_prop_idx[pool_id as usize] = existing;
                    existing
                } else {
                    let idx = properties.len() as u32;
                    let mut prop = Property::new(name.clone());
                    prop.num_occurrences = count;
                    properties.push(prop);
                    pool_to_prop_idx[pool_id as usize] = idx;
                    if has_fallback {
                        fallback_map.insert(name, idx);
                    }
                    idx
                }
            } else if let Some(&existing) = fallback_map.get(&name) {
                properties[existing as usize].num_occurrences += count;
                existing
            } else {
                let idx = properties.len() as u32;
                let mut prop = Property::new(name.clone());
                prop.num_occurrences = count;
                properties.push(prop);
                fallback_map.insert(name, idx);
                idx
            };
            remap.push(idx);
        }
        if !batch.string_nodes.is_empty() {
            node_batches.push((batch.string_nodes, remap));
        }
        for name in batch.quoted_names {
            if !quoted_names.contains(&name) {
                quoted_names.insert(name);
            }
        }
        for (call, parent) in batch.call_nodes {
            call_node_to_parent_map.insert(call, parent);
        }
        if let Some(compiler) = compiler_for_diags.as_deref_mut() {
            for diag in batch.call_diags {
                let dt = if diag.is_bad_arg { &BAD_ARG } else { &BAD_CALL };
                compiler.report(JSError::make(
                    compiler,
                    diag.call_node,
                    dt,
                    &[&diag.fn_name],
                ));
            }
        }
        to_remove.extend(batch.to_remove);
        accessor_nodes.extend(batch.accessor_nodes);
        if !batch.private_scopes.is_empty() {
            let scope_base = private_scopes_in_pre_order.len();
            for mut scope in batch.private_scopes {
                scope.enclosing = scope.enclosing.map(|e| e + scope_base);
                private_scopes_in_pre_order.push(scope);
            }
        }
    }
    (node_batches, accessor_nodes)
}

struct WorkerProcessProperties<'a> {
    ast: &'a Ast,
    coding_convention: &'a dyn CodingConvention,
    externed_names: &'a ExternedNameFilter<'a>,
    current_private_scope: Option<usize>,
    current_change_scope: Option<NodeId>,
    local_pool_map: LookupMap<u32, u32>,
    local_other_map: LookupMap<JsString, u32>,
    out: WorkerPropsResult,
}

impl WorkerProcessProperties<'_> {
    #[inline]
    fn count_prop(&mut self, name: &JsString) -> u32 {
        if let Some(pool_id) = name.interned_pool_id() {
            if let Some(&idx) = self.local_pool_map.get(&pool_id) {
                self.out.local_props[idx as usize].2 += 1;
                return idx;
            }
            let idx = self.out.local_props.len() as u32;
            self.local_pool_map.insert(pool_id, idx);
            self.out.local_props.push((name.clone(), pool_id, 1));
            return idx;
        }
        if let Some(&idx) = self.local_other_map.get(name) {
            self.out.local_props[idx as usize].2 += 1;
            return idx;
        }
        let idx = self.out.local_props.len() as u32;
        self.local_other_map.insert(name.clone(), idx);
        self.out.local_props.push((name.clone(), u32::MAX, 1));
        idx
    }

    fn resolve_private_property(&self, name: &JsString) -> Option<(usize, usize)> {
        let mut s = self.current_private_scope;
        while let Some(scope) = s {
            let private_scope = &self.out.private_scopes[scope];
            if let Some(index) = private_scope.declared_properties.get_index_of(name) {
                return Some((scope, index));
            }
            s = private_scope.enclosing;
        }
        None
    }

    #[inline]
    fn maybe_mark_candidate(&mut self, n: NodeId) {
        let name = n.get_string_ref(self.ast);
        if n.is_private_identifier(self.ast) {
            let Some((scope, index)) = self.resolve_private_property(name) else {
                return;
            };
            self.out.private_scopes[scope].declared_properties[index]
                .nodes_to_rename
                .push(n);
            return;
        }
        if self.externed_names.contains(name) {
            return;
        }
        let local_idx = self.count_prop(name);
        self.out
            .string_nodes
            .push((n, local_idx, self.current_change_scope));
    }

    fn count_call_candidates(&mut self, call_node: NodeId) {
        let fn_name = call_node
            .get_first_child(self.ast)
            .unwrap()
            .get_string(self.ast);
        let first_arg = call_node.get_second_child(self.ast).unwrap();
        if !first_arg.is_string_lit(self.ast) {
            self.out.call_diags.push(DeferredPropDiag {
                call_node,
                is_bad_arg: false,
                fn_name: fn_name.to_string(),
            });
            return;
        }

        let arg_str = first_arg.get_string_ref(self.ast);
        if !arg_str.as_units().contains(&u16::from(b'.')) {
            if !TokenStream::is_js_identifier(arg_str) {
                self.out.call_diags.push(DeferredPropDiag {
                    call_node,
                    is_bad_arg: true,
                    fn_name: fn_name.to_string(),
                });
                return;
            }
            if !self.externed_names.contains(arg_str) {
                self.count_prop(arg_str);
            }
            return;
        }

        for name in dot_splitter_split(arg_str) {
            if !TokenStream::is_js_identifier(&name) {
                self.out.call_diags.push(DeferredPropDiag {
                    call_node,
                    is_bad_arg: true,
                    fn_name: fn_name.to_string(),
                });
                continue;
            }
            let interned = RhinoStringPool::add_or_get(name);
            if !self.externed_names.contains(&interned) {
                self.count_prop(&interned);
            }
        }
    }

    fn visit_node(&mut self, n: NodeId, parent: Option<NodeId>) {
        match n.get_token(self.ast) {
            Token::GETPROP | Token::OPTCHAIN_GETPROP | Token::MEMBER_FIELD_DEF => {
                self.maybe_mark_candidate(n);
            }
            Token::IN => {
                let lhs = n.get_first_child(self.ast).unwrap();
                if lhs.is_name(self.ast) && lhs.is_private_identifier(self.ast) {
                    self.maybe_mark_candidate(lhs);
                }
            }
            Token::GETELEM | Token::OPTCHAIN_GETELEM => {
                let child = n.get_last_child(self.ast);
                if let Some(child) = child
                    && child.is_string_lit(self.ast)
                {
                    let name = child.get_string_ref(self.ast);
                    if !self.out.quoted_names.contains(name) {
                        self.out.quoted_names.insert(name.clone());
                    }
                }
            }
            Token::CALL => {
                let fn_name = n.get_first_child(self.ast).unwrap();
                if self
                    .coding_convention
                    .is_property_rename_function(self.ast, fn_name)
                {
                    self.out.call_nodes.push((n, parent.unwrap()));
                    self.count_call_candidates(n);
                    let _ = n.get_second_child(self.ast).unwrap();
                } else if fn_name.is_get_prop(self.ast) {
                    let units = fn_name.get_string_ref(self.ast).as_units();
                    if matches!(units.len(), 6 | 14 | 16)
                        && matches!(units[0], 0x64 /* d */ | 0x63 /* c */)
                    {
                        self.out.accessor_nodes.push(n);
                    }
                }
            }
            Token::MEMBER_FUNCTION_DEF => {
                check_state!(!n.is_quoted_string_key(self.ast));
                if NodeUtil::is_es6_constructor_member_function_def(self.ast, n) {
                    self.out.saw_es6_constructor = true;
                } else {
                    self.maybe_mark_candidate(n);
                }
            }
            Token::GETTER_DEF | Token::SETTER_DEF => {
                self.out.accessor_nodes.push(n);
                if n.is_quoted_string_key(self.ast) {
                    let name = n.get_string_ref(self.ast);
                    if !self.out.quoted_names.contains(name) {
                        self.out.quoted_names.insert(name.clone());
                    }
                } else {
                    self.maybe_mark_candidate(n);
                }
            }
            Token::STRING_KEY => {
                if n.is_quoted_string_key(self.ast) {
                    let name = n.get_string_ref(self.ast);
                    if !self.out.quoted_names.contains(name) {
                        self.out.quoted_names.insert(name.clone());
                    }
                } else {
                    self.maybe_mark_candidate(n);
                }
            }
            Token::FUNCTION => {
                let parent = parent.unwrap();
                if NodeUtil::is_function_declaration(self.ast, n) {
                    let name = n
                        .get_first_child(self.ast)
                        .unwrap()
                        .get_string_ref(self.ast);
                    if *name == NodeUtil::JSC_PROPERTY_NAME_FN {
                        self.out.to_remove.push(n);
                    }
                } else if parent.is_name(self.ast)
                    && *parent.get_string_ref(self.ast) == NodeUtil::JSC_PROPERTY_NAME_FN
                {
                    let var_node = parent.get_parent(self.ast).unwrap();
                    if var_node.is_var(self.ast) {
                        self.out.to_remove.push(parent);
                    }
                } else if NodeUtil::is_function_expression(self.ast, n)
                    && parent.is_assign(self.ast)
                    && parent
                        .get_first_child(self.ast)
                        .unwrap()
                        .is_get_prop(self.ast)
                    && self.coding_convention.is_property_rename_function(
                        self.ast,
                        parent.get_first_child(self.ast).unwrap(),
                    )
                {
                    let expr_result = parent.get_parent(self.ast).unwrap();
                    if expr_result.is_expr_result(self.ast)
                        && NodeUtil::is_statement_block(
                            self.ast,
                            expr_result.get_parent(self.ast).unwrap(),
                        )
                        && expr_result
                            .get_first_child(self.ast)
                            .unwrap()
                            .is_assign(self.ast)
                    {
                        self.out.to_remove.push(expr_result);
                    }
                }
            }
            _ => {}
        }
    }

    fn traverse_node(&mut self, n: NodeId, parent: Option<NodeId>) {
        match n.get_token(self.ast) {
            Token::NUMBER
            | Token::STRINGLIT
            | Token::THIS
            | Token::TRUE
            | Token::FALSE
            | Token::NULL
            | Token::EMPTY
            | Token::REGEXP
            | Token::TEMPLATELIT_STRING
            | Token::BIGINT
            | Token::BREAK
            | Token::CONTINUE
            | Token::DEBUGGER => return,
            Token::NAME => {
                if let Some(c) = n.get_first_child(self.ast) {
                    self.traverse_node(c, Some(n));
                }
                return;
            }
            Token::GETPROP | Token::OPTCHAIN_GETPROP => {
                if let Some(c) = n.get_first_child(self.ast) {
                    self.traverse_node(c, Some(n));
                }
                self.maybe_mark_candidate(n);
                return;
            }
            Token::FUNCTION | Token::SCRIPT => {
                let prev_cs = self.current_change_scope;
                self.current_change_scope = Some(n);
                let mut child = n.get_first_child(self.ast);
                while let Some(c) = child {
                    self.traverse_node(c, Some(n));
                    child = c.get_next(self.ast);
                }
                self.current_change_scope = prev_cs;
                self.visit_node(n, parent);
                return;
            }
            Token::CLASS => {
                let class_name = n.get_first_child(self.ast).unwrap();
                let extends_clause = class_name.get_next(self.ast).unwrap();
                let body = extends_clause.get_next(self.ast).unwrap();
                self.traverse_node(extends_clause, Some(n));
                self.traverse_node(class_name, Some(n));
                self.traverse_node(body, Some(n));
                return;
            }
            Token::CLASS_MEMBERS => {
                let scope = self.out.private_scopes.len();
                self.out
                    .private_scopes
                    .push(PrivateClassScope::new(self.current_private_scope));
                self.current_private_scope = Some(scope);
                let mut member = n.get_first_child(self.ast);
                while let Some(m) = member {
                    if m.is_private_identifier(self.ast) {
                        let name = m.get_string_ref(self.ast);
                        if !self.out.private_scopes[scope]
                            .declared_properties
                            .contains_key(name)
                        {
                            let owned = name.clone();
                            self.out.private_scopes[scope]
                                .declared_properties
                                .insert(owned.clone(), PrivateProperty::new(owned));
                        }
                    }
                    member = m.get_next(self.ast);
                }
                let mut child = n.get_first_child(self.ast);
                while let Some(c) = child {
                    if c.is_computed_prop(self.ast) || c.is_computed_field_def(self.ast) {
                        self.traverse_node(c.get_first_child(self.ast).unwrap(), Some(c));
                    }
                    child = c.get_next(self.ast);
                }
                let mut child = n.get_first_child(self.ast);
                while let Some(c) = child {
                    match c.get_token(self.ast) {
                        Token::COMPUTED_PROP => {
                            self.traverse_node(c.get_last_child(self.ast).unwrap(), Some(c));
                        }
                        Token::COMPUTED_FIELD_DEF => {
                            if c.has_two_children(self.ast) {
                                self.traverse_node(c.get_last_child(self.ast).unwrap(), Some(c));
                            }
                        }
                        Token::MEMBER_FIELD_DEF
                        | Token::BLOCK
                        | Token::MEMBER_FUNCTION_DEF
                        | Token::MEMBER_VARIABLE_DEF
                        | Token::GETTER_DEF
                        | Token::SETTER_DEF => {
                            self.traverse_node(c, Some(n));
                        }
                        other => panic!("Invalid class member: {other}"),
                    }
                    child = c.get_next(self.ast);
                }
                let scope = check_not_null!(self.current_private_scope);
                self.current_private_scope = self.out.private_scopes[scope].enclosing;
                return;
            }
            _ => {}
        }

        let mut child = n.get_first_child(self.ast);
        while let Some(c) = child {
            self.traverse_node(c, Some(n));
            child = c.get_next(self.ast);
        }
        self.visit_node(n, parent);
    }
}
