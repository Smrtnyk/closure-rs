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
//   src/com/google/javascript/jscomp/NodeTraversal.java,
//   src/com/google/javascript/jscomp/RenameVars.java.

//! Port of RenameVars.java: renames all the variables names into short names, to reduce code size
//! and also to obfuscate the code.
use crate::{
    AbstractCompiler,
    abstract_scope::ImplicitVar,
    change_tracker::ChangeTracker,
    coding_convention::CodingConvention,
    compiler_pass::CompilerPass,
    default_name_generator::DefaultNameGenerator,
    make_declared_names_unique::ContextualRenameInverter,
    name_generator::{NameGenerator, ReservedNames},
    node_traversal::{Callback, NodeTraversal, ScopedCallback},
    node_util::NodeUtil,
    parallel_parse,
    reference_collector::ReferenceCollector,
    scope::{ScopeArena, ScopeId},
    source_file::{bundled_externs::ScriptNames, bundled_script::BundledScript},
    syntactic_scope_cache::SyntacticScopeCache,
    syntactic_scope_creator::SyntacticScopeCreator,
    var::VarId,
    variable_map::VariableMap,
};
use closure_rhino::fast_hash::{IndexMap, IndexSet, LookupMap, LookupSet};
use closure_rhino::{
    check_state,
    js_string::JsString,
    node::{Ast, NodeId, SnapshotUse},
    rhino_string_pool::RhinoStringPool,
    token::Token,
};
use std::{
    cmp::Ordering,
    sync::{Arc, LazyLock, RwLock},
};

/// Rust-only (performance divergence): controls parallel local/global variable counting and
/// collection on `&Ast` worker threads in `RenameVars` (`CLOSURE_RS_RENAME_VARS_PARALLEL=off|verify`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum RenameVarsParallelMode {
    Off,
    On,
    Verify,
}

static RENAME_VARS_PARALLEL_MODE: LazyLock<RenameVarsParallelMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_RENAME_VARS_PARALLEL").as_deref() {
            Ok("off") => RenameVarsParallelMode::Off,
            Ok("verify") => RenameVarsParallelMode::Verify,
            _ => RenameVarsParallelMode::On,
        },
    );

/// Rust-only (performance divergence): cached node, assignment slot, and enclosing change
/// scope(s) captured during `ProcessVars` so final renaming deduplicates `report_change` per
/// scope without walking AST parent/externs chains on every renamed identifier.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct RenamedVarNode {
    node: NodeId,
    assign_idx: u32,
    change_scope: Option<NodeId>,
    extra_fn_decl_scope: Option<NodeId>,
}

/// RenameVars renames all the variables names into short names, to reduce code size and also to
/// obfuscate the code.
pub struct RenameVars {
    /// List of global NAME nodes and their assignment indices.
    global_name_nodes: Vec<RenamedVarNode>,
    /// List of local NAME nodes and their temporary assignment indices.
    /// Rust-only (performance divergence): avoids writing temporary `"L <n>"` strings to the AST
    /// and avoids a separate per-node `original_name_by_node` hash map.
    local_name_nodes: Vec<RenamedVarNode>,
    /// Cache mapping temporary local index `i` to its slot in `assignments`.
    local_temp_assignments: Vec<Option<usize>>,
    /// Maps a name node to its pseudo name, null if we are not generating so there will be no
    /// overhead unless we are debugging.
    pseudo_name_map: Option<IndexMap<NodeId, JsString>>,
    /// Set of extern variable names
    extern_names: IndexSet<JsString>,
    /// Set of reserved variable names
    reserved_names: ReservedNames,
    /// The renaming map
    rename_map: IndexMap<JsString, JsString>,
    /// The previously used rename map.
    prev_used_rename_map: Option<Arc<VariableMap>>,
    /// The global name prefix
    prefix: JsString,
    /// Counter for each assignment
    assignment_count: i32,
    // Logic for bleeding functions, where the name leaks into the outer
    // scope on IE but not on other browsers.
    local_bleeding_functions: IndexSet<VarId>,
    local_bleeding_functions_per_scope: IndexMap<ScopeId, Vec<VarId>>,
    /// Maps an old name to a new name assignment
    assignments: IndexMap<JsString, Assignment>,
    /// Whether renaming should apply to local variables only.
    local_renaming_only: bool,
    prefer_stable_names: bool,
    /// Characters that shouldn't be used in variable names.
    reserved_characters: IndexSet<u16>,
    // Shared name generator
    name_generator: Box<dyn NameGenerator>,
}

/// Rust-only: borrowed `RenameVars` fields for the test harness (Java reflection).
pub struct RenameVarsReplayFields<'a> {
    pub prefix: &'a JsString,
    pub assignment_count: i32,
    pub local_renaming_only: bool,
    pub prefer_stable_names: bool,
    pub name_generator: &'a dyn NameGenerator,
}

pub struct Assignment {
    is_local: bool,
    old_name: JsString,
    order_of_occurrence: i32,
    new_name: Option<JsString>,
    count: i32, // Number of times this is referenced
}

impl Assignment {
    // port: RenameVars.Assignment#Assignment
    fn new(name: JsString, assignment_count: &mut i32) -> Self {
        let is_local = name.starts_with(JsString::from(RenameVars::LOCAL_VAR_PREFIX));
        // Represents the order at which a symbol appears in the source.
        let order_of_occurrence = *assignment_count;
        *assignment_count += 1;
        Self {
            is_local,
            old_name: name,
            new_name: None,
            count: 0,
            order_of_occurrence,
        }
    }

    /// Assigns the new name.
    // port: RenameVars.Assignment#setNewName
    fn set_new_name(&mut self, new_name: JsString) {
        check_state!(self.new_name.is_none());
        self.new_name = Some(new_name);
    }
}

impl RenameVars {
    /// Limit on number of locals in a scope for temporary local renaming when
    /// `preferStableNames` is true.
    // port: RenameVars#MAX_LOCALS_IN_SCOPE_TO_TEMP_RENAME
    const MAX_LOCALS_IN_SCOPE_TO_TEMP_RENAME: i32 = 1000;

    /// A prefix to distinguish temporary local names from global names
    // port: RenameVars#LOCAL_VAR_PREFIX
    const LOCAL_VAR_PREFIX: &'static str = "L ";

