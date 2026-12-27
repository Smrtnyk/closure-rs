/*
 * Copyright 2004 The Closure Compiler Authors.
 * Copyright 2009 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/MakeDeclaredNamesUnique.java,
//   src/com/google/javascript/jscomp/NodeTraversal.java.

//! Port of `MakeDeclaredNamesUnique.java`: finds all functions, vars and exception names and
//! makes them unique, plus the renamers (`ContextualRenamer`, `InlineRenamer`,
//! `TargettedRenamer`) and `ContextualRenameInverter`.
use crate::{
    abstract_compiler::AbstractCompiler,
    coding_convention::CodingConvention,
    compiler_pass::CompilerPass,
    node_traversal::{Callback, NodeTraversal, ScopedCallback},
    node_util::NodeUtil,
    parallel_parse::{
        parallel_thread_count, parallel_thread_count_for_chars, root_source_chars,
        run_scoped_indexed,
    },
    scope::ScopeId,
    source_file::bundled_externs::RENAMED_PARAMS,
    var::VarId,
};
use closure_rhino::fast_hash::{IndexMap, IndexSet, LookupMap, LookupSet};
use closure_rhino::{
    check_argument, check_not_null, check_state,
    js_string::JsString,
    jsdoc_info::Builder as JSDocInfoBuilder,
    node::{Ast, NodeId, Prop},
    rhino_string_pool::RhinoStringPool,
    token::Token,
};
use std::{
    cell::RefCell,
    rc::{Rc, Weak},
    sync::{Arc, LazyLock},
};

/// Java's `Supplier<String>` of unique ids (`Compiler#getUniqueNameIdSupplier`).
pub type UniqueIdSupplierFn = Arc<dyn Fn() -> String + Send + Sync>;

/// A shared, mutable `Renamer` object. Java renamers are referenced from the renamer stack and
/// from their child renamers (`hoistRenamer`); Java identity is `Rc::ptr_eq`.
pub type RenamerRef = Rc<RefCell<dyn Renamer>>;

/// Rust-only (performance divergence): scope frame on `MakeDeclaredNamesUnique`'s generic stack.
/// Empty non-hoisting child scopes omit allocating a `Renamer` (`renamer: None`), and per-frame
/// 64-bit Bloom masks skip `RefCell::borrow()` + hash probes for names with no replacement.
struct StackFrame {
    renamer: Option<RenamerRef>,
    own_mask: u64,
    cumulative_mask: u64,
}

/// Rust-only (performance divergence): scope frame inside [`FlatContextualRenamer`], storing
/// declarations either in a slice of the shared `entries` arena (`len <= FLAT_LINEAR_LIMIT`) or
/// in a side `LookupMap` for unusually large scopes.
const FLAT_LINEAR_LIMIT: usize = 12;

struct FlatFrame {
    offset: usize,
    len: usize,
    big_map: Option<LookupMap<JsString, Option<JsString>>>,
    own_mask: u64,
    cumulative_mask: u64,
    is_global: bool,
}

/// Rust-only (performance divergence): single-owner flat replacement for `ContextualRenamer`
/// when `MakeDeclaredNamesUnique` is built with the default contextual renamer (e.g. `Normalize`).
/// Replaces ~80K `Rc<RefCell<ContextualRenamer>>` + per-scope `IndexMap` allocations with one
/// `LookupMap<JsString, i32>` (probing `&JsString` before cloning) and a reusable flat `entries`
/// stack of `(offset, len)` slices.
pub(crate) struct FlatContextualRenamer {
    name_usage: LookupMap<JsString, i32>,
    entries: Vec<(JsString, Option<JsString>)>,
    frames: Vec<FlatFrame>,
    /// Rust-only (performance divergence): true if any source/extern reserved or declared name
    /// has the form of the generated names `<name>$jscomp$<id>` (`is_numbered_name`). When false
    /// across all units, those cannot collide with any declared name or each other.
    has_numbered_name: bool,
    /// Rust-only (performance divergence): count of generated `<name>$jscomp$<id>` names skipped
    /// from insertion into `name_usage` under `allocate_unique_id_no_sep`, keeping
    /// `name_usage_len()` exact.
    generated_count: usize,
    /// Rust-only (performance divergence): set once the caller has verified that NO reserved or
    /// declared name anywhere in the remaining compilation is an `is_numbered_name`, so even
    /// fallback `allocate_unique_name` calls skip inserting generated names into `name_usage`.
    no_separator_mode: bool,
    /// Rust-only (performance divergence): the generated names that are not in `name_usage` yet.
    /// While no `is_numbered_name` was reserved or declared, no lookup can ask for one, and the
    /// next name generated from another one is new because its id is; so they are added to the
    /// map only when such a name appears.
    deferred_names: Vec<JsString>,
}

impl FlatContextualRenamer {
    pub(crate) fn new() -> Self {
        Self {
            name_usage: LookupMap::default(),
            entries: Vec::new(),
            frames: Vec::new(),
            has_numbered_name: false,
            generated_count: 0,
            no_separator_mode: false,
            deferred_names: Vec::new(),
        }
    }

    #[inline]
    pub(crate) fn has_numbered_name(&self) -> bool {
        self.has_numbered_name
    }

    #[inline]
    pub(crate) fn set_no_separator_mode(&mut self, enabled: bool) {
        self.no_separator_mode = enabled;
    }

    #[inline]
    pub(crate) fn reserve_global_name(&mut self, name: &JsString) {
        if *name != MakeDeclaredNamesUnique::ARGUMENTS {
            self.reserve_name(name);
        }
    }

    #[inline]
    pub(crate) fn push_global_frame(&mut self) {
        self.frames.push(FlatFrame {
            offset: 0,
            len: 0,
            big_map: None,
            own_mask: 0,
            cumulative_mask: 0,
            is_global: true,
        });
    }

    #[inline]
    pub(crate) fn enter_empty_scope(&mut self) {
        let parent_mask = self.frames.last().map_or(0, |f| f.cumulative_mask);
        let offset = self.entries.len();
        self.frames.push(FlatFrame {
            offset,
            len: 0,
            big_map: None,
            own_mask: 0,
            cumulative_mask: parent_mask,
            is_global: false,
        });
    }

    /// Pushes a local scope frame for already-deduplicated declared `names` (skipping
    /// `"arguments"`), without constructing an arena `SyntacticScope`.
    pub(crate) fn enter_scope_names(&mut self, names: &[JsString]) {
        if names.is_empty() {
            self.enter_empty_scope();
            return;
        }
        let parent_mask = self.frames.last().map_or(0, |f| f.cumulative_mask);
        let offset = self.entries.len();
        let mut own_mask = 0u64;
        if names.len() > FLAT_LINEAR_LIMIT {
            let mut map: LookupMap<JsString, Option<JsString>> =
                LookupMap::with_capacity(names.len());
            for name in names {
                if *name == MakeDeclaredNamesUnique::ARGUMENTS || map.contains_key(name) {
                    continue;
                }
                let new_name = self.allocate_unique_name(name);
                if new_name.is_some() {
                    own_mask |= 1u64 << (name.hash_code() & 63);
                }
                map.insert(name.clone(), new_name);
            }
            self.frames.push(FlatFrame {
                offset,
                len: 0,
                big_map: Some(map),
                own_mask,
                cumulative_mask: parent_mask | own_mask,
                is_global: false,
            });
        } else {
            for name in names {
                if *name == MakeDeclaredNamesUnique::ARGUMENTS
                    || self.entries[offset..].iter().any(|(k, _)| k == name)
                {
                    continue;
                }
                let new_name = self.allocate_unique_name(name);
                if new_name.is_some() {
                    own_mask |= 1u64 << (name.hash_code() & 63);
                }
                self.entries.push((name.clone(), new_name));
            }
            let len = self.entries.len() - offset;
            self.frames.push(FlatFrame {
                offset,
                len,
                big_map: None,
                own_mask,
                cumulative_mask: parent_mask | own_mask,
                is_global: false,
            });
        }
    }

    /// Pushes a local scope frame for deduplicated `names` (e.g. a split giant IIFE's `fn_scope`
    /// or `body_scope`) and appends each name's allocated replacement (`Option<JsString>`) to
    /// `out_repls` in exact index correspondence.
    pub(crate) fn enter_scope_names_collecting(
        &mut self,
        names: &[JsString],
        out_repls: &mut Vec<Option<JsString>>,
    ) {
        if names.is_empty() {
            self.enter_empty_scope();
            return;
        }
        let parent_mask = self.frames.last().map_or(0, |f| f.cumulative_mask);
        let offset = self.entries.len();
        let mut own_mask = 0u64;
        if names.len() > FLAT_LINEAR_LIMIT {
            let mut map: LookupMap<JsString, Option<JsString>> =
                LookupMap::with_capacity(names.len());
            for name in names {
                if *name == MakeDeclaredNamesUnique::ARGUMENTS || map.contains_key(name) {
                    out_repls.push(None);
                    continue;
                }
                let new_name = self.allocate_unique_name(name);
                if new_name.is_some() {
                    own_mask |= 1u64 << (name.hash_code() & 63);
                }
                out_repls.push(new_name.clone());
                map.insert(name.clone(), new_name);
            }
            self.frames.push(FlatFrame {
                offset,
                len: 0,
                big_map: Some(map),
                own_mask,
                cumulative_mask: parent_mask | own_mask,
                is_global: false,
            });
        } else {
            for name in names {
                if *name == MakeDeclaredNamesUnique::ARGUMENTS
                    || self.entries[offset..].iter().any(|(k, _)| k == name)
                {
                    out_repls.push(None);
                    continue;
                }
                let new_name = self.allocate_unique_name(name);
                if new_name.is_some() {
                    own_mask |= 1u64 << (name.hash_code() & 63);
                }
                out_repls.push(new_name.clone());
                self.entries.push((name.clone(), new_name));
            }
            let len = self.entries.len() - offset;
            self.frames.push(FlatFrame {
                offset,
                len,
                big_map: None,
                own_mask,
                cumulative_mask: parent_mask | own_mask,
                is_global: false,
            });
        }
    }

    #[inline]
    pub(crate) fn exit_local_scope(&mut self) {
        if let Some(frame) = self.frames.pop() {
            debug_assert!(!frame.is_global);
            self.entries.truncate(frame.offset);
        }
    }

    #[cold]
    fn note_numbered_name(&mut self) {
        self.has_numbered_name = true;
        for name in std::mem::take(&mut self.deferred_names) {
            self.reserve_generated_name(&name);
        }
    }

    #[inline]
    fn reserve_name(&mut self, name: &JsString) {
        if is_numbered_name(name) {
            self.note_numbered_name();
        }
        self.reserve_generated_name(name);
    }

    #[inline]
    fn reserve_generated_name(&mut self, name: &JsString) {
        if let Some(count) = self.name_usage.get_mut(name) {
            if *count == 0 {
                *count = 1;
            }
        } else {
            self.name_usage.insert(name.clone(), 1);
        }
    }

    #[inline]
    fn increment_name_count(&mut self, name: &JsString) -> i32 {
        if is_numbered_name(name) {
            self.note_numbered_name();
        }
        if let Some(count) = self.name_usage.get_mut(name) {
            let old_count = *count;
            *count = old_count + 1;
            old_count
        } else {
            self.name_usage.insert(name.clone(), 1);
            0
        }
    }

    #[inline]
    pub(crate) fn allocate_unique_name(&mut self, name: &JsString) -> Option<JsString> {
        if self.no_separator_mode {
            let id = self.allocate_unique_id_no_sep(name);
            return (id > 0).then(|| ContextualRenamer::get_unique_name(name, id));
        }
        let mut id = self.increment_name_count(name);
        if id == 0 {
            return None;
        }
        let mut unique_name = ContextualRenamer::get_unique_name(name, id);
        if !self.has_numbered_name {
            self.deferred_names.push(unique_name.clone());
            return Some(unique_name);
        }
        while self
            .name_usage
            .get(&unique_name)
            .is_some_and(|&count| count > 0)
        {
            id = self.increment_name_count(&unique_name);
            unique_name = ContextualRenamer::get_unique_name(name, id);
        }
        self.reserve_generated_name(&unique_name);
        Some(unique_name)
    }

    /// Rust-only (performance divergence): `allocate_unique_name` for a parameter of the bundled
    /// externs with the name `index` of `RENAMED_PARAMS`.
    #[inline]
    pub(crate) fn allocate_extern_param_name(
        &mut self,
        name: &JsString,
        index: u16,
    ) -> Option<JsString> {
        if self.no_separator_mode || self.has_numbered_name {
            return self.allocate_unique_name(name);
        }
        let id = self.increment_name_count(name);
        if id == 0 {
            return None;
        }
        let unique_name = RENAMED_PARAMS
            .get(index, id)
            .unwrap_or_else(|| ContextualRenamer::get_unique_name(name, id));
        self.deferred_names.push(unique_name.clone());
        Some(unique_name)
    }

    /// Rust-only (performance divergence): fast counter-only allocation when NO reserved or
    /// declared name in the compilation is an `is_numbered_name`. Since generated
    /// `<name>$jscomp$<id>` names cannot collide with any declared name or each other, we avoid inserting generated
    /// strings into `name_usage` (keeping it compact) and defer string formatting/interning so it
    /// can run in parallel across worker threads.
    #[inline]
    pub(crate) fn allocate_unique_id_no_sep(&mut self, name: &JsString) -> i32 {
        debug_assert!(!self.has_numbered_name && !is_numbered_name(name));
        let id = if let Some(count) = self.name_usage.get_mut(name) {
            let old_count = *count;
            *count = old_count + 1;
            old_count
        } else {
            self.name_usage.insert(name.clone(), 1);
            0
        };
        if id > 0 {
            self.generated_count += 1;
        }
        id
    }

    #[inline]
    pub(crate) fn get_replacement_name_ref(&self, old_name: &JsString) -> Option<&JsString> {
        let top = self.frames.last()?;
        let bit = 1u64 << (old_name.hash_code() & 63);
        if (top.cumulative_mask & bit) == 0 {
            return None;
        }
        for frame in self.frames.iter().rev() {
            if (frame.own_mask & bit) == 0 {
                continue;
            }
            if let Some(map) = &frame.big_map {
                if let Some(Some(new_name)) = map.get(old_name) {
                    return Some(new_name);
                }
            } else {
                for (k, v) in &self.entries[frame.offset..frame.offset + frame.len] {
                    if k == old_name {
                        return v.as_ref();
                    }
                }
            }
        }
        None
    }

    #[inline]
    pub(crate) fn name_usage_len(&self) -> usize {
        self.name_usage.len() + self.deferred_names.len() + self.generated_count
    }

    fn enter_scope(&mut self, t: &mut NodeTraversal<'_>) {
        let declaration_root = check_not_null!(t.get_scope_root());
        if self.frames.is_empty() {
            check_state!(!declaration_root.is_function(t));
            check_state!(
                NodeUtil::creates_scope(t, declaration_root) || declaration_root.is_script(t),
                "%s",
                declaration_root.to_string(t)
            );
            let scope = t.get_scope();
            for v in scope.get_var_iterable(t.get_compiler()) {
                let name = v.get_name(t.get_compiler());
                if name != MakeDeclaredNamesUnique::ARGUMENTS {
                    self.reserve_name(&name);
                }
            }
            self.frames.push(FlatFrame {
                offset: 0,
                len: 0,
                big_map: None,
                own_mask: 0,
                cumulative_mask: 0,
                is_global: true,
            });
            return;
        }

        check_state!(
            NodeUtil::creates_scope(t, declaration_root) || declaration_root.is_script(t),
            "%s",
            declaration_root.to_string(t)
        );
        let scope = t.get_scope();
        let var_count = scope.get_var_count(t.get_compiler());
        let parent_mask = self.frames.last().unwrap().cumulative_mask;
        let offset = self.entries.len();
        if var_count == 0 {
            self.frames.push(FlatFrame {
                offset,
                len: 0,
                big_map: None,
                own_mask: 0,
                cumulative_mask: parent_mask,
                is_global: false,
            });
            return;
        }

        let mut own_mask = 0u64;
        if (var_count as usize) > FLAT_LINEAR_LIMIT {
            let mut map: LookupMap<JsString, Option<JsString>> =
                LookupMap::with_capacity(var_count as usize);
            for v in scope.get_var_iterable(t.get_compiler()) {
                let name = v.get_name(t.get_compiler());
                if name == MakeDeclaredNamesUnique::ARGUMENTS || map.contains_key(&name) {
                    continue;
                }
                let new_name = self.allocate_unique_name(&name);
                if new_name.is_some() {
                    own_mask |= 1u64 << (name.hash_code() & 63);
                }
                map.insert(name, new_name);
            }
            self.frames.push(FlatFrame {
                offset,
                len: 0,
                big_map: Some(map),
                own_mask,
                cumulative_mask: parent_mask | own_mask,
                is_global: false,
            });
        } else {
            for v in scope.get_var_iterable(t.get_compiler()) {
                let name = v.get_name(t.get_compiler());
                if name == MakeDeclaredNamesUnique::ARGUMENTS
                    || self.entries[offset..].iter().any(|(k, _)| *k == name)
                {
                    continue;
                }
                let new_name = self.allocate_unique_name(&name);
                if new_name.is_some() {
                    own_mask |= 1u64 << (name.hash_code() & 63);
                }
                self.entries.push((name, new_name));
            }
            let len = self.entries.len() - offset;
            self.frames.push(FlatFrame {
                offset,
                len,
                big_map: None,
                own_mask,
                cumulative_mask: parent_mask | own_mask,
                is_global: false,
            });
        }
    }

    #[inline]
    fn exit_scope(&mut self, t: &mut NodeTraversal<'_>) {
        if !t.in_global_scope()
            && let Some(frame) = self.frames.pop()
        {
            self.entries.truncate(frame.offset);
        }
    }

    #[inline]
    fn get_replacement_name(&self, old_name: &JsString) -> Option<JsString> {
        let top = self.frames.last()?;
        let bit = 1u64 << (old_name.hash_code() & 63);
        if (top.cumulative_mask & bit) == 0 {
            return None;
        }
        for frame in self.frames.iter().rev() {
            if (frame.own_mask & bit) == 0 {
                continue;
            }
            if let Some(map) = &frame.big_map {
                if let Some(Some(new_name)) = map.get(old_name) {
                    return Some(new_name.clone());
                }
            } else {
                for (k, v) in &self.entries[frame.offset..frame.offset + frame.len] {
                    if k == old_name {
                        if let Some(new_name) = v {
                            return Some(new_name.clone());
                        }
                        break;
                    }
                }
            }
        }
        None
    }

    #[inline]
    pub(crate) fn can_fast_path_plain_extern_stub_params(&self) -> bool {
        self.frames.len() == 1 && self.frames[0].cumulative_mask == 0 && self.frames[0].is_global
    }
}

enum RenamerEngine {
    FlatContextual(FlatContextualRenamer),
    Generic {
        renamer_stack: Vec<StackFrame>,
        root_renamer: RenamerRef,
    },
}

/// Find all Functions, VARs, and Exception names and make them unique. Specifically, it will not
/// modify object properties.
pub struct MakeDeclaredNamesUnique {
    // There is one renamer on the stack for each scope. This was added before any support for ES6
    // was in place, so it was necessary to maintain this separate stack, rather than just using
    // the NodeTraversal's stack of scopes, in order to handle catch blocks and function names
    // correctly. (Java's ArrayDeque pushes at its head; the head is the last element here.)
    engine: RenamerEngine,
    mark_changes: bool,
    assert_on_change: bool,
    /// Rust-only (`CLOSURE_RS_NORMALIZE_PASS1_FAST=verify`): optional log of `(node, new_name)`
    /// renames applied during serial Pass 1.
    verify_renames: Option<Vec<(NodeId, JsString)>>,
}

impl MakeDeclaredNamesUnique {
    // Arguments is special cased to handle cases where a local name shadows
    // the arguments declaration.
    pub const ARGUMENTS: &'static str = "arguments";

    // port: MakeDeclaredNamesUnique#MakeDeclaredNamesUnique
    fn new(renamer: Option<RenamerRef>, mark_changes: bool, assert_on_change: bool) -> Self {
        let engine = match renamer {
            None => RenamerEngine::FlatContextual(FlatContextualRenamer::new()),
            Some(root_renamer) => RenamerEngine::Generic {
                renamer_stack: Vec::new(),
                root_renamer,
            },
        };
        Self {
            engine,
            mark_changes,
            assert_on_change,
            verify_renames: None,
        }
    }

    pub(crate) fn enable_verify_renames(&mut self) {
        self.verify_renames = Some(Vec::new());
    }

    pub(crate) fn take_verify_renames(&mut self) -> Vec<(NodeId, JsString)> {
        self.verify_renames.take().unwrap_or_default()
    }

    pub(crate) fn flat_renamer(&self) -> Option<&FlatContextualRenamer> {
        match &self.engine {
            RenamerEngine::FlatContextual(flat) => Some(flat),
            RenamerEngine::Generic { .. } => None,
        }
    }

    fn nearest_generic_renamer(renamer_stack: &[StackFrame]) -> &RenamerRef {
        renamer_stack
            .iter()
            .rev()
            .find_map(|f| f.renamer.as_ref())
            .expect("renamer stack has a root renamer")
    }

    // port: MakeDeclaredNamesUnique#getContextualRenameInverter
    pub fn get_contextual_rename_inverter(
        _compiler: &mut AbstractCompiler,
    ) -> Box<dyn CompilerPass> {
        Box::new(ContextualRenameInverter::new())
    }

    // port: MakeDeclaredNamesUnique#builder
    pub fn builder() -> Builder {
        Builder::new()
    }

    // port: MakeDeclaredNamesUnique#visitNameOrImportStar
    fn visit_name_or_import_star(
        &mut self,
        t: &mut NodeTraversal<'_>,
        n: NodeId,
        parent: Option<NodeId>,
    ) {
        // Don't rename the exported name foo in export {a as foo}; or import {foo as b};
        if n.is_name(t) && NodeUtil::is_nonlocal_module_export_name(t, n) {
            return;
        }
        let Some(new_name) = self.get_replacement_name(n.get_string_ref(t)) else {
            return;
        };
        if self.assert_on_change {
            panic!(
                "Unexpected renaming in MakeDeclaredNamesUnique. new name: {} for {}",
                new_name,
                n.to_string(t)
            );
        }

        let strip_const = match &self.engine {
            RenamerEngine::FlatContextual(_) => false,
            RenamerEngine::Generic { renamer_stack, .. } => {
                Self::nearest_generic_renamer(renamer_stack)
                    .borrow()
                    .strip_const_if_replaced()
            }
        };
        if strip_const {
            n.put_boolean_prop(t, Prop::IS_CONSTANT_NAME, false);
            let js_doc_info_node = NodeUtil::get_best_jsdoc_info_node(t, n);
            if let Some(js_doc_info_node) = js_doc_info_node
                && let Some(info) = js_doc_info_node.get_jsdoc_info(t)
            {
                let mut builder = JSDocInfoBuilder::copy_from(&info);
                builder.record_mutable();
                let info = builder.build();
                js_doc_info_node.set_jsdoc_info(t, info);
            }
        }
        if let Some(log) = &mut self.verify_renames {
            log.push((n, new_name.clone()));
        }
        n.set_string(t, new_name);
        if self.mark_changes {
            t.report_code_change();
            // If we are renaming a function declaration, make sure the containing scope
            // has the opportunity to act on the change.
            let parent = check_not_null!(parent);
            if parent.is_function(t) && NodeUtil::is_function_declaration(t, parent) {
                t.get_compiler().report_change_to_enclosing_scope(parent);
            }
        }
    }

    /// Walks the stack of name maps and finds the replacement name for the current scope.
    // port: MakeDeclaredNamesUnique#getReplacementName
    fn get_replacement_name(&self, old_name: &JsString) -> Option<JsString> {
        match &self.engine {
            RenamerEngine::FlatContextual(flat) => flat.get_replacement_name(old_name),
            RenamerEngine::Generic { renamer_stack, .. } => {
                let top = renamer_stack.last()?;
                let bit = 1u64 << (old_name.hash_code() & 63);
                if (top.cumulative_mask & bit) == 0 {
                    return None;
                }
                for frame in renamer_stack.iter().rev() {
                    if (frame.own_mask & bit) != 0
                        && let Some(renamer) = &frame.renamer
                    {
                        let new_name = renamer.borrow().get_replacement_name(old_name);
                        if new_name.is_some() {
                            return new_name;
                        }
                    }
                }
                None
            }
        }
    }

    /// Traverses the current scope and collects declared names by calling `addDeclaredName` on
    /// the `Renamer` that is at the top of the `renamerStack`.
    // port: MakeDeclaredNamesUnique#findDeclaredNames
    fn find_declared_names_generic(
        renamer_stack: &mut [StackFrame],
        t: &mut NodeTraversal<'_>,
        n: NodeId,
    ) {
        check_state!(
            NodeUtil::creates_scope(t, n) || n.is_script(t),
            "%s",
            n.to_string(t)
        );

        let scope = t.get_scope();
        let top_renamer = renamer_stack.last().unwrap().renamer.as_ref().unwrap();
        let mut borrowed = top_renamer.borrow_mut();
        for v in scope.get_var_iterable(t.get_compiler()) {
            let name = v.get_name(t.get_compiler());
            borrowed.add_declared_name(&name, false);
        }
        let own_mask = borrowed.replacement_mask();
        drop(borrowed);
        let parent_mask = if renamer_stack.len() >= 2 {
            renamer_stack[renamer_stack.len() - 2].cumulative_mask
        } else {
            0
        };
        let top = renamer_stack.last_mut().unwrap();
        top.own_mask = own_mask;
        top.cumulative_mask = parent_mask | own_mask;
    }

    /// Rust-only (performance divergence): whether `process_plain_extern_stub_params` can handle
    /// empty bundled extern function stubs without building per-function scopes or child renamers.
    pub(crate) fn can_fast_path_plain_extern_stub_params(&self) -> bool {
        match &self.engine {
            RenamerEngine::FlatContextual(flat) => flat.can_fast_path_plain_extern_stub_params(),
            RenamerEngine::Generic { renamer_stack, .. } => {
                renamer_stack.len() == 1
                    && renamer_stack[0].cumulative_mask == 0
                    && renamer_stack[0]
                        .renamer
                        .as_ref()
                        .is_some_and(|r| r.borrow().is_global_contextual_renamer())
            }
        }
    }

    /// Rust-only (performance divergence): processes distinct, non-`arguments` plain `NAME`
    /// parameters of an empty bundled extern function stub directly against the root
    /// `ContextualRenamer`'s shared `name_usage` table, avoiding child `SyntacticScope` and child
    /// `ContextualRenamer` allocations while preserving exact rename counts and AST changes.
    pub(crate) fn process_plain_extern_stub_params(
        &mut self,
        t: &mut NodeTraversal<'_>,
        fn_node: NodeId,
    ) {
        let params = fn_node.get_second_child(t).unwrap();
        let mut param = params.get_first_child(t);
        if param.is_none() {
            return;
        }
        match &mut self.engine {
            RenamerEngine::FlatContextual(flat) => {
                while let Some(p) = param {
                    let new_name = flat.allocate_unique_name(p.get_string_ref(t));
                    if let Some(new_name) = new_name {
                        if self.assert_on_change {
                            panic!(
                                "Unexpected renaming in MakeDeclaredNamesUnique. new name: {} for {}",
                                new_name,
                                p.to_string(t)
                            );
                        }
                        if let Some(log) = &mut self.verify_renames {
                            log.push((p, new_name.clone()));
                        }
                        p.set_string(t, new_name);
                        if self.mark_changes {
                            t.position_at_node(p);
                            t.report_code_change();
                        }
                    }
                    param = p.get_next(t);
                }
            }
            RenamerEngine::Generic { renamer_stack, .. } => {
                let renamer = renamer_stack[0].renamer.as_ref().unwrap().clone();
                while let Some(p) = param {
                    let new_name = renamer
                        .borrow_mut()
                        .rename_plain_extern_stub_param(p.get_string_ref(t))
                        .expect("checked global contextual renamer");
                    if let Some(new_name) = new_name {
                        if self.assert_on_change {
                            panic!(
                                "Unexpected renaming in MakeDeclaredNamesUnique. new name: {} for {}",
                                new_name,
                                p.to_string(t)
                            );
                        }
                        if let Some(log) = &mut self.verify_renames {
                            log.push((p, new_name.clone()));
                        }
                        p.set_string(t, new_name);
                        if self.mark_changes {
                            t.position_at_node(p);
                            t.report_code_change();
                        }
                    }
                    param = p.get_next(t);
                }
            }
        }
    }
}

impl Callback for MakeDeclaredNamesUnique {
    // port: NodeTraversal.AbstractScopedCallback#shouldTraverse
    fn should_traverse(
        &mut self,
        _t: &mut NodeTraversal<'_>,
        _n: NodeId,
        _parent: Option<NodeId>,
    ) -> bool {
        true
    }

    // port: MakeDeclaredNamesUnique#visit
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, parent: Option<NodeId>) {
        match n.get_token(t) {
            Token::NAME | Token::IMPORT_STAR => self.visit_name_or_import_star(t, n, parent),
            _ => {}
        }
    }

    fn as_scoped_callback(&mut self) -> Option<&mut dyn ScopedCallback> {
        Some(self)
    }
}

impl ScopedCallback for MakeDeclaredNamesUnique {
    // port: MakeDeclaredNamesUnique#enterScope
    fn enter_scope(&mut self, t: &mut NodeTraversal<'_>) {
        match &mut self.engine {
            RenamerEngine::FlatContextual(flat) => flat.enter_scope(t),
            RenamerEngine::Generic {
                renamer_stack,
                root_renamer,
            } => {
                let declaration_root = check_not_null!(t.get_scope_root());

                if renamer_stack.is_empty() {
                    // If the contextual renamer is being used, the starting context can not
                    // be a function.
                    check_state!(
                        !declaration_root.is_function(t)
                            || !root_renamer.borrow().is_contextual_renamer()
                    );
                    renamer_stack.push(StackFrame {
                        renamer: Some(root_renamer.clone()),
                        own_mask: 0,
                        cumulative_mask: 0,
                    });
                    Self::find_declared_names_generic(renamer_stack, t, declaration_root);
                    return;
                }

                let hoist = !declaration_root.is_function(t)
                    && !NodeUtil::creates_block_scope(t, declaration_root);
                let scope = t.get_scope();
                if !hoist
                    && renamer_stack.len() > 1
                    && scope.get_var_count(t.get_compiler()) == 0
                    && (NodeUtil::creates_block_scope(t, declaration_root)
                        || declaration_root.is_function(t))
                {
                    check_state!(
                        NodeUtil::creates_scope(t, declaration_root)
                            || declaration_root.is_script(t),
                        "%s",
                        declaration_root.to_string(t)
                    );
                    let parent_mask = renamer_stack.last().unwrap().cumulative_mask;
                    renamer_stack.push(StackFrame {
                        renamer: None,
                        own_mask: 0,
                        cumulative_mask: parent_mask,
                    });
                    return;
                }

                let scope_root = check_not_null!(t.get_scope_root());
                let top = Self::nearest_generic_renamer(renamer_stack).clone();
                let renamer = top.borrow().create_for_child_scope(t, scope_root, hoist);
                let parent_mask = renamer_stack.last().unwrap().cumulative_mask;
                renamer_stack.push(StackFrame {
                    renamer: Some(renamer),
                    own_mask: 0,
                    cumulative_mask: parent_mask,
                });

                Self::find_declared_names_generic(renamer_stack, t, declaration_root);
            }
        }
    }

    // port: MakeDeclaredNamesUnique#exitScope
    fn exit_scope(&mut self, t: &mut NodeTraversal<'_>) {
        match &mut self.engine {
            RenamerEngine::FlatContextual(flat) => flat.exit_scope(t),
            RenamerEngine::Generic { renamer_stack, .. } => {
                if !t.in_global_scope() {
                    renamer_stack.pop();
                }
            }
        }
    }
}

pub struct Builder {
    renamer: Option<RenamerRef>,
    mark_changes: bool,
    assert_on_change: bool,
}

impl Builder {
    // port: MakeDeclaredNamesUnique.Builder#Builder
    fn new() -> Self {
        Self {
            renamer: None,
            mark_changes: true,
            assert_on_change: false,
        }
    }

    // port: MakeDeclaredNamesUnique.Builder#withRenamer
    pub fn with_renamer(mut self, renamer: RenamerRef) -> Self {
        self.renamer = Some(renamer);
        self
    }

    /// Enables the option to report any code changes to the compiler object.
    ///
    /// This option is `true` by default.
    // port: MakeDeclaredNamesUnique.Builder#withMarkChanges
    pub fn with_mark_changes(mut self, mark_changes: bool) -> Self {
        self.mark_changes = mark_changes;
        self
    }

    /// If this class finds any names that are not unique, throws an exception
    ///
    /// This is intended for use in validating that an AST is already normalized.
    ///
    /// This option is `false` by default.
    // port: MakeDeclaredNamesUnique.Builder#withAssertOnChange
    pub fn with_assert_on_change(mut self, assert_on_change: bool) -> Self {
        self.assert_on_change = assert_on_change;
        self
    }

    // port: MakeDeclaredNamesUnique.Builder#build
    pub fn build(self) -> MakeDeclaredNamesUnique {
        MakeDeclaredNamesUnique::new(self.renamer, self.mark_changes, self.assert_on_change)
    }
}

/// Declared names renaming policy interface.
pub trait Renamer {
    /// Called when a declared name is found in the local current scope.
    ///
    /// `hoisted`: Whether this name should be declared in the nearest enclosing "hoist scope"
    /// instead of the scope represented by this Renamer.
    // port: MakeDeclaredNamesUnique.Renamer#addDeclaredName
    fn add_declared_name(&mut self, name: &JsString, hoisted: bool);

    /// Returns a replacement name, null if oldName is unknown or should not be replaced.
    // port: MakeDeclaredNamesUnique.Renamer#getReplacementName
    fn get_replacement_name(&self, old_name: &JsString) -> Option<JsString>;

    /// Returns whether the constant-ness of a name should be removed.
    // port: MakeDeclaredNamesUnique.Renamer#stripConstIfReplaced
    fn strip_const_if_replaced(&self) -> bool;

    /// `hoisted`: True if this is a "hoist" scope: A function, module, or global scope.
    /// Returns a Renamer for a scope within the scope of the current Renamer.
    // port: MakeDeclaredNamesUnique.Renamer#createForChildScope
    fn create_for_child_scope(&self, ast: &Ast, scope_root: NodeId, hoisted: bool) -> RenamerRef;

    /// Returns the closest hoisting target for var and function declarations.
    // port: MakeDeclaredNamesUnique.Renamer#getHoistRenamer
    fn get_hoist_renamer(&self) -> RenamerRef;

    // Rust-only counterpart of Java's `rootRenamer instanceof ContextualRenamer`.
    fn is_contextual_renamer(&self) -> bool {
        false
    }

    /// Rust-only (performance divergence): 64-bit Bloom mask of `old_name.hash_code() & 63` for
    /// all keys that currently map to a non-`None` replacement in this renamer.
    fn replacement_mask(&self) -> u64 {
        u64::MAX
    }

    /// Rust-only (performance divergence): true only for a global-scope `ContextualRenamer`.
    fn is_global_contextual_renamer(&self) -> bool {
        false
    }

    /// Rust-only (performance divergence): fast-path name counting and unique-name allocation for
    /// a single distinct plain parameter of an empty extern function stub.
    fn rename_plain_extern_stub_param(&mut self, _name: &JsString) -> Option<Option<JsString>> {
        None
    }
}

/// Rust-only (performance divergence): `CLOSURE_RS_INVERT_RENAME_PARALLEL=off` uses serial
/// `NodeTraversal` + `SyntacticScopeCreator`; `=verify` runs both the `&Ast` worker path and
/// serial `NodeTraversal` and asserts identical renames.
#[derive(Clone, Copy, PartialEq, Eq)]
enum InvertRenameParallelMode {
    Off,
    On,
    Verify,
}

static INVERT_RENAME_PARALLEL: LazyLock<InvertRenameParallelMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_INVERT_RENAME_PARALLEL").as_deref() {
            Ok("off") => InvertRenameParallelMode::Off,
            Ok("verify") => InvertRenameParallelMode::Verify,
            _ => InvertRenameParallelMode::On,
        },
    );

/// Rust-only (performance divergence): `CLOSURE_RS_INVERT_RENAME_FAST=off` disables the
/// `renamable_declared_variable_infos` conflict fast path, `LookupSet` referenced-vars tracking,
/// and giant top-level IIFE splitting; `=verify` runs both the fast path and serial
/// `NodeTraversal` and asserts identical renames.
static INVERT_RENAME_FAST: LazyLock<InvertRenameParallelMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_INVERT_RENAME_FAST").as_deref() {
            Ok("off") => InvertRenameParallelMode::Off,
            Ok("verify") => InvertRenameParallelMode::Verify,
            _ => InvertRenameParallelMode::On,
        },
    );

/// Inverts the transformation by `ContextualRenamer`, when possible.
pub struct ContextualRenameInverter {
    /// The top of this stack is always an object storing information about the current variable
    /// scope or `null` for the global scope. (The top is the last element; the `parent` of each
    /// `ScopeContext` is the element below it.)
    scope_context_stack: Vec<ScopeContext>,

    /// Keeps track of all `VariableInfo` objects for all variables visible in the current
    /// variable scope.
    ///
    /// Basically this is a map whose keys are names and whose values are stacks of
    /// `VariableInfo` objects. The top of each stack represents the variable with that name that
    /// is visible in the scope we are currently traversing.
    variables_stacked_by_name: VariableInfoStackMap,

    // Rust-only arena of the Java VariableInfo objects; a VariableInfoId is Java object identity.
    // It is emptied together with variablesStackedByName, when no ScopeContext refers to it.
    variable_infos: Vec<VariableInfo>,

    /// Rust-only (`CLOSURE_RS_INVERT_RENAME_PARALLEL=verify` / `CLOSURE_RS_INVERT_RENAME_FAST=verify`):
    /// collects serial renames to compare against the parallel `&Ast` worker results.
    verify_log: Option<Vec<(Vec<NodeId>, JsString)>>,
}

impl CompilerPass for ContextualRenameInverter {
    // port: MakeDeclaredNamesUnique.ContextualRenameInverter#process
    fn process(&mut self, compiler: &mut AbstractCompiler, _externs: NodeId, js: NodeId) {
        let par_mode = *INVERT_RENAME_PARALLEL;
        if par_mode == InvertRenameParallelMode::Off
            || compiler.get_change_tracker_ref().change_times_are_shown()
        {
            NodeTraversal::traverse(compiler, js, self);
            return;
        }
        let fast_mode = *INVERT_RENAME_FAST;
        let verify = par_mode == InvertRenameParallelMode::Verify
            || fast_mode == InvertRenameParallelMode::Verify;
        let fast = fast_mode != InvertRenameParallelMode::Off;
        self.process_parallel(compiler, js, verify, fast);
    }
}

impl ContextualRenameInverter {
    // port: MakeDeclaredNamesUnique.ContextualRenameInverter#ContextualRenameInverter
    fn new() -> Self {
        Self {
            scope_context_stack: Vec::new(),
            variables_stacked_by_name: VariableInfoStackMap::new(),
            variable_infos: Vec::new(),
            verify_log: None,
        }
    }

    // port: MakeDeclaredNamesUnique.ContextualRenameInverter#getOriginalName
    pub fn get_original_name(name: &JsString) -> JsString {
        let index = Self::index_of_separator(name);
        if index <= 0 {
            name.clone()
        } else {
            name.substring(0, index as usize)
        }
    }

    // port: MakeDeclaredNamesUnique.ContextualRenameInverter#indexOfSeparator
    fn index_of_separator(name: &JsString) -> i32 {
        name.last_index_of(ContextualRenamer::UNIQUE_ID_SEPARATOR)
    }

    // port: MakeDeclaredNamesUnique.ContextualRenameInverter#createDeclaredVariableInfo
    fn create_declared_variable_info(
        &mut self,
        compiler: &AbstractCompiler,
        var: VarId,
    ) -> VariableInfoId {
        let current_name = var.get_name(compiler);
        let index_of_separator = Self::index_of_separator(&current_name);
        let renaming_info = if index_of_separator > 0 {
            // We check for an index > 0, because a variable created directly by the compiler
            // generally begin with `$jscomp$` (the separator). We can't and don't want to try to
            // rename any variable to an empty string.
            let inverted_name = current_name.substring(0, index_of_separator as usize);
            Some(RenamingInfo::new(current_name.clone(), inverted_name))
        } else {
            None
        };
        self.new_variable_info(VariableInfo::Declared(DeclaredVariableInfo::new(
            compiler,
            var,
            renaming_info,
        )))
    }

    // Rust-only allocation of a Java VariableInfo object in the arena.
    fn new_variable_info(&mut self, info: VariableInfo) -> VariableInfoId {
        self.variable_infos.push(info);
        VariableInfoId(self.variable_infos.len() - 1)
    }

    // port: MakeDeclaredNamesUnique.ContextualRenameInverter.DeclaredVariableInfo#tryToInvertName
    fn try_to_invert_name(&mut self, compiler: &mut AbstractCompiler, id: VariableInfoId) {
        let VariableInfo::Declared(declared) = &self.variable_infos[id.0] else {
            unreachable!("only DeclaredVariableInfo objects are inverted")
        };
        if let Some(renaming_info) = &declared.renaming_info {
            // update the name for the sake of other variables that may check this one for
            // conflicts.
            let name =
                renaming_info.attempt_rename(compiler, &self.variable_infos, &mut self.verify_log);
            let VariableInfo::Declared(declared) = &mut self.variable_infos[id.0] else {
                unreachable!()
            };
            declared.name = name;
            declared.renaming_info = None; // allow garbage collection
        }
    }

    // port: MakeDeclaredNamesUnique.ContextualRenameInverter#createUndeclaredVariableInfo
    fn create_undeclared_variable_info(&mut self, name: &JsString) -> VariableInfoId {
        self.new_variable_info(VariableInfo::Undeclared(UndeclaredVariableInfo::new(
            name.clone(),
        )))
    }

    // port: MakeDeclaredNamesUnique.ContextualRenameInverter.VariableInfoStackMap#getOrCreateCurrentVariableInfo
    fn get_or_create_current_variable_info(&mut self, name: &JsString) -> VariableInfoId {
        if let Some(stack) = self.variables_stacked_by_name.map_of_stacks.get(name)
            && let Some(&top) = stack.last()
        {
            return top;
        }
        let variable_info = self.create_undeclared_variable_info(name);
        self.variables_stacked_by_name
            .get_variable_info_stack(name)
            .push(variable_info);
        variable_info
    }
}

impl Callback for ContextualRenameInverter {
    // port: MakeDeclaredNamesUnique.ContextualRenameInverter#shouldTraverse
    fn should_traverse(
        &mut self,
        _t: &mut NodeTraversal<'_>,
        _n: NodeId,
        _parent: Option<NodeId>,
    ) -> bool {
        true
    }

    // port: MakeDeclaredNamesUnique.ContextualRenameInverter#visit
    fn visit(&mut self, t: &mut NodeTraversal<'_>, node: NodeId, _parent: Option<NodeId>) {
        if !self.scope_context_stack.is_empty() {
            // We're not in the global scope
            if NodeUtil::is_reference_name(t, node) || node.is_import_star(t) {
                let name = node.get_string_ref(t);
                // Get the corresponding VariableInfo, creating one if we haven't found a
                // declaration for it.
                let variable_info = self.get_or_create_current_variable_info(name);
                // add this reference to the variable
                self.variable_infos[variable_info.0].add_reference_node(node);
                // tell the current scope that it references the variable
                self.scope_context_stack
                    .last_mut()
                    .unwrap()
                    .add_referenced_variable_info(variable_info);
            }
        } // else nothing to do for the global scope
    }

    fn as_scoped_callback(&mut self) -> Option<&mut dyn ScopedCallback> {
        Some(self)
    }
}

impl ScopedCallback for ContextualRenameInverter {
    /// Prepare a set for the new scope.
    // port: MakeDeclaredNamesUnique.ContextualRenameInverter#enterScope
    fn enter_scope(&mut self, t: &mut NodeTraversal<'_>) {
        if t.in_global_scope() {
            // Don't track any information for the global scope, because it is likely to be
            // very large, and we will never rename any variables it contains.
            // MakeDeclaredNamesUnique favors keeping global variables unchanged, so they won't
            // need to be restored.
            return;
        }

        let scope = t.get_scope();

        // Create DeclaredVariableInfo objects for all variables declared in this scope.
        // Push them onto the variablesByName data structure to make them visible,
        // and store them into a ScopeContext object for the scope we're entering.
        let mut declared_variables_builder = Vec::new();
        let mut has_renamable_declared = false;
        for var in scope.get_var_iterable(t.get_compiler()) {
            let variable_info = self.create_declared_variable_info(t.get_compiler(), var);
            if matches!(
                &self.variable_infos[variable_info.0],
                VariableInfo::Declared(d) if d.renaming_info.is_some()
            ) {
                has_renamable_declared = true;
            }
            declared_variables_builder.push(variable_info);
            self.variables_stacked_by_name
                .push_variable_info(&self.variable_infos, variable_info);
        }
        self.scope_context_stack.push(ScopeContext::new(
            scope,
            declared_variables_builder,
            has_renamable_declared,
        ));
    }

    /// Rename vars for the current scope, and merge any referenced names into the parent scope
    /// reference set.
    // port: MakeDeclaredNamesUnique.ContextualRenameInverter#exitScope
    fn exit_scope(&mut self, t: &mut NodeTraversal<'_>) {
        if t.in_global_scope() {
            return;
        }

        let scope_context = check_not_null!(self.scope_context_stack.pop());

        // Tell all the variables we referenced and the variables that might conflict with them
        // about each other.
        // This needs to happen before we start trying to rename the variables in this scope
        // next.
        for referenced_variable in scope_context.referenced_variables.iter().copied() {
            scope_context.record_potential_conflicts(
                t.get_compiler(),
                &self.scope_context_stack,
                &mut self.variable_infos,
                referenced_variable,
            );
        }

        // Pop each variable declared in the scope we're exiting off of the variable stack
        // data structure.
        // Try to rename each one.
        for declared_variable_info in scope_context.declared_variable_infos.iter().copied() {
            let variable_name = self.variable_infos[declared_variable_info.0]
                .get_name()
                .clone();
            // Out of an abundance of caution:
            // 1. Pop the variable from its name stack and make sure it matches
            // 2. Do this before renaming causes the name to be different.
            let old_stack_top = self
                .variables_stacked_by_name
                .pop_variable_info(&variable_name);
            check_state!(
                old_stack_top == declared_variable_info,
                "Declared variable \"%s\" was not the top of the name stack",
                variable_name
            );
            self.try_to_invert_name(t.get_compiler(), declared_variable_info);
        }

        if self.scope_context_stack.is_empty() {
            // clear the records for any global or undeclared variables before we start
            // traversing a new local scope.
            self.variables_stacked_by_name.clear();
            // Rust-only: no ScopeContext or name stack refers to a VariableInfo any more.
            self.variable_infos.clear();
        }
    }
}

/// Java object identity of a `VariableInfo` (its index in the inverter's arena).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct VariableInfoId(usize);

/// Keep track of information needed to rename a `DeclaredVariableInfo`.
struct RenamingInfo {
    /// Will be filled with all nodes referring to the variable.
    reference_nodes: Vec<NodeId>,

    /// Will be filled with objects representing variables whose names must not conflict with
    /// this one.
    potential_shadow_variables: IndexSet<VariableInfoId>,

    /// The name the variable has currently
    current_name: JsString,

    /// The name we want to use when renaming the variable.
    preferred_name: JsString,
}

impl RenamingInfo {
    // port: MakeDeclaredNamesUnique.ContextualRenameInverter.RenamingInfo#RenamingInfo
    fn new(current_name: JsString, preferred_name: JsString) -> Self {
        Self {
            reference_nodes: Vec::new(),
            potential_shadow_variables: IndexSet::<_>::default(),
            current_name,
            preferred_name,
        }
    }

    // port: MakeDeclaredNamesUnique.ContextualRenameInverter.RenamingInfo#addPotentialShadowVariable
    fn add_potential_shadow_variable(&mut self, variable_info: VariableInfoId) {
        self.potential_shadow_variables.insert(variable_info);
    }

    // port: MakeDeclaredNamesUnique.ContextualRenameInverter.RenamingInfo#attemptRename
    fn attempt_rename(
        &self,
        compiler: &mut AbstractCompiler,
        variable_infos: &[VariableInfo],
        verify_log: &mut Option<Vec<(Vec<NodeId>, JsString)>>,
    ) -> JsString {
        let mut disallowed_names: LookupSet<&JsString> =
            LookupSet::with_capacity(self.potential_shadow_variables.len());
        // If we somehow ended up with "arguments$jscomp$..." it's not safe to rename
        // that to "arguments", because that name is special, but it would still be good
        // to simplify its name, if possible. See the note below regarding why we
        // rename variables to something other than their original name.
        for potential_shadow_variable in self.potential_shadow_variables.iter().copied() {
            // NOTE: We need to look up these names immediately before making our rename
            // decision, because some of these variables could themselves have been renamed.
            let potential_shadow_name = variable_infos[potential_shadow_variable.0].get_name();
            disallowed_names.insert(potential_shadow_name);
        }
        let mut new_name = self.preferred_name.clone();
        if self.preferred_name == MakeDeclaredNamesUnique::ARGUMENTS
            || disallowed_names.contains(&self.preferred_name)
        {
            // Why are we bothering to find a name other than the original one?
            // The reason is that we would like the final output name to depend more on the
            // shape of the output code than on the process the compiler followed to reach that
            // shape. This keeps our unit tests more stable. Without it, a tweak to the details of
            // some optimization pass would be more likely to make a trivial change to the output
            // that breaks unit tests.
            let base_name = self
                .preferred_name
                .concat(&ContextualRenamer::UNIQUE_ID_SEPARATOR.into());
            let mut i: i32 = 0;
            loop {
                new_name = base_name.concat(&JsString::from(i.to_string()));
                i += 1;
                if new_name != MakeDeclaredNamesUnique::ARGUMENTS
                    && !disallowed_names.contains(&new_name)
                {
                    break;
                }
            }
        }

        // It's possible we ended up generating the same name we already had.
        if new_name == self.current_name {
            return self.current_name.clone();
        }

        // Rust-only (performance divergence): intern once before renaming every reference node
        // so `set_string` takes the interned fast path without re-hashing/locking per reference.
        let new_name = RhinoStringPool::add_or_get(new_name);
        if let Some(log) = verify_log {
            log.push((self.reference_nodes.clone(), new_name.clone()));
        }
        for reference_node in self.reference_nodes.iter().copied() {
            reference_node.set_string(compiler, new_name.clone());
            // NOTE: This could probably be made more efficient by only reporting after doing all
            // the nodes that occur in the same scope.
            compiler.report_change_to_enclosing_scope(reference_node);
            let parent = reference_node.get_parent(compiler).unwrap();
            // If we are renaming a function declaration, make sure the containing scope
            // has the opportunity to act on the change.
            if parent.is_function(compiler) && NodeUtil::is_function_declaration(compiler, parent) {
                compiler.report_change_to_enclosing_scope(parent);
            }
        }

        new_name
    }
}

/// One of these will be created for every variable we encounter.
enum VariableInfo {
    Declared(DeclaredVariableInfo),
    Undeclared(UndeclaredVariableInfo),
}

impl VariableInfo {
    // port: MakeDeclaredNamesUnique.ContextualRenameInverter.VariableInfo#addReferenceNode
    fn add_reference_node(&mut self, name_node: NodeId) {
        match self {
            // port: MakeDeclaredNamesUnique.ContextualRenameInverter.DeclaredVariableInfo#addReferenceNode
            Self::Declared(declared) => {
                if let Some(renaming_info) = &mut declared.renaming_info {
                    renaming_info.reference_nodes.push(name_node);
                } // else we won't rename, so we don't care
            }
            // port: MakeDeclaredNamesUnique.ContextualRenameInverter.UndeclaredVariableInfo#addReferenceNode
            Self::Undeclared(_) => {
                // no need to track references
            }
        }
    }

    // port: MakeDeclaredNamesUnique.ContextualRenameInverter.VariableInfo#getName
    fn get_name(&self) -> &JsString {
        match self {
            // port: MakeDeclaredNamesUnique.ContextualRenameInverter.DeclaredVariableInfo#getName
            Self::Declared(declared) => &declared.name,
            // port: MakeDeclaredNamesUnique.ContextualRenameInverter.UndeclaredVariableInfo#getName
            Self::Undeclared(undeclared) => &undeclared.name,
        }
    }

    // port: MakeDeclaredNamesUnique.ContextualRenameInverter.VariableInfo#getScopeDepth
    fn get_scope_depth(&self, compiler: &AbstractCompiler) -> i32 {
        match self {
            // port: MakeDeclaredNamesUnique.ContextualRenameInverter.DeclaredVariableInfo#getScopeDepth
            Self::Declared(declared) => declared.var.get_scope(compiler).get_depth(compiler),
            // port: MakeDeclaredNamesUnique.ContextualRenameInverter.UndeclaredVariableInfo#getScopeDepth
            Self::Undeclared(_) => {
                // NOTE: Pretend that any variable for which we didn't see a declaration was
                // declared in the global scope, which is depth 0. This will most often be
                // actually true, since we skip creating variables for the global scope to avoid
                // wasting time and space on variables that will never be renamed.
                0
            }
        }
    }
}

// port: MakeDeclaredNamesUnique.ContextualRenameInverter.VariableInfo#addPotentialConflict
// (`this` is the receiver object's identity in the arena)
fn add_potential_conflict(
    variable_infos: &mut [VariableInfo],
    this: VariableInfoId,
    variable_info: VariableInfoId,
) {
    match &mut variable_infos[this.0] {
        // port: MakeDeclaredNamesUnique.ContextualRenameInverter.DeclaredVariableInfo#addPotentialConflict
        VariableInfo::Declared(declared) => {
            if let Some(renaming_info) = &mut declared.renaming_info
                && variable_info != this
            {
                renaming_info.add_potential_shadow_variable(variable_info);
            } // else we won't rename, so we don't care.
        }
        // port: MakeDeclaredNamesUnique.ContextualRenameInverter.UndeclaredVariableInfo#addPotentialConflict
        VariableInfo::Undeclared(_) => {
            // No need to record the potential conflict, because this variable will never be
            // renamed.
        }
    }
}

/// Records information about a variable for which we have seen a non-global declaration.
struct DeclaredVariableInfo {
    var: VarId,
    name: JsString,

    /// Keep track of information needed to rename this variable, if that is possible.
    ///
    /// This will be `null` if renaming has already been done or cannot be done.
    renaming_info: Option<RenamingInfo>,
}

impl DeclaredVariableInfo {
    // port: MakeDeclaredNamesUnique.ContextualRenameInverter.DeclaredVariableInfo#DeclaredVariableInfo
    fn new(compiler: &AbstractCompiler, var: VarId, renaming_info: Option<RenamingInfo>) -> Self {
        Self {
            var,
            name: var.get_name(compiler),
            renaming_info,
        }
    }
}

/// Keep track of information about variables declared and referenced in a local scope.
///
/// We do not create one of these objects for the global scope, because we know those won't be
/// renamed. It isn't worthwhile to track all of them.
struct ScopeContext {
    scope: ScopeId,
    declared_variable_infos: Vec<VariableInfoId>,
    /// Rust-only (performance divergence): whether any entry in `declared_variable_infos` has
    /// `renaming_info.is_some()`, letting `record_potential_conflicts` skip scopes where neither
    /// the referenced variable nor any declared variable can be renamed.
    has_renamable_declared: bool,

    /// Will be filled with objects for all variables we reference in this scope.
    referenced_variables: IndexSet<VariableInfoId>,
}

impl ScopeContext {
    // port: MakeDeclaredNamesUnique.ContextualRenameInverter.ScopeContext#ScopeContext
    fn new(
        scope: ScopeId,
        declared_variable_infos: Vec<VariableInfoId>,
        has_renamable_declared: bool,
    ) -> Self {
        Self {
            scope,
            declared_variable_infos,
            has_renamable_declared,
            referenced_variables: IndexSet::<_>::default(),
        }
    }

    // port: MakeDeclaredNamesUnique.ContextualRenameInverter.ScopeContext#addReferencedVariableInfo
    fn add_referenced_variable_info(&mut self, variable_info: VariableInfoId) {
        self.referenced_variables.insert(variable_info);
    }

    // port: MakeDeclaredNamesUnique.ContextualRenameInverter.ScopeContext#recordPotentialConflicts
    // (`parents` is the scope context stack below this context: `parent` is its last element)
    fn record_potential_conflicts(
        &self,
        compiler: &AbstractCompiler,
        parents: &[ScopeContext],
        variable_infos: &mut [VariableInfo],
        referenced_variable: VariableInfoId,
    ) {
        let this_scope_depth = self.scope.get_depth(compiler);
        let referenced_variable_declaration_depth =
            variable_infos[referenced_variable.0].get_scope_depth(compiler);
        if this_scope_depth >= referenced_variable_declaration_depth {
            let ref_renamable = matches!(
                &variable_infos[referenced_variable.0],
                VariableInfo::Declared(d) if d.renaming_info.is_some()
            );
            if ref_renamable || self.has_renamable_declared {
                for declared_variable_info in self.declared_variable_infos.iter().copied() {
                    // NOTE: No need to check whether the 2 variables are actually the same here.
                    // The logic in addPotentialConflict() can do that more efficiently.

                    // The referenced variable must be sure not to "hide behind" another variable
                    // declared between its declaration and the location where it is referenced.
                    if ref_renamable {
                        add_potential_conflict(
                            variable_infos,
                            referenced_variable,
                            declared_variable_info,
                        );
                    }

                    // The declared variable must be sure not to "shadow" a variable declared in its
                    // own or a higher scope, thus preventing the reference from seeing it.
                    if self.has_renamable_declared {
                        add_potential_conflict(
                            variable_infos,
                            declared_variable_info,
                            referenced_variable,
                        );
                    }
                }
            }
            if let Some((parent, grandparents)) = parents.split_last() {
                parent.record_potential_conflicts(
                    compiler,
                    grandparents,
                    variable_infos,
                    referenced_variable,
                );
            }
        }
    }
}

/// Handle storing and looking up `VariableInfo` objects for the variables that are visible in
/// the current `ScopeContext`.
struct VariableInfoStackMap {
    // Java's Deque stacks push at their head; the head is the last element here.
    map_of_stacks: LookupMap<JsString, Vec<VariableInfoId>>,
}

impl VariableInfoStackMap {
    // Rust-only constructor (Java field initializer).
    fn new() -> Self {
        Self {
            map_of_stacks: LookupMap::default(),
        }
    }

    /// Push a `VariableInfo` onto the stack corresponding to its name.
    // port: MakeDeclaredNamesUnique.ContextualRenameInverter.VariableInfoStackMap#pushVariableInfo
    fn push_variable_info(&mut self, variable_infos: &[VariableInfo], info: VariableInfoId) {
        let name = variable_infos[info.0].get_name();
        if let Some(stack) = self.map_of_stacks.get_mut(name) {
            stack.push(info);
        } else {
            self.map_of_stacks.insert(name.clone(), vec![info]);
        }
    }

    // port: MakeDeclaredNamesUnique.ContextualRenameInverter.VariableInfoStackMap#getVariableInfoStack
    fn get_variable_info_stack(&mut self, name: &JsString) -> &mut Vec<VariableInfoId> {
        self.map_of_stacks.entry(name.clone()).or_default()
    }

    /// Pop the topmost `VariableInfo` off of the stack for the given variable name.
    // port: MakeDeclaredNamesUnique.ContextualRenameInverter.VariableInfoStackMap#popVariableInfo
    fn pop_variable_info(&mut self, name: &JsString) -> VariableInfoId {
        let variable_infos = check_not_null!(
            self.map_of_stacks.get_mut(name),
            "Nonexistent variable info requested: '%s'",
            name
        );
        let info = variable_infos.pop().expect("NoSuchElementException");
        if variable_infos.is_empty() {
            // Remove empty stacks, so they can be garbage collected.
            self.map_of_stacks.remove(name);
        }
        info
    }

    /// Empty all the variable name stacks.
    // port: MakeDeclaredNamesUnique.ContextualRenameInverter.VariableInfoStackMap#clear
    fn clear(&mut self) {
        self.map_of_stacks.clear();
    }
}

/// Represent a variable we've seen referenced but not declared.
///
/// One of these will be created when a global variable or simply undeclared variable is
/// referenced. It doesn't do much more than keep track of the name and the fact that we don't
/// have a declaration for it (as a 0 scope depth).
struct UndeclaredVariableInfo {
    name: JsString,
}

impl UndeclaredVariableInfo {
    // port: MakeDeclaredNamesUnique.ContextualRenameInverter.UndeclaredVariableInfo#UndeclaredVariableInfo
    fn new(name: JsString) -> Self {
        Self { name }
    }
}

/// Renames every local name to be unique. The first encountered declaration of a given name
/// (specifically a global declaration) is left in its original form. Those that are renamed are
/// made unique by giving them a unique suffix based on the number of declarations of the name.
///
/// The root ContextualRenamer is assumed to be in GlobalScope.
///
/// Used by the Normalize pass.
pub struct ContextualRenamer {
    scope_root: Option<NodeId>,

    // This multiset is shared between this ContextualRenamer and its parent (and its parent's
    // parent, etc.) because it tracks counts of variables across the entire JS program.
    // (Guava HashMultiset as element -> count; no code depends on its iteration order.)
    name_usage: Rc<RefCell<IndexMap<JsString, i32>>>,

    // By contrast, this is a different map for each ContextualRenamer because it's just keeping
    // track of the names used by this renamer. (A null value: the name keeps its name.)
    declarations: IndexMap<JsString, Option<JsString>>,
    /// Rust-only (performance divergence): 64-bit Bloom mask of renamed keys in `declarations`.
    own_replacement_mask: u64,
    global: bool,

    // None is Java's `hoistRenamer == this`.
    hoist_renamer: Option<RenamerRef>,

    // Rust-only: Java's `this` as a shared renamer.
    this: Weak<RefCell<dyn Renamer>>,
}

impl ContextualRenamer {
    pub const UNIQUE_ID_SEPARATOR: &'static str = "$jscomp$";

    // port: MakeDeclaredNamesUnique.ContextualRenamer#toString
    pub fn to_string(&self, ast: &Ast) -> String {
        let name_usage = self
            .name_usage
            .borrow()
            .iter()
            .map(|(name, count)| {
                if *count == 1 {
                    name.to_string()
                } else {
                    format!("{name} x {count}")
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        let declarations = self
            .declarations
            .iter()
            .map(|(name, new_name)| match new_name {
                Some(new_name) => format!("{name}={new_name}"),
                None => format!("{name}=null"),
            })
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "ContextualRenamer{{scopeRoot={}, nameUsage=[{}], declarations={{{}}}, global={}}}",
            self.scope_root
                .map_or_else(|| "null".to_string(), |n| n.to_string(ast)),
            name_usage,
            declarations,
            self.global
        )
    }

    // port: MakeDeclaredNamesUnique.ContextualRenamer#ContextualRenamer()
    #[allow(clippy::new_ret_no_self)]
    pub fn new() -> RenamerRef {
        let renamer: Rc<RefCell<ContextualRenamer>> =
            Rc::new_cyclic(|this: &Weak<RefCell<ContextualRenamer>>| {
                let this: Weak<RefCell<dyn Renamer>> = this.clone();
                RefCell::new(Self::new_root(this))
            });
        renamer
    }

    // Rust-only body of the no-argument constructor.
    fn new_root(this: Weak<RefCell<dyn Renamer>>) -> Self {
        Self {
            scope_root: None,
            global: true,
            name_usage: Rc::new(RefCell::new(IndexMap::<_, _>::default())),
            declarations: IndexMap::<_, _>::default(),
            own_replacement_mask: 0,
            hoist_renamer: None,
            this,
        }
    }

    /// Constructor for child scopes.
    // port: MakeDeclaredNamesUnique.ContextualRenamer#ContextualRenamer(Node, Multiset, boolean, Renamer)
    fn new_child(
        ast: &Ast,
        scope_root: NodeId,
        name_usage: Rc<RefCell<IndexMap<JsString, i32>>>,
        hoisting_target_scope: bool,
        parent: &dyn Renamer,
    ) -> RenamerRef {
        check_state!(
            NodeUtil::creates_scope(ast, scope_root),
            "%s",
            scope_root.to_string(ast)
        );

        if scope_root.is_function(ast) {
            check_state!(!hoisting_target_scope, "%s", scope_root.to_string(ast));
        }

        let hoist_renamer = if hoisting_target_scope {
            check_state!(
                !NodeUtil::creates_block_scope(ast, scope_root),
                "%s",
                scope_root.to_string(ast)
            );
            None
        } else {
            check_state!(
                NodeUtil::creates_block_scope(ast, scope_root) || scope_root.is_function(ast),
                "%s",
                scope_root.to_string(ast)
            );
            Some(parent.get_hoist_renamer())
        };

        let renamer: Rc<RefCell<ContextualRenamer>> =
            Rc::new_cyclic(|this: &Weak<RefCell<ContextualRenamer>>| {
                let this: Weak<RefCell<dyn Renamer>> = this.clone();
                RefCell::new(Self {
                    scope_root: Some(scope_root),
                    global: false,
                    name_usage,
                    declarations: IndexMap::<_, _>::default(),
                    own_replacement_mask: 0,
                    hoist_renamer,
                    this,
                })
            });
        renamer
    }

    /// Given a name and the associated id, create a new unique name.
    // port: MakeDeclaredNamesUnique.ContextualRenamer#getUniqueName
    pub(crate) fn get_unique_name(name: &JsString, id: i32) -> JsString {
        const SEP: &[u16] = &[
            b'$' as u16,
            b'j' as u16,
            b's' as u16,
            b'c' as u16,
            b'o' as u16,
            b'm' as u16,
            b'p' as u16,
            b'$' as u16,
        ];
        let base = name.as_units();
        let mut digits = [0u8; 16];
        let mut n = id as i64;
        let mut len = 0usize;
        if n < 0 {
            n = -n;
        }
        if n == 0 {
            digits[0] = b'0';
            len = 1;
        } else {
            while n > 0 {
                digits[len] = b'0' + (n % 10) as u8;
                n /= 10;
                len += 1;
            }
        }
        // Rust-only (performance divergence): most generated names fit a
        // small temporary buffer, and the pool copies the spelling only once.
        let total = base.len() + SEP.len() + usize::from(id < 0) + len;
        let mut inline = [0u16; 64];
        let mut long;
        let out = if total <= inline.len() {
            &mut inline[..total]
        } else {
            long = vec![0u16; total];
            &mut long[..]
        };
        out[..base.len()].copy_from_slice(base);
        let suffix = &mut out[base.len()..];
        suffix[..SEP.len()].copy_from_slice(SEP);
        if id < 0 {
            suffix[SEP.len()] = u16::from(b'-');
        }
        for (unit, &digit) in suffix.iter_mut().rev().zip(&digits[..len]) {
            *unit = u16::from(digit);
        }
        RhinoStringPool::add_or_get_slice(out)
    }

    // port: MakeDeclaredNamesUnique.ContextualRenamer#reserveName
    fn reserve_name(&self, name: &JsString) {
        // Multiset#setCount(name, 0, 1)
        let mut name_usage = self.name_usage.borrow_mut();
        if let Some(count) = name_usage.get_mut(name) {
            if *count == 0 {
                *count = 1;
            }
        } else {
            name_usage.insert(name.clone(), 1);
        }
    }

    // port: MakeDeclaredNamesUnique.ContextualRenamer#incrementNameCount
    fn increment_name_count(&self, name: &JsString) -> i32 {
        // Multiset#add(name, 1) returns the count before the addition.
        let mut name_usage = self.name_usage.borrow_mut();
        if let Some(count) = name_usage.get_mut(name) {
            let old_count = *count;
            *count = old_count + 1;
            old_count
        } else {
            name_usage.insert(name.clone(), 1);
            0
        }
    }

    // Rust-only: Java's `this` as a shared renamer.
    fn this(&self) -> RenamerRef {
        self.this
            .upgrade()
            .expect("a renamer is alive while it is used")
    }
}

impl Renamer for ContextualRenamer {
    /// Adds a name to the map of names declared in this scope.
    // port: MakeDeclaredNamesUnique.ContextualRenamer#addDeclaredName
    fn add_declared_name(&mut self, name: &JsString, hoisted: bool) {
        if hoisted && let Some(hoist_renamer) = &self.hoist_renamer {
            hoist_renamer.borrow_mut().add_declared_name(name, true);
        } else if *name != MakeDeclaredNamesUnique::ARGUMENTS {
            if self.global {
                self.reserve_name(name);
            } else {
                // It hasn't been declared locally yet, so increment the count.
                if !self.declarations.contains_key(name) {
                    let mut id = self.increment_name_count(name);
                    let mut new_name = None;
                    if id != 0 {
                        // this name is exists at another source location, create another
                        // The stack of renamers traverse all scopes and track all declared
                        // names and their counts. This means, they could generate conflicting
                        // names if it does not see the entire program (e.g. when used via
                        // library level checks). Currently, the renamer stack is only used by
                        // Normalize and ScopedAliases pass.
                        // 1. When used in normalize, renamer stack see the whole program and
                        // tracks the name counts. Hence, when generating a unique name, it's
                        // guaranteed to generate names unique across the entire program.
                        // 2. When used in ScopedAliases, the renamer stack sees only the current
                        // library sources. But, in this use case, is only renames locals within
                        // a function body. Hence it does not generate conflicting declarations.
                        // We could stop tracking the counts and switch the renamer to use the
                        // file hashcode based UniqueIdSupplier, but that requires updating
                        // several unit tests that run normalize.
                        let mut unique_name = Self::get_unique_name(name, id);
                        while self
                            .name_usage
                            .borrow()
                            .get(&unique_name)
                            .is_some_and(|count| *count > 0)
                        {
                            // if the newName also exists at another location, create another
                            id = self.increment_name_count(&unique_name);
                            unique_name = Self::get_unique_name(name, id);
                        }
                        self.reserve_name(&unique_name); // reserve this new name so that it's never reused
                        new_name = Some(unique_name);
                    }
                    if new_name.is_some() {
                        self.own_replacement_mask |= 1u64 << (name.hash_code() & 63);
                    }
                    self.declarations.insert(name.clone(), new_name);
                }
            }
        }
    }

    // port: MakeDeclaredNamesUnique.ContextualRenamer#getReplacementName
    fn get_replacement_name(&self, old_name: &JsString) -> Option<JsString> {
        self.declarations.get(old_name).cloned().flatten()
    }

    // port: MakeDeclaredNamesUnique.ContextualRenamer#stripConstIfReplaced
    fn strip_const_if_replaced(&self) -> bool {
        false
    }

    /// Create a ContextualRenamer
    // port: MakeDeclaredNamesUnique.ContextualRenamer#createForChildScope
    fn create_for_child_scope(
        &self,
        ast: &Ast,
        scope_root: NodeId,
        hoisting_target_scope: bool,
    ) -> RenamerRef {
        ContextualRenamer::new_child(
            ast,
            scope_root,
            self.name_usage.clone(),
            hoisting_target_scope,
            self,
        )
    }

    // port: MakeDeclaredNamesUnique.ContextualRenamer#getHoistRenamer
    fn get_hoist_renamer(&self) -> RenamerRef {
        match &self.hoist_renamer {
            Some(hoist_renamer) => hoist_renamer.clone(),
            None => self.this(),
        }
    }

    fn is_contextual_renamer(&self) -> bool {
        true
    }

    fn replacement_mask(&self) -> u64 {
        self.own_replacement_mask
    }

    fn is_global_contextual_renamer(&self) -> bool {
        self.global
    }

    fn rename_plain_extern_stub_param(&mut self, name: &JsString) -> Option<Option<JsString>> {
        if !self.global {
            return None;
        }
        let mut id = self.increment_name_count(name);
        if id == 0 {
            return Some(None);
        }
        let mut unique_name = Self::get_unique_name(name, id);
        while self
            .name_usage
            .borrow()
            .get(&unique_name)
            .is_some_and(|count| *count > 0)
        {
            id = self.increment_name_count(&unique_name);
            unique_name = Self::get_unique_name(name, id);
        }
        self.reserve_name(&unique_name);
        Some(Some(unique_name))
    }
}

/// Rename every declared name to be unique. Typically, this would be used when injecting code to
/// ensure that names do not conflict with existing names.
///
/// Used by the FunctionInjector
pub struct InlineRenamer {
    declarations: IndexMap<JsString, JsString>,
    own_replacement_mask: u64,
    unique_id_supplier: UniqueIdSupplierFn,
    id_prefix: String,
    remove_constness: bool,
    convention: Arc<dyn CodingConvention>,

    // None is Java's `hoistRenamer == this`.
    hoist_renamer: Option<RenamerRef>,

    // Rust-only: Java's `this` as a shared renamer.
    this: Weak<RefCell<dyn Renamer>>,
}

impl InlineRenamer {
    // port: MakeDeclaredNamesUnique.InlineRenamer#InlineRenamer
    #[allow(clippy::new_ret_no_self)]
    pub fn new(
        convention: Arc<dyn CodingConvention>,
        unique_id_supplier: UniqueIdSupplierFn,
        id_prefix: impl Into<String>,
        remove_constness: bool,
        hoisting_target_scope: bool,
        parent: Option<&dyn Renamer>,
    ) -> RenamerRef {
        let id_prefix = id_prefix.into();
        // To ensure that the id does not conflict with the id from the
        // ContextualRenamer some prefix is needed.
        check_argument!(!id_prefix.is_empty());

        let hoist_renamer = if hoisting_target_scope {
            None
        } else {
            Some(check_not_null!(parent).get_hoist_renamer())
        };

        let renamer: Rc<RefCell<InlineRenamer>> =
            Rc::new_cyclic(|this: &Weak<RefCell<InlineRenamer>>| {
                let this: Weak<RefCell<dyn Renamer>> = this.clone();
                RefCell::new(Self {
                    declarations: IndexMap::<_, _>::default(),
                    own_replacement_mask: 0,
                    unique_id_supplier,
                    id_prefix,
                    remove_constness,
                    convention,
                    hoist_renamer,
                    this,
                })
            });
        renamer
    }

    // port: MakeDeclaredNamesUnique.InlineRenamer#getUniqueName
    fn get_unique_name(&self, name: &JsString) -> JsString {
        if name.is_empty() {
            return name.clone();
        }

        let separator: JsString = ContextualRenamer::UNIQUE_ID_SEPARATOR.into();
        let mut name = name.clone();
        if name.index_of(&separator) >= 0 {
            name = name.substring(0, name.last_index_of(&separator) as usize);
        }

        if self.convention.is_exported_name(&name) {
            // The google internal coding convention includes a naming convention
            // to export names starting with "_".  Simply strip "_" those to avoid
            // exporting names.
            name = JsString::from("JSCompiler_").concat(&name);
        }

        // By using the same separator the id will be stripped if it isn't
        // needed when variable renaming is turned off.
        name.concat(&separator)
            .concat(&JsString::from(self.id_prefix.as_str()))
            .concat(&JsString::from((self.unique_id_supplier)()))
    }

    // Rust-only: Java's `this` as a shared renamer.
    fn this(&self) -> RenamerRef {
        self.this
            .upgrade()
            .expect("a renamer is alive while it is used")
    }
}

impl Renamer for InlineRenamer {
    // port: MakeDeclaredNamesUnique.InlineRenamer#addDeclaredName
    fn add_declared_name(&mut self, name: &JsString, hoisted: bool) {
        check_state!(*name != MakeDeclaredNamesUnique::ARGUMENTS);
        if hoisted && let Some(hoist_renamer) = &self.hoist_renamer {
            hoist_renamer.borrow_mut().add_declared_name(name, hoisted);
        } else if !self.declarations.contains_key(name) {
            let unique_name = self.get_unique_name(name);
            self.own_replacement_mask |= 1u64 << (name.hash_code() & 63);
            self.declarations.insert(name.clone(), unique_name);
        }
    }

    // port: MakeDeclaredNamesUnique.InlineRenamer#getReplacementName
    fn get_replacement_name(&self, old_name: &JsString) -> Option<JsString> {
        self.declarations.get(old_name).cloned()
    }

    // port: MakeDeclaredNamesUnique.InlineRenamer#createForChildScope
    fn create_for_child_scope(
        &self,
        _ast: &Ast,
        _scope_root: NodeId,
        hoisting_target_scope: bool,
    ) -> RenamerRef {
        InlineRenamer::new(
            self.convention.clone(),
            self.unique_id_supplier.clone(),
            self.id_prefix.clone(),
            self.remove_constness,
            hoisting_target_scope,
            Some(self),
        )
    }

    // port: MakeDeclaredNamesUnique.InlineRenamer#stripConstIfReplaced
    fn strip_const_if_replaced(&self) -> bool {
        self.remove_constness
    }

    // port: MakeDeclaredNamesUnique.InlineRenamer#getHoistRenamer
    fn get_hoist_renamer(&self) -> RenamerRef {
        match &self.hoist_renamer {
            Some(hoist_renamer) => hoist_renamer.clone(),
            None => self.this(),
        }
    }

    fn replacement_mask(&self) -> u64 {
        self.own_replacement_mask
    }
}

/// Only rename things that match specific names. Wraps another renamer.
pub struct TargettedRenamer {
    delegate: RenamerRef,
    targets: Rc<IndexSet<JsString>>,
}

impl TargettedRenamer {
    // port: MakeDeclaredNamesUnique.TargettedRenamer#TargettedRenamer
    #[allow(clippy::new_ret_no_self)]
    pub fn new(delegate: RenamerRef, targets: Rc<IndexSet<JsString>>) -> RenamerRef {
        Rc::new(RefCell::new(Self { delegate, targets }))
    }
}

impl Renamer for TargettedRenamer {
    // port: MakeDeclaredNamesUnique.TargettedRenamer#addDeclaredName
    fn add_declared_name(&mut self, name: &JsString, hoisted: bool) {
        if self.targets.contains(name) {
            self.delegate.borrow_mut().add_declared_name(name, hoisted);
        }
    }

    // port: MakeDeclaredNamesUnique.TargettedRenamer#getReplacementName
    fn get_replacement_name(&self, old_name: &JsString) -> Option<JsString> {
        if self.targets.contains(old_name) {
            self.delegate.borrow().get_replacement_name(old_name)
        } else {
            None
        }
    }

    // port: MakeDeclaredNamesUnique.TargettedRenamer#stripConstIfReplaced
    fn strip_const_if_replaced(&self) -> bool {
        self.delegate.borrow().strip_const_if_replaced()
    }

    // port: MakeDeclaredNamesUnique.TargettedRenamer#createForChildScope
    fn create_for_child_scope(
        &self,
        ast: &Ast,
        scope_root: NodeId,
        hoisting_target_scope: bool,
    ) -> RenamerRef {
        let delegate =
            self.delegate
                .borrow()
                .create_for_child_scope(ast, scope_root, hoisting_target_scope);
        TargettedRenamer::new(delegate, self.targets.clone())
    }

    // port: MakeDeclaredNamesUnique.TargettedRenamer#getHoistRenamer
    fn get_hoist_renamer(&self) -> RenamerRef {
        self.delegate.borrow().get_hoist_renamer()
    }

    fn replacement_mask(&self) -> u64 {
        self.delegate.borrow().replacement_mask()
    }
}

/// Rust-only (performance divergence): parallel per-script/top-level-statement/split-IIFE driver
/// for [`ContextualRenameInverter`] on `&Ast` workers without arena `SyntacticScope`s.
enum InvertWorkUnit {
    /// Whole top-level script processed as a single coarse worker unit (used when there are many
    /// scripts so we avoid per-chunk main-thread overhead and IIFE header splitting).
    WholeScript {
        script_idx: usize,
        container: NodeId,
    },
    /// A slice of `count` sibling top-level statements inside `script` (or directly under `js`),
    /// starting at `first`.
    StmtRange {
        script_idx: usize,
        first: NodeId,
        count: usize,
    },
    /// A slice of `count` sibling statements inside a split top-level giant IIFE's body.
    IifeBodyChunk {
        script_idx: usize,
        iife_idx: usize,
        first: NodeId,
        count: usize,
    },
}

const INVERT_STMT_CHUNK: usize = 128;
const INVERT_IIFE_MIN_STMTS: usize = 64;
const INVERT_IIFE_BODY_CHUNK: usize = 128;

#[derive(Clone, Hash, PartialEq, Eq)]
enum IifeShadow {
    IifeVar(u32),
    FinalName(JsString),
}

struct IifeVarDecl {
    scope_depth: i32,
    current_name: JsString,
    preferred_name: Option<JsString>,
    header_ref_nodes: Vec<NodeId>,
}

struct IifeInvertHeader {
    /// `0..fn_var_count` are `fn_scope` (depth 1); `fn_var_count..` are `body_scope` (depth 2).
    vars: Vec<IifeVarDecl>,
    fn_var_count: usize,
    name_to_var: LookupMap<JsString, u32>,
    header_fn_refs: Vec<IifeShadow>,
    last_unit_idx: usize,
}

struct FlatRenames {
    nodes: Vec<NodeId>,
    /// `(node_count, new_name)` slices into `nodes` in exact order.
    runs: Vec<(u32, JsString)>,
}

impl FlatRenames {
    fn new() -> Self {
        Self {
            nodes: Vec::new(),
            runs: Vec::new(),
        }
    }

    #[inline]
    fn push(&mut self, nodes: &[NodeId], new_name: JsString) {
        self.nodes.extend_from_slice(nodes);
        self.runs.push((nodes.len() as u32, new_name));
    }
}

struct IifeChunkOutput {
    iife_idx: usize,
    pending_renames: FlatRenames,
    changed_scopes: Vec<NodeId>,
    /// Per lazily-created renamable IIFE proxy var: `(iife_var_idx, ref_nodes, shadows)`.
    var_contribs: Vec<(u32, Vec<NodeId>, Vec<IifeShadow>)>,
    body_refs: Vec<IifeShadow>,
    fn_refs: Vec<IifeShadow>,
}

enum InvertUnitResult {
    Renames {
        renames: FlatRenames,
        changed_scopes: Vec<NodeId>,
    },
    IifeChunk(IifeChunkOutput),
}

fn invert_unit_weight(ast: &Ast, unit: &InvertWorkUnit) -> usize {
    match *unit {
        InvertWorkUnit::WholeScript { container, .. } => container.get_length(ast).max(64) as usize,
        InvertWorkUnit::StmtRange { first, count, .. }
        | InvertWorkUnit::IifeBodyChunk { first, count, .. } => {
            let mut sum = 0usize;
            let mut cur = Some(first);
            let mut rem = count;
            while rem > 0
                && let Some(n) = cur
            {
                sum += (n.get_length(ast).max(64)) as usize;
                cur = n.get_next(ast);
                rem -= 1;
            }
            sum
        }
    }
}

fn invert_unit_script_idx(unit: &InvertWorkUnit) -> usize {
    match *unit {
        InvertWorkUnit::WholeScript { script_idx, .. }
        | InvertWorkUnit::StmtRange { script_idx, .. }
        | InvertWorkUnit::IifeBodyChunk { script_idx, .. } => script_idx,
    }
}

fn invert_callee_iife_fn(ast: &Ast, callee: NodeId) -> Option<NodeId> {
    if callee.is_function(ast) {
        Some(callee)
    } else if callee.is_get_prop(ast) {
        let prop = callee.get_string_ref(ast);
        if prop == "call" || prop == "apply" {
            callee.get_first_child(ast).filter(|r| r.is_function(ast))
        } else {
            None
        }
    } else {
        None
    }
}

/// Checks if `fn_node` is a top-level IIFE function expression with plain `NAME` parameters and a
/// `BLOCK` body with more than `INVERT_IIFE_MIN_STMTS` statements.
fn is_splittable_invert_iife_fn(ast: &Ast, fn_node: NodeId) -> Option<NodeId> {
    if !fn_node.is_function(ast) || !NodeUtil::is_function_expression(ast, fn_node) {
        return None;
    }
    let fn_name = fn_node.get_first_child(ast)?;
    let params = fn_name.get_next(ast)?;
    let body = params.get_next(ast)?;
    if !params.is_param_list(ast) || !body.is_block(ast) {
        return None;
    }
    let mut p = params.get_first_child(ast);
    while let Some(param) = p {
        if !param.is_name(ast) || param.has_children(ast) {
            return None;
        }
        p = param.get_next(ast);
    }
    let mut count = 0usize;
    let mut c = body.get_first_child(ast);
    while let Some(st) = c {
        count += 1;
        if count > INVERT_IIFE_MIN_STMTS {
            return Some(body);
        }
        c = st.get_next(ast);
    }
    None
}

fn unwrap_invert_iife_stmt(ast: &Ast, stmt: NodeId) -> Option<(NodeId, Option<NodeId>)> {
    let expr = match stmt.get_token(ast) {
        Token::EXPR_RESULT => stmt.get_first_child(ast)?,
        Token::VAR => {
            if !stmt.has_one_child(ast) {
                return None;
            }
            let name = stmt.get_first_child(ast)?;
            if !name.is_name(ast) {
                return None;
            }
            name.get_first_child(ast)?
        }
        _ => return None,
    };
    let mut cur = expr;
    let mut assign_lhs = None;
    for _ in 0..3 {
        match cur.get_token(ast) {
            Token::NOT | Token::VOID | Token::POS | Token::NEG | Token::BITNOT => {
                cur = cur.get_first_child(ast)?;
            }
            Token::ASSIGN => {
                if assign_lhs.is_some() {
                    return None;
                }
                assign_lhs = cur.get_first_child(ast);
                cur = cur.get_last_child(ast)?;
            }
            Token::CALL => {
                let callee = cur.get_first_child(ast)?;
                let has_large = invert_callee_iife_fn(ast, callee)
                    .and_then(|f| is_splittable_invert_iife_fn(ast, f))
                    .is_some()
                    || {
                        let mut arg = callee.get_next(ast);
                        let mut found = false;
                        while let Some(a) = arg {
                            if is_splittable_invert_iife_fn(ast, a).is_some() {
                                found = true;
                                break;
                            }
                            arg = a.get_next(ast);
                        }
                        found
                    };
                return has_large.then_some((cur, assign_lhs));
            }
            _ => return None,
        }
    }
    None
}

fn build_iife_invert_header(
    ast: &Ast,
    fn_node: NodeId,
    body: NodeId,
) -> Result<IifeInvertHeader, ()> {
    let fn_name_node = fn_node.get_first_child(ast).unwrap();
    let args = fn_name_node.get_next(ast).unwrap();

    let mut vars: Vec<IifeVarDecl> = Vec::new();
    let mut fn_seen: LookupSet<JsString> = LookupSet::default();
    let mut param_names: LookupSet<JsString> = LookupSet::default();
    let mut name_to_var: LookupMap<JsString, u32> = LookupMap::default();
    let mut fn_name_to_idx: LookupMap<JsString, u32> = LookupMap::default();

    let make_preferred = |name: &JsString| -> Option<JsString> {
        let idx = ContextualRenameInverter::index_of_separator(name);
        (idx > 0).then(|| name.substring(0, idx as usize))
    };

    // 1. Function scope declarations: params then optional function expression name.
    let mut p = args.get_first_child(ast);
    while let Some(param) = p {
        let name = param.get_string_ref(ast);
        if *name != MakeDeclaredNamesUnique::ARGUMENTS && !fn_seen.contains(name) {
            let owned = name.clone();
            let id = vars.len() as u32;
            fn_seen.insert(owned.clone());
            param_names.insert(owned.clone());
            fn_name_to_idx.insert(owned.clone(), id);
            name_to_var.insert(owned.clone(), id);
            let preferred_name = make_preferred(&owned);
            vars.push(IifeVarDecl {
                scope_depth: 1,
                current_name: owned,
                preferred_name,
                header_ref_nodes: Vec::new(),
            });
        }
        p = param.get_next(ast);
    }
    if !fn_name_node.get_string_ref(ast).is_empty()
        && NodeUtil::is_function_expression(ast, fn_node)
    {
        let name = fn_name_node.get_string_ref(ast);
        if *name != MakeDeclaredNamesUnique::ARGUMENTS && !fn_seen.contains(name) {
            let owned = name.clone();
            let id = vars.len() as u32;
            fn_seen.insert(owned.clone());
            fn_name_to_idx.insert(owned.clone(), id);
            name_to_var.insert(owned.clone(), id);
            let preferred_name = make_preferred(&owned);
            vars.push(IifeVarDecl {
                scope_depth: 1,
                current_name: owned,
                preferred_name,
                header_ref_nodes: Vec::new(),
            });
        }
    }
    let fn_var_count = vars.len();

    // Record references for fn_name (non-decl function expression) and plain params in exact order.
    let mut header_fn_refs: Vec<IifeShadow> = Vec::new();
    let mut header_fn_seen: LookupSet<IifeShadow> = LookupSet::default();
    let mut record_fn_ref = |node: NodeId| {
        if NodeUtil::is_reference_name(ast, node) || node.is_import_star(ast) {
            let name = node.get_string_ref(ast);
            let shadow = if let Some(&idx) = fn_name_to_idx.get(name) {
                if vars[idx as usize].preferred_name.is_some() {
                    vars[idx as usize].header_ref_nodes.push(node);
                }
                IifeShadow::IifeVar(idx)
            } else {
                IifeShadow::FinalName(name.clone())
            };
            if header_fn_seen.insert(shadow.clone()) {
                header_fn_refs.push(shadow);
            }
        }
    };
    record_fn_ref(fn_name_node);
    let mut p = args.get_first_child(ast);
    while let Some(param) = p {
        record_fn_ref(param);
        p = param.get_next(ast);
    }

    // 2. Body block scope declarations (`hoist = true, block = true`).
    let mut body_seen: LookupSet<JsString> = LookupSet::default();
    scan_vars_local(ast, body, body, true, true, &mut |lhs| {
        let name = lhs.get_string_ref(ast);
        if body_seen.contains(name)
            || param_names.contains(name)
            || *name == MakeDeclaredNamesUnique::ARGUMENTS
        {
            return;
        }
        let owned = name.clone();
        let id = vars.len() as u32;
        body_seen.insert(owned.clone());
        name_to_var.insert(owned.clone(), id);
        let preferred_name = make_preferred(&owned);
        vars.push(IifeVarDecl {
            scope_depth: 2,
            current_name: owned,
            preferred_name,
            header_ref_nodes: Vec::new(),
        });
    })?;

    Ok(IifeInvertHeader {
        vars,
        fn_var_count,
        name_to_var,
        header_fn_refs,
        last_unit_idx: 0,
    })
}

fn finalize_iife_renames(
    header: &IifeInvertHeader,
    chunks: &[&IifeChunkOutput],
    out: &mut Vec<(Vec<NodeId>, JsString)>,
) {
    let total_vars = header.vars.len();
    let fn_count = header.fn_var_count;
    let mut live_names: Vec<JsString> =
        header.vars.iter().map(|v| v.current_name.clone()).collect();
    let mut ref_nodes: Vec<Vec<NodeId>> = header
        .vars
        .iter()
        .map(|v| v.header_ref_nodes.clone())
        .collect();
    let mut shadow_iife_vars: Vec<Vec<u32>> = vec![Vec::new(); total_vars];
    let mut shadow_final_names: Vec<LookupSet<JsString>> =
        (0..total_vars).map(|_| LookupSet::default()).collect();

    let mut in_body_refs: Vec<bool> = vec![false; total_vars];
    let mut in_fn_refs: Vec<bool> = vec![false; total_vars];
    let mut all_body_refs_names: LookupSet<JsString> = LookupSet::default();
    let mut all_fn_refs_names: LookupSet<JsString> = LookupSet::default();

    for s in &header.header_fn_refs {
        match s {
            IifeShadow::IifeVar(idx) => in_fn_refs[*idx as usize] = true,
            IifeShadow::FinalName(name) => {
                all_fn_refs_names.insert(name.clone());
            }
        }
    }

    for chunk in chunks {
        for (idx, nodes, shadows) in &chunk.var_contribs {
            let idx = *idx as usize;
            ref_nodes[idx].extend_from_slice(nodes);
            for s in shadows {
                match s {
                    IifeShadow::IifeVar(other) => {
                        if *other as usize != idx {
                            shadow_iife_vars[idx].push(*other);
                        }
                    }
                    IifeShadow::FinalName(name) => {
                        shadow_final_names[idx].insert(name.clone());
                    }
                }
            }
        }
        for s in &chunk.body_refs {
            match s {
                IifeShadow::IifeVar(idx) => in_body_refs[*idx as usize] = true,
                IifeShadow::FinalName(name) => {
                    all_body_refs_names.insert(name.clone());
                }
            }
        }
        for s in &chunk.fn_refs {
            match s {
                IifeShadow::IifeVar(idx) => in_fn_refs[*idx as usize] = true,
                IifeShadow::FinalName(name) => {
                    all_fn_refs_names.insert(name.clone());
                }
            }
        }
    }

    // O(V) live-name multisets for scope-level conflict checks instead of O(V^2) per-var copies.
    let mut body_decls_live: LookupMap<JsString, u32> =
        LookupMap::with_capacity(total_vars - fn_count);
    let mut fn_decls_live: LookupMap<JsString, u32> = LookupMap::with_capacity(fn_count);
    let mut body_refs_live: LookupMap<JsString, u32> = LookupMap::default();
    let mut fn_refs_live: LookupMap<JsString, u32> = LookupMap::default();

    for (idx, name) in live_names.iter().enumerate() {
        if idx >= fn_count {
            *body_decls_live.entry(name.clone()).or_insert(0) += 1;
        } else {
            *fn_decls_live.entry(name.clone()).or_insert(0) += 1;
        }
        if in_body_refs[idx] {
            *body_refs_live.entry(name.clone()).or_insert(0) += 1;
        }
        if in_fn_refs[idx] {
            *fn_refs_live.entry(name.clone()).or_insert(0) += 1;
        }
    }

    let dec = |m: &mut LookupMap<JsString, u32>, k: &JsString| {
        if let Some(c) = m.get_mut(k) {
            *c -= 1;
        }
    };
    let inc = |m: &mut LookupMap<JsString, u32>, k: &JsString| {
        if let Some(c) = m.get_mut(k) {
            *c += 1;
        } else {
            m.insert(k.clone(), 1);
        }
    };

    // Invert `body_scope` vars first (exact declaration order), then `fn_scope` vars.
    let mut invert_range = |range: std::ops::Range<usize>, is_body: bool| {
        for idx in range {
            let Some(preferred) = &header.vars[idx].preferred_name else {
                continue;
            };
            let cur_name = &live_names[idx];
            // Temporarily exclude `idx` itself from live-name multisets to satisfy `other != idx`.
            if is_body {
                dec(&mut body_decls_live, cur_name);
            } else {
                dec(&mut fn_decls_live, cur_name);
            }
            if in_body_refs[idx] {
                dec(&mut body_refs_live, cur_name);
            }
            if in_fn_refs[idx] {
                dec(&mut fn_refs_live, cur_name);
            }

            let inner_vars = &shadow_iife_vars[idx];
            let inner_set: Option<LookupSet<&JsString>> = if inner_vars.len() > 12 {
                let mut s = LookupSet::with_capacity(inner_vars.len());
                for &other in inner_vars {
                    s.insert(&live_names[other as usize]);
                }
                Some(s)
            } else {
                None
            };
            let is_disallowed = |cand: &JsString| -> bool {
                if *cand == MakeDeclaredNamesUnique::ARGUMENTS {
                    return true;
                }
                if shadow_final_names[idx].contains(cand) {
                    return true;
                }
                if let Some(ref s) = inner_set {
                    if s.contains(cand) {
                        return true;
                    }
                } else if inner_vars.iter().any(|&o| &live_names[o as usize] == cand) {
                    return true;
                }
                if is_body {
                    if all_body_refs_names.contains(cand)
                        || body_refs_live.get(cand).copied().unwrap_or(0) > 0
                    {
                        return true;
                    }
                    if in_body_refs[idx] && body_decls_live.get(cand).copied().unwrap_or(0) > 0 {
                        return true;
                    }
                } else {
                    if all_fn_refs_names.contains(cand)
                        || fn_refs_live.get(cand).copied().unwrap_or(0) > 0
                    {
                        return true;
                    }
                    if in_fn_refs[idx] && fn_decls_live.get(cand).copied().unwrap_or(0) > 0 {
                        return true;
                    }
                    if in_body_refs[idx] && body_decls_live.get(cand).copied().unwrap_or(0) > 0 {
                        return true;
                    }
                }
                false
            };

            let mut new_name = preferred.clone();
            if is_disallowed(&new_name) {
                let base_name = preferred.concat(&ContextualRenamer::UNIQUE_ID_SEPARATOR.into());
                let mut i: i32 = 0;
                loop {
                    new_name = base_name.concat(&JsString::from(i.to_string()));
                    i += 1;
                    if !is_disallowed(&new_name) {
                        break;
                    }
                }
            }
            drop(inner_set);

            if new_name != header.vars[idx].current_name {
                let nodes = std::mem::take(&mut ref_nodes[idx]);
                out.push((nodes, new_name.clone()));
                live_names[idx] = new_name;
            }

            let updated = &live_names[idx];
            if is_body {
                inc(&mut body_decls_live, updated);
            } else {
                inc(&mut fn_decls_live, updated);
            }
            if in_body_refs[idx] {
                inc(&mut body_refs_live, updated);
            }
            if in_fn_refs[idx] {
                inc(&mut fn_refs_live, updated);
            }
        }
    };
    invert_range(fn_count..total_vars, true);
    invert_range(0..fn_count, false);
}

impl ContextualRenameInverter {
    fn process_parallel(
        &mut self,
        compiler: &mut AbstractCompiler,
        js: NodeId,
        verify: bool,
        fast: bool,
    ) {
        let ast: &Ast = &compiler.ast;
        // Partition `js` into scripts (if `js` is ROOT containing SCRIPTs) or a single root.
        let mut scripts: Vec<NodeId> = Vec::new();
        let mut units: Vec<InvertWorkUnit> = Vec::new();
        let mut iife_headers: Vec<Arc<IifeInvertHeader>> = Vec::new();
        let mut fallback_script: Vec<bool> = Vec::new();
        let total_chars = root_source_chars(ast, js);
        if js.is_root(ast) {
            let mut child = js.get_first_child(ast);
            while let Some(c) = child {
                scripts.push(c);
                fallback_script.push(false);
                child = c.get_next(ast);
            }
            let many_scripts = scripts.len() >= 32;
            for (script_idx, &c) in scripts.iter().enumerate() {
                if c.is_script(ast) {
                    let script_chars = c.get_length(ast).max(0) as usize;
                    let is_dominant =
                        !many_scripts || script_chars.saturating_mul(8) >= total_chars;
                    if fast && !is_dominant {
                        units.push(InvertWorkUnit::WholeScript {
                            script_idx,
                            container: c,
                        });
                    } else if !push_invert_stmt_chunks(
                        ast,
                        script_idx,
                        c,
                        fast,
                        &mut iife_headers,
                        &mut units,
                    ) {
                        fallback_script[script_idx] = true;
                    }
                } else {
                    units.push(InvertWorkUnit::StmtRange {
                        script_idx,
                        first: c,
                        count: 1,
                    });
                }
            }
        } else {
            scripts.push(js);
            fallback_script.push(false);
            if !push_invert_stmt_chunks(ast, 0, js, fast, &mut iife_headers, &mut units) {
                fallback_script[0] = true;
            }
        }

        if units.is_empty() && fallback_script.iter().all(|&f| !f) {
            if verify {
                NodeTraversal::traverse(compiler, js, self);
            }
            return;
        }

        let threads = if verify {
            parallel_thread_count(units.len(), 1, 8).max(1)
        } else {
            parallel_thread_count_for_chars(units.len(), 2, total_chars, 400_000, 8)
        };
        // LPT ordering: schedule heaviest units first so large scripts start immediately while
        // preserving exact `0..units.len()` apply order.
        let mut order: Vec<usize> = (0..units.len()).collect();
        if threads >= 2 && order.len() > 1 {
            let weights: Vec<usize> = units.iter().map(|u| invert_unit_weight(ast, u)).collect();
            order.sort_unstable_by(|&a, &b| weights[b].cmp(&weights[a]));
        }
        let iife_headers_ref = &iife_headers;
        let fallback_ref = &fallback_script;
        let units_ref = &units;
        let worker_batches = run_scoped_indexed("invert-rename", threads, &order, |_, &idx| {
            let unit = &units_ref[idx];
            let script_idx = invert_unit_script_idx(unit);
            if fallback_ref[script_idx] {
                return None;
            }
            match *unit {
                InvertWorkUnit::WholeScript { container, .. } => {
                    let mut inverter = LocalInverter::new(fast);
                    inverter.current_change_scope = Some(container);
                    let mut cur = container.get_first_child(ast);
                    while let Some(stmt) = cur {
                        if inverter.traverse_global_subtree(ast, stmt).is_err() {
                            return Some((idx, script_idx, None));
                        }
                        cur = stmt.get_next(ast);
                    }
                    Some((
                        idx,
                        script_idx,
                        Some(InvertUnitResult::Renames {
                            renames: inverter.pending_renames,
                            changed_scopes: inverter.changed_scopes,
                        }),
                    ))
                }
                InvertWorkUnit::StmtRange { first, count, .. } => {
                    let mut inverter = LocalInverter::new(fast);
                    inverter.current_change_scope =
                        crate::change_tracker::ChangeTracker::get_enclosing_change_scope_root(
                            ast,
                            first.get_parent(ast),
                        );
                    let mut cur = Some(first);
                    let mut rem = count;
                    while rem > 0
                        && let Some(stmt) = cur
                    {
                        if inverter.traverse_global_subtree(ast, stmt).is_err() {
                            return Some((idx, script_idx, None));
                        }
                        cur = stmt.get_next(ast);
                        rem -= 1;
                    }
                    Some((
                        idx,
                        script_idx,
                        Some(InvertUnitResult::Renames {
                            renames: inverter.pending_renames,
                            changed_scopes: inverter.changed_scopes,
                        }),
                    ))
                }
                InvertWorkUnit::IifeBodyChunk {
                    iife_idx,
                    first,
                    count,
                    ..
                } => {
                    let header = &iife_headers_ref[iife_idx];
                    let mut inverter = LocalInverter::new(fast);
                    match inverter
                        .traverse_iife_body_chunk(ast, iife_idx, header, first, count, verify)
                    {
                        Ok(out) => Some((idx, script_idx, Some(InvertUnitResult::IifeChunk(out)))),
                        Err(()) => Some((idx, script_idx, None)),
                    }
                }
            }
        });

        let mut per_unit: Vec<Option<InvertUnitResult>> = (0..units.len()).map(|_| None).collect();
        for batch in worker_batches {
            for (_, (unit_idx, script_idx, res)) in batch {
                match res {
                    Some(out) => per_unit[unit_idx] = Some(out),
                    None => fallback_script[script_idx] = true,
                }
            }
        }

        if verify {
            let mut expected: Vec<(Vec<NodeId>, JsString)> = Vec::new();
            let all_parallel = fallback_script.iter().all(|&f| !f);
            if all_parallel {
                let mut iife_collected: LookupMap<usize, Vec<&IifeChunkOutput>> =
                    LookupMap::default();
                let mut actual_cs: LookupSet<NodeId> = LookupSet::default();
                for (u_idx, item) in per_unit.iter().enumerate() {
                    let Some(res) = item else {
                        continue;
                    };
                    match res {
                        InvertUnitResult::Renames {
                            renames,
                            changed_scopes,
                        } => {
                            let mut pos = 0usize;
                            for (count, name) in &renames.runs {
                                let end = pos + *count as usize;
                                expected.push((renames.nodes[pos..end].to_vec(), name.clone()));
                                pos = end;
                            }
                            for &cs in changed_scopes {
                                actual_cs.insert(cs);
                            }
                        }
                        InvertUnitResult::IifeChunk(chunk) => {
                            let mut pos = 0usize;
                            for (count, name) in &chunk.pending_renames.runs {
                                let end = pos + *count as usize;
                                expected.push((
                                    chunk.pending_renames.nodes[pos..end].to_vec(),
                                    name.clone(),
                                ));
                                pos = end;
                            }
                            for &cs in &chunk.changed_scopes {
                                actual_cs.insert(cs);
                            }
                            let iife_idx = chunk.iife_idx;
                            iife_collected.entry(iife_idx).or_default().push(chunk);
                            if iife_headers[iife_idx].last_unit_idx == u_idx {
                                let chunks = iife_collected.remove(&iife_idx).unwrap_or_default();
                                let mut iife_out = Vec::new();
                                finalize_iife_renames(
                                    &iife_headers[iife_idx],
                                    &chunks,
                                    &mut iife_out,
                                );
                                for cs in collect_changed_scopes_for_renames(ast, &iife_out) {
                                    actual_cs.insert(cs);
                                }
                                expected.extend(iife_out);
                            }
                        }
                    }
                }
                let expected_cs_vec = collect_changed_scopes_for_renames(ast, &expected);
                assert_eq!(
                    actual_cs.len(),
                    expected_cs_vec.len(),
                    "CLOSURE_RS_INVERT_RENAME_FAST=verify: changed_scopes count mismatch"
                );
                for cs in &expected_cs_vec {
                    assert!(
                        actual_cs.contains(cs),
                        "CLOSURE_RS_INVERT_RENAME_FAST=verify: missing changed scope {cs:?}"
                    );
                }
            }
            self.verify_log = Some(Vec::new());
            NodeTraversal::traverse(compiler, js, self);
            let actual = self.verify_log.take().unwrap_or_default();
            if all_parallel {
                assert_eq!(
                    expected.len(),
                    actual.len(),
                    "CLOSURE_RS_INVERT_RENAME_FAST=verify: rename count mismatch (parallel={}, serial={})",
                    expected.len(),
                    actual.len()
                );
                for (i, ((p_nodes, p_name), (s_nodes, s_name))) in
                    expected.iter().zip(actual.iter()).enumerate()
                {
                    assert!(
                        p_nodes == s_nodes && p_name == s_name,
                        "CLOSURE_RS_INVERT_RENAME_FAST=verify: rename #{i} mismatch: parallel=({p_nodes:?}, {p_name}) vs serial=({s_nodes:?}, {s_name})"
                    );
                }
            }
            return;
        }

        // Apply renames in exact unit/script order (flat node buffers with zero per-var Vec
        // frees on the main thread); fall back serially only for scripts with an unsupported
        // construct. Each script's change scopes are disjoint from all other scripts, and a
        // `WholeScript` unit already deduplicated its own `changed_scopes`.
        let mut unit_cursor = 0usize;
        let mut iife_renames: Vec<(Vec<NodeId>, JsString)> = Vec::new();
        let mut reported_cs: LookupSet<NodeId> = LookupSet::default();
        for (script_idx, &script_node) in scripts.iter().enumerate() {
            let start = unit_cursor;
            while unit_cursor < units.len()
                && invert_unit_script_idx(&units[unit_cursor]) == script_idx
            {
                unit_cursor += 1;
            }
            if fallback_script[script_idx] {
                NodeTraversal::traverse(compiler, script_node, self);
                continue;
            }
            let single_whole = start + 1 == unit_cursor
                && matches!(units[start], InvertWorkUnit::WholeScript { .. });
            if !single_whole {
                reported_cs.clear();
            }
            let mut iife_collected: LookupMap<usize, Vec<IifeChunkOutput>> = LookupMap::default();
            for (u_idx, item) in per_unit
                .iter_mut()
                .enumerate()
                .take(unit_cursor)
                .skip(start)
            {
                let Some(res) = item.take() else {
                    continue;
                };
                match res {
                    InvertUnitResult::Renames {
                        renames,
                        changed_scopes,
                    } => {
                        let mut pos = 0usize;
                        for (count, new_name) in renames.runs {
                            let end = pos + count as usize;
                            for &reference_node in &renames.nodes[pos..end] {
                                reference_node.set_string(compiler, new_name.clone());
                            }
                            pos = end;
                        }
                        if single_whole {
                            for cs in changed_scopes {
                                compiler.report_change_to_change_scope(cs);
                            }
                        } else {
                            for cs in changed_scopes {
                                if reported_cs.insert(cs) {
                                    compiler.report_change_to_change_scope(cs);
                                }
                            }
                        }
                    }
                    InvertUnitResult::IifeChunk(mut chunk) => {
                        let pending =
                            std::mem::replace(&mut chunk.pending_renames, FlatRenames::new());
                        let mut pos = 0usize;
                        for (count, new_name) in pending.runs {
                            let end = pos + count as usize;
                            for &reference_node in &pending.nodes[pos..end] {
                                reference_node.set_string(compiler, new_name.clone());
                            }
                            pos = end;
                        }
                        for cs in std::mem::take(&mut chunk.changed_scopes) {
                            if reported_cs.insert(cs) {
                                compiler.report_change_to_change_scope(cs);
                            }
                        }
                        let iife_idx = chunk.iife_idx;
                        iife_collected.entry(iife_idx).or_default().push(chunk);
                        if iife_headers[iife_idx].last_unit_idx == u_idx {
                            let chunks_owned = iife_collected.remove(&iife_idx).unwrap_or_default();
                            let chunk_refs: Vec<&IifeChunkOutput> = chunks_owned.iter().collect();
                            iife_renames.clear();
                            finalize_iife_renames(
                                &iife_headers[iife_idx],
                                &chunk_refs,
                                &mut iife_renames,
                            );
                            let iife_changed_scopes =
                                collect_changed_scopes_for_renames(&compiler.ast, &iife_renames);
                            for (nodes, new_name) in iife_renames.drain(..) {
                                let new_name = RhinoStringPool::add_or_get(new_name);
                                for reference_node in nodes {
                                    reference_node.set_string(compiler, new_name.clone());
                                }
                            }
                            for cs in iife_changed_scopes {
                                if reported_cs.insert(cs) {
                                    compiler.report_change_to_change_scope(cs);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn collect_changed_scopes_for_renames(
    ast: &Ast,
    renames: &[(Vec<NodeId>, JsString)],
) -> Vec<NodeId> {
    use crate::change_tracker::ChangeTracker;
    let mut seen: LookupSet<NodeId> = LookupSet::default();
    let mut out: Vec<NodeId> = Vec::new();
    for (nodes, _) in renames {
        for &reference_node in nodes {
            if let Some(cs) =
                ChangeTracker::get_enclosing_change_scope_root(ast, Some(reference_node))
                && seen.insert(cs)
            {
                out.push(cs);
            }
            let parent = reference_node.get_parent(ast).unwrap();
            if parent.is_function(ast)
                && NodeUtil::is_function_declaration(ast, parent)
                && let Some(cs) =
                    ChangeTracker::get_enclosing_change_scope_root(ast, parent.get_parent(ast))
                && seen.insert(cs)
            {
                out.push(cs);
            }
        }
    }
    out
}

fn push_invert_stmt_chunks(
    ast: &Ast,
    script_idx: usize,
    container: NodeId,
    split_iifes: bool,
    iife_headers: &mut Vec<Arc<IifeInvertHeader>>,
    units: &mut Vec<InvertWorkUnit>,
) -> bool {
    let mut run_first: Option<NodeId> = None;
    let mut run_count = 0usize;
    let flush = |first: &mut Option<NodeId>, count: &mut usize, units: &mut Vec<InvertWorkUnit>| {
        if let Some(f) = first.take() {
            units.push(InvertWorkUnit::StmtRange {
                script_idx,
                first: f,
                count: *count,
            });
            *count = 0;
        }
    };
    let mut cur = container.get_first_child(ast);
    while let Some(stmt) = cur {
        if split_iifes && let Some((call, assign_lhs)) = unwrap_invert_iife_stmt(ast, stmt) {
            flush(&mut run_first, &mut run_count, units);
            if let Some(lhs) = assign_lhs {
                units.push(InvertWorkUnit::StmtRange {
                    script_idx,
                    first: lhs,
                    count: 1,
                });
            }
            let callee = call.get_first_child(ast).unwrap();
            let push_fn = |fn_node: NodeId,
                           orig: NodeId,
                           iife_headers: &mut Vec<Arc<IifeInvertHeader>>,
                           units: &mut Vec<InvertWorkUnit>|
             -> Result<(), ()> {
                if let Some(body) = is_splittable_invert_iife_fn(ast, fn_node) {
                    let mut header = build_iife_invert_header(ast, fn_node, body)?;
                    let iife_idx = iife_headers.len();
                    let mut s = body.get_first_child(ast);
                    while let Some(chunk_first) = s {
                        let mut count = 0usize;
                        let mut c = Some(chunk_first);
                        while let Some(node) = c {
                            count += 1;
                            c = node.get_next(ast);
                            if count >= INVERT_IIFE_BODY_CHUNK {
                                break;
                            }
                        }
                        header.last_unit_idx = units.len();
                        units.push(InvertWorkUnit::IifeBodyChunk {
                            script_idx,
                            iife_idx,
                            first: chunk_first,
                            count,
                        });
                        s = c;
                    }
                    iife_headers.push(Arc::new(header));
                } else {
                    units.push(InvertWorkUnit::StmtRange {
                        script_idx,
                        first: orig,
                        count: 1,
                    });
                }
                Ok(())
            };
            if let Some(fn_node) = invert_callee_iife_fn(ast, callee) {
                if push_fn(fn_node, callee, iife_headers, units).is_err() {
                    return false;
                }
            } else {
                units.push(InvertWorkUnit::StmtRange {
                    script_idx,
                    first: callee,
                    count: 1,
                });
            }
            let mut arg = callee.get_next(ast);
            while let Some(a) = arg {
                if push_fn(a, a, iife_headers, units).is_err() {
                    return false;
                }
                arg = a.get_next(ast);
            }
            cur = stmt.get_next(ast);
            continue;
        }
        if run_first.is_none() {
            run_first = Some(stmt);
        }
        run_count += 1;
        if run_count >= INVERT_STMT_CHUNK {
            flush(&mut run_first, &mut run_count, units);
        }
        cur = stmt.get_next(ast);
    }
    flush(&mut run_first, &mut run_count, units);
    true
}

/// Rust-only (performance divergence): whether `s` ends with `"$jscomp$"` and digits, like the names
/// that `ContextualRenamer::get_unique_name` makes. No other name can be the same as one of those,
/// and two of those are the same only when they are made from the same name with the same id.
#[inline]
pub(crate) fn is_numbered_name(s: &JsString) -> bool {
    let units = s.as_units();
    let is_digit = |unit: &u16| (b'0' as u16..=b'9' as u16).contains(unit);
    if !units.last().is_some_and(is_digit) {
        return false;
    }
    let digits = units.iter().rev().take_while(|unit| is_digit(unit)).count();
    let rest = &units[..units.len() - digits];
    rest.len() >= ContextualRenamer::UNIQUE_ID_SEPARATOR.len()
        && rest[rest.len() - ContextualRenamer::UNIQUE_ID_SEPARATOR.len()..]
            .iter()
            .copied()
            .eq(ContextualRenamer::UNIQUE_ID_SEPARATOR.encode_utf16())
}

/// Fast check: returns `Some(idx)` iff `s` contains `"$jscomp$"` at index > 0.
#[inline]
fn jscomp_separator_index(s: &JsString) -> Option<usize> {
    let units = s.as_units();
    if units.len() <= 8 {
        return None;
    }
    // Check if any '$' occurs after index 0 before running `last_index_of`.
    if !units[1..].contains(&(b'$' as u16)) {
        return None;
    }
    let idx = ContextualRenameInverter::index_of_separator(s);
    (idx > 0).then_some(idx as usize)
}

/// Fast check: whether `s` contains `"$jscomp$"` at index > 0.
#[inline]
fn has_jscomp_separator_str(s: &JsString) -> bool {
    jscomp_separator_index(s).is_some()
}

/// Fast pre-scan over a top-level local scope subtree: returns `true` iff any `NAME` or
/// `IMPORT_STAR` node in the subtree contains `"$jscomp$"` at index > 0.
fn subtree_has_jscomp_name(ast: &Ast, mut root: NodeId) -> bool {
    'descend: loop {
        match root.get_token(ast) {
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
            | Token::DEBUGGER => return false,
            Token::NAME => {
                if has_jscomp_separator_str(root.get_string_ref(ast)) {
                    return true;
                }
                if let Some(c) = root.get_first_child(ast) {
                    root = c;
                    continue 'descend;
                }
                return false;
            }
            Token::GETPROP | Token::OPTCHAIN_GETPROP => {
                if let Some(c) = root.get_first_child(ast) {
                    root = c;
                    continue 'descend;
                }
                return false;
            }
            Token::IMPORT_STAR if has_jscomp_separator_str(root.get_string_ref(ast)) => {
                return true;
            }
            _ => {}
        }
        let mut child = root.get_first_child(ast);
        while let Some(c) = child {
            let next = c.get_next(ast);
            if next.is_none() {
                root = c;
                continue 'descend;
            }
            if subtree_has_jscomp_name(ast, c) {
                return true;
            }
            child = next;
        }
        return false;
    }
}

/// Read-only `&Ast` mirror of `NodeUtil::visit_lhs_nodes_in_node`.
fn visit_lhs_nodes_ro(ast: &Ast, n: NodeId, cb: &mut impl FnMut(NodeId)) {
    match n.get_token(ast) {
        Token::IMPORT => {
            if let Some(first) = n.get_first_child(ast) {
                visit_lhs_nodes_ro(ast, first, cb);
            }
            if let Some(second) = n.get_second_child(ast) {
                visit_lhs_nodes_ro(ast, second, cb);
            }
        }
        Token::VAR
        | Token::CONST
        | Token::LET
        | Token::OBJECT_PATTERN
        | Token::ARRAY_PATTERN
        | Token::PARAM_LIST
        | Token::IMPORT_SPECS => {
            let mut child = n.get_first_child(ast);
            while let Some(cur) = child {
                visit_lhs_nodes_ro(ast, cur, cb);
                child = cur.get_next(ast);
            }
        }
        Token::DESTRUCTURING_LHS
        | Token::DEFAULT_VALUE
        | Token::CATCH
        | Token::ITER_REST
        | Token::OBJECT_REST
        | Token::CAST => {
            if let Some(first) = n.get_first_child(ast) {
                visit_lhs_nodes_ro(ast, first, cb);
            }
        }
        Token::IMPORT_SPEC | Token::COMPUTED_PROP | Token::STRING_KEY => {
            if let Some(last) = n.get_last_child(ast) {
                visit_lhs_nodes_ro(ast, last, cb);
            }
        }
        Token::NAME | Token::IMPORT_STAR | Token::GETPROP | Token::GETELEM => cb(n),
        Token::EMPTY => {}
        Token::FOR_IN | Token::FOR_OF | Token::FOR_AWAIT_OF => {
            if let Some(first) = n.get_first_child(ast) {
                visit_lhs_nodes_ro(ast, first, cb);
            }
        }
        _ => {
            if NodeUtil::is_assignment_op(ast, n)
                && let Some(first) = n.get_first_child(ast)
            {
                visit_lhs_nodes_ro(ast, first, cb);
            }
        }
    }
}

/// Rust-only (performance divergence): inline-first node list avoiding heap `Vec` allocation for
/// the >80% of local variables with at most 4 references.
enum SmallNodeVec {
    Empty,
    One(NodeId),
    Two([NodeId; 2]),
    Three([NodeId; 3]),
    Four([NodeId; 4]),
    Spill(Vec<NodeId>),
}

impl SmallNodeVec {
    #[inline]
    fn new() -> Self {
        Self::Empty
    }

    #[inline]
    fn push(&mut self, node: NodeId) {
        match self {
            Self::Empty => *self = Self::One(node),
            Self::One(a) => *self = Self::Two([*a, node]),
            Self::Two([a, b]) => *self = Self::Three([*a, *b, node]),
            Self::Three([a, b, c]) => *self = Self::Four([*a, *b, *c, node]),
            Self::Four([a, b, c, d]) => {
                let mut v = Vec::with_capacity(8);
                v.extend_from_slice(&[*a, *b, *c, *d, node]);
                *self = Self::Spill(v);
            }
            Self::Spill(v) => v.push(node),
        }
    }

    #[inline]
    fn as_slice(&self) -> &[NodeId] {
        match self {
            Self::Empty => &[],
            Self::One(a) => std::slice::from_ref(a),
            Self::Two(arr) => arr.as_slice(),
            Self::Three(arr) => arr.as_slice(),
            Self::Four(arr) => arr.as_slice(),
            Self::Spill(v) => v.as_slice(),
        }
    }
}

/// Rust-only (performance divergence): tracks distinct enclosing change scopes of a renamable
/// local variable with zero heap allocation in the common single-function case.
struct SmallScopeSet {
    first: Option<NodeId>,
    extra: Vec<NodeId>,
}

impl SmallScopeSet {
    #[inline]
    fn new() -> Self {
        Self {
            first: None,
            extra: Vec::new(),
        }
    }

    #[inline]
    fn insert(&mut self, cs: NodeId) {
        match self.first {
            None => self.first = Some(cs),
            Some(f) if f == cs => {}
            Some(_) => {
                if !self.extra.contains(&cs) {
                    self.extra.push(cs);
                }
            }
        }
    }
}

struct LocalRenamingInfo {
    current_name: JsString,
    /// Prefix length before the last `"$jscomp$"` separator in `current_name` (avoids allocating
    /// a `preferred_name: JsString` until `try_to_invert_local` resolves the final interned name).
    separator_index: usize,
    reference_nodes: SmallNodeVec,
    changed_scopes: SmallScopeSet,
    potential_shadow_variables: FastVarRefSet,
}

impl LocalRenamingInfo {
    fn new(current_name: JsString, separator_index: usize) -> Self {
        Self {
            current_name,
            separator_index,
            reference_nodes: SmallNodeVec::new(),
            changed_scopes: SmallScopeSet::new(),
            potential_shadow_variables: FastVarRefSet::default(),
        }
    }
}

struct LocalDeclaredVariableInfo {
    scope_depth: i32,
    name: JsString,
    renaming_info: Option<LocalRenamingInfo>,
    /// `Some(iife_var_idx)` only for lazily materialized proxy entries of a split top-level IIFE.
    iife_var_idx: Option<u32>,
}

enum LocalVariableInfo {
    Declared(LocalDeclaredVariableInfo),
    Undeclared(UndeclaredVariableInfo),
}

impl LocalVariableInfo {
    #[inline]
    fn get_name(&self) -> &JsString {
        match self {
            Self::Declared(d) => &d.name,
            Self::Undeclared(u) => &u.name,
        }
    }

    #[inline]
    fn get_scope_depth(&self) -> i32 {
        match self {
            Self::Declared(d) => d.scope_depth,
            Self::Undeclared(_) => 0,
        }
    }

    #[inline]
    fn add_reference_node(
        &mut self,
        node: NodeId,
        change_scope: Option<NodeId>,
        extra_scope: Option<NodeId>,
    ) {
        if let Self::Declared(d) = self
            && let Some(info) = &mut d.renaming_info
        {
            info.reference_nodes.push(node);
            if let Some(cs) = change_scope {
                info.changed_scopes.insert(cs);
            }
            if let Some(es) = extra_scope {
                info.changed_scopes.insert(es);
            }
        }
    }
}

/// Rust-only (performance divergence): stack map keyed by interned pool ID with inline top slot,
/// avoiding a heap `Vec<VariableInfoId>` allocation for the >98% of names that are not shadowed.
struct SmallVarStack {
    top: VariableInfoId,
    rest: Vec<VariableInfoId>,
}

struct FastVarStackMap {
    by_pool_id: LookupMap<u32, SmallVarStack>,
    by_other: LookupMap<JsString, SmallVarStack>,
}

impl FastVarStackMap {
    fn new() -> Self {
        Self {
            by_pool_id: LookupMap::default(),
            by_other: LookupMap::default(),
        }
    }

    #[inline]
    fn top(&self, name: &JsString) -> Option<VariableInfoId> {
        if let Some(pid) = name.interned_pool_id() {
            self.by_pool_id.get(&pid).map(|s| s.top)
        } else {
            self.by_other.get(name).map(|s| s.top)
        }
    }

    #[inline]
    fn push(&mut self, name: &JsString, id: VariableInfoId) {
        if let Some(pid) = name.interned_pool_id() {
            if let Some(stack) = self.by_pool_id.get_mut(&pid) {
                stack.rest.push(stack.top);
                stack.top = id;
            } else {
                self.by_pool_id.insert(
                    pid,
                    SmallVarStack {
                        top: id,
                        rest: Vec::new(),
                    },
                );
            }
        } else if let Some(stack) = self.by_other.get_mut(name) {
            stack.rest.push(stack.top);
            stack.top = id;
        } else {
            self.by_other.insert(
                name.clone(),
                SmallVarStack {
                    top: id,
                    rest: Vec::new(),
                },
            );
        }
    }

    #[inline]
    fn pop(&mut self, name: &JsString) -> VariableInfoId {
        if let Some(pid) = name.interned_pool_id() {
            let stack = self
                .by_pool_id
                .get_mut(&pid)
                .expect("Nonexistent variable info requested");
            let popped = stack.top;
            if let Some(prev) = stack.rest.pop() {
                stack.top = prev;
            } else {
                self.by_pool_id.remove(&pid);
            }
            popped
        } else {
            let stack = self
                .by_other
                .get_mut(name)
                .expect("Nonexistent variable info requested");
            let popped = stack.top;
            if let Some(prev) = stack.rest.pop() {
                stack.top = prev;
            } else {
                self.by_other.remove(name);
            }
            popped
        }
    }

    #[inline]
    fn clear(&mut self) {
        self.by_pool_id.clear();
        self.by_other.clear();
    }
}

const SMALL_REF_SET_LIMIT: usize = 8;

/// Rust-only (performance divergence): fast insertion-ordered deduplicating set of
/// `VariableInfoId`s. Uses an inline linear scan over `Vec` up to `SMALL_REF_SET_LIMIT`
/// (zero hash allocation for small scopes) and switches to a `LookupSet` backing for larger
/// scopes, avoiding `IndexSet`'s dual-table indirection while preserving deterministic iteration.
#[derive(Default)]
struct FastVarRefSet {
    list: Vec<VariableInfoId>,
    seen: Option<LookupSet<VariableInfoId>>,
}

impl FastVarRefSet {
    #[inline]
    fn insert(&mut self, id: VariableInfoId) {
        if let Some(seen) = &mut self.seen {
            if seen.insert(id) {
                self.list.push(id);
            }
            return;
        }
        if self.list.contains(&id) {
            return;
        }
        self.list.push(id);
        if self.list.len() > SMALL_REF_SET_LIMIT {
            let mut seen = LookupSet::with_capacity(self.list.len() * 2);
            for &existing in &self.list {
                seen.insert(existing);
            }
            self.seen = Some(seen);
        }
    }

    #[inline]
    fn as_slice(&self) -> &[VariableInfoId] {
        &self.list
    }
}

struct LocalScopeContext {
    scope_depth: i32,
    declared_variable_infos: Vec<VariableInfoId>,
    /// Rust-only (performance divergence): subset of `declared_variable_infos` whose
    /// `renaming_info` is `Some(_)`, avoiding O(total_declared) inner loops in giant scopes.
    renamable_declared_variable_infos: Vec<VariableInfoId>,
    has_renamable_declared: bool,
    /// Rust-only (performance divergence): true iff this scope or any ancestor scope in
    /// `scope_context_stack` declares at least one renamable (`$jscomp$`) variable.
    any_renamable_in_chain: bool,
    referenced_variables: FastVarRefSet,
    /// Populated only for `Token::FUNCTION` scopes so their child function-block scope can check
    /// `SyntacticScopeCreator::is_shadowing_allowed`.
    param_names: Option<LookupSet<JsString>>,
}

impl LocalScopeContext {
    fn record_potential_conflicts(
        &self,
        parents: &[LocalScopeContext],
        variable_infos: &mut [LocalVariableInfo],
        name_roots: &[u32],
        referenced_variable: VariableInfoId,
        fast: bool,
    ) {
        let referenced_decl_depth = variable_infos[referenced_variable.0].get_scope_depth();
        if self.scope_depth < referenced_decl_depth {
            return;
        }
        let ref_renamable = matches!(
            &variable_infos[referenced_variable.0],
            LocalVariableInfo::Declared(d) if d.renaming_info.is_some()
        );
        if fast && !ref_renamable && !self.any_renamable_in_chain {
            return;
        }
        let ref_root = name_roots[referenced_variable.0];
        for ctx in std::iter::once(self).chain(parents.iter().rev()) {
            if ctx.scope_depth < referenced_decl_depth {
                break;
            }
            if fast {
                if ref_renamable {
                    for &declared_variable_info in &ctx.declared_variable_infos {
                        if name_roots[declared_variable_info.0] == ref_root {
                            local_add_potential_conflict(
                                variable_infos,
                                referenced_variable,
                                declared_variable_info,
                            );
                        }
                    }
                }
                if !ctx.renamable_declared_variable_infos.is_empty() {
                    for &declared_variable_info in &ctx.renamable_declared_variable_infos {
                        if name_roots[declared_variable_info.0] == ref_root {
                            local_add_potential_conflict(
                                variable_infos,
                                declared_variable_info,
                                referenced_variable,
                            );
                        }
                    }
                }
            } else if ref_renamable || ctx.has_renamable_declared {
                for &declared_variable_info in &ctx.declared_variable_infos {
                    if ref_renamable {
                        local_add_potential_conflict(
                            variable_infos,
                            referenced_variable,
                            declared_variable_info,
                        );
                    }
                    if ctx.has_renamable_declared {
                        local_add_potential_conflict(
                            variable_infos,
                            declared_variable_info,
                            referenced_variable,
                        );
                    }
                }
            }
        }
    }
}

fn local_add_potential_conflict(
    variable_infos: &mut [LocalVariableInfo],
    this: VariableInfoId,
    variable_info: VariableInfoId,
) {
    if let LocalVariableInfo::Declared(declared) = &mut variable_infos[this.0]
        && let Some(renaming_info) = &mut declared.renaming_info
        && variable_info != this
    {
        renaming_info
            .potential_shadow_variables
            .insert(variable_info);
    }
}

/// Rust-only (performance divergence): a hash of `name` up to the first `"$jscomp"` in it but not
/// at its start. ContextualRenameInverter renames a variable to the part of its name before the
/// last `"$jscomp$"`, or to that with a `"$jscomp$"` and a number behind it, neither of which
/// changes this. Java remembers for a variable to be renamed all variables its new name could
/// shadow or be shadowed by, only to compare their names with the new one; those of another root
/// are never equal to it.
/// Uses `JsString::hash_bits_u32()` directly (O(1)) when `name` contains no `"$jscomp"` after
/// index 0, and `JsString::key_of_units(&units[..i])` when it does.
#[inline]
fn name_root(name: &JsString) -> u32 {
    const SEPARATOR_START: [u16; 7] = [
        b'$' as u16,
        b'j' as u16,
        b's' as u16,
        b'c' as u16,
        b'o' as u16,
        b'm' as u16,
        b'p' as u16,
    ];
    let units = name.as_units();
    if units.len() > 7 {
        let mut i = 1;
        while i + 7 <= units.len() {
            if units[i] == SEPARATOR_START[0] && units[i..].starts_with(&SEPARATOR_START) {
                return JsString::key_of_units(&units[..i]);
            }
            i += 1;
        }
    }
    name.hash_bits_u32()
}

struct LocalInverter<'h> {
    fast: bool,
    base_depth: i32,
    iife_header: Option<&'h IifeInvertHeader>,
    iife_proxy_ids: Vec<(u32, VariableInfoId)>,
    chunk_body_refs: FastVarRefSet,
    chunk_fn_refs: FastVarRefSet,
    scope_context_stack: Vec<LocalScopeContext>,
    variables_stacked_by_name: FastVarStackMap,
    variable_infos: Vec<LocalVariableInfo>,
    /// `name_root` of each of `variable_infos`.
    name_roots: Vec<u32>,
    pending_renames: FlatRenames,
    current_change_scope: Option<NodeId>,
    pending_fn_decl_outer_cs: Option<NodeId>,
    changed_scopes_seen: LookupSet<NodeId>,
    changed_scopes: Vec<NodeId>,
}

impl<'h> LocalInverter<'h> {
    fn new(fast: bool) -> Self {
        Self {
            fast,
            base_depth: 0,
            iife_header: None,
            iife_proxy_ids: Vec::new(),
            chunk_body_refs: FastVarRefSet::default(),
            chunk_fn_refs: FastVarRefSet::default(),
            scope_context_stack: Vec::new(),
            variables_stacked_by_name: FastVarStackMap::new(),
            variable_infos: Vec::new(),
            name_roots: Vec::new(),
            pending_renames: FlatRenames::new(),
            current_change_scope: None,
            pending_fn_decl_outer_cs: None,
            changed_scopes_seen: LookupSet::default(),
            changed_scopes: Vec::new(),
        }
    }

    #[inline]
    fn record_changed_scope(&mut self, cs: NodeId) {
        if self.changed_scopes_seen.insert(cs) {
            self.changed_scopes.push(cs);
        }
    }

    fn traverse_iife_body_chunk(
        &mut self,
        ast: &Ast,
        iife_idx: usize,
        header: &'h IifeInvertHeader,
        first: NodeId,
        count: usize,
        _verify: bool,
    ) -> Result<IifeChunkOutput, ()> {
        self.base_depth = 2;
        self.iife_header = Some(header);
        let parent = first.get_parent(ast);
        self.current_change_scope =
            crate::change_tracker::ChangeTracker::get_enclosing_change_scope_root(ast, parent);
        let mut cur = Some(first);
        let mut rem = count;
        while rem > 0
            && let Some(stmt) = cur
        {
            self.traverse_local_node(ast, stmt, parent)?;
            cur = stmt.get_next(ast);
            rem -= 1;
        }
        let to_shadow = |infos: &[LocalVariableInfo], id: VariableInfoId| -> IifeShadow {
            match &infos[id.0] {
                LocalVariableInfo::Declared(d) => {
                    if let Some(iife_var_idx) = d.iife_var_idx {
                        IifeShadow::IifeVar(iife_var_idx)
                    } else {
                        IifeShadow::FinalName(d.name.clone())
                    }
                }
                LocalVariableInfo::Undeclared(u) => IifeShadow::FinalName(u.name.clone()),
            }
        };
        let mut var_contribs = Vec::new();
        for &(iife_var_idx, var_id) in &self.iife_proxy_ids {
            if let LocalVariableInfo::Declared(d) = &self.variable_infos[var_id.0]
                && let Some(info) = &d.renaming_info
            {
                let shadows = info
                    .potential_shadow_variables
                    .as_slice()
                    .iter()
                    .map(|&sid| to_shadow(&self.variable_infos, sid))
                    .collect();
                var_contribs.push((
                    iife_var_idx,
                    info.reference_nodes.as_slice().to_vec(),
                    shadows,
                ));
            }
        }
        let body_refs = self
            .chunk_body_refs
            .as_slice()
            .iter()
            .map(|&id| to_shadow(&self.variable_infos, id))
            .collect();
        let fn_refs = self
            .chunk_fn_refs
            .as_slice()
            .iter()
            .map(|&id| to_shadow(&self.variable_infos, id))
            .collect();
        let pending_renames = std::mem::replace(&mut self.pending_renames, FlatRenames::new());
        let changed_scopes = std::mem::take(&mut self.changed_scopes);
        Ok(IifeChunkOutput {
            iife_idx,
            pending_renames,
            changed_scopes,
            var_contribs,
            body_refs,
            fn_refs,
        })
    }

    fn new_variable_info(&mut self, info: LocalVariableInfo) -> VariableInfoId {
        self.name_roots.push(name_root(info.get_name()));
        self.variable_infos.push(info);
        VariableInfoId(self.variable_infos.len() - 1)
    }

    fn push_var_info_on_stack(&mut self, info: VariableInfoId) {
        let name = self.variable_infos[info.0].get_name();
        self.variables_stacked_by_name.push(name, info);
    }

    fn get_or_create_current_variable_info(&mut self, name: &JsString) -> VariableInfoId {
        if let Some(top) = self.variables_stacked_by_name.top(name) {
            return top;
        }
        if let Some(header) = self.iife_header
            && let Some(&iife_var_idx) = header.name_to_var.get(name)
        {
            let decl = &header.vars[iife_var_idx as usize];
            let renaming_info = decl.preferred_name.as_ref().map(|pref| {
                LocalRenamingInfo::new(decl.current_name.clone(), pref.as_units().len())
            });
            let is_renamable = renaming_info.is_some();
            let id =
                self.new_variable_info(LocalVariableInfo::Declared(LocalDeclaredVariableInfo {
                    scope_depth: decl.scope_depth,
                    name: decl.current_name.clone(),
                    renaming_info,
                    iife_var_idx: Some(iife_var_idx),
                }));
            if is_renamable {
                self.iife_proxy_ids.push((iife_var_idx, id));
            }
            self.variables_stacked_by_name.push(name, id);
            return id;
        }
        let variable_info = self.new_variable_info(LocalVariableInfo::Undeclared(
            UndeclaredVariableInfo::new(name.clone()),
        ));
        self.variables_stacked_by_name.push(name, variable_info);
        variable_info
    }

    /// Walks a global-scope subtree at depth 0, skipping any top-level local scope that contains
    /// zero `$jscomp$` names and running `LocalInverter` on those that do.
    fn traverse_global_subtree(&mut self, ast: &Ast, n: NodeId) -> Result<(), ()> {
        match n.get_token(ast) {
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
            | Token::DEBUGGER => return Ok(()),
            Token::MODULE_BODY => return Err(()),
            Token::FUNCTION => {
                if !subtree_has_jscomp_name(ast, n) {
                    return Ok(());
                }
                return self.traverse_function(ast, n, n.get_parent(ast));
            }
            Token::CLASS => {
                let class_name = n.get_first_child(ast).unwrap();
                let extends_clause = class_name.get_next(ast).unwrap();
                let body = extends_clause.get_next(ast).unwrap();
                self.traverse_global_subtree(ast, extends_clause)?;
                if !subtree_has_jscomp_name(ast, n) {
                    return Ok(());
                }
                let is_class_expression = NodeUtil::is_class_expression(ast, n);
                self.enter_local_scope(ast, n)?;
                if is_class_expression {
                    self.traverse_local_node(ast, class_name, Some(n))?;
                }
                self.traverse_local_node(ast, body, Some(n))?;
                self.exit_local_scope();
                return Ok(());
            }
            _ => {}
        }
        if NodeUtil::creates_block_scope(ast, n) {
            if !subtree_has_jscomp_name(ast, n) {
                return Ok(());
            }
            self.enter_local_scope(ast, n)?;
            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                self.traverse_local_node(ast, c, Some(n))?;
                child = c.get_next(ast);
            }
            self.exit_local_scope();
            return Ok(());
        }
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            self.traverse_global_subtree(ast, c)?;
            child = c.get_next(ast);
        }
        Ok(())
    }

    fn traverse_function(
        &mut self,
        ast: &Ast,
        n: NodeId,
        parent: Option<NodeId>,
    ) -> Result<(), ()> {
        let fn_name = n.get_first_child(ast).unwrap();
        let is_function_declaration = parent.is_some() && NodeUtil::is_function_declaration(ast, n);
        let outer_cs = self.current_change_scope;
        if is_function_declaration && (self.base_depth > 0 || !self.scope_context_stack.is_empty())
        {
            self.current_change_scope = Some(n);
            self.pending_fn_decl_outer_cs = outer_cs;
            self.traverse_local_node(ast, fn_name, Some(n))?;
            self.pending_fn_decl_outer_cs = None;
            self.current_change_scope = outer_cs;
        }
        self.enter_local_scope(ast, n)?;
        self.current_change_scope = Some(n);
        if !is_function_declaration {
            self.traverse_local_node(ast, fn_name, Some(n))?;
        }
        let args = fn_name.get_next(ast).unwrap();
        let body = args.get_next(ast).unwrap();
        self.traverse_local_node(ast, args, Some(n))?;
        self.traverse_local_node(ast, body, Some(n))?;
        self.current_change_scope = outer_cs;
        self.exit_local_scope();
        Ok(())
    }

    fn traverse_local_node(
        &mut self,
        ast: &Ast,
        n: NodeId,
        parent: Option<NodeId>,
    ) -> Result<(), ()> {
        let token = n.get_token(ast);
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
            | Token::DEBUGGER => return Ok(()),
            Token::GETPROP | Token::OPTCHAIN_GETPROP => {
                if let Some(c) = n.get_first_child(ast) {
                    self.traverse_local_node(ast, c, Some(n))?;
                }
                return Ok(());
            }
            Token::MODULE_BODY | Token::IMPORT | Token::EXPORT => return Err(()),
            Token::NAME => {
                if let Some(c) = n.get_first_child(ast) {
                    self.traverse_local_node(ast, c, Some(n))?;
                }
                let name = n.get_string_ref(ast);
                if !name.is_empty() {
                    let variable_info = self.get_or_create_current_variable_info(name);
                    self.variable_infos[variable_info.0].add_reference_node(
                        n,
                        self.current_change_scope,
                        self.pending_fn_decl_outer_cs,
                    );
                    if let Some(top) = self.scope_context_stack.last_mut() {
                        top.referenced_variables.insert(variable_info);
                    } else if self.base_depth > 0 {
                        self.chunk_body_refs.insert(variable_info);
                        if self.variable_infos[variable_info.0].get_scope_depth() <= 1 {
                            self.chunk_fn_refs.insert(variable_info);
                        }
                    }
                }
                return Ok(());
            }
            Token::IMPORT_STAR => {
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    self.traverse_local_node(ast, c, Some(n))?;
                    child = c.get_next(ast);
                }
                let name = n.get_string_ref(ast);
                let variable_info = self.get_or_create_current_variable_info(name);
                self.variable_infos[variable_info.0].add_reference_node(
                    n,
                    self.current_change_scope,
                    self.pending_fn_decl_outer_cs,
                );
                if let Some(top) = self.scope_context_stack.last_mut() {
                    top.referenced_variables.insert(variable_info);
                } else if self.base_depth > 0 {
                    self.chunk_body_refs.insert(variable_info);
                    if self.variable_infos[variable_info.0].get_scope_depth() <= 1 {
                        self.chunk_fn_refs.insert(variable_info);
                    }
                }
                return Ok(());
            }
            Token::FUNCTION => {
                return self.traverse_function(ast, n, parent);
            }
            Token::CLASS => {
                let class_name = n.get_first_child(ast).unwrap();
                let extends_clause = class_name.get_next(ast).unwrap();
                let body = extends_clause.get_next(ast).unwrap();
                let is_class_expression = NodeUtil::is_class_expression(ast, n);
                self.traverse_local_node(ast, extends_clause, Some(n))?;
                if !is_class_expression {
                    self.traverse_local_node(ast, class_name, Some(n))?;
                }
                self.enter_local_scope(ast, n)?;
                if is_class_expression {
                    self.traverse_local_node(ast, class_name, Some(n))?;
                }
                self.traverse_local_node(ast, body, Some(n))?;
                self.exit_local_scope();
                return Ok(());
            }
            Token::CLASS_MEMBERS => {
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    if c.is_computed_prop(ast) || c.is_computed_field_def(ast) {
                        self.traverse_local_node(ast, c.get_first_child(ast).unwrap(), Some(c))?;
                    }
                    child = c.get_next(ast);
                }
                let mut child = n.get_first_child(ast);
                while let Some(c) = child {
                    match c.get_token(ast) {
                        Token::COMPUTED_PROP => {
                            self.traverse_local_node(ast, c.get_last_child(ast).unwrap(), Some(c))?;
                        }
                        Token::COMPUTED_FIELD_DEF => {
                            self.enter_local_scope(ast, c)?;
                            if c.has_two_children(ast) {
                                self.traverse_local_node(
                                    ast,
                                    c.get_last_child(ast).unwrap(),
                                    Some(c),
                                )?;
                            }
                            self.exit_local_scope();
                        }
                        Token::MEMBER_FIELD_DEF => {
                            self.enter_local_scope(ast, c)?;
                            let mut fchild = c.get_first_child(ast);
                            while let Some(fc) = fchild {
                                self.traverse_local_node(ast, fc, Some(c))?;
                                fchild = fc.get_next(ast);
                            }
                            self.exit_local_scope();
                        }
                        _ => {
                            self.traverse_local_node(ast, c, Some(n))?;
                        }
                    }
                    child = c.get_next(ast);
                }
                return Ok(());
            }
            _ => {}
        }

        let creates_block = matches!(
            token,
            Token::BLOCK
                | Token::FOR
                | Token::FOR_IN
                | Token::FOR_OF
                | Token::FOR_AWAIT_OF
                | Token::SWITCH_BODY
        ) && {
            let toks = n.subtree_tokens(ast);
            (toks.may_have_declaration() || toks.may_have_function_or_class())
                && NodeUtil::creates_block_scope(ast, n)
        };
        if creates_block {
            self.enter_local_scope(ast, n)?;
        }
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            self.traverse_local_node(ast, c, Some(n))?;
            child = c.get_next(ast);
        }
        if creates_block {
            self.exit_local_scope();
        }
        Ok(())
    }

    fn enter_local_scope(&mut self, ast: &Ast, root: NodeId) -> Result<(), ()> {
        let scope_depth = self.base_depth + self.scope_context_stack.len() as i32 + 1;
        let is_function_scope = root.is_function(ast);
        let is_function_block_scope = root.is_block(ast) && NodeUtil::is_function_block(ast, root);
        let parent_params: Option<&LookupSet<JsString>> = if is_function_block_scope {
            self.scope_context_stack
                .last()
                .and_then(|p| p.param_names.as_ref())
        } else {
            None
        };

        let mut big_seen: Option<LookupSet<JsString>> = None;
        let mut declared_names: Vec<JsString> = Vec::new();
        let mut param_names: Option<LookupSet<JsString>> = None;

        let mut declare = |node: NodeId, is_param: bool| {
            let name = node.get_string_ref(ast);
            if is_function_block_scope && parent_params.is_some_and(|pp| pp.contains(name)) {
                return;
            }
            if (is_function_scope || is_function_block_scope)
                && *name == MakeDeclaredNamesUnique::ARGUMENTS
            {
                return;
            }
            if let Some(seen) = &mut big_seen {
                if !seen.insert(name.clone()) {
                    return;
                }
            } else {
                if declared_names.iter().any(|existing| existing == name) {
                    return;
                }
                if declared_names.len() >= 12 {
                    let mut seen = LookupSet::with_capacity(24);
                    for existing in &declared_names {
                        seen.insert(existing.clone());
                    }
                    seen.insert(name.clone());
                    big_seen = Some(seen);
                }
            }
            let owned = name.clone();
            if is_param {
                param_names
                    .get_or_insert_with(LookupSet::default)
                    .insert(owned.clone());
            }
            declared_names.push(owned);
        };

        match root.get_token(ast) {
            Token::FUNCTION => {
                let fn_name_node = root.get_first_child(ast).unwrap();
                let args = fn_name_node.get_next(ast).unwrap();
                visit_lhs_nodes_ro(ast, args, &mut |lhs| declare(lhs, true));
                if !fn_name_node.get_string_ref(ast).is_empty()
                    && NodeUtil::is_function_expression(ast, root)
                {
                    declare(fn_name_node, false);
                }
            }
            Token::CLASS => {
                let class_name_node = root.get_first_child(ast).unwrap();
                if !class_name_node.is_empty(ast) && NodeUtil::is_class_expression(ast, root) {
                    declare(class_name_node, false);
                }
            }
            Token::BLOCK => {
                let hoist = is_function_block_scope || NodeUtil::is_class_static_block(ast, root);
                scan_vars_local(ast, root, root, hoist, true, &mut |lhs| declare(lhs, false))?;
            }
            Token::FOR
            | Token::FOR_OF
            | Token::FOR_AWAIT_OF
            | Token::FOR_IN
            | Token::SWITCH_BODY => {
                scan_vars_local(ast, root, root, false, true, &mut |lhs| declare(lhs, false))?;
            }
            Token::COMPUTED_FIELD_DEF | Token::MEMBER_FIELD_DEF => {}
            _ => return Err(()),
        }

        let mut declared_variable_infos = Vec::with_capacity(declared_names.len());
        let mut renamable_declared_variable_infos = Vec::new();
        let mut has_renamable_declared = false;
        for current_name in declared_names {
            let renaming_info =
                if let Some(index_of_separator) = jscomp_separator_index(&current_name) {
                    has_renamable_declared = true;
                    Some(LocalRenamingInfo::new(
                        current_name.clone(),
                        index_of_separator,
                    ))
                } else {
                    None
                };
            let is_renamable = renaming_info.is_some();
            let id =
                self.new_variable_info(LocalVariableInfo::Declared(LocalDeclaredVariableInfo {
                    scope_depth,
                    name: current_name,
                    renaming_info,
                    iife_var_idx: None,
                }));
            declared_variable_infos.push(id);
            if is_renamable {
                renamable_declared_variable_infos.push(id);
            }
            self.push_var_info_on_stack(id);
        }

        let any_renamable_in_chain = has_renamable_declared
            || self
                .scope_context_stack
                .last()
                .is_some_and(|p| p.any_renamable_in_chain);
        self.scope_context_stack.push(LocalScopeContext {
            scope_depth,
            declared_variable_infos,
            renamable_declared_variable_infos,
            has_renamable_declared,
            any_renamable_in_chain,
            referenced_variables: FastVarRefSet::default(),
            param_names,
        });
        Ok(())
    }

    fn exit_local_scope(&mut self) {
        let scope_context = self.scope_context_stack.pop().unwrap();
        let fast = self.fast;
        for &referenced_variable in scope_context.referenced_variables.as_slice() {
            scope_context.record_potential_conflicts(
                &self.scope_context_stack,
                &mut self.variable_infos,
                &self.name_roots,
                referenced_variable,
                fast,
            );
            if self.base_depth > 0 {
                let ref_depth = self.variable_infos[referenced_variable.0].get_scope_depth();
                if ref_depth <= 2 {
                    self.chunk_body_refs.insert(referenced_variable);
                    if ref_depth <= 1 {
                        self.chunk_fn_refs.insert(referenced_variable);
                    }
                }
            }
        }
        for &declared_variable_info in &scope_context.declared_variable_infos {
            let old_stack_top = self
                .variables_stacked_by_name
                .pop(self.variable_infos[declared_variable_info.0].get_name());
            debug_assert_eq!(old_stack_top, declared_variable_info);
            self.try_to_invert_local(declared_variable_info);
        }
        if self.base_depth == 0 && self.scope_context_stack.is_empty() {
            self.variables_stacked_by_name.clear();
            self.variable_infos.clear();
            self.name_roots.clear();
        }
    }

    fn try_to_invert_local(&mut self, id: VariableInfoId) {
        const ARGUMENTS_UNITS: &[u16] = &[
            b'a' as u16,
            b'r' as u16,
            b'g' as u16,
            b'u' as u16,
            b'm' as u16,
            b'e' as u16,
            b'n' as u16,
            b't' as u16,
            b's' as u16,
        ];
        const SEP_UNITS: &[u16] = &[
            b'$' as u16,
            b'j' as u16,
            b's' as u16,
            b'c' as u16,
            b'o' as u16,
            b'm' as u16,
            b'p' as u16,
            b'$' as u16,
        ];
        let LocalVariableInfo::Declared(declared) = &self.variable_infos[id.0] else {
            unreachable!();
        };
        let Some(renaming_info) = &declared.renaming_info else {
            return;
        };
        let shadows = renaming_info.potential_shadow_variables.as_slice();
        let disallowed_set: Option<LookupSet<&[u16]>> = if shadows.len() > 16 {
            let mut s = LookupSet::with_capacity(shadows.len());
            for &sid in shadows {
                s.insert(self.variable_infos[sid.0].get_name().as_units());
            }
            Some(s)
        } else {
            None
        };
        let is_disallowed = |cand: &[u16]| -> bool {
            if cand == ARGUMENTS_UNITS {
                return true;
            }
            if let Some(ref s) = disallowed_set {
                s.contains(cand)
            } else {
                shadows
                    .iter()
                    .any(|&sid| self.variable_infos[sid.0].get_name().as_units() == cand)
            }
        };
        let cur_units = renaming_info.current_name.as_units();
        let pref_units = &cur_units[..renaming_info.separator_index];
        // Rust-only (performance divergence): test candidate spellings directly as UTF-16 slices
        // (stack buffer for `$jscomp$N` retries) and intern via the worker thread-local pool cache
        // only once a changed final name is chosen, avoiding per-variable `substring`/`concat`
        // heap allocations.
        let interned_new: Option<JsString> = if !is_disallowed(pref_units) {
            Some(RhinoStringPool::add_or_get_slice(pref_units))
        } else {
            let base_len = pref_units.len() + SEP_UNITS.len();
            let mut stack_buf = [0u16; 64];
            let mut heap_buf: Vec<u16> = Vec::new();
            let use_stack = base_len + 12 <= stack_buf.len();
            if use_stack {
                stack_buf[..pref_units.len()].copy_from_slice(pref_units);
                stack_buf[pref_units.len()..base_len].copy_from_slice(SEP_UNITS);
            } else {
                heap_buf.reserve(base_len + 12);
                heap_buf.extend_from_slice(pref_units);
                heap_buf.extend_from_slice(SEP_UNITS);
            }
            let mut i: i32 = 0;
            let mut digits = [0u16; 12];
            loop {
                let mut n = i;
                let mut dlen = 0usize;
                if n == 0 {
                    digits[0] = b'0' as u16;
                    dlen = 1;
                } else {
                    while n > 0 {
                        digits[dlen] = b'0' as u16 + (n % 10) as u16;
                        n /= 10;
                        dlen += 1;
                    }
                }
                let cand: &[u16] = if use_stack {
                    for (dst, &d) in stack_buf[base_len..base_len + dlen]
                        .iter_mut()
                        .zip(digits[..dlen].iter().rev())
                    {
                        *dst = d;
                    }
                    &stack_buf[..base_len + dlen]
                } else {
                    heap_buf.truncate(base_len);
                    for &d in digits[..dlen].iter().rev() {
                        heap_buf.push(d);
                    }
                    &heap_buf
                };
                i += 1;
                if !is_disallowed(cand) {
                    break if cand == cur_units {
                        None
                    } else {
                        Some(RhinoStringPool::add_or_get_slice(cand))
                    };
                }
            }
        };
        drop(disallowed_set);
        let LocalVariableInfo::Declared(declared) = &mut self.variable_infos[id.0] else {
            unreachable!();
        };
        if let Some(new_name) = interned_new {
            let info = declared.renaming_info.take().unwrap();
            self.pending_renames
                .push(info.reference_nodes.as_slice(), new_name.clone());
            declared.name = new_name;
            if let Some(cs) = info.changed_scopes.first {
                self.record_changed_scope(cs);
            }
            for cs in info.changed_scopes.extra {
                self.record_changed_scope(cs);
            }
        } else {
            declared.renaming_info = None;
        }
    }
}

fn scan_vars_local(
    ast: &Ast,
    n: NodeId,
    scope_root: NodeId,
    hoist_scope: bool,
    block_scope: bool,
    declare: &mut impl FnMut(NodeId),
) -> Result<(), ()> {
    match n.get_token(ast) {
        Token::VAR => {
            if hoist_scope {
                visit_lhs_nodes_ro(ast, n, declare);
            }
            return Ok(());
        }
        Token::LET | Token::CONST => {
            if block_scope {
                visit_lhs_nodes_ro(ast, n, declare);
            }
            return Ok(());
        }
        Token::IMPORT | Token::EXPORT | Token::MODULE_BODY => return Err(()),
        Token::FUNCTION => {
            if NodeUtil::is_function_expression(ast, n) || !block_scope {
                return Ok(());
            }
            let fn_name_node = n.get_first_child(ast).unwrap();
            if !fn_name_node.get_string_ref(ast).is_empty() {
                declare(fn_name_node);
            }
            return Ok(());
        }
        Token::CLASS => {
            if NodeUtil::is_class_expression(ast, n) || !block_scope {
                return Ok(());
            }
            let class_name_node = n.get_first_child(ast).unwrap();
            if !class_name_node.get_string_ref(ast).is_empty() {
                declare(class_name_node);
            }
            return Ok(());
        }
        Token::CATCH => {
            if block_scope {
                visit_lhs_nodes_ro(ast, n, declare);
            }
            let block = n.get_second_child(ast).unwrap();
            return scan_vars_local(ast, block, scope_root, hoist_scope, block_scope, declare);
        }
        _ => {}
    }
    let toks = n.subtree_tokens(ast);
    if !toks.may_have_declaration()
        && !toks.may_have_function_or_class()
        && !matches!(n.get_token(ast), Token::EXPORT | Token::MODULE_BODY)
    {
        return Ok(());
    }
    let is_block_start = block_scope && n == scope_root;
    let entering_new_block = !is_block_start && NodeUtil::creates_block_scope(ast, n);
    if entering_new_block && !hoist_scope {
        return Ok(());
    }
    if NodeUtil::is_shallow_statement_tree(ast, Some(n)) {
        let mut child = n.get_first_child(ast);
        while let Some(current) = child {
            scan_vars_local(
                ast,
                current,
                scope_root,
                hoist_scope,
                if entering_new_block {
                    false
                } else {
                    block_scope
                },
                declare,
            )?;
            child = current.get_next(ast);
        }
    }
    Ok(())
}

// Rust-only: names fitting the local buffer and its heap fallback must agree.
#[test]
fn unique_name_preserves_utf16_and_signed_decimal_suffix() {
    for len in [0, 1, 44, 45, 46, 54, 55, 56, 512] {
        let base = vec![0xd800; len];
        let name = JsString::from_slice(&base);
        for id in [i32::MIN, -9, 0, 1, 9, 10, 99, 100, i32::MAX] {
            let mut expected = base.clone();
            expected.extend("$jscomp$".encode_utf16());
            expected.extend(id.to_string().encode_utf16());
            let actual = ContextualRenamer::get_unique_name(&name, id);
            assert_eq!(actual.as_units(), expected);
        }
    }
}

#[test]
fn numbered_names_are_those_a_renamer_can_make() {
    for name in [
        "a$jscomp$1",
        "$jscomp$0",
        "$jscomp$iter$2$jscomp$34",
        "a$jscomp$007",
    ] {
        assert!(is_numbered_name(&name.into()), "{name}");
    }
    for name in [
        "",
        "1",
        "a",
        "a1",
        "a$jscomp$",
        "a$jscomp$1a",
        "$jscomp$iter$2",
        "x$jscomp$inline_3",
        "jscomp$1",
    ] {
        assert!(!is_numbered_name(&name.into()), "{name}");
    }
}

/// The names that are not reserved at once change nothing: the result is that of Java's loop
/// over a multiset of all names.
#[test]
fn deferred_names_are_reserved_when_a_numbered_name_appears() {
    fn expected(usage: &mut IndexMap<String, i32>, name: &str) -> Option<String> {
        let mut add = |name: &str| {
            let count = usage.entry(name.to_owned()).or_default();
            *count += 1;
            *count - 1
        };
        let mut id = add(name);
        if id == 0 {
            return None;
        }
        let mut unique = format!("{name}$jscomp${id}");
        loop {
            let count = add(&unique);
            if count == 0 {
                return Some(unique);
            }
            id = count;
            unique = format!("{name}$jscomp${id}");
        }
    }
    for names in [
        &["a", "a", "a", "b", "$jscomp$iter$1", "$jscomp$iter$1", "a"][..],
        &["a", "a", "a$jscomp$1", "a", "a$jscomp$1", "a"],
        &["a$jscomp$2", "a", "a", "a", "a", "a$jscomp$2$jscomp$1"],
        &[
            "a",
            "a",
            "a",
            "a$jscomp$2",
            "a$jscomp$2$jscomp$1",
            "a",
            "a$jscomp$2",
        ],
    ] {
        let mut renamer = FlatContextualRenamer::new();
        let mut usage = IndexMap::default();
        for name in names {
            assert_eq!(
                renamer
                    .allocate_unique_name(&(*name).into())
                    .map(|name| name.to_string()),
                expected(&mut usage, name),
                "{names:?} {name}"
            );
            assert_eq!(renamer.name_usage_len(), usage.len());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inverted_names_keep_the_root_of_a_name() {
        for name in [
            "a$jscomp$1",
            "ab$jscomp$12$jscomp$3",
            "a$jscomp$jscomp$0",
            "a$jscomp$b$jscomp$0",
            "$jscomp$1$jscomp$2",
            "$$jscomp$1",
        ] {
            let name = JsString::from(name);
            let preferred = ContextualRenameInverter::get_original_name(&name);
            assert_ne!(preferred, name);
            assert_eq!(name_root(&preferred), name_root(&name));
            let numbered = preferred.concat(&JsString::from("$jscomp$7"));
            assert_eq!(name_root(&numbered), name_root(&name));
        }
        assert_ne!(
            name_root(&JsString::from("a")),
            name_root(&JsString::from("b$jscomp$a"))
        );
    }
}
