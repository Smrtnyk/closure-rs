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
    change_tracker::ChangeTracker,
    coding_convention::CodingConvention,
    compiler_pass::CompilerPass,
    diagnostic_type::DiagnosticType,
    gather_getter_and_setter_properties::GatherGetterAndSetterProperties,
    js_error::JSError,
    name_generator::{NameGenerator, ReservedNames},
    node_traversal::{Callback, NodeTraversal},
    node_util::NodeUtil,
    parallel_parse,
    variable_map::VariableMap,
};
use closure_rhino::fast_hash::{IndexMap, IndexSet, LookupSet};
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
    // Map from property name to Property object
    property_map: IndexMap<JsString, Property>,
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
    // port: RenameProperties#FREQUENCY_COMPARATOR
    fn frequency_comparator(p1: &Property, p2: &Property) -> i32 {
        // First a frequently used names would always be picked first.
        if p1.num_occurrences != p2.num_occurrences {
            return p2.num_occurrences.wrapping_sub(p1.num_occurrences);
        }

        // Finally, for determinism, we compare them based on the old name.
        p1.old_name.compare_to(&p2.old_name)
    }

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
            property_map: IndexMap::<_, _>::default(),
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
        if can_parallel {
            let units = parallel_parse::statement_units(&compiler.ast, root);
            let total_weight: u64 = units
                .iter()
                .map(|&u| (u.get_length(&compiler.ast).max(64)) as u64)
                .sum();
            let approx_batches = ((total_weight / 4096) as usize).max(1).min(units.len());
            let threads = parallel_parse::parallel_thread_count_for_chars(
                approx_batches,
                1,
                parallel_parse::root_source_chars(&compiler.ast, root),
                500_000,
                8,
            );
            let batches = pack_rename_props_batches(&compiler.ast, &units, total_weight, threads);
            if mode == RenamePropsParallelMode::Verify {
                let (constructor_externed, parallel_batches) = {
                    let mut externed_lookup: LookupSet<&JsString> =
                        LookupSet::with_capacity(self.externed_names.len());
                    for name in &self.externed_names {
                        externed_lookup.insert(name);
                    }
                    let constructor_externed =
                        externed_lookup.contains(&JsString::from("constructor"));
                    let parallel_batches = run_parallel_process_properties(
                        &compiler.ast,
                        compiler.get_coding_convention(),
                        &externed_lookup,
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
                ran_parallel = true;
                if let Some(p_batches) = parallel_batches {
                    let saw_ctor = p_batches.iter().any(|b| b.saw_es6_constructor);
                    if constructor_externed || !saw_ctor {
                        let mut p_property_map = IndexMap::<JsString, Property>::default();
                        let mut p_string_nodes = Vec::new();
                        let mut p_quoted = IndexSet::<JsString>::default();
                        let mut p_calls = IndexMap::<NodeId, NodeId>::default();
                        let mut p_to_remove = Vec::new();
                        let mut p_private_scopes = Vec::new();
                        merge_parallel_props(
                            p_batches,
                            &mut p_property_map,
                            &mut p_string_nodes,
                            &mut p_quoted,
                            &mut p_calls,
                            &mut p_to_remove,
                            &mut p_private_scopes,
                            None,
                        );
                        assert_eq!(
                            p_property_map.len(),
                            self.property_map.len(),
                            "CLOSURE_RS_RENAME_PROPS_PARALLEL=verify: property_map len mismatch"
                        );
                        for (i, ((pk, pp), (sk, sp))) in p_property_map
                            .iter()
                            .zip(self.property_map.iter())
                            .enumerate()
                        {
                            assert_eq!(
                                (pk, &pp.old_name, pp.num_occurrences),
                                (sk, &sp.old_name, sp.num_occurrences),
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
                    let mut externed_lookup: LookupSet<&JsString> =
                        LookupSet::with_capacity(self.externed_names.len());
                    for name in &self.externed_names {
                        externed_lookup.insert(name);
                    }
                    let constructor_externed =
                        externed_lookup.contains(&JsString::from("constructor"));
                    let parallel_batches = if threads >= 2 {
                        run_parallel_process_properties(
                            &compiler.ast,
                            compiler.get_coding_convention(),
                            &externed_lookup,
                            &batches,
                            threads,
                        )
                    } else {
                        Some(vec![run_worker_props_batch(
                            &compiler.ast,
                            compiler.get_coding_convention(),
                            &externed_lookup,
                            &units,
                        )])
                    };
                    (constructor_externed, parallel_batches)
                };
                if let Some(p_batches) = parallel_batches {
                    let saw_ctor = p_batches.iter().any(|b| b.saw_es6_constructor);
                    if constructor_externed || !saw_ctor {
                        merge_parallel_props(
                            p_batches,
                            &mut self.property_map,
                            &mut self.string_nodes_to_rename,
                            &mut self.quoted_names,
                            &mut self.call_node_to_parent_map,
                            &mut self.to_remove,
                            &mut self.private_scopes_in_pre_order,
                            Some(compiler),
                        );
                        ran_parallel = true;
                    }
                }
            }
        }
        if !ran_parallel {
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
        // Rust-only (performance divergence): bulk sort instead of O(N^2) Vec::insert (which shifts
        // hundreds of millions of indices via scalar memmove on musl). Every entry in property_map
        // has a distinct old_name, so frequency_comparator is a strict total order.
        let mut props_by_freq: Vec<usize> = (0..self.property_map.len()).collect();
        let property_map = &self.property_map;
        props_by_freq.sort_unstable_by(|&a, &b| {
            Self::frequency_comparator(&property_map[a], &property_map[b]).cmp(&0)
        });

        // First, try and reuse as many property names from the previous compilation
        // as possible.
        if self.prev_used_property_map.is_some() {
            self.reuse_property_names(&reserved_names, &props_by_freq);
        }

        self.generate_names(&props_by_freq, &reserved_names);

        // Update the string nodes.
        // Rust-only (performance divergence): deduplicate change-scope reports via pre-captured
        // enclosing change scopes instead of walking parent/externs chains on every renamed node.
        let has_filtered = !self.filtered_out_names.is_empty();
        let report_each = compiler.get_change_tracker_ref().change_times_are_shown();
        let mut last_cs: Option<NodeId> = None;
        let mut reported_cs: LookupSet<NodeId> = LookupSet::default();
        for &(n, prop_idx, change_scope) in &self.string_nodes_to_rename {
            let p = &self.property_map[prop_idx];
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

        self.rename_private_properties(compiler);

        // Update the call nodes.
        for (call, parent) in self.call_node_to_parent_map.clone() {
            let first_arg = call.get_second_child(compiler).unwrap();
            let mut sb: Vec<u16> = Vec::new();
            for old_name in dot_splitter_split(&first_arg.get_string(compiler)) {
                let p = self.property_map.get(&old_name);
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
        // This pass may rename getter or setter properties
        GatherGetterAndSetterProperties::update(compiler, externs, root);
    }

    /// Runs through the list of properties and renames as many as possible with names from the
    /// previous compilation. Also, updates reservedNames with the set of reused names.
    // port: RenameProperties#reusePropertyNames
    fn reuse_property_names(&mut self, reserved_names: &ReservedNames, all_props: &[usize]) {
        let prev_used_property_map = self.prev_used_property_map.clone().unwrap();
        for &prop in all_props {
            // Check if this node can reuse a name from a previous compilation - if
            // it can set the newName for the property too.
            let prev_name =
                prev_used_property_map.lookup_new_name(&self.property_map[prop].old_name);
            if !self.generate_pseudo_names
                && let Some(prev_name) = prev_name
            {
                // We can reuse prevName if it's not reserved.
                if reserved_names.read().unwrap().contains(&prev_name) {
                    continue;
                }

                let interned = RhinoStringPool::add_or_get(prev_name);
                self.property_map[prop].new_name = Some(interned.clone());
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
        for &p in props {
            if self.generate_pseudo_names {
                let new_name = RhinoStringPool::add_or_get(
                    JsString::from("$")
                        .concat(&self.property_map[p].old_name)
                        .concat(&JsString::from("$")),
                );
                self.property_map[p].new_name = Some(new_name);
            } else {
                // If we haven't already given this property a reusable name.
                if self.property_map[p].new_name.is_none() {
                    let generated =
                        RhinoStringPool::add_or_get(self.name_generator.generate_next_name());
                    self.property_map[p].new_name = Some(generated);
                }
            }
            reserved_names
                .write()
                .unwrap()
                .insert(self.property_map[p].new_name.clone().unwrap());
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
        let mut map: IndexMap<JsString, JsString> = IndexMap::<_, _>::default();
        for p in self.property_map.values() {
            if let Some(new_name) = &p.new_name {
                // ImmutableMap.Builder#buildOrThrow: duplicate keys throw; property names are
                // unique keys of propertyMap.
                map.insert(p.old_name.clone(), new_name.clone());
            }
        }
        VariableMap::new(&map)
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
    /// in `property_map`.
    // port: RenameProperties.ProcessProperties#countPropertyOccurrence
    fn count_property_occurrence_ref(&mut self, name: &JsString) -> usize {
        if let Some((idx, _, prop)) = self.property_map.get_full_mut(name) {
            prop.num_occurrences += 1;
            return idx;
        }
        let owned = name.clone();
        let (idx, _) = self
            .property_map
            .insert_full(owned.clone(), Property::new(owned));
        self.property_map[idx].num_occurrences += 1;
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

struct RenamePropsBatch {
    units: Vec<NodeId>,
    weight: u64,
}

struct DeferredPropDiag {
    call_node: NodeId,
    is_bad_arg: bool,
    fn_name: String,
}

struct WorkerPropsResult {
    local_props: IndexMap<JsString, i32>,
    string_nodes: Vec<(NodeId, u32, Option<NodeId>)>,
    quoted_names: IndexSet<JsString>,
    call_nodes: Vec<(NodeId, NodeId)>,
    call_diags: Vec<DeferredPropDiag>,
    to_remove: Vec<NodeId>,
    private_scopes: Vec<PrivateClassScope>,
    saw_es6_constructor: bool,
}

fn pack_rename_props_batches(
    ast: &Ast,
    units: &[NodeId],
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
        let w = (unit.get_length(ast).max(64)) as u64;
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
    externed_names: &LookupSet<&JsString>,
    units: &[NodeId],
) -> WorkerPropsResult {
    let mut worker = WorkerProcessProperties {
        ast,
        coding_convention,
        externed_names,
        current_private_scope: None,
        current_change_scope: None,
        out: WorkerPropsResult {
            local_props: IndexMap::default(),
            string_nodes: Vec::new(),
            quoted_names: IndexSet::default(),
            call_nodes: Vec::new(),
            call_diags: Vec::new(),
            to_remove: Vec::new(),
            private_scopes: Vec::new(),
            saw_es6_constructor: false,
        },
    };
    for &unit in units {
        let parent = unit.get_parent(ast);
        worker.current_change_scope = ChangeTracker::get_enclosing_change_scope_root(ast, parent);
        worker.traverse_node(unit, parent);
    }
    worker.out
}

fn run_parallel_process_properties(
    ast: &Ast,
    coding_convention: &dyn CodingConvention,
    externed_names: &LookupSet<&JsString>,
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

#[allow(clippy::too_many_arguments)]
fn merge_parallel_props(
    batches: Vec<WorkerPropsResult>,
    property_map: &mut IndexMap<JsString, Property>,
    string_nodes_to_rename: &mut Vec<(NodeId, usize, Option<NodeId>)>,
    quoted_names: &mut IndexSet<JsString>,
    call_node_to_parent_map: &mut IndexMap<NodeId, NodeId>,
    to_remove: &mut Vec<NodeId>,
    private_scopes_in_pre_order: &mut Vec<PrivateClassScope>,
    mut compiler_for_diags: Option<&mut AbstractCompiler>,
) {
    let total_nodes: usize = batches.iter().map(|b| b.string_nodes.len()).sum();
    string_nodes_to_rename.reserve(total_nodes);
    let mut remap: Vec<usize> = Vec::new();
    for batch in batches {
        remap.clear();
        remap.reserve(batch.local_props.len());
        for (name, count) in batch.local_props {
            let idx = if let Some((idx, _, prop)) = property_map.get_full_mut(&name) {
                prop.num_occurrences += count;
                idx
            } else {
                let mut prop = Property::new(name.clone());
                prop.num_occurrences = count;
                let (idx, _) = property_map.insert_full(name, prop);
                idx
            };
            remap.push(idx);
        }
        for (node, local_idx, cs) in batch.string_nodes {
            string_nodes_to_rename.push((node, remap[local_idx as usize], cs));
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
        if !batch.private_scopes.is_empty() {
            let scope_base = private_scopes_in_pre_order.len();
            for mut scope in batch.private_scopes {
                scope.enclosing = scope.enclosing.map(|e| e + scope_base);
                private_scopes_in_pre_order.push(scope);
            }
        }
    }
}

struct WorkerProcessProperties<'a> {
    ast: &'a Ast,
    coding_convention: &'a dyn CodingConvention,
    externed_names: &'a LookupSet<&'a JsString>,
    current_private_scope: Option<usize>,
    current_change_scope: Option<NodeId>,
    out: WorkerPropsResult,
}

impl WorkerProcessProperties<'_> {
    #[inline]
    fn count_prop(&mut self, name: &JsString) -> u32 {
        if let Some((idx, _, count)) = self.out.local_props.get_full_mut(name) {
            *count += 1;
            return idx as u32;
        }
        let (idx, _) = self.out.local_props.insert_full(name.clone(), 1);
        idx as u32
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

        for name in dot_splitter_split(&first_arg.get_string(self.ast)) {
            if !TokenStream::is_js_identifier(&name) {
                self.out.call_diags.push(DeferredPropDiag {
                    call_node,
                    is_bad_arg: true,
                    fn_name: fn_name.to_string(),
                });
                continue;
            }
            if !self.externed_names.contains(&name) {
                self.count_prop(&name);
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
            Token::GETTER_DEF | Token::SETTER_DEF | Token::STRING_KEY => {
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