    /// nameGenerator is a shared NameGenerator that this instance can use; the instance may reset
    /// or reconfigure it, so the caller should not expect any state to be preserved.
    // port: RenameVars#RenameVars
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        prefix: Option<JsString>,
        local_renaming_only: bool,
        generate_pseudo_names: bool,
        prefer_stable_names: bool,
        prev_used_rename_map: Option<Arc<VariableMap>>,
        reserved_characters: IndexSet<u16>,
        reserved_names: Option<IndexSet<JsString>>,
        name_generator: Box<dyn NameGenerator>,
    ) -> Self {
        let pseudo_name_map = if generate_pseudo_names {
            Some(IndexMap::<_, _>::default())
        } else {
            None
        };
        let reserved_names = reserved_names.unwrap_or_default();
        Self {
            global_name_nodes: Vec::new(),
            local_name_nodes: Vec::new(),
            local_temp_assignments: Vec::new(),
            pseudo_name_map,
            extern_names: IndexSet::<_>::default(),
            reserved_names: Arc::new(RwLock::new(reserved_names)),
            rename_map: IndexMap::<_, _>::default(),
            prev_used_rename_map,
            prefix: prefix.unwrap_or_else(|| JsString::from("")),
            assignment_count: 0,
            local_bleeding_functions: IndexSet::<_>::default(),
            local_bleeding_functions_per_scope: IndexMap::<_, _>::default(),
            assignments: IndexMap::<_, _>::default(),
            local_renaming_only,
            prefer_stable_names,
            reserved_characters,
            name_generator,
        }
    }

    /// Sorts Assignment objects by their count, breaking ties by their order of occurrence in the
    /// source to ensure a deterministic total ordering.
    // port: RenameVars#frequencyComparator
    fn frequency_comparator(a1: &Assignment, a2: &Assignment) -> i32 {
        if a1.count != a2.count {
            return a2.count.wrapping_sub(a1.count);
        }
        // Break a tie using the order in which the variable first appears in
        // the source.
        Self::order_of_occurrence_comparator(a1, a2)
    }

    /// Sorts Assignment objects by the order the variable name first appears in the source.
    // port: RenameVars#ORDER_OF_OCCURRENCE_COMPARATOR
    fn order_of_occurrence_comparator(a1: &Assignment, a2: &Assignment) -> i32 {
        match a1.order_of_occurrence.cmp(&a2.order_of_occurrence) {
            Ordering::Less => -1,
            Ordering::Equal => 0,
            Ordering::Greater => 1,
        }
    }

    /// Builds the iteration order of a `TreeSet<Assignment>` with the given comparator over the
    /// given assignments (by index into `assignments`).
    fn tree_set(
        assignments: &IndexMap<JsString, Assignment>,
        indices: impl IntoIterator<Item = usize>,
        comparator: fn(&Assignment, &Assignment) -> i32,
    ) -> Vec<usize> {
        // Rust-only (performance divergence): O(N log N) sort + dedup instead of O(N^2) Vec::insert.
        let mut set: Vec<usize> = indices.into_iter().collect();
        set.sort_by(|&a, &b| comparator(&assignments[a], &assignments[b]).cmp(&0));
        set.dedup_by(|&mut b, &mut a| comparator(&assignments[a], &assignments[b]) == 0);
        set
    }

    // port: RenameVars#process
    pub fn process(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, root: NodeId) {
        // The passes before gave most local variables their old names back.
        SyntacticScopeCache::drain_changes_coarsely(compiler);
        let mode = *RENAME_VARS_PARALLEL_MODE;
        self.extern_names = if mode == RenameVarsParallelMode::Off {
            NodeUtil::collect_extern_variable_names(compiler, externs)
        } else {
            let fast_ext = collect_extern_variable_names_fast(compiler, externs);
            if mode == RenameVarsParallelMode::Verify {
                let expected = NodeUtil::collect_extern_variable_names(compiler, externs);
                assert_eq!(
                    fast_ext.len(),
                    expected.len(),
                    "CLOSURE_RS_RENAME_VARS_PARALLEL=verify: extern_names len mismatch"
                );
                for name in &expected {
                    assert!(
                        fast_ext.contains(name),
                        "CLOSURE_RS_RENAME_VARS_PARALLEL=verify: missing extern name {name}"
                    );
                }
            }
            fast_ext
        };

        // Do variable reference counting.
        // Rust-only (performance divergence): collect per-unit variable references in parallel on
        // `&Ast` worker threads and merge in exact traversal order, preserving `order_of_occurrence`
        // and local temporary indices.
        let can_parallel = mode != RenameVarsParallelMode::Off
            && (root.is_root(compiler) || root.is_script(compiler));
        let mut parallel_rewrite_batches: Option<Vec<MergedVarsBatch>> = None;
        if can_parallel {
            let units = collect_rename_vars_units(&compiler.ast, root);
            let total_weight: u64 = units
                .iter()
                .map(|&u| (u.get_length(&compiler.ast).max(64)) as u64)
                .sum();
            let approx_batches = ((total_weight / 4096) as usize).max(1).min(units.len());
            let threads = parallel_parse::parallel_thread_count_for_long_pass(
                approx_batches,
                1,
                parallel_parse::root_source_chars(&compiler.ast, root),
            );
            let batches = pack_rename_vars_batches(&compiler.ast, &units, total_weight, threads);
            if mode == RenameVarsParallelMode::Verify {
                let global_vars = collect_global_var_names(compiler, root);
                let may_contain_synthetic_blocks = compiler
                    .get_options_opt()
                    .is_none_or(|options| options.get_synthetic_block_start_marker().is_some());
                let parallel_batches = run_parallel_process_vars(
                    &compiler.ast,
                    compiler.get_coding_convention(),
                    &global_vars,
                    &batches,
                    threads.max(2),
                    self.local_renaming_only,
                    self.prefer_stable_names,
                    self.pseudo_name_map.is_some(),
                    may_contain_synthetic_blocks,
                );
                // Run serial traversal first (with O(1) offset verification against Java's
                // `get_local_var_index`) so the authoritative state & any de-uniquify AST edits
                // are produced by the serial reference implementation.
                let mut serial_deuniquify = Vec::new();
                {
                    let mut reserved_names = self.reserved_names.write().unwrap();
                    let mut p_reserved = reserved_names.clone();
                    let mut visitor = ProcessVars {
                        global_name_nodes: &mut self.global_name_nodes,
                        local_name_nodes: &mut self.local_name_nodes,
                        local_temp_assignments: &mut self.local_temp_assignments,
                        pseudo_name_map: &mut self.pseudo_name_map,
                        reserved_names: &mut reserved_names,
                        assignment_count: &mut self.assignment_count,
                        local_bleeding_functions: &mut self.local_bleeding_functions,
                        local_bleeding_functions_per_scope: &mut self
                            .local_bleeding_functions_per_scope,
                        assignments: &mut self.assignments,
                        local_renaming_only: self.local_renaming_only,
                        prefer_stable_names: self.prefer_stable_names,
                        scope_stack: Vec::new(),
                        verify_offsets: true,
                        deuniquified_for_verify: Some(&mut serial_deuniquify),
                    };
                    NodeTraversal::traverse(compiler, root, &mut visitor);

                    // Verify parallel worker output matches serial bit-for-bit.
                    if let Some(worker_batches) = parallel_batches {
                        let mut p_temp = Vec::new();
                        let mut p_pseudo = self
                            .pseudo_name_map
                            .as_ref()
                            .map(|_| IndexMap::<NodeId, JsString>::default());
                        let mut p_count = 0i32;
                        let mut p_assignments = IndexMap::<JsString, Assignment>::default();
                        let mut p_deuniquify = Vec::new();
                        let merged = merge_parallel_events(
                            compiler,
                            worker_batches,
                            &mut p_temp,
                            &mut p_pseudo,
                            &mut p_reserved,
                            &mut p_count,
                            &mut p_assignments,
                            false,
                            Some(&mut p_deuniquify),
                        );
                        let mut p_global = Vec::new();
                        let mut p_local = Vec::new();
                        for b in &merged {
                            for g in &b.global_nodes {
                                p_global.push(RenamedVarNode {
                                    node: g.node,
                                    assign_idx: b.named_remap[g.local_idx as usize],
                                    change_scope: g.change_scope,
                                    extra_fn_decl_scope: g.extra_fn_decl_scope,
                                });
                            }
                            for l in &b.local_nodes {
                                let assign_idx = if let Ok(slot) = usize::try_from(l.temp_index) {
                                    p_temp[slot].unwrap() as u32
                                } else {
                                    let tmp = JsString::from(format!(
                                        "{}{}",
                                        Self::LOCAL_VAR_PREFIX,
                                        l.temp_index
                                    ));
                                    p_assignments.get_index_of(&tmp).unwrap() as u32
                                };
                                p_local.push(RenamedVarNode {
                                    node: l.node,
                                    assign_idx,
                                    change_scope: l.change_scope,
                                    extra_fn_decl_scope: l.extra_fn_decl_scope,
                                });
                            }
                        }
                        assert_eq!(
                            p_count, self.assignment_count,
                            "CLOSURE_RS_RENAME_VARS_PARALLEL=verify: assignment_count mismatch"
                        );
                        assert_eq!(
                            p_global.len(),
                            self.global_name_nodes.len(),
                            "CLOSURE_RS_RENAME_VARS_PARALLEL=verify: global_name_nodes len mismatch"
                        );
                        for (pg, sg) in p_global.iter().zip(self.global_name_nodes.iter()) {
                            assert_eq!(
                                (pg.node, pg.assign_idx),
                                (sg.node, sg.assign_idx),
                                "CLOSURE_RS_RENAME_VARS_PARALLEL=verify: global_name_nodes mismatch"
                            );
                            verify_renamed_var_change_scopes(&compiler.ast, *pg);
                        }
                        assert_eq!(
                            p_local.len(),
                            self.local_name_nodes.len(),
                            "CLOSURE_RS_RENAME_VARS_PARALLEL=verify: local_name_nodes len mismatch"
                        );
                        for (pl, sl) in p_local.iter().zip(self.local_name_nodes.iter()) {
                            assert_eq!(
                                (pl.node, pl.assign_idx),
                                (sl.node, sl.assign_idx),
                                "CLOSURE_RS_RENAME_VARS_PARALLEL=verify: local_name_nodes mismatch"
                            );
                            verify_renamed_var_change_scopes(&compiler.ast, *pl);
                        }
                        assert_eq!(
                            p_deuniquify, serial_deuniquify,
                            "CLOSURE_RS_RENAME_VARS_PARALLEL=verify: deuniquify list mismatch"
                        );
                        assert_eq!(
                            p_assignments.len(),
                            self.assignments.len(),
                            "CLOSURE_RS_RENAME_VARS_PARALLEL=verify: assignments len mismatch"
                        );
                        for (i, ((pk, pa), (sk, sa))) in p_assignments
                            .iter()
                            .zip(self.assignments.iter())
                            .enumerate()
                        {
                            assert_eq!(
                                (
                                    pk,
                                    pa.is_local,
                                    &pa.old_name,
                                    pa.order_of_occurrence,
                                    pa.count
                                ),
                                (
                                    sk,
                                    sa.is_local,
                                    &sa.old_name,
                                    sa.order_of_occurrence,
                                    sa.count
                                ),
                                "CLOSURE_RS_RENAME_VARS_PARALLEL=verify: assignment[{i}] mismatch"
                            );
                        }
                        assert_eq!(
                            p_pseudo, self.pseudo_name_map,
                            "CLOSURE_RS_RENAME_VARS_PARALLEL=verify: pseudo_name_map mismatch"
                        );
                        assert_eq!(
                            p_reserved, *reserved_names,
                            "CLOSURE_RS_RENAME_VARS_PARALLEL=verify: reserved_names mismatch"
                        );
                    }

                    // Make sure that new names don't overlap with extern names.
                    reserved_names.extend(self.extern_names.iter().cloned());
                }
            } else {
                let global_vars = collect_global_var_names(compiler, root);
                let may_contain_synthetic_blocks = compiler
                    .get_options_opt()
                    .is_none_or(|options| options.get_synthetic_block_start_marker().is_some());
                let worker_batches = if threads >= 2 {
                    run_parallel_process_vars(
                        &compiler.ast,
                        compiler.get_coding_convention(),
                        &global_vars,
                        &batches,
                        threads,
                        self.local_renaming_only,
                        self.prefer_stable_names,
                        self.pseudo_name_map.is_some(),
                        may_contain_synthetic_blocks,
                    )
                } else {
                    Some(vec![run_worker_batch(
                        &compiler.ast,
                        compiler.get_coding_convention(),
                        &global_vars,
                        &units,
                        self.local_renaming_only,
                        self.prefer_stable_names,
                        self.pseudo_name_map.is_some(),
                        may_contain_synthetic_blocks,
                    )])
                };
                if let Some(worker_batches) = worker_batches {
                    let mut reserved_names = self.reserved_names.write().unwrap();
                    let merged = merge_parallel_events(
                        compiler,
                        worker_batches,
                        &mut self.local_temp_assignments,
                        &mut self.pseudo_name_map,
                        &mut reserved_names,
                        &mut self.assignment_count,
                        &mut self.assignments,
                        true,
                        None,
                    );
                    parallel_rewrite_batches = Some(merged);
                    // Make sure that new names don't overlap with extern names.
                    reserved_names.extend(self.extern_names.iter().cloned());
                } else {
                    self.run_serial_process_vars(compiler, root);
                }
            }
        } else {
            self.run_serial_process_vars(compiler, root);
        }

        // Rename vars, sorted by frequency of occurrence to minimize code size.
        let vars_by_frequency = Self::tree_set(
            &self.assignments,
            0..self.assignments.len(),
            Self::frequency_comparator,
        );

        // First try to reuse names from an earlier compilation.
        if self.prev_used_rename_map.is_some() {
            self.reuse_previously_used_variable_map(&vars_by_frequency);
        }

        // Assign names, sorted by descending frequency to minimize code size.
        self.assign_names(&vars_by_frequency);

        // Rust-only (performance divergence): deduplicate change-scope reports across renamed
        // nodes using pre-captured enclosing change scopes so each changed scope updates
        // `change_timeline` once instead of walking parent/externs chains on every renamed node.
        let report_each = compiler.get_change_tracker_ref().change_times_are_shown();
        let mut last_cs: Option<NodeId> = None;
        let mut reported_cs: LookupSet<NodeId> = LookupSet::default();
        let mut report_cs = |compiler: &mut AbstractCompiler, cs: NodeId| {
            if last_cs != Some(cs) || report_each {
                last_cs = Some(cs);
                if reported_cs.insert(cs) || report_each {
                    compiler.report_change_to_change_scope(cs);
                }
            }
        };

        if let Some(ref merged_batches) = parallel_rewrite_batches
            && self.pseudo_name_map.is_none()
        {
            // Compact L1/L2-resident new-name tables: avoid indexing `self.assignments` and avoid
            // comparing `old_name == new_name` on every node.
            let assign_new_names: Vec<Option<JsString>> = self
                .assignments
                .values()
                .map(|a| {
                    a.new_name
                        .as_ref()
                        .filter(|new_name| **new_name != a.old_name)
                        .cloned()
                })
                .collect();
            let mut local_temp_new_names: Vec<Option<JsString>> =
                Vec::with_capacity(self.local_temp_assignments.len());
            let mut has_self_mapped_temp = false;
            for &slot in &self.local_temp_assignments {
                if let Some(a_idx) = slot {
                    if let Some(ref nn) = assign_new_names[a_idx] {
                        local_temp_new_names.push(Some(nn.clone()));
                    } else {
                        has_self_mapped_temp = true;
                        local_temp_new_names.push(None);
                    }
                } else {
                    local_temp_new_names.push(None);
                }
            }
            // Pass 1: Rename globals (per-batch L1-resident slice; `old_name != new_name` already
            // checked per assignment).
            let mut batch_new: Vec<Option<&JsString>> = Vec::new();
            for batch in merged_batches {
                if batch.global_nodes.is_empty() {
                    continue;
                }
                batch_new.clear();
                batch_new.extend(
                    batch
                        .named_remap
                        .iter()
                        .map(|&a_idx| assign_new_names[a_idx as usize].as_ref()),
                );
                for entry in &batch.global_nodes {
                    if let Some(new_name) = batch_new[entry.local_idx as usize] {
                        entry.node.set_string(compiler, new_name.clone());
                        if let Some(cs) = entry.change_scope {
                            report_cs(compiler, cs);
                            if let Some(extra) = entry.extra_fn_decl_scope {
                                report_cs(compiler, extra);
                            }
                        } else {
                            compiler.report_change_to_enclosing_scope(entry.node);
                            let parent = entry.node.get_parent(compiler).unwrap();
                            if parent.is_function(compiler)
                                && NodeUtil::is_function_declaration(compiler, parent)
                            {
                                compiler.report_change_to_enclosing_scope(parent);
                            }
                        }
                    }
                }
            }
            // Pass 2: Rename locals (indexed directly by `temp_index` into L1-resident table).
            for batch in merged_batches {
                for entry in &batch.local_nodes {
                    let new_name_opt: Option<&JsString> =
                        if let Ok(slot) = usize::try_from(entry.temp_index) {
                            local_temp_new_names.get(slot).and_then(|o| o.as_ref())
                        } else {
                            let tmp = JsString::from(format!(
                                "{}{}",
                                Self::LOCAL_VAR_PREFIX,
                                entry.temp_index
                            ));
                            self.assignments
                                .get_index_of(&tmp)
                                .and_then(|idx| assign_new_names[idx].as_ref())
                        };
                    if let Some(new_name) = new_name_opt {
                        if *new_name != *entry.node.get_string_ref(compiler) {
                            entry.node.set_string(compiler, new_name.clone());
                            if let Some(cs) = entry.change_scope {
                                report_cs(compiler, cs);
                                if let Some(extra) = entry.extra_fn_decl_scope {
                                    report_cs(compiler, extra);
                                }
                            } else {
                                compiler.report_change_to_enclosing_scope(entry.node);
                                let parent = entry.node.get_parent(compiler).unwrap();
                                if parent.is_function(compiler)
                                    && NodeUtil::is_function_declaration(compiler, parent)
                                {
                                    compiler.report_change_to_enclosing_scope(parent);
                                }
                            }
                        }
                    } else if has_self_mapped_temp {
                        let temp_name = JsString::from(format!(
                            "{}{}",
                            Self::LOCAL_VAR_PREFIX,
                            entry.temp_index
                        ));
                        if temp_name != *entry.node.get_string_ref(compiler) {
                            entry.node.set_string(compiler, temp_name);
                        }
                    }
                }
            }
        } else if let Some(merged_batches) = parallel_rewrite_batches {
            // Pseudo-name mode with parallel batches.
            for batch in &merged_batches {
                for g in &batch.global_nodes {
                    let assign_idx = batch.named_remap[g.local_idx as usize];
                    let entry = RenamedVarNode {
                        node: g.node,
                        assign_idx,
                        change_scope: g.change_scope,
                        extra_fn_decl_scope: g.extra_fn_decl_scope,
                    };
                    let new_name = self.get_new_global_name(entry.node, assign_idx as usize);
                    Self::set_name_and_report_dedup(compiler, entry, new_name, &mut report_cs);
                }
            }
            for batch in &merged_batches {
                for l in &batch.local_nodes {
                    let assign_idx = if let Ok(slot) = usize::try_from(l.temp_index) {
                        self.local_temp_assignments[slot].unwrap()
                    } else {
                        let tmp =
                            JsString::from(format!("{}{}", Self::LOCAL_VAR_PREFIX, l.temp_index));
                        self.assignments.get_index_of(&tmp).unwrap()
                    };
                    let entry = RenamedVarNode {
                        node: l.node,
                        assign_idx: assign_idx as u32,
                        change_scope: l.change_scope,
                        extra_fn_decl_scope: l.extra_fn_decl_scope,
                    };
                    let new_name = self.get_new_local_name(entry.node, assign_idx);
                    if new_name.is_some() {
                        Self::set_name_and_report_dedup(compiler, entry, new_name, &mut report_cs);
                    } else {
                        let temp_name = self.assignments[assign_idx].old_name.clone();
                        if temp_name != *entry.node.get_string_ref(compiler) {
                            entry.node.set_string(compiler, temp_name);
                        }
                    }
                }
            }
        } else {
            // Rename the globals!
            for i in 0..self.global_name_nodes.len() {
                let entry = self.global_name_nodes[i];
                let new_name = self.get_new_global_name(entry.node, entry.assign_idx as usize);
                Self::set_name_and_report_dedup(compiler, entry, new_name, &mut report_cs);
            }

            // Rename the locals!
            for i in 0..self.local_name_nodes.len() {
                let entry = self.local_name_nodes[i];
                let new_name = self.get_new_local_name(entry.node, entry.assign_idx as usize);
                if new_name.is_some() {
                    Self::set_name_and_report_dedup(compiler, entry, new_name, &mut report_cs);
                } else {
                    // Edge case: `prev_used_rename_map` mapped the temp name to itself;
                    // Java leaves the temporary name on the node without reporting a change.
                    let temp_name = self.assignments[entry.assign_idx as usize].old_name.clone();
                    if temp_name != *entry.node.get_string_ref(compiler) {
                        entry.node.set_string(compiler, temp_name);
                    }
                }
            }
        }
        SyntacticScopeCache::drain_changes_coarsely(compiler);
    }

    // port: RenameVars#setNameAndReport
    #[inline]
    fn set_name_and_report_dedup(
        compiler: &mut AbstractCompiler,
        entry: RenamedVarNode,
        new_name: Option<JsString>,
        report_cs: &mut impl FnMut(&mut AbstractCompiler, NodeId),
    ) {
        // A null newName, indicates it should not be renamed.
        // Because local nodes keep their original spelling until final renaming,
        // `new_name != *n.get_string_ref(compiler)` checks both whether the node
        // needs updating and whether the final name differs from the original.
        if let Some(new_name) = new_name
            && new_name != *entry.node.get_string_ref(compiler)
        {
            entry.node.set_string(compiler, new_name);
            if let Some(cs) = entry.change_scope {
                report_cs(compiler, cs);
                if let Some(extra) = entry.extra_fn_decl_scope {
                    report_cs(compiler, extra);
                }
            } else {
                compiler.report_change_to_enclosing_scope(entry.node);
                let parent = entry.node.get_parent(compiler).unwrap();
                if parent.is_function(compiler)
                    && NodeUtil::is_function_declaration(compiler, parent)
                {
                    // If we are renaming a function declaration, make sure the containing scope
                    // has the opportunity to act on the change.
                    compiler.report_change_to_enclosing_scope(parent);
                }
            }
        }
    }

    // port: RenameVars#getNewGlobalName
    fn get_new_global_name(&self, n: NodeId, assign_idx: usize) -> Option<JsString> {
        let a = &self.assignments[assign_idx];
        if let Some(new_name) = &a.new_name
            && *new_name != a.old_name
        {
            if let Some(pseudo_name_map) = &self.pseudo_name_map {
                return pseudo_name_map.get(&n).cloned();
            }
            Some(new_name.clone())
        } else {
            None
        }
    }

    // port: RenameVars#getNewLocalName
    fn get_new_local_name(&self, n: NodeId, assign_idx: usize) -> Option<JsString> {
        let a = &self.assignments[assign_idx];
        if *a.new_name.as_ref().unwrap() != a.old_name {
            if let Some(pseudo_name_map) = &self.pseudo_name_map {
                return pseudo_name_map.get(&n).cloned();
            }
            return a.new_name.clone();
        }
        None
    }

    // port: RenameVars#recordPseudoName
    fn record_pseudo_name(
        pseudo_name_map: &mut IndexMap<NodeId, JsString>,
        compiler: &AbstractCompiler,
        n: NodeId,
    ) {
        // Variable names should be in a different name space than
        // property pseudo names.
        let pseudo_name = JsString::from("$")
            .concat(n.get_string_ref(compiler))
            .concat(&JsString::from("$$"));
        pseudo_name_map.insert(n, pseudo_name);
    }

    /// Runs through the assignments and reuses as many names as possible from the previously used
    /// variable map. Updates reservedNames with the set of names that were reused.
    // port: RenameVars#reusePreviouslyUsedVariableMap
    fn reuse_previously_used_variable_map(&mut self, vars_to_rename: &[usize]) {
        let prev_used_rename_map = self.prev_used_rename_map.clone().unwrap();
        // If prevUsedRenameMap had duplicate values then this pass would be
        // non-deterministic.
        // In such a case, the following will throw an IllegalArgumentException.
        prev_used_rename_map.get_new_name_to_original_name_map();
        for &a in vars_to_rename {
            let prev_new_name = prev_used_rename_map.lookup_new_name(&self.assignments[a].old_name);
            let Some(prev_new_name) = prev_new_name else {
                continue;
            };
            if self.reserved_names.read().unwrap().contains(&prev_new_name) {
                continue;
            }

            if self.assignments[a].is_local
                || (!self.extern_names.contains(&self.assignments[a].old_name)
                    && prev_new_name.starts_with(&self.prefix))
            {
                self.reserved_names
                    .write()
                    .unwrap()
                    .insert(prev_new_name.clone());
                self.finalize_name_assignment(a, prev_new_name);
            }
        }
    }

    /// Determines which new names to substitute for the original names.
    // port: RenameVars#assignNames
    fn assign_names(&mut self, vars_to_rename: &[usize]) {
        self.name_generator.reset(
            self.reserved_names.clone(),
            self.prefix.clone(),
            &self.reserved_characters,
        );

        // Local variables never need a prefix.
        // Also, we need to avoid conflicts between global and local variable
        // names; we do this by having using the same generator (not two
        // instances). The case where global variables have a prefix (and
        // therefore we use two different generators) but a local variable name
        // might nevertheless conflict with a global one is not handled.
        // (`None` stands for "the same generator as globalNameGenerator".)
        let mut local_name_generator: Option<Box<dyn NameGenerator>> = if self.prefix.is_empty() {
            None
        } else {
            Some(self.name_generator.clone(
                self.reserved_names.clone(),
                JsString::from(""),
                &self.reserved_characters,
            ))
        };

        // Generated names and the assignments for non-local vars.
        let mut pending_assignments: Vec<usize> = Vec::new();
        let mut generated_names_for_assignments: Vec<JsString> = Vec::new();

        if local_name_generator.is_none()
            && let Some(dng) = (&mut *self.name_generator as &mut dyn std::any::Any)
                .downcast_mut::<DefaultNameGenerator>()
        {
            let needed = vars_to_rename
                .iter()
                .filter(|&&a| {
                    self.assignments[a].new_name.is_none()
                        && !self.extern_names.contains(&self.assignments[a].old_name)
                })
                .count();
            let mut batch_names = Vec::with_capacity(needed);
            dng.generate_next_names_interned(needed, &mut batch_names, true);
            let mut gen_iter = batch_names.into_iter();
            for &a in vars_to_rename {
                if self.assignments[a].new_name.is_some()
                    || self.extern_names.contains(&self.assignments[a].old_name)
                {
                    continue;
                }
                let new_name = gen_iter.next().unwrap();
                if self.assignments[a].is_local {
                    self.finalize_name_assignment(a, new_name);
                } else {
                    pending_assignments.push(a);
                    generated_names_for_assignments.push(new_name);
                }
            }
        } else {
            for &a in vars_to_rename {
                if self.assignments[a].new_name.is_some() {
                    continue;
                }

                if self.extern_names.contains(&self.assignments[a].old_name) {
                    continue;
                }

                let new_name;
                if self.assignments[a].is_local {
                    // For local variable, we make the assignment right away.
                    new_name = match &mut local_name_generator {
                        Some(local_name_generator) => local_name_generator.generate_next_name(),
                        None => self.name_generator.generate_next_name(),
                    };
                    self.finalize_name_assignment(a, new_name.clone());
                } else {
                    // For non-local variable, delay finalizing the name assignment
                    // until we know how many new names we'll have of length 2, 3, etc.
                    new_name = self.name_generator.generate_next_name();
                    pending_assignments.push(a);
                    generated_names_for_assignments.push(new_name.clone());
                }
                self.reserved_names.write().unwrap().insert(new_name);
            }
        }

        // Now that we have a list of generated names, and a list of variable
        // Assignment objects, we assign the generated names to the vars as
        // follows:
        // 1) The most frequent vars get the shorter names.
        // 2) If N number of vars are going to be assigned names of the same
        //    length, we assign the N names based on the order at which the vars
        //    first appear in the source. This makes the output somewhat less
        //    random, because symbols declared close together are assigned names
        //    that are quite similar. With this heuristic, the output is more
        //    compressible.
        //    For instance, the output may look like:
        //    var da = "..", ea = "..";
        //    function fa() { .. } function ga() { .. }

        let num_pending_assignments = generated_names_for_assignments.len();
        let mut i = 0;
        while i < num_pending_assignments {
            // Add k number of Assignment to the set, where k is the number of
            // generated names of the same length.
            let len = generated_names_for_assignments[i].length();
            let mut same_length = Vec::new();
            let mut j = i;
            while j < num_pending_assignments && generated_names_for_assignments[j].length() == len
            {
                same_length.push(pending_assignments[j]);
                j += 1;
            }
            let vars_by_order_of_occurrence = Self::tree_set(
                &self.assignments,
                same_length,
                Self::order_of_occurrence_comparator,
            );

            // Now, make the assignments
            for a in vars_by_order_of_occurrence {
                self.finalize_name_assignment(a, generated_names_for_assignments[i].clone());
                i += 1;
            }
        }
    }

    /// Makes a final name assignment.
    // port: RenameVars#finalizeNameAssignment
    fn finalize_name_assignment(&mut self, a: usize, new_name: JsString) {
        // Rust-only (performance divergence): intern once so every renamed node shares the handle.
        let new_name = RhinoStringPool::add_or_get(new_name);
        self.assignments[a].set_new_name(new_name.clone());

        // Keep track of the mapping
        let old_name = self.assignments[a].old_name.clone();
        self.rename_map.insert(old_name, new_name);
    }

    /// Gets the variable map.
    // port: RenameVars#getVariableMap
    pub fn get_variable_map(&self) -> VariableMap {
        VariableMap::new(&self.rename_map)
    }

    /// Rust-only: the field values the test harness reads reflectively (Java tests share the
    /// `nameGenerator` object with the pass and inspect it after the run).
    pub fn replay_fields(&self) -> RenameVarsReplayFields<'_> {
        RenameVarsReplayFields {
            prefix: &self.prefix,
            assignment_count: self.assignment_count,
            local_renaming_only: self.local_renaming_only,
            prefer_stable_names: self.prefer_stable_names,
            name_generator: &*self.name_generator,
        }
    }

    /// Determines whether a variable name is okay to rename.
    // port: RenameVars#okToRenameVar
    fn ok_to_rename_var(compiler: &AbstractCompiler, name: &JsString, is_local: bool) -> bool {
        !compiler
            .get_coding_convention()
            .is_exported(name, /* local= */ is_local)
    }

    /// Returns the index within the scope stack.
    /// e.g. function Foo(a) { var b; function c(d) { } }
    /// a = 0, b = 1, c = 2, d = 3
    // port: RenameVars#getLocalVarIndex
    fn get_local_var_index(
        local_bleeding_functions: &IndexSet<VarId>,
        local_bleeding_functions_per_scope: &IndexMap<ScopeId, Vec<VarId>>,
        prefer_stable_names: bool,
        compiler: &AbstractCompiler,
        v: VarId,
    ) -> i32 {
        let mut num = v.get_index(compiler);
        let Some(mut s) = v.get_scope(compiler).get_parent(compiler) else {
            panic!("Var is not local");
        };

        let mut is_bleeding_into_scope =
            s.get_parent(compiler).is_some() && local_bleeding_functions.contains(&v);

        while s.get_parent(compiler).is_some() {
            let bleeding_functions = local_bleeding_functions_per_scope
                .get(&s)
                .map(Vec::as_slice)
                .unwrap_or_default();
            if is_bleeding_into_scope {
                let index_of = bleeding_functions
                    .iter()
                    .position(|f| *f == v)
                    .map_or(-1, |i| i as i32);
                num += index_of + 1;
                is_bleeding_into_scope = false;
            } else {
                num += bleeding_functions.len() as i32;
            }
            if Self::should_temporarily_rename_locals_in_scope(prefer_stable_names, compiler, s) {
                num += s.get_var_count(compiler);
            }
            s = s.get_parent(compiler).unwrap();
        }
        num
    }

    /// Returns true if the local variables in a scope should be given temporary names (eg, 'L 123')
    /// prior to renaming to allow reuse of names across scopes. With `preferStableNames`,
    /// temporary renaming is disabled if the number of locals in the scope is above a heuristic
    /// threshold to allow effective reuse of rename maps (see `prevUsedRenameMap`). In scopes with
    /// many variables the temporary name given to a variable is unlikely to be the same temporary
    /// name used when the rename map was created.
    // port: RenameVars#shouldTemporarilyRenameLocalsInScope
    fn should_temporarily_rename_locals_in_scope(
        prefer_stable_names: bool,
        compiler: &AbstractCompiler,
        s: ScopeId,
    ) -> bool {
        !prefer_stable_names
            || s.get_var_count(compiler) <= Self::MAX_LOCALS_IN_SCOPE_TO_TEMP_RENAME
    }

    // Increment count of an assignment
    // port: RenameVars.ProcessVars#incCount
    fn inc_count_ref(
        assignments: &mut IndexMap<JsString, Assignment>,
        assignment_count: &mut i32,
        name: &JsString,
    ) -> usize {
        if let Some((idx, _, s)) = assignments.get_full_mut(name) {
            s.count += 1;
            return idx;
        }
        let owned = name.clone();
        let (idx, _) =
            assignments.insert_full(owned.clone(), Assignment::new(owned, assignment_count));
        assignments[idx].count += 1;
        idx
    }

    /// Rust-only (performance divergence): cache temporary `"L <index>"` assignment slots by
    /// integer index so local references avoid formatting and hashing a string per node.
    fn inc_local_temp_count(
        assignments: &mut IndexMap<JsString, Assignment>,
        assignment_count: &mut i32,
        local_temp_assignments: &mut Vec<Option<usize>>,
        index: i32,
    ) -> usize {
        if let Ok(slot) = usize::try_from(index) {
            if let Some(Some(assign_idx)) = local_temp_assignments.get(slot).copied() {
                assignments[assign_idx].count += 1;
                return assign_idx;
            }
            let temp_name = JsString::from(format!("{}{}", Self::LOCAL_VAR_PREFIX, index));
            let assign_idx = Self::inc_count_ref(assignments, assignment_count, &temp_name);
            if local_temp_assignments.len() <= slot {
                local_temp_assignments.resize(slot + 1, None);
            }
            local_temp_assignments[slot] = Some(assign_idx);
            return assign_idx;
        }
        let temp_name = JsString::from(format!("{}{}", Self::LOCAL_VAR_PREFIX, index));
        Self::inc_count_ref(assignments, assignment_count, &temp_name)
    }

    /// Rust-only (performance divergence): serial `ProcessVars` traversal using the O(1)
    /// `scope_base_offset` stack (fallback for single-unit inputs or `CLOSURE_RS_RENAME_VARS_PARALLEL=off`).
    fn run_serial_process_vars(&mut self, compiler: &mut AbstractCompiler, root: NodeId) {
        let mut reserved_names = self.reserved_names.write().unwrap();
        let mut visitor = ProcessVars {
            global_name_nodes: &mut self.global_name_nodes,
            local_name_nodes: &mut self.local_name_nodes,
            local_temp_assignments: &mut self.local_temp_assignments,
            pseudo_name_map: &mut self.pseudo_name_map,
            reserved_names: &mut reserved_names,
            assignment_count: &mut self.assignment_count,
            local_bleeding_functions: &mut self.local_bleeding_functions,
            local_bleeding_functions_per_scope: &mut self.local_bleeding_functions_per_scope,
            assignments: &mut self.assignments,
            local_renaming_only: self.local_renaming_only,
            prefer_stable_names: self.prefer_stable_names,
            scope_stack: Vec::new(),
            verify_offsets: false,
            deuniquified_for_verify: None,
        };
        NodeTraversal::traverse(compiler, root, &mut visitor);

        // Make sure that new names don't overlap with extern names.
        reserved_names.extend(self.extern_names.iter().cloned());
    }
}

impl CompilerPass for RenameVars {
    fn process(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, root: NodeId) {
        RenameVars::process(self, compiler, externs, root);
    }
}

/// Rust-only (performance divergence): O(1) per-scope base offset frame maintained by
/// `ProcessVars::enter_scope` / `exit_scope` to avoid walking the scope parent chain in
/// `get_local_var_index`.
struct SerialScopeFrame {
    base_offset: i32,
    var_count: i32,
    should_temp_rename: bool,
    bleeding_count: i32,
}

/// Iterate through the nodes, collect all the NAME nodes that need to be renamed, and count how
/// many times each variable name is referenced.
///
/// Keep track of all name references in globalNameNodes, and localNameNodes.
///
/// To get shorter local variable renaming, we rename local variables to a temporary name
/// "LOCAL_VAR_PREFIX + index" where index is the index of the variable declared in the local scope
/// stack. e.g.
/// Foo(fa, fb) {
///   var c = function(d, e) { return fa; }
/// }
/// The indexes are: fa:0, fb:1, c:2, d:3, e:4
///
/// In that way, local variable names are reused in each global function. e.g. the final code might
/// look like
/// function x(a,b) { ... }
/// function y(a,b,c) { ... }
struct ProcessVars<'a> {
    global_name_nodes: &'a mut Vec<RenamedVarNode>,
    local_name_nodes: &'a mut Vec<RenamedVarNode>,
    local_temp_assignments: &'a mut Vec<Option<usize>>,
    pseudo_name_map: &'a mut Option<IndexMap<NodeId, JsString>>,
    reserved_names: &'a mut IndexSet<JsString>,
    assignment_count: &'a mut i32,
    local_bleeding_functions: &'a mut IndexSet<VarId>,
    local_bleeding_functions_per_scope: &'a mut IndexMap<ScopeId, Vec<VarId>>,
    assignments: &'a mut IndexMap<JsString, Assignment>,
    local_renaming_only: bool,
    prefer_stable_names: bool,
    /// Rust-only (performance divergence): active scope offset stack indexed by scope depth.
    scope_stack: Vec<SerialScopeFrame>,
    /// Rust-only: when true (`CLOSURE_RS_RENAME_VARS_PARALLEL=verify`), cross-check the O(1)
    /// offset stack against Java's `get_local_var_index` on every local variable reference.
    verify_offsets: bool,
    /// Rust-only: records de-uniquified nodes during `verify`.
    deuniquified_for_verify: Option<&'a mut Vec<NodeId>>,
}

impl Callback for ProcessVars<'_> {
    // port: NodeTraversal.AbstractPostOrderCallback#shouldTraverse
    fn should_traverse(
        &mut self,
        _t: &mut NodeTraversal<'_>,
        _n: NodeId,
        _parent: Option<NodeId>,
    ) -> bool {
        true
    }

    // port: RenameVars.ProcessVars#visit
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, parent: Option<NodeId>) {
        if !(n.is_name(t) || n.is_import_star(t)) {
            return;
        }

        // Ignore anonymous functions and classes.
        if n.get_string_ref(t).is_empty() {
            return;
        }

        // "import {x as y} from 'm';"
        // Skip x because it's not a variable in this scope.
        let parent = parent.unwrap();
        if parent.is_import_spec(t)
            && parent.has_two_children(t)
            && parent.get_first_child(t) == Some(n)
        {
            return;
        }

        // Is this local or Global?
        // Bleeding functions should be treated as part of their outer
        // scope, because IE has bugs in how it handles bleeding
        // functions.
        let scope = t.get_scope();
        let var = scope.get_var_of_node(t.get_compiler(), n);
        let local = {
            let compiler = t.get_compiler();
            var.is_some_and(|var| {
                var.is_local(compiler)
                    && (var
                        .get_scope(compiler)
                        .get_parent(compiler)
                        .unwrap()
                        .is_local(compiler)
                        || !var.is_bleeding_function(compiler))
            })
        };

        // Never rename references to the arguments array
        if var.is_some_and(|var| var.is_arguments(t.get_compiler())) {
            let name = n.get_string_ref(t);
            if !self.reserved_names.contains(name) {
                self.reserved_names.insert(name.clone());
            }
            return;
        }

        // Are we renaming global variables?
        if !local && self.local_renaming_only {
            let name = n.get_string_ref(t);
            if !self.reserved_names.contains(name) {
                self.reserved_names.insert(name.clone());
            }
            return;
        }

        // Check if we can rename this.
        let ok_to_rename = {
            let compiler = t.get_compiler();
            let name = n.get_string_ref(compiler);
            RenameVars::ok_to_rename_var(compiler, name, local)
        };
        if !ok_to_rename {
            if local {
                // Blindly de-uniquify for the Prototype library for
                // http://blickly.github.io/closure-compiler-issues/#103
                let name = n.get_string(t);
                let new_name = ContextualRenameInverter::get_original_name(&name);
                if new_name != name {
                    if let Some(log) = self.deuniquified_for_verify.as_mut() {
                        log.push(n);
                    }
                    n.set_string(t, new_name);
                }
            }
            return;
        }

        if let Some(pseudo_name_map) = self.pseudo_name_map.as_mut() {
            RenameVars::record_pseudo_name(pseudo_name_map, t.get_compiler(), n);
        }

        if local && {
            let compiler = t.get_compiler();
            let var_scope = var.unwrap().get_scope(compiler);
            RenameVars::should_temporarily_rename_locals_in_scope(
                self.prefer_stable_names,
                compiler,
                var_scope,
            )
        } {
            // Give local variables a temporary name based on the
            // variable's index in the scope to enable name reuse across
            // locals in independent scopes.
            // Rust-only (performance divergence): O(1) lookup from `scope_stack` instead of
            // walking the scope parent chain on every local reference.
            let var_id = var.unwrap();
            let index = {
                let compiler = t.get_compiler();
                let var_scope = var_id.get_scope(compiler);
                let depth = var_scope.get_depth(compiler) as usize;
                let fast_index = self.scope_stack[depth].base_offset + var_id.get_index(compiler);
                if self.verify_offsets {
                    let ref_index = RenameVars::get_local_var_index(
                        self.local_bleeding_functions,
                        self.local_bleeding_functions_per_scope,
                        self.prefer_stable_names,
                        compiler,
                        var_id,
                    );
                    assert_eq!(
                        fast_index, ref_index,
                        "RenameVars O(1) scope_base_offset mismatch"
                    );
                }
                fast_index
            };
            let assign_idx = RenameVars::inc_local_temp_count(
                self.assignments,
                self.assignment_count,
                self.local_temp_assignments,
                index,
            );
            self.local_name_nodes.push(RenamedVarNode {
                node: n,
                assign_idx: assign_idx as u32,
                change_scope: None,
                extra_fn_decl_scope: None,
            });
        } else if var.is_some() {
            // Not an extern
            // If it's global, increment global count
            let assign_idx = RenameVars::inc_count_ref(
                self.assignments,
                self.assignment_count,
                n.get_string_ref(t),
            );
            self.global_name_nodes.push(RenamedVarNode {
                node: n,
                assign_idx: assign_idx as u32,
                change_scope: None,
                extra_fn_decl_scope: None,
            });
        }
    }

    fn as_scoped_callback(&mut self) -> Option<&mut dyn ScopedCallback> {
        Some(self)
    }
}

impl ScopedCallback for ProcessVars<'_> {
    // port: RenameVars.ProcessVars#enterScope
    fn enter_scope(&mut self, t: &mut NodeTraversal<'_>) {
        let in_global_hoist = t.in_global_hoist_scope();
        let scope = t.get_scope();
        let compiler = t.get_compiler();
        let var_count = scope.get_var_count(compiler);
        let should_temp_rename = !self.prefer_stable_names
            || var_count <= RenameVars::MAX_LOCALS_IN_SCOPE_TO_TEMP_RENAME;

        if !in_global_hoist && should_temp_rename {
            // Rust-only (performance divergence): only a named FUNCTION expression scope can
            // declare a bleeding function var; avoid allocating `get_var_iterable()` on every scope.
            let root_node = scope.get_root_node(compiler);
            if root_node.is_function(compiler)
                && NodeUtil::is_function_expression(compiler, root_node)
            {
                let fn_name = root_node.get_first_child(compiler).unwrap();
                let name_ref = fn_name.get_string_ref(compiler);
                if !name_ref.is_empty() {
                    let name_owned = name_ref.clone();
                    if let Some(current) = scope.get_own_slot(compiler, &name_owned)
                        && current.is_bleeding_function(compiler)
                    {
                        if let Some(parent_frame) = self.scope_stack.last_mut() {
                            parent_frame.bleeding_count += 1;
                        }
                        if self.verify_offsets {
                            self.local_bleeding_functions.insert(current);
                            let parent = scope.get_parent(compiler).unwrap();
                            self.local_bleeding_functions_per_scope
                                .entry(parent)
                                .or_default()
                                .push(current);
                        }
                    }
                }
            }
        }

        let base_offset = if self.scope_stack.len() <= 1 {
            0
        } else {
            let parent = self.scope_stack.last().unwrap();
            parent.base_offset
                + parent.bleeding_count
                + if parent.should_temp_rename {
                    parent.var_count
                } else {
                    0
                }
        };
        self.scope_stack.push(SerialScopeFrame {
            base_offset,
            var_count,
            should_temp_rename,
            bleeding_count: 0,
        });
    }

    // port: RenameVars.ProcessVars#exitScope
    fn exit_scope(&mut self, _t: &mut NodeTraversal<'_>) {
        self.scope_stack.pop();
    }
}

// ---------------------------------------------------------------------------
// Rust-only (performance divergence): parallel ProcessVars on `&Ast` workers.
// ---------------------------------------------------------------------------

/// Rust-only (performance divergence): reads precomputed `BundledScript` / `ScriptNames` for
/// unchanged bundled extern scripts and runs `ReferenceCollector` ONLY on non-bundled or
/// appended user extern scripts, avoiding re-traversing ~300K bundled browser extern AST nodes
/// whenever a user extern file contains non-empty function bodies.
fn collect_extern_variable_names_fast(
    compiler: &mut AbstractCompiler,
    externs: NodeId,
) -> IndexSet<JsString> {
    let mut names = IndexSet::<JsString>::default();
    let mut rc_scripts: Vec<NodeId> = Vec::new();
    let mut saw_bundled = false;
    {
        let ast = &compiler.ast;
        let mut script = externs.get_first_child(ast);
        while let Some(s) = script {
            if !s.is_script(ast) {
                return NodeUtil::collect_extern_variable_names(compiler, externs);
            }
            if let Some(record) = ast.parsed_script_record_with_generated::<BundledScript>(
                s,
                SnapshotUse::SyntaxAndNonParamNames,
            ) && let Some(declared) = record.data.declared_var_names
            {
                saw_bundled = true;
                if record.rest.is_none() {
                    if let Some(nodes) = ScriptNames::of(ast, s, record.data) {
                        names.extend(nodes.globals().map(|name| name.get_string(ast)));
                    } else {
                        names.extend(
                            declared
                                .iter()
                                .map(|&name| RhinoStringPool::add_or_get_str(name)),
                        );
                    }
                } else {
                    rc_scripts.push(s);
                }
            } else {
                rc_scripts.push(s);
            }
            script = s.get_next(ast);
        }
    }
    if !saw_bundled {
        return NodeUtil::collect_extern_variable_names(compiler, externs);
    }
    for s in rc_scripts {
        let mut scope_creator = SyntacticScopeCreator::new();
        let mut refs = ReferenceCollector::new(
            compiler,
            ReferenceCollector::DO_NOTHING_BEHAVIOR,
            &mut scope_creator,
        );
        refs.process(compiler, s);
        for v in refs.get_all_symbols() {
            if !v.is_param(compiler) {
                names.insert(v.get_name(compiler));
            }
        }
    }
    names
}

#[derive(Clone, Copy)]
enum FirstVarOrder {
    LocalTemp(i32),
    Named(u32),
}

#[derive(Clone, Copy)]
struct WorkerLocalNode {
    node: NodeId,
    temp_index: i32,
    change_scope: Option<NodeId>,
    extra_fn_decl_scope: Option<NodeId>,
}

#[derive(Clone, Copy)]
struct WorkerNamedNode {
    node: NodeId,
    local_idx: u32,
    change_scope: Option<NodeId>,
    extra_fn_decl_scope: Option<NodeId>,
}

struct WorkerVarsResult {
    first_orders: Vec<FirstVarOrder>,
    temp_counts: Vec<i32>,
    neg_temp_counts: LookupMap<i32, i32>,
    local_named: Vec<(JsString, i32)>,
    local_nodes: Vec<WorkerLocalNode>,
    global_nodes: Vec<WorkerNamedNode>,
    deuniquify_nodes: Vec<NodeId>,
    pseudo_nodes: Vec<NodeId>,
    local_reserved: IndexSet<JsString>,
}

struct MergedVarsBatch {
    local_nodes: Vec<WorkerLocalNode>,
    global_nodes: Vec<WorkerNamedNode>,
    named_remap: Vec<u32>,
}

fn verify_renamed_var_change_scopes(ast: &Ast, entry: RenamedVarNode) {
    let expected_cs = if entry.node.is_script(ast) {
        Some(entry.node)
    } else {
        ChangeTracker::get_enclosing_change_scope_root(ast, entry.node.get_parent(ast))
    };
    let parent = entry.node.get_parent(ast).unwrap();
    let expected_extra =
        if parent.is_function(ast) && NodeUtil::is_function_declaration(ast, parent) {
            ChangeTracker::get_enclosing_change_scope_root(ast, parent.get_parent(ast))
        } else {
            None
        };
    if entry.change_scope.is_some() {
        assert_eq!(
            entry.change_scope, expected_cs,
            "CLOSURE_RS_RENAME_VARS_PARALLEL=verify: change_scope mismatch"
        );
        assert_eq!(
            entry.extra_fn_decl_scope, expected_extra,
            "CLOSURE_RS_RENAME_VARS_PARALLEL=verify: extra_fn_decl_scope mismatch"
        );
    }
}

struct RenameVarsBatch {
    units: Vec<NodeId>,
    weight: u64,
}

const MAX_GLOBAL_VAR_POOL_BIT_ID: u32 = 1 << 20;

struct GlobalVarFilter {
    pool_bits: Vec<u64>,
    max_bit_id: u32,
    all_in_bits: bool,
    fallback: LookupSet<JsString>,
}

impl GlobalVarFilter {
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

fn collect_global_var_names(compiler: &mut AbstractCompiler, root: NodeId) -> GlobalVarFilter {
    let global_scope = SyntacticScopeCreator::new().create_scope(compiler, root, None);
    let arena = ScopeArena::read(compiler);
    let vars = &arena.scopes[global_scope.index()].abstract_scope.vars;
    let mut names = LookupSet::with_capacity(vars.len());
    let mut max_id = 0u32;
    let mut has_any = false;
    let mut all_in_bits = true;
    for (name, _) in vars.iter() {
        if let Some(id) = name.interned_pool_id()
            && id < MAX_GLOBAL_VAR_POOL_BIT_ID
        {
            has_any = true;
            if id > max_id {
                max_id = id;
            }
        } else {
            all_in_bits = false;
        }
        names.insert(name.clone());
    }
    let (pool_bits, max_bit_id) = if has_any {
        let limit = max_id + 1;
        let mut bits = vec![0u64; ((limit as usize) + 63) >> 6];
        for (name, _) in vars.iter() {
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
    GlobalVarFilter {
        pool_bits,
        max_bit_id,
        all_in_bits,
        fallback: names,
    }
}

/// Collects top-level units under `root` whose local scopes are independent of one another:
/// each child statement of every non-module `SCRIPT`, and each `MODULE_BODY` as a whole unit
/// (since sibling statements inside a `MODULE_BODY` share the module's local bleeding count).
fn collect_rename_vars_units(ast: &Ast, root: NodeId) -> Vec<NodeId> {
    fn push_children(ast: &Ast, n: NodeId, out: &mut Vec<NodeId>) {
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            out.push(c);
            child = c.get_next(ast);
        }
    }
    let mut units = Vec::new();
    if root.is_root(ast) {
        let mut child = root.get_first_child(ast);
        while let Some(c) = child {
            if c.is_script(ast) {
                push_children(ast, c, &mut units);
            } else {
                units.push(c);
            }
            child = c.get_next(ast);
        }
    } else if root.is_script(ast) {
        push_children(ast, root, &mut units);
    }
    units
}

fn pack_rename_vars_batches(
    ast: &Ast,
    units: &[NodeId],
    total_weight: u64,
    threads: usize,
) -> Vec<RenameVarsBatch> {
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
            batches.push(RenameVarsBatch {
                units: std::mem::take(&mut current_units),
                weight: current_weight,
            });
            current_weight = 0;
        }
        current_units.push(unit);
        current_weight += w;
        if current_weight >= target_weight {
            batches.push(RenameVarsBatch {
                units: std::mem::take(&mut current_units),
                weight: current_weight,
            });
            current_weight = 0;
        }
    }
    if !current_units.is_empty() {
        batches.push(RenameVarsBatch {
            units: current_units,
            weight: current_weight,
        });
    }
    batches
}

#[allow(clippy::too_many_arguments)]
fn run_worker_batch(
    ast: &Ast,
    coding_convention: &dyn CodingConvention,
    global_vars: &GlobalVarFilter,
    units: &[NodeId],
    local_renaming_only: bool,
    prefer_stable_names: bool,
    generate_pseudo_names: bool,
    may_contain_synthetic_blocks: bool,
) -> WorkerVarsResult {
    let mut worker = WorkerProcessVars {
        ast,
        coding_convention,
        global_vars,
        local_renaming_only,
        prefer_stable_names,
        generate_pseudo_names,
        may_contain_synthetic_blocks,
        in_local_hoist: false,
        current_change_scope: None,
        pending_fn_decl_outer_cs: None,
        frames: Vec::new(),
        named_pool_map: LookupMap::default(),
        named_other_map: LookupMap::default(),
        out: WorkerVarsResult {
            first_orders: Vec::new(),
            temp_counts: Vec::new(),
            neg_temp_counts: LookupMap::default(),
            local_named: Vec::new(),
            local_nodes: Vec::new(),
            global_nodes: Vec::new(),
            deuniquify_nodes: Vec::new(),
            pseudo_nodes: Vec::new(),
            local_reserved: IndexSet::default(),
        },
    };
    for &unit in units {
        let parent = unit.get_parent(ast);
        worker.current_change_scope = ChangeTracker::get_enclosing_change_scope_root(ast, parent);
        worker.pending_fn_decl_outer_cs = None;
        worker.traverse_node(unit, parent);
    }
    worker.out
}

#[allow(clippy::too_many_arguments)]
fn run_parallel_process_vars(
    ast: &Ast,
    coding_convention: &dyn CodingConvention,
    global_vars: &GlobalVarFilter,
    batches: &[RenameVarsBatch],
    threads: usize,
    local_renaming_only: bool,
    prefer_stable_names: bool,
    generate_pseudo_names: bool,
    may_contain_synthetic_blocks: bool,
) -> Option<Vec<WorkerVarsResult>> {
    if batches.is_empty() {
        return Some(Vec::new());
    }
    // Schedule heaviest batches first so long functions/modules start immediately while merging
    // back in exact `0..batches.len()` source order.
    let mut order: Vec<usize> = (0..batches.len()).collect();
    order.sort_by(|&a, &b| batches[b].weight.cmp(&batches[a].weight));

    let results = parallel_parse::run_scoped_indexed(
        "closure-rename-vars",
        threads,
        &order,
        |_, &batch_idx| {
            let batch = &batches[batch_idx];
            Some((
                batch_idx,
                parallel_parse::catch_unwind_quietly(|| {
                    run_worker_batch(
                        ast,
                        coding_convention,
                        global_vars,
                        &batch.units,
                        local_renaming_only,
                        prefer_stable_names,
                        generate_pseudo_names,
                        may_contain_synthetic_blocks,
                    )
                }),
            ))
        },
    );

    let mut ordered: Vec<Option<WorkerVarsResult>> = (0..batches.len()).map(|_| None).collect();
    for (_, (batch_idx, res)) in results.into_iter().flatten() {
        ordered[batch_idx] = Some(res?);
    }
    ordered.into_iter().collect()
}

#[allow(clippy::too_many_arguments)]
fn merge_parallel_events(
    compiler: &mut AbstractCompiler,
    batches: Vec<WorkerVarsResult>,
    local_temp_assignments: &mut Vec<Option<usize>>,
    pseudo_name_map: &mut Option<IndexMap<NodeId, JsString>>,
    reserved_names: &mut IndexSet<JsString>,
    assignment_count: &mut i32,
    assignments: &mut IndexMap<JsString, Assignment>,
    apply_deuniquify: bool,
    mut deuniquified_log: Option<&mut Vec<NodeId>>,
) -> Vec<MergedVarsBatch> {
    let mut merged = Vec::with_capacity(batches.len());
    for batch in batches {
        for name in batch.local_reserved {
            if !reserved_names.contains(&name) {
                reserved_names.insert(name);
            }
        }
        for n in batch.deuniquify_nodes {
            if let Some(log) = deuniquified_log.as_mut() {
                log.push(n);
            }
            if apply_deuniquify {
                let name = n.get_string(compiler);
                let new_name = ContextualRenameInverter::get_original_name(&name);
                if new_name != name {
                    n.set_string(compiler, new_name);
                }
            }
        }
        if let Some(pseudo) = pseudo_name_map.as_mut() {
            for n in batch.pseudo_nodes {
                RenameVars::record_pseudo_name(pseudo, compiler, n);
            }
        }
        let mut named_remap = vec![u32::MAX; batch.local_named.len()];
        for order in batch.first_orders {
            match order {
                FirstVarOrder::LocalTemp(temp_index) => {
                    let count = if let Ok(slot) = usize::try_from(temp_index) {
                        batch.temp_counts[slot]
                    } else {
                        *batch.neg_temp_counts.get(&temp_index).unwrap()
                    };
                    let assign_idx = RenameVars::inc_local_temp_count(
                        assignments,
                        assignment_count,
                        local_temp_assignments,
                        temp_index,
                    );
                    if count > 1 {
                        assignments[assign_idx].count += count - 1;
                    }
                }
                FirstVarOrder::Named(local_idx) => {
                    let (ref name, count) = batch.local_named[local_idx as usize];
                    let assign_idx = RenameVars::inc_count_ref(assignments, assignment_count, name);
                    if count > 1 {
                        assignments[assign_idx].count += count - 1;
                    }
                    named_remap[local_idx as usize] = assign_idx as u32;
                }
            }
        }
        merged.push(MergedVarsBatch {
            local_nodes: batch.local_nodes,
            global_nodes: batch.global_nodes,
            named_remap,
        });
    }
    merged
}

#[derive(Clone, Copy)]
struct WorkerVar {
    index: i32,
    is_param: bool,
    is_bleeding: bool,
}

const EMPTY_WORKER_VAR: WorkerVar = WorkerVar {
    index: 0,
    is_param: false,
    is_bleeding: false,
};

/// Rust-only (performance divergence): inline-first scope variable table keyed by interned pool
/// ID (`<= 8` entries with zero heap allocations and zero `JsString` clones), promoting to a
/// pool-ID `LookupMap` above 8 entries and falling back to `JsString` keys if uninterned names
/// are encountered.
enum WorkerVarTable {
    Inline {
        entries: [(u32, WorkerVar); 8],
        len: u8,
    },
    LargePool {
        map: LookupMap<u32, WorkerVar>,
        keys: Vec<u32>,
    },
    LargeMap(LookupMap<JsString, WorkerVar>),
}

impl WorkerVarTable {
    #[inline]
    fn new() -> Self {
        Self::Inline {
            entries: [(0, EMPTY_WORKER_VAR); 8],
            len: 0,
        }
    }

    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::Inline { len, .. } => *len as usize,
            Self::LargePool { map, .. } => map.len(),
            Self::LargeMap(m) => m.len(),
        }
    }

    #[inline]
    fn get(&self, name: &JsString) -> Option<WorkerVar> {
        match self {
            Self::Inline { entries, len } => {
                let slice = &entries[..*len as usize];
                if let Some(pid) = name.interned_pool_id() {
                    for &(k_pid, var) in slice {
                        if k_pid == pid {
                            return Some(var);
                        }
                    }
                    None
                } else {
                    for &(k_pid, var) in slice {
                        if JsString::from_interned_id_ref(k_pid) == name {
                            return Some(var);
                        }
                    }
                    None
                }
            }
            Self::LargePool { map, keys } => {
                if let Some(pid) = name.interned_pool_id() {
                    map.get(&pid).copied()
                } else {
                    keys.iter()
                        .find(|&&pid| JsString::from_interned_id_ref(pid) == name)
                        .and_then(|pid| map.get(pid).copied())
                }
            }
            Self::LargeMap(m) => m.get(name).copied(),
        }
    }

    fn insert(&mut self, name: &JsString, var: WorkerVar) {
        match self {
            Self::Inline { entries, len } => {
                if let Some(pid) = name.interned_pool_id() {
                    let n = *len as usize;
                    if n < entries.len() {
                        entries[n] = (pid, var);
                        *len = (n + 1) as u8;
                    } else {
                        let mut map = LookupMap::with_capacity(16);
                        let mut keys = Vec::with_capacity(16);
                        for &(k_pid, v) in entries.iter() {
                            map.insert(k_pid, v);
                            keys.push(k_pid);
                        }
                        map.insert(pid, var);
                        keys.push(pid);
                        *self = Self::LargePool { map, keys };
                    }
                } else {
                    let n = *len as usize;
                    let mut map = LookupMap::with_capacity((n + 1).max(8));
                    for &(k_pid, v) in &entries[..n] {
                        map.insert(JsString::from_interned_id_ref(k_pid).clone(), v);
                    }
                    map.insert(name.clone(), var);
                    *self = Self::LargeMap(map);
                }
            }
            Self::LargePool { map, keys } => {
                if let Some(pid) = name.interned_pool_id() {
                    if map.insert(pid, var).is_none() {
                        keys.push(pid);
                    }
                } else {
                    let mut promoted = LookupMap::with_capacity(map.len() * 2);
                    for &k_pid in keys.iter() {
                        if let Some(&v) = map.get(&k_pid) {
                            promoted.insert(JsString::from_interned_id_ref(k_pid).clone(), v);
                        }
                    }
                    promoted.insert(name.clone(), var);
                    *self = Self::LargeMap(promoted);
                }
            }
            Self::LargeMap(m) => {
                m.insert(name.clone(), var);
            }
        }
    }
}

const IMPLICIT_ARGUMENTS: u8 = 1 << 0;
const IMPLICIT_EXPORTS: u8 = 1 << 1;
const IMPLICIT_SUPER: u8 = 1 << 2;
const IMPLICIT_THIS: u8 = 1 << 3;

#[inline]
fn implicit_mask(ast: &Ast, root: NodeId) -> u8 {
    match root.get_token(ast) {
        Token::FUNCTION => {
            if !root.is_arrow_function(ast) {
                IMPLICIT_ARGUMENTS | IMPLICIT_SUPER | IMPLICIT_THIS
            } else {
                0
            }
        }
        Token::MODULE_BODY => {
            if root
                .get_parent(ast)
                .is_some_and(|p| p.get_boolean_prop(ast, NodeId::GOOG_MODULE))
            {
                IMPLICIT_EXPORTS
            } else {
                0
            }
        }
        Token::BLOCK => {
            if NodeUtil::is_class_static_block(ast, root) {
                IMPLICIT_SUPER | IMPLICIT_THIS
            } else {
                0
            }
        }
        Token::MEMBER_FIELD_DEF | Token::COMPUTED_FIELD_DEF => IMPLICIT_SUPER | IMPLICIT_THIS,
        _ => 0,
    }
}

#[inline]
fn implicit_bit(iv: ImplicitVar) -> u8 {
    match iv {
        ImplicitVar::ARGUMENTS => IMPLICIT_ARGUMENTS,
        ImplicitVar::EXPORTS => IMPLICIT_EXPORTS,
        ImplicitVar::SUPER => IMPLICIT_SUPER,
        ImplicitVar::THIS => IMPLICIT_THIS,
    }
}

#[inline]
fn name_bloom_bit(name: &JsString) -> u64 {
    1u64 << (name.hash_bits_u32() & 63)
}

struct WorkerScopeFrame {
    vars: WorkerVarTable,
    name_bits: u64,
    implicit_bits: u8,
    is_function_scope: bool,
    base_offset: i32,
    var_count: i32,
    should_temp_rename: bool,
    bleeding_count: i32,
}

#[derive(Clone, Copy)]
enum WorkerResolvedVar {
    Global,
    Local {
        is_arguments: bool,
        is_bleeding: bool,
        parent_is_local: bool,
        should_temp_rename: bool,
        temp_index: i32,
    },
}

struct WorkerProcessVars<'a> {
    ast: &'a Ast,
    coding_convention: &'a dyn CodingConvention,
    global_vars: &'a GlobalVarFilter,
    local_renaming_only: bool,
    prefer_stable_names: bool,
    generate_pseudo_names: bool,
    may_contain_synthetic_blocks: bool,
    in_local_hoist: bool,
    current_change_scope: Option<NodeId>,
    pending_fn_decl_outer_cs: Option<NodeId>,
    frames: Vec<WorkerScopeFrame>,
    named_pool_map: LookupMap<u32, u32>,
    named_other_map: LookupMap<JsString, u32>,
    out: WorkerVarsResult,
}

impl<'a> WorkerProcessVars<'a> {
    #[inline]
    fn creates_block_scope(&self, n: NodeId) -> bool {
        match n.get_token(self.ast) {
            Token::BLOCK => {
                if self.may_contain_synthetic_blocks && n.is_synthetic_block(self.ast) {
                    return false;
                }
                n.get_parent(self.ast).is_some_and(|parent| {
                    !NodeUtil::is_switch_case(self.ast, parent) && !parent.is_catch(self.ast)
                })
            }
            Token::FOR
            | Token::FOR_IN
            | Token::FOR_OF
            | Token::FOR_AWAIT_OF
            | Token::SWITCH_BODY
            | Token::CLASS => true,
            _ => false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn declare_worker_var(
        &self,
        vars: &mut WorkerVarTable,
        name_bits: &mut u64,
        implicit_bits: u8,
        is_fn_scope: bool,
        is_fn_block: bool,
        parent_frame: Option<&WorkerScopeFrame>,
        name_node: NodeId,
        is_param: bool,
        is_bleeding: bool,
    ) -> bool {
        let name = name_node.get_string_ref(self.ast);
        if (is_fn_scope || is_fn_block) && name == "arguments" {
            return false;
        }
        if matches!(name.length(), 4 | 5 | 7 | 9)
            && let Some(iv) = ImplicitVar::of(name)
            && implicit_bits & implicit_bit(iv) != 0
        {
            return false;
        }
        let bit = name_bloom_bit(name);
        if *name_bits & bit != 0 && vars.get(name).is_some() {
            return false;
        }
        if is_fn_block
            && let Some(parent) = parent_frame
            && parent.name_bits & bit != 0
            && parent.vars.get(name).is_some_and(|v| v.is_param)
        {
            return false;
        }
        let index = vars.len() as i32;
        vars.insert(
            name,
            WorkerVar {
                index,
                is_param,
                is_bleeding,
            },
        );
        *name_bits |= bit;
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn declare_lhs(
        &self,
        vars: &mut WorkerVarTable,
        name_bits: &mut u64,
        implicit_bits: u8,
        is_fn_scope: bool,
        is_fn_block: bool,
        parent_frame: Option<&WorkerScopeFrame>,
        n: NodeId,
        is_param: bool,
    ) {
        if n.has_one_child(self.ast) && n.get_first_child(self.ast).unwrap().is_name(self.ast) {
            let name_node = n.get_first_child(self.ast).unwrap();
            self.declare_worker_var(
                vars,
                name_bits,
                implicit_bits,
                is_fn_scope,
                is_fn_block,
                parent_frame,
                name_node,
                is_param,
                false,
            );
        } else {
            NodeUtil::visit_lhs_nodes_in_node_readonly(self.ast, n, &mut |lhs| {
                self.declare_worker_var(
                    vars,
                    name_bits,
                    implicit_bits,
                    is_fn_scope,
                    is_fn_block,
                    parent_frame,
                    lhs,
                    is_param,
                    false,
                );
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn scan_vars(
        &self,
        vars: &mut WorkerVarTable,
        name_bits: &mut u64,
        implicit_bits: u8,
        scope_root: NodeId,
        is_fn_block: bool,
        parent_frame: Option<&WorkerScopeFrame>,
        n: NodeId,
        hoist: bool,
        block: bool,
    ) {
        match n.get_token(self.ast) {
            Token::VAR => {
                if hoist {
                    self.declare_lhs(
                        vars,
                        name_bits,
                        implicit_bits,
                        false,
                        is_fn_block,
                        parent_frame,
                        n,
                        false,
                    );
                }
                return;
            }
            Token::LET | Token::CONST => {
                if block {
                    self.declare_lhs(
                        vars,
                        name_bits,
                        implicit_bits,
                        false,
                        is_fn_block,
                        parent_frame,
                        n,
                        false,
                    );
                }
                return;
            }
            Token::IMPORT => {
                if hoist {
                    self.declare_lhs(
                        vars,
                        name_bits,
                        implicit_bits,
                        false,
                        is_fn_block,
                        parent_frame,
                        n,
                        false,
                    );
                }
                return;
            }
            Token::EXPORT => {
                let decl = n.get_first_child(self.ast).unwrap();
                self.scan_vars(
                    vars,
                    name_bits,
                    implicit_bits,
                    scope_root,
                    is_fn_block,
                    parent_frame,
                    decl,
                    hoist,
                    block,
                );
                return;
            }
            Token::FUNCTION => {
                if NodeUtil::is_function_expression(self.ast, n) || !block {
                    return;
                }
                let fn_name = n.get_first_child(self.ast).unwrap();
                if fn_name.get_string_ref(self.ast).is_empty() {
                    return;
                }
                self.declare_worker_var(
                    vars,
                    name_bits,
                    implicit_bits,
                    false,
                    is_fn_block,
                    parent_frame,
                    fn_name,
                    false,
                    false,
                );
                return;
            }
            Token::CLASS => {
                if NodeUtil::is_class_expression(self.ast, n) || !block {
                    return;
                }
                let class_name = n.get_first_child(self.ast).unwrap();
                if class_name.get_string_ref(self.ast).is_empty() {
                    return;
                }
                self.declare_worker_var(
                    vars,
                    name_bits,
                    implicit_bits,
                    false,
                    is_fn_block,
                    parent_frame,
                    class_name,
                    false,
                    false,
                );
                return;
            }
            Token::CATCH => {
                if block {
                    self.declare_lhs(
                        vars,
                        name_bits,
                        implicit_bits,
                        false,
                        is_fn_block,
                        parent_frame,
                        n,
                        false,
                    );
                }
                let body = n.get_second_child(self.ast).unwrap();
                self.scan_vars(
                    vars,
                    name_bits,
                    implicit_bits,
                    scope_root,
                    is_fn_block,
                    parent_frame,
                    body,
                    hoist,
                    block,
                );
                return;
            }
            _ => {}
        }

        let toks = n.subtree_tokens(self.ast);
        if !toks.may_have_declaration()
            && !toks.may_have_function_or_class()
            && !n.is_export(self.ast)
        {
            return;
        }
        let is_block_start = block && n == scope_root;
        let entering_new_block = !is_block_start && NodeUtil::creates_block_scope(self.ast, n);
        if entering_new_block && !hoist {
            return;
        }
        if NodeUtil::is_shallow_statement_tree(self.ast, Some(n)) {
            let child_block = if entering_new_block { false } else { block };
            let mut child = n.get_first_child(self.ast);
            while let Some(c) = child {
                self.scan_vars(
                    vars,
                    name_bits,
                    implicit_bits,
                    scope_root,
                    is_fn_block,
                    parent_frame,
                    c,
                    hoist,
                    child_block,
                );
                child = c.get_next(self.ast);
            }
        }
    }

    fn push_scope(&mut self, root: NodeId) {
        let mut vars = WorkerVarTable::new();
        let mut name_bits = 0u64;
        let implicit_bits = implicit_mask(self.ast, root);
        let mut is_function_scope = false;
        let mut has_bleeding = false;

        match root.get_token(self.ast) {
            Token::FUNCTION => {
                is_function_scope = true;
                let fn_name = root.get_first_child(self.ast).unwrap();
                let args = fn_name.get_next(self.ast).unwrap();
                self.declare_lhs(
                    &mut vars,
                    &mut name_bits,
                    implicit_bits,
                    true,
                    false,
                    None,
                    args,
                    true,
                );
                if !fn_name.get_string_ref(self.ast).is_empty()
                    && NodeUtil::is_function_expression(self.ast, root)
                    && self.declare_worker_var(
                        &mut vars,
                        &mut name_bits,
                        implicit_bits,
                        true,
                        false,
                        None,
                        fn_name,
                        false,
                        true,
                    )
                {
                    has_bleeding = true;
                }
            }
            Token::CLASS => {
                let class_name = root.get_first_child(self.ast).unwrap();
                if !class_name.is_empty(self.ast) && NodeUtil::is_class_expression(self.ast, root) {
                    self.declare_worker_var(
                        &mut vars,
                        &mut name_bits,
                        implicit_bits,
                        false,
                        false,
                        None,
                        class_name,
                        false,
                        false,
                    );
                }
            }
            Token::MODULE_BODY => {
                self.scan_vars(
                    &mut vars,
                    &mut name_bits,
                    implicit_bits,
                    root,
                    false,
                    None,
                    root,
                    true,
                    true,
                );
            }
            Token::FOR
            | Token::FOR_OF
            | Token::FOR_AWAIT_OF
            | Token::FOR_IN
            | Token::SWITCH_BODY => {
                self.scan_vars(
                    &mut vars,
                    &mut name_bits,
                    implicit_bits,
                    root,
                    false,
                    None,
                    root,
                    false,
                    true,
                );
            }
            Token::BLOCK => {
                let is_fn_block = NodeUtil::is_function_block(self.ast, root);
                let is_static_block = NodeUtil::is_class_static_block(self.ast, root);
                let hoist = is_fn_block || is_static_block;
                let parent_frame = self.frames.last();
                self.scan_vars(
                    &mut vars,
                    &mut name_bits,
                    implicit_bits,
                    root,
                    is_fn_block,
                    parent_frame,
                    root,
                    hoist,
                    true,
                );
            }
            Token::COMPUTED_FIELD_DEF | Token::MEMBER_FIELD_DEF => {}
            other => panic!("Illegal worker scope root: {other}"),
        }

        let var_count = vars.len() as i32;
        let should_temp_rename = !self.prefer_stable_names
            || var_count <= RenameVars::MAX_LOCALS_IN_SCOPE_TO_TEMP_RENAME;

        if self.in_local_hoist
            && should_temp_rename
            && has_bleeding
            && let Some(parent) = self.frames.last_mut()
        {
            parent.bleeding_count += 1;
        }

        let base_offset = match self.frames.last() {
            None => 0,
            Some(parent) => {
                parent.base_offset
                    + parent.bleeding_count
                    + if parent.should_temp_rename {
                        parent.var_count
                    } else {
                        0
                    }
            }
        };

        self.frames.push(WorkerScopeFrame {
            vars,
            name_bits,
            implicit_bits,
            is_function_scope,
            base_offset,
            var_count,
            should_temp_rename,
            bleeding_count: 0,
        });
    }

    #[inline]
    fn pop_scope(&mut self) {
        self.frames.pop();
    }

    #[inline]
    fn resolve(&self, name: &JsString) -> Option<WorkerResolvedVar> {
        let bit = name_bloom_bit(name);
        let implicit = if matches!(name.length(), 4 | 5 | 7 | 9) {
            ImplicitVar::of(name)
        } else {
            None
        };
        let imp_bit = implicit.map(implicit_bit).unwrap_or(0);
        for idx in (0..self.frames.len()).rev() {
            let frame = &self.frames[idx];
            if frame.name_bits & bit != 0
                && let Some(var) = frame.vars.get(name)
            {
                return Some(WorkerResolvedVar::Local {
                    is_arguments: false,
                    is_bleeding: var.is_bleeding,
                    parent_is_local: idx > 0,
                    should_temp_rename: frame.should_temp_rename,
                    temp_index: frame.base_offset + var.index,
                });
            }
            if imp_bit != 0 && frame.implicit_bits & imp_bit != 0 {
                let is_arguments =
                    implicit == Some(ImplicitVar::ARGUMENTS) && frame.is_function_scope;
                return Some(WorkerResolvedVar::Local {
                    is_arguments,
                    is_bleeding: false,
                    parent_is_local: idx > 0,
                    should_temp_rename: frame.should_temp_rename,
                    temp_index: frame.base_offset - 1,
                });
            }
        }
        if self.global_vars.contains(name) {
            Some(WorkerResolvedVar::Global)
        } else {
            None
        }
    }

    fn visit_name(&mut self, n: NodeId, parent: Option<NodeId>) {
        let name = n.get_string_ref(self.ast);
        if name.is_empty() {
            return;
        }
        let parent = parent.unwrap();
        if parent.is_import_spec(self.ast)
            && parent.has_two_children(self.ast)
            && parent.get_first_child(self.ast) == Some(n)
        {
            return;
        }

        let resolved = self.resolve(name);
        let local = matches!(
            resolved,
            Some(WorkerResolvedVar::Local {
                parent_is_local,
                is_bleeding,
                ..
            }) if parent_is_local || !is_bleeding
        );

        if matches!(
            resolved,
            Some(WorkerResolvedVar::Local {
                is_arguments: true,
                ..
            })
        ) {
            if !self.out.local_reserved.contains(name) {
                self.out.local_reserved.insert(name.clone());
            }
            return;
        }

        if !local && self.local_renaming_only {
            if !self.out.local_reserved.contains(name) {
                self.out.local_reserved.insert(name.clone());
            }
            return;
        }

        if self.coding_convention.is_exported(name, local) {
            if local {
                let new_name = ContextualRenameInverter::get_original_name(name);
                if new_name != *name {
                    self.out.deuniquify_nodes.push(n);
                }
            }
            return;
        }

        if self.generate_pseudo_names {
            self.out.pseudo_nodes.push(n);
        }

        let change_scope = self.current_change_scope;
        let extra_fn_decl_scope = self.pending_fn_decl_outer_cs;
        match resolved {
            Some(WorkerResolvedVar::Local {
                should_temp_rename: true,
                temp_index,
                ..
            }) if local => {
                if let Ok(slot) = usize::try_from(temp_index) {
                    if slot >= self.out.temp_counts.len() {
                        self.out.temp_counts.resize(slot + 1, 0);
                    }
                    let c = &mut self.out.temp_counts[slot];
                    if *c == 0 {
                        self.out
                            .first_orders
                            .push(FirstVarOrder::LocalTemp(temp_index));
                    }
                    *c += 1;
                } else {
                    let c = self.out.neg_temp_counts.entry(temp_index).or_insert(0);
                    if *c == 0 {
                        self.out
                            .first_orders
                            .push(FirstVarOrder::LocalTemp(temp_index));
                    }
                    *c += 1;
                }
                self.out.local_nodes.push(WorkerLocalNode {
                    node: n,
                    temp_index,
                    change_scope,
                    extra_fn_decl_scope,
                });
            }
            Some(_) => {
                let local_idx = if let Some(pid) = name.interned_pool_id() {
                    if let Some(&idx) = self.named_pool_map.get(&pid) {
                        self.out.local_named[idx as usize].1 += 1;
                        idx
                    } else {
                        let idx = self.out.local_named.len() as u32;
                        self.named_pool_map.insert(pid, idx);
                        self.out.local_named.push((name.clone(), 1));
                        self.out.first_orders.push(FirstVarOrder::Named(idx));
                        idx
                    }
                } else if let Some(&idx) = self.named_other_map.get(name) {
                    self.out.local_named[idx as usize].1 += 1;
                    idx
                } else {
                    let idx = self.out.local_named.len() as u32;
                    self.named_other_map.insert(name.clone(), idx);
                    self.out.local_named.push((name.clone(), 1));
                    self.out.first_orders.push(FirstVarOrder::Named(idx));
                    idx
                };
                self.out.global_nodes.push(WorkerNamedNode {
                    node: n,
                    local_idx,
                    change_scope,
                    extra_fn_decl_scope,
                });
            }
            None => {}
        }
    }

    fn traverse_node(&mut self, n: NodeId, parent: Option<NodeId>) {
        let token = n.get_token(self.ast);
        match token {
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
            Token::GETPROP | Token::OPTCHAIN_GETPROP => {
                if let Some(c) = n.get_first_child(self.ast) {
                    self.traverse_node(c, Some(n));
                }
                return;
            }
            Token::NAME => {
                if let Some(c) = n.get_first_child(self.ast) {
                    self.traverse_node(c, Some(n));
                }
                self.visit_name(n, parent);
                return;
            }
            Token::IMPORT_STAR => {
                let mut child = n.get_first_child(self.ast);
                while let Some(c) = child {
                    self.traverse_node(c, Some(n));
                    child = c.get_next(self.ast);
                }
                self.visit_name(n, parent);
                return;
            }
            Token::SCRIPT => {
                let prev_cs = self.current_change_scope;
                self.current_change_scope = Some(n);
                let mut child = n.get_first_child(self.ast);
                while let Some(c) = child {
                    self.traverse_node(c, Some(n));
                    child = c.get_next(self.ast);
                }
                self.current_change_scope = prev_cs;
                return;
            }
            Token::FUNCTION => {
                let fn_name = n.get_first_child(self.ast).unwrap();
                let is_fn_decl = parent.is_some() && NodeUtil::is_function_declaration(self.ast, n);
                let outer_cs = self.current_change_scope;
                if is_fn_decl {
                    if outer_cs.is_some() {
                        self.current_change_scope = Some(n);
                        self.pending_fn_decl_outer_cs = outer_cs;
                    } else {
                        self.current_change_scope = None;
                        self.pending_fn_decl_outer_cs = None;
                    }
                    self.traverse_node(fn_name, Some(n));
                    self.pending_fn_decl_outer_cs = None;
                    self.current_change_scope = outer_cs;
                }
                let prev_hoist = self.in_local_hoist;
                self.in_local_hoist = true;
                self.push_scope(n);
                self.current_change_scope = Some(n);
                if !is_fn_decl {
                    self.traverse_node(fn_name, Some(n));
                }
                let args = fn_name.get_next(self.ast).unwrap();
                let body = args.get_next(self.ast).unwrap();
                self.traverse_node(args, Some(n));
                self.traverse_node(body, Some(n));
                self.current_change_scope = outer_cs;
                self.pop_scope();
                self.in_local_hoist = prev_hoist;
                return;
            }
            Token::MODULE_BODY => {
                let prev_hoist = self.in_local_hoist;
                self.in_local_hoist = true;
                self.push_scope(n);
                let mut child = n.get_first_child(self.ast);
                while let Some(c) = child {
                    self.traverse_node(c, Some(n));
                    child = c.get_next(self.ast);
                }
                self.pop_scope();
                self.in_local_hoist = prev_hoist;
                return;
            }
            Token::CLASS => {
                let class_name = n.get_first_child(self.ast).unwrap();
                let extends_clause = class_name.get_next(self.ast).unwrap();
                let body = extends_clause.get_next(self.ast).unwrap();
                let is_class_expr = NodeUtil::is_class_expression(self.ast, n);
                self.traverse_node(extends_clause, Some(n));
                if !is_class_expr {
                    self.traverse_node(class_name, Some(n));
                }
                self.push_scope(n);
                if is_class_expr {
                    self.traverse_node(class_name, Some(n));
                }
                self.traverse_node(body, Some(n));
                self.pop_scope();
                return;
            }
            Token::CLASS_MEMBERS => {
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
                            let prev_hoist = self.in_local_hoist;
                            self.in_local_hoist = true;
                            self.push_scope(c);
                            if c.has_two_children(self.ast) {
                                self.traverse_node(c.get_last_child(self.ast).unwrap(), Some(c));
                            }
                            self.pop_scope();
                            self.in_local_hoist = prev_hoist;
                        }
                        Token::MEMBER_FIELD_DEF => {
                            let prev_hoist = self.in_local_hoist;
                            self.in_local_hoist = true;
                            self.push_scope(c);
                            self.traverse_node(c, Some(n));
                            self.pop_scope();
                            self.in_local_hoist = prev_hoist;
                        }
                        Token::BLOCK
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
                return;
            }
            _ => {}
        }

        let creates_scope = matches!(
            token,
            Token::BLOCK
                | Token::FOR
                | Token::FOR_IN
                | Token::FOR_OF
                | Token::FOR_AWAIT_OF
                | Token::SWITCH_BODY
        ) && {
            let toks = n.subtree_tokens(self.ast);
            (toks.may_have_declaration()
                || toks.may_have_function_or_class()
                || (token == Token::BLOCK && NodeUtil::is_class_static_block(self.ast, n)))
                && self.creates_block_scope(n)
        };
        let prev_hoist = self.in_local_hoist;
        if creates_scope {
            self.push_scope(n);
            if NodeUtil::is_class_static_block(self.ast, n) {
                self.in_local_hoist = true;
            }
        }
        let mut child = n.get_first_child(self.ast);
        while let Some(c) = child {
            self.traverse_node(c, Some(n));
            child = c.get_next(self.ast);
        }
        if creates_scope {
            self.pop_scope();
            self.in_local_hoist = prev_hoist;
        }
    }
}
