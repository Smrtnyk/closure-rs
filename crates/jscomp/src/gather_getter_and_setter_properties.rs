/*
 * Copyright 2004 The Closure Compiler Authors.
 * Copyright 2018 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/GatherGetterAndSetterProperties.java,
//   src/com/google/javascript/jscomp/NodeTraversal.java.

//! Port of `GatherGetterAndSetterProperties.java`: finds all properties defined by getters or
//! setters and records them in the compiler's `AccessorSummary`.

use crate::{
    AbstractCompiler,
    accessor_summary::{AccessorSummary, PropertyAccessKind},
    compiler_pass::CompilerPass,
    convert_to_dotted_properties::{
        PostOrderWalkItem, QuickPassFastMode, collect_postorder_in_parallel,
        push_split_stmt_postorder, quick_pass_fast_mode,
    },
    node_traversal::{Callback, NodeTraversal},
    node_util::NodeUtil,
    parallel_parse::parallel_thread_count_for_chars,
    platform::Platform,
    source_file::bundled_script::BundledScript,
    syntactic_scope_cache::{DeepFunctionStamp, SyntacticScopeCache},
};
use closure_rhino::fast_hash::{IndexMap, LookupMap};
use closure_rhino::{
    check_state,
    js_string::JsString,
    node::{Ast, NodeId, SnapshotUse, TokenSet},
    token::Token,
};
use std::sync::{Arc, LazyLock};

/// Rust-only (performance divergence): controls whole-root and per-script caching in
/// `GatherGetterAndSetterProperties` (`CLOSURE_RS_GATHER_ACCESSORS_CACHE=off|verify`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum AccessorCacheMode {
    On,
    Off,
    Verify,
}

static ACCESSOR_CACHE_MODE: LazyLock<AccessorCacheMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_GATHER_ACCESSORS_CACHE").as_deref() {
            Ok("off") => AccessorCacheMode::Off,
            Ok("verify") => AccessorCacheMode::Verify,
            _ => AccessorCacheMode::On,
        },
    );

type AccessorEntry = (JsString, PropertyAccessKind);
type AccessorList = Box<[AccessorEntry]>;
type StampedAccessors = (DeepFunctionStamp, AccessorList);
type CachedNodeAccessors = (NodeId, DeepFunctionStamp, AccessorList);

/// Rust-only (performance divergence): compiler-owned per-script and whole-root cache of
/// getter/setter property definitions, keyed by `SyntacticScopeCache` structural stamps so
/// repeated `GatherGetterAndSetterProperties::update` calls skip unchanged scripts and no-op
/// refreshes in O(1). Late post-optimization passes (`LifeCycleStage::NORMALIZED_OBFUSCATED`,
/// such as `RenameProperties` and ADVANCED `ConvertToDottedProperties`, or post-`Denormalize`
/// `LifeCycleStage::RAW` after `NORMALIZED`, such as SIMPLE `ConvertToDottedProperties`) bypass
/// `SyntacticScopeCache` and run `gather_direct` directly so they never pay to drain hundreds of
/// thousands of late property/variable-rename mutations that no later scope-cached pass will read.
#[derive(Default)]
pub(crate) struct GetterSetterCache {
    resets: u32,
    saw_normalized: bool,
    last_root: Option<(
        NodeId,
        DeepFunctionStamp,
        IndexMap<JsString, PropertyAccessKind>,
    )>,
    last_summary: Option<(NodeId, DeepFunctionStamp, Arc<AccessorSummary>)>,
    per_script: LookupMap<NodeId, StampedAccessors>,
}

impl GetterSetterCache {
    fn sync_resets(&mut self, resets: u32) {
        if self.resets != resets {
            self.resets = resets;
            self.last_root = None;
            self.last_summary = None;
            self.per_script.clear();
        }
    }

    #[inline]
    fn should_bypass_scope_cache(
        &mut self,
        stage: crate::abstract_compiler::LifeCycleStage,
    ) -> bool {
        if stage.is_normalized_obfuscated() {
            self.saw_normalized = true;
            return true;
        }
        if stage.is_normalized() {
            self.saw_normalized = true;
            return false;
        }
        self.saw_normalized && stage == crate::abstract_compiler::LifeCycleStage::RAW
    }
}

/// Finds all getters and setters in the compilation (Java `CompilerPass`).
pub struct GatherGetterAndSetterProperties;

impl GatherGetterAndSetterProperties {
    // port: GatherGetterAndSetterProperties#GatherGetterAndSetterProperties
    pub fn new() -> Self {
        Self
    }

    // port: GatherGetterAndSetterProperties#update
    pub fn update(compiler: &mut AbstractCompiler, externs: NodeId, root: NodeId) {
        // Java scans the live externs and sources anew, including for callers that provided
        // different roots or changed a descriptor between optimizer passes.
        check_state!(externs.get_parent(compiler) == root.get_parent(compiler));
        if !compiler
            .get_options()
            .get_assume_properties_are_statically_analyzable()
        {
            compiler.set_accessor_summary(Arc::new(
                AccessorSummary::create_assuming_always_getter_and_setter(),
            ));
            return;
        }
        let parent = externs.get_parent(compiler).unwrap();
        let quick_mode = quick_pass_fast_mode();
        let cache_mode = *ACCESSOR_CACHE_MODE;
        let can_cache = quick_mode == QuickPassFastMode::On
            && cache_mode == AccessorCacheMode::On
            && compiler
                .get_options()
                .get_synthetic_block_start_marker()
                .is_none();
        if can_cache {
            let stage = compiler.get_life_cycle_stage();
            if compiler
                .remove_unused_code_cache
                .getter_setter_cache
                .should_bypass_scope_cache(stage)
            {
                let accessor_summary =
                    AccessorSummary::create(Self::gather_direct(&compiler.ast, parent));
                compiler.set_accessor_summary(Arc::new(accessor_summary));
                return;
            }
            let root_stamp = SyntacticScopeCache::deep_function_stamp(compiler, parent);
            let resets = SyntacticScopeCache::change_clock(compiler).2;
            let cache = &mut compiler.remove_unused_code_cache.getter_setter_cache;
            cache.sync_resets(resets);
            if let Some((cached_root, cached_stamp, ref cached_summary)) = cache.last_summary
                && cached_root == parent
                && cached_stamp.structural_eq(root_stamp)
            {
                let summary = Arc::clone(cached_summary);
                compiler.set_accessor_summary(summary);
                return;
            }
            let props = Self::gather_cached(compiler, parent, root_stamp, resets, false);
            let summary = Arc::new(AccessorSummary::create(props));
            compiler
                .remove_unused_code_cache
                .getter_setter_cache
                .last_summary = Some((parent, root_stamp, Arc::clone(&summary)));
            compiler.set_accessor_summary(summary);
            return;
        }
        let accessor_summary = AccessorSummary::create(Self::gather(compiler, parent));
        compiler.set_accessor_summary(Arc::new(accessor_summary));
    }

    /// Rust-only (performance divergence): updates the `AccessorSummary` using JS-root accessors
    /// already collected by `ConvertToDottedProperties` during its own walk of `root` (when zero
    /// `COMPUTED_PROP` or `Object.{defineProperty,defineProperties,create}` `GETELEM` nodes
    /// changed), scanning only `externs` directly (bundled extern prefixes are skipped in O(1) via
    /// `BundledScript`, and bypassing `SyntacticScopeCache` avoids draining late `RenameVars` /
    /// `Denormalize` mutations from `root`).
    pub(crate) fn update_with_precomputed_js(
        compiler: &mut AbstractCompiler,
        externs: NodeId,
        root: NodeId,
        js_accessors: Vec<(JsString, PropertyAccessKind)>,
    ) {
        check_state!(externs.get_parent(compiler) == root.get_parent(compiler));
        let mut properties = Self::gather_direct(&compiler.ast, externs);
        for (name, kind) in js_accessors {
            Self::merge_entry(&mut properties, name, kind);
        }
        compiler.set_accessor_summary(Arc::new(AccessorSummary::create(properties)));
    }

    // port: GatherGetterAndSetterProperties#gather
    pub fn gather(
        compiler: &mut AbstractCompiler,
        root: NodeId,
    ) -> IndexMap<JsString, PropertyAccessKind> {
        let mode = quick_pass_fast_mode();
        let can_fast = mode != QuickPassFastMode::Off
            && compiler
                .get_options_opt()
                .is_none_or(|options| options.get_synthetic_block_start_marker().is_none());
        if !can_fast {
            let mut gather_callback = GatherCallback::default();
            NodeTraversal::traverse(compiler, root, &mut gather_callback);
            return gather_callback.properties;
        }
        let cache_mode = *ACCESSOR_CACHE_MODE;
        let stage = compiler.get_life_cycle_stage();
        let properties = if cache_mode == AccessorCacheMode::Off
            || compiler
                .remove_unused_code_cache
                .getter_setter_cache
                .should_bypass_scope_cache(stage)
        {
            Self::gather_direct(&compiler.ast, root)
        } else {
            let root_stamp = SyntacticScopeCache::deep_function_stamp(compiler, root);
            let resets = SyntacticScopeCache::change_clock(compiler).2;
            Self::gather_cached(compiler, root, root_stamp, resets, true)
        };
        if mode == QuickPassFastMode::Verify || cache_mode == AccessorCacheMode::Verify {
            let mut legacy = GatherCallback::default();
            NodeTraversal::traverse(compiler, root, &mut legacy);
            assert!(
                properties.iter().eq(legacy.properties.iter()),
                "GatherGetterAndSetterProperties verify mismatch"
            );
        }
        properties
    }

    #[inline]
    fn merge_entry(
        properties: &mut IndexMap<JsString, PropertyAccessKind>,
        property: JsString,
        kind: PropertyAccessKind,
    ) {
        match properties.get_mut(&property) {
            Some(existing) => *existing = existing.union_with(kind),
            None => {
                properties.insert(property, kind);
            }
        }
    }

    /// Rust-only: inspects a `Token::CALL` node for
    /// `Object.{defineProperty,defineProperties,create}` descriptors.
    #[inline]
    pub(crate) fn collect_accessors_from_call(
        ast: &Ast,
        n: NodeId,
        emit: &mut impl FnMut(JsString, PropertyAccessKind),
    ) {
        if let Some(first_child) = n.get_first_child(ast) {
            Self::collect_accessors_from_call_with_callee(ast, n, first_child, emit);
        }
    }

    #[inline]
    fn collect_accessors_from_call_with_callee(
        ast: &Ast,
        n: NodeId,
        getprop: NodeId,
        emit: &mut impl FnMut(JsString, PropertyAccessKind),
    ) {
        // Reject non-matching property names in O(1) before checking `Object.*` helpers.
        if Self::may_be_descriptor_helper(ast, getprop) {
            if NodeUtil::is_object_define_property_definition(ast, n) {
                Self::emit_define_property(ast, n, emit);
            } else if NodeUtil::is_object_define_properties_definition(ast, n)
                || NodeUtil::is_object_create_with_properties_definition(ast, n)
            {
                Self::emit_define_properties(ast, n, emit);
            }
        }
    }

    #[inline]
    fn collect_accessors_from_node(
        ast: &Ast,
        n: NodeId,
        emit: &mut impl FnMut(JsString, PropertyAccessKind),
    ) {
        match n.get_token(ast) {
            Token::GETTER_DEF => {
                emit(n.get_string(ast), PropertyAccessKind::GETTER_ONLY);
            }
            Token::SETTER_DEF => {
                emit(n.get_string(ast), PropertyAccessKind::SETTER_ONLY);
            }
            Token::CALL => Self::collect_accessors_from_call(ast, n, emit),
            _ => {}
        }
    }

    fn emit_descriptor(
        ast: &Ast,
        property_name: &JsString,
        descriptor: NodeId,
        emit: &mut impl FnMut(JsString, PropertyAccessKind),
    ) {
        let mut key = descriptor.get_first_child(ast);
        while let Some(k) = key {
            if k.is_string_key(ast) || k.is_member_function_def(ast) {
                let s = k.get_string_ref(ast);
                if s == "get" {
                    emit(property_name.clone(), PropertyAccessKind::GETTER_ONLY);
                } else if s == "set" {
                    emit(property_name.clone(), PropertyAccessKind::SETTER_ONLY);
                }
            }
            key = k.get_next(ast);
        }
    }

    fn emit_define_property(
        ast: &Ast,
        define_property_call: NodeId,
        emit: &mut impl FnMut(JsString, PropertyAccessKind),
    ) {
        let property_name_node = define_property_call.get_child_at_index(ast, 2).unwrap();
        let descriptor = define_property_call.get_child_at_index(ast, 3).unwrap();
        if !property_name_node.is_string_lit(ast) || !descriptor.is_object_lit(ast) {
            return;
        }
        let property_name = property_name_node.get_string(ast);
        Self::emit_descriptor(ast, &property_name, descriptor, emit);
    }

    fn emit_define_properties(
        ast: &Ast,
        define_properties_call: NodeId,
        emit: &mut impl FnMut(JsString, PropertyAccessKind),
    ) {
        let props = define_properties_call.get_child_at_index(ast, 2).unwrap();
        if !props.is_object_lit(ast) {
            return;
        }
        let mut prop = props.get_first_child(ast);
        while let Some(p) = prop {
            if p.is_string_key(ast)
                && p.has_one_child(ast)
                && p.get_first_child(ast).unwrap().is_object_lit(ast)
            {
                let property_name = p.get_string(ast);
                let descriptor = p.get_first_child(ast).unwrap();
                Self::emit_descriptor(ast, &property_name, descriptor, emit);
            }
            prop = p.get_next(ast);
        }
    }

    /// `walk_subtree` for a whole statement or script. Before the optimization loops no subtree
    /// token groups say what a subtree has, so a skim looks for the nodes that can give an entry
    /// first; most statements have none, and the walk in traversal order is not needed.
    fn walk_item(ast: &Ast, n: NodeId, out: &mut Vec<(JsString, PropertyAccessKind)>) {
        static SOURCES: TokenSet =
            TokenSet::of(&[Token::GETTER_DEF, Token::SETTER_DEF, Token::CALL]);
        if !n.subtree_tokens(ast).is_known()
            && !n.subtree_has(ast, &SOURCES, |c, token| {
                token != Token::CALL
                    || c.get_first_child(ast)
                        .is_some_and(|callee| Self::may_be_descriptor_helper(ast, callee))
            })
        {
            return;
        }
        Self::walk_subtree(ast, n, out);
    }

    /// Whether `callee` has the name of an `Object.*` function that takes descriptors.
    #[inline]
    fn may_be_descriptor_helper(ast: &Ast, callee: NodeId) -> bool {
        callee.is_get_prop(ast) && {
            let units = callee.get_string_ref(ast).as_units();
            // `"create"` = 6, `"defineProperty"` = 14, `"defineProperties"` = 16.
            matches!(units.len(), 6 | 14 | 16)
                && matches!(units[0], 0x64 /* d */ | 0x63 /* c */)
        }
    }

    fn walk_subtree(ast: &Ast, n: NodeId, out: &mut Vec<(JsString, PropertyAccessKind)>) {
        if !n.subtree_tokens(ast).may_have_accessors() {
            return;
        }
        let has_get_set =
            ast.has_seen_token(Token::GETTER_DEF) || ast.has_seen_token(Token::SETTER_DEF);
        if let Some(first_child) = n.get_first_child(ast) {
            match (ast.has_seen_token(Token::CLASS_MEMBERS), has_get_set) {
                (false, false) => {
                    Self::walk_nonleaf_inner::<false, false>(ast, n, first_child, out);
                }
                (false, true) => {
                    Self::walk_nonleaf_inner::<false, true>(ast, n, first_child, out);
                }
                (true, false) => {
                    Self::walk_nonleaf_inner::<true, false>(ast, n, first_child, out);
                }
                (true, true) => {
                    Self::walk_nonleaf_inner::<true, true>(ast, n, first_child, out);
                }
            }
        } else if has_get_set {
            let tok = n.get_token(ast);
            if tok == Token::GETTER_DEF {
                out.push((n.get_string(ast), PropertyAccessKind::GETTER_ONLY));
            } else if tok == Token::SETTER_DEF {
                out.push((n.get_string(ast), PropertyAccessKind::SETTER_ONLY));
            }
        }
    }

    fn walk_nonleaf_inner<const HAS_CLASS_MEMBERS: bool, const HAS_GET_SET: bool>(
        ast: &Ast,
        n: NodeId,
        first_child: NodeId,
        out: &mut Vec<(JsString, PropertyAccessKind)>,
    ) {
        if HAS_CLASS_MEMBERS && n.get_token(ast) == Token::CLASS_MEMBERS {
            // Exact `NodeTraversal::handle_class_members` order: computed keys first, then
            // member values and other members.
            let mut child = Some(first_child);
            while let Some(c) = child {
                let next = c.get_next(ast);
                if c.is_computed_prop(ast) || c.is_computed_field_def(ast) {
                    Self::walk_subtree(ast, c.get_first_child(ast).unwrap(), out);
                }
                child = next;
            }
            let mut child = Some(first_child);
            while let Some(c) = child {
                let next = c.get_next(ast);
                match c.get_token(ast) {
                    Token::COMPUTED_PROP => {
                        Self::walk_subtree(ast, c.get_last_child(ast).unwrap(), out);
                    }
                    Token::COMPUTED_FIELD_DEF => {
                        if c.has_two_children(ast) {
                            Self::walk_subtree(ast, c.get_last_child(ast).unwrap(), out);
                        }
                    }
                    _ => Self::walk_subtree(ast, c, out),
                }
                child = next;
            }
            return;
        }
        let mut child = Some(first_child);
        while let Some(c) = child {
            let next = c.get_next(ast);
            if !c.subtree_tokens(ast).may_have_accessors() {
                child = next;
                continue;
            }
            if let Some(gc) = c.get_first_child(ast) {
                if !HAS_CLASS_MEMBERS && !HAS_GET_SET {
                    // Rust-only (performance divergence): inline 1-leaf and 2-leaf expression
                    // fast path (`a.b`, `this.b`, `a + b`, `a = 0`, `a[i]`, `!x`, `return x`) so
                    // we skip recursive stack frames for nodes that cannot contain any `CALL`.
                    if c.get_token(ast) != Token::CALL && gc.get_first_child(ast).is_none() {
                        match gc.get_next(ast) {
                            None => {
                                child = next;
                                continue;
                            }
                            Some(gc2)
                                if gc2.get_next(ast).is_none()
                                    && gc2.get_first_child(ast).is_none() =>
                            {
                                child = next;
                                continue;
                            }
                            _ => {}
                        }
                    }
                }
                Self::walk_nonleaf_inner::<HAS_CLASS_MEMBERS, HAS_GET_SET>(ast, c, gc, out);
            } else if HAS_GET_SET {
                let ctok = c.get_token(ast);
                if ctok == Token::GETTER_DEF {
                    out.push((c.get_string(ast), PropertyAccessKind::GETTER_ONLY));
                } else if ctok == Token::SETTER_DEF {
                    out.push((c.get_string(ast), PropertyAccessKind::SETTER_ONLY));
                }
            }
            child = next;
        }
        let tok = n.get_token(ast);
        if HAS_GET_SET {
            match tok {
                Token::GETTER_DEF => {
                    out.push((n.get_string(ast), PropertyAccessKind::GETTER_ONLY));
                }
                Token::SETTER_DEF => {
                    out.push((n.get_string(ast), PropertyAccessKind::SETTER_ONLY));
                }
                Token::CALL => {
                    Self::collect_accessors_from_call_with_callee(
                        ast,
                        n,
                        first_child,
                        &mut |k, v| {
                            out.push((k, v));
                        },
                    );
                }
                _ => {}
            }
        } else if tok == Token::CALL {
            Self::collect_accessors_from_call_with_callee(ast, n, first_child, &mut |k, v| {
                out.push((k, v));
            });
        }
    }

    fn collect_live_scripts(
        ast: &Ast,
        node: NodeId,
        scripts: &mut Vec<(NodeId, Option<NodeId>, usize)>,
        total_chars: &mut usize,
    ) {
        if node.is_root(ast) {
            let mut child = node.get_first_child(ast);
            while let Some(c) = child {
                Self::collect_live_scripts(ast, c, scripts, total_chars);
                child = c.get_next(ast);
            }
            return;
        }
        if node.is_script(ast) {
            if Platform::is_thread_interrupted() {
                panic!("java.lang.InterruptedException");
            }
            if !node.subtree_tokens(ast).may_have_accessors() {
                return;
            }
            // Rust-only (performance divergence): renaming a plain parameter cannot
            // introduce an accessor or change the callee of an Object.* call.
            if let Some(record) = ast.parsed_script_record_with_generated::<BundledScript>(
                node,
                SnapshotUse::SyntaxAndNonParamNames,
            ) {
                let suffix = record.rest;
                if suffix.is_some() {
                    let mut c = suffix;
                    let mut ch = 0usize;
                    while let Some(s) = c {
                        ch = ch.saturating_add(s.get_length(ast).max(0) as usize);
                        c = s.get_next(ast);
                    }
                    *total_chars = total_chars.saturating_add(ch);
                    scripts.push((node, suffix, ch));
                }
                return;
            }
            if node.get_first_child(ast).is_some() {
                let ch = node.get_length(ast).max(0) as usize;
                *total_chars = total_chars.saturating_add(ch);
                scripts.push((node, None, ch));
            }
            return;
        }
        let ch = node.get_length(ast).max(0) as usize;
        *total_chars = total_chars.saturating_add(ch);
        scripts.push((node, None, ch));
    }

    fn gather_direct(ast: &Ast, root: NodeId) -> IndexMap<JsString, PropertyAccessKind> {
        let mut live_scripts = Vec::new();
        let mut walk_chars = 0usize;
        Self::collect_live_scripts(ast, root, &mut live_scripts, &mut walk_chars);
        let mut properties = IndexMap::<JsString, PropertyAccessKind>::default();
        if live_scripts.is_empty() {
            return properties;
        }
        if walk_chars < 500_000 {
            let mut entries = Vec::new();
            for (node, suffix, _) in live_scripts {
                if let Some(first_new) = suffix {
                    let mut c = Some(first_new);
                    while let Some(s) = c {
                        Self::walk_subtree(ast, s, &mut entries);
                        c = s.get_next(ast);
                    }
                } else {
                    Self::walk_subtree(ast, node, &mut entries);
                }
            }
            for (name, kind) in entries {
                Self::merge_entry(&mut properties, name, kind);
            }
            return properties;
        }

        let script_count = live_scripts.len();
        let mut walk_items = Vec::with_capacity(script_count);
        for (node, suffix, ch) in live_scripts {
            if let Some(first_new) = suffix {
                let mut c = Some(first_new);
                while let Some(s) = c {
                    push_split_stmt_postorder(ast, s, true, Some(node), 0, &mut walk_items);
                    c = s.get_next(ast);
                }
            } else if node.is_script(ast)
                && (script_count < 32 || (ch >= 64_000 && ch.saturating_mul(8) >= walk_chars))
            {
                match node.get_first_child(ast) {
                    Some(body) if body.is_module_body(ast) => {
                        let mut c = body.get_first_child(ast);
                        while let Some(s) = c {
                            push_split_stmt_postorder(
                                ast,
                                s,
                                false,
                                Some(node),
                                0,
                                &mut walk_items,
                            );
                            c = s.get_next(ast);
                        }
                    }
                    _ => {
                        let mut c = node.get_first_child(ast);
                        while let Some(s) = c {
                            push_split_stmt_postorder(ast, s, true, Some(node), 0, &mut walk_items);
                            c = s.get_next(ast);
                        }
                    }
                }
            } else {
                walk_items.push(PostOrderWalkItem {
                    node,
                    descend: true,
                    in_global_hoist: true,
                    script: node.is_script(ast).then_some(node),
                    chars: ch,
                });
            }
        }

        let threads = parallel_thread_count_for_chars(walk_items.len(), 4, walk_chars, 250_000, 8);
        let entries = collect_postorder_in_parallel(
            "closure-accessors",
            threads,
            &walk_items,
            |item, out| {
                if item.descend {
                    Self::walk_item(ast, item.node, out);
                } else {
                    Self::collect_accessors_from_node(ast, item.node, &mut |k, v| out.push((k, v)));
                }
            },
        );
        for (name, kind) in entries {
            Self::merge_entry(&mut properties, name, kind);
        }
        properties
    }

    /// Rust-only (performance divergence): change-stamp-cached `gather` that skips the entire
    /// tree when `root`'s deep structural stamp is unchanged and otherwise re-walks only scripts
    /// whose own deep structural stamp changed since the previous scan.
    fn gather_cached(
        compiler: &mut AbstractCompiler,
        root: NodeId,
        root_stamp: DeepFunctionStamp,
        resets: u32,
        store_last_root: bool,
    ) -> IndexMap<JsString, PropertyAccessKind> {
        {
            let cache = &mut compiler.remove_unused_code_cache.getter_setter_cache;
            cache.sync_resets(resets);
            if let Some((cached_root, cached_stamp, ref cached_props)) = cache.last_root
                && cached_root == root
                && cached_stamp.structural_eq(root_stamp)
            {
                return cached_props.clone();
            }
        }

        let mut live_scripts = Vec::new();
        let mut walk_chars = 0usize;
        Self::collect_live_scripts(&compiler.ast, root, &mut live_scripts, &mut walk_chars);
        let mut properties = IndexMap::<JsString, PropertyAccessKind>::default();
        if live_scripts.is_empty() {
            if store_last_root {
                compiler
                    .remove_unused_code_cache
                    .getter_setter_cache
                    .last_root = Some((root, root_stamp, properties.clone()));
            }
            return properties;
        }

        // Partition `live_scripts` into unchanged cached scripts vs scripts/nodes to walk.
        struct MissUnit {
            live_idx: usize,
            node: NodeId,
            suffix: Option<NodeId>,
            chars: usize,
            cacheable_stamp: Option<DeepFunctionStamp>,
        }
        let mut misses: Vec<MissUnit> = Vec::new();
        let mut miss_chars = 0usize;
        {
            let ast = &compiler.ast;
            let scope_cache = &compiler.syntactic_scope_cache;
            let per_script = &compiler
                .remove_unused_code_cache
                .getter_setter_cache
                .per_script;
            for (live_idx, &(node, suffix, ch)) in live_scripts.iter().enumerate() {
                if node.is_script(ast) && suffix.is_none() {
                    let stamp = scope_cache.recorded_deep_stamp(node);
                    if per_script
                        .get(&node)
                        .is_some_and(|&(cached_stamp, _)| cached_stamp.structural_eq(stamp))
                    {
                        continue;
                    }
                    miss_chars = miss_chars.saturating_add(ch);
                    misses.push(MissUnit {
                        live_idx,
                        node,
                        suffix: None,
                        chars: ch,
                        cacheable_stamp: Some(stamp),
                    });
                } else {
                    miss_chars = miss_chars.saturating_add(ch);
                    misses.push(MissUnit {
                        live_idx,
                        node,
                        suffix,
                        chars: ch,
                        cacheable_stamp: None,
                    });
                }
            }
        }

        let mut ephemeral: LookupMap<usize, Vec<(JsString, PropertyAccessKind)>> =
            LookupMap::default();
        if !misses.is_empty() {
            if miss_chars < 500_000 {
                let mut raw = Vec::new();
                let mut dedup: IndexMap<JsString, PropertyAccessKind> = IndexMap::default();
                let mut newly_cached: Vec<CachedNodeAccessors> = Vec::new();
                {
                    let ast = &compiler.ast;
                    for miss in misses {
                        raw.clear();
                        if let Some(first_new) = miss.suffix {
                            let mut c = Some(first_new);
                            while let Some(s) = c {
                                Self::walk_subtree(ast, s, &mut raw);
                                c = s.get_next(ast);
                            }
                        } else {
                            Self::walk_subtree(ast, miss.node, &mut raw);
                        }
                        if let Some(stamp) = miss.cacheable_stamp {
                            if raw.is_empty() {
                                newly_cached.push((miss.node, stamp, Box::default()));
                            } else {
                                dedup.clear();
                                for (name, kind) in raw.drain(..) {
                                    Self::merge_entry(&mut dedup, name, kind);
                                }
                                let boxed: AccessorList = dedup.drain(..).collect();
                                newly_cached.push((miss.node, stamp, boxed));
                            }
                        } else if !raw.is_empty() {
                            ephemeral.insert(miss.live_idx, std::mem::take(&mut raw));
                        }
                    }
                }
                let gs_cache = &mut compiler.remove_unused_code_cache.getter_setter_cache;
                for (node, stamp, boxed) in newly_cached {
                    gs_cache.per_script.insert(node, (stamp, boxed));
                }
            } else {
                let ast = &compiler.ast;
                let miss_count = misses.len();
                let mut walk_items = Vec::with_capacity(miss_count);
                let mut item_miss_idx: Vec<usize> = Vec::with_capacity(miss_count);
                for (miss_idx, miss) in misses.iter().enumerate() {
                    if let Some(first_new) = miss.suffix {
                        let mut c = Some(first_new);
                        while let Some(s) = c {
                            push_split_stmt_postorder(
                                ast,
                                s,
                                true,
                                Some(miss.node),
                                0,
                                &mut walk_items,
                            );
                            c = s.get_next(ast);
                        }
                    } else if miss.node.is_script(ast)
                        && (miss_count < 32
                            || (miss.chars >= 64_000 && miss.chars.saturating_mul(8) >= miss_chars))
                    {
                        match miss.node.get_first_child(ast) {
                            Some(body) if body.is_module_body(ast) => {
                                let mut c = body.get_first_child(ast);
                                while let Some(s) = c {
                                    push_split_stmt_postorder(
                                        ast,
                                        s,
                                        false,
                                        Some(miss.node),
                                        0,
                                        &mut walk_items,
                                    );
                                    c = s.get_next(ast);
                                }
                            }
                            _ => {
                                let mut c = miss.node.get_first_child(ast);
                                while let Some(s) = c {
                                    push_split_stmt_postorder(
                                        ast,
                                        s,
                                        true,
                                        Some(miss.node),
                                        0,
                                        &mut walk_items,
                                    );
                                    c = s.get_next(ast);
                                }
                            }
                        }
                    } else {
                        walk_items.push(PostOrderWalkItem {
                            node: miss.node,
                            descend: true,
                            in_global_hoist: true,
                            script: miss.node.is_script(ast).then_some(miss.node),
                            chars: miss.chars,
                        });
                    }
                    item_miss_idx.resize(walk_items.len(), miss_idx);
                }
                let mut order: Vec<usize> = (0..walk_items.len()).collect();
                order.sort_unstable_by_key(|&i| std::cmp::Reverse(walk_items[i].chars));
                let threads =
                    parallel_thread_count_for_chars(order.len(), 4, miss_chars, 250_000, 8);
                let raw_per_item = crate::parallel_parse::run_scoped_indexed(
                    "closure-accessors",
                    threads,
                    &order,
                    |_, &orig_idx| -> Option<(usize, usize, Vec<AccessorEntry>)> {
                        let item = &walk_items[orig_idx];
                        let mut out = Vec::new();
                        if item.descend {
                            Self::walk_item(ast, item.node, &mut out);
                        } else {
                            Self::collect_accessors_from_node(ast, item.node, &mut |k, v| {
                                out.push((k, v));
                            });
                        }
                        if out.is_empty() {
                            None
                        } else {
                            Some((orig_idx, item_miss_idx[orig_idx], out))
                        }
                    },
                );
                let mut ordered: Vec<(usize, usize, Vec<AccessorEntry>)> = Vec::new();
                for bucket in raw_per_item {
                    for (_, entry) in bucket {
                        ordered.push(entry);
                    }
                }
                ordered.sort_unstable_by_key(|(orig_idx, _, _)| *orig_idx);
                let mut miss_dedup: Vec<IndexMap<JsString, PropertyAccessKind>> =
                    (0..miss_count).map(|_| IndexMap::default()).collect();
                for (_, miss_idx, chunk) in ordered {
                    let map = &mut miss_dedup[miss_idx];
                    for (name, kind) in chunk {
                        Self::merge_entry(map, name, kind);
                    }
                }
                let gs_cache = &mut compiler.remove_unused_code_cache.getter_setter_cache;
                for (miss, mut map) in misses.into_iter().zip(miss_dedup) {
                    if let Some(stamp) = miss.cacheable_stamp {
                        let boxed: AccessorList = if map.is_empty() {
                            Box::default()
                        } else {
                            map.drain(..).collect()
                        };
                        gs_cache.per_script.insert(miss.node, (stamp, boxed));
                    } else if !map.is_empty() {
                        ephemeral.insert(miss.live_idx, map.drain(..).collect());
                    }
                }
            }
        }

        {
            let ast = &compiler.ast;
            let per_script = &compiler
                .remove_unused_code_cache
                .getter_setter_cache
                .per_script;
            for (live_idx, &(node, suffix, _)) in live_scripts.iter().enumerate() {
                if node.is_script(ast) && suffix.is_none() {
                    if let Some((_, entries)) = per_script.get(&node) {
                        for (name, kind) in entries {
                            Self::merge_entry(&mut properties, name.clone(), *kind);
                        }
                    }
                } else if let Some(entries) = ephemeral.get(&live_idx) {
                    for (name, kind) in entries {
                        Self::merge_entry(&mut properties, name.clone(), *kind);
                    }
                }
            }
        }

        if store_last_root {
            compiler
                .remove_unused_code_cache
                .getter_setter_cache
                .last_root = Some((root, root_stamp, properties.clone()));
        }
        properties
    }
}

impl Default for GatherGetterAndSetterProperties {
    fn default() -> Self {
        Self::new()
    }
}

impl CompilerPass for GatherGetterAndSetterProperties {
    // port: GatherGetterAndSetterProperties#process
    fn process(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, root: NodeId) {
        Self::update(compiler, externs, root);
    }
}

// port: GatherGetterAndSetterProperties.GatherCallback
#[derive(Default)]
struct GatherCallback {
    properties: IndexMap<JsString, PropertyAccessKind>,
}

impl GatherCallback {
    // port: GatherGetterAndSetterProperties.GatherCallback#record
    fn record(&mut self, property: JsString, kind: PropertyAccessKind) {
        GatherGetterAndSetterProperties::merge_entry(&mut self.properties, property, kind);
    }

    // port: GatherGetterAndSetterProperties.GatherCallback#recordGetterDef
    fn record_getter_def(&mut self, ast: &Ast, getter_def: NodeId) {
        check_state!(getter_def.is_getter_def(ast));
        let name = getter_def.get_string(ast);
        self.record(name, PropertyAccessKind::GETTER_ONLY);
    }

    // port: GatherGetterAndSetterProperties.GatherCallback#recordSetterDef
    fn record_setter_def(&mut self, ast: &Ast, setter_def: NodeId) {
        check_state!(setter_def.is_setter_def(ast));
        let name = setter_def.get_string(ast);
        self.record(name, PropertyAccessKind::SETTER_ONLY);
    }

    // port: GatherGetterAndSetterProperties.GatherCallback#visitDescriptor
    fn visit_descriptor(&mut self, ast: &Ast, property_name: &JsString, descriptor: NodeId) {
        let mut key = descriptor.get_first_child(ast);
        while let Some(k) = key {
            if k.is_string_key(ast) || k.is_member_function_def(ast) {
                if k.get_string_ref(ast) == "get" {
                    self.record(property_name.clone(), PropertyAccessKind::GETTER_ONLY);
                } else if k.get_string_ref(ast) == "set" {
                    self.record(property_name.clone(), PropertyAccessKind::SETTER_ONLY);
                }
            }
            key = k.get_next(ast);
        }
    }

    // port: GatherGetterAndSetterProperties.GatherCallback#visitDefineProperty
    fn visit_define_property(&mut self, ast: &Ast, define_property_call: NodeId) {
        let property_name_node = define_property_call.get_child_at_index(ast, 2).unwrap();
        let descriptor = define_property_call.get_child_at_index(ast, 3).unwrap();
        if !property_name_node.is_string_lit(ast) || !descriptor.is_object_lit(ast) {
            return;
        }
        let property_name = property_name_node.get_string(ast);
        self.visit_descriptor(ast, &property_name, descriptor);
    }

    // port: GatherGetterAndSetterProperties.GatherCallback#visitDefineProperties
    fn visit_define_properties(&mut self, ast: &Ast, define_properties_call: NodeId) {
        let props = define_properties_call.get_child_at_index(ast, 2).unwrap();
        if !props.is_object_lit(ast) {
            return;
        }
        let mut prop = props.get_first_child(ast);
        while let Some(p) = prop {
            if p.is_string_key(ast)
                && p.has_one_child(ast)
                && p.get_first_child(ast).unwrap().is_object_lit(ast)
            {
                let property_name = p.get_string(ast);
                let descriptor = p.get_first_child(ast).unwrap();
                self.visit_descriptor(ast, &property_name, descriptor);
            }
            prop = p.get_next(ast);
        }
    }
}

impl Callback for GatherCallback {
    // port: NodeTraversal.AbstractPostOrderCallback#shouldTraverse
    fn should_traverse(
        &mut self,
        _t: &mut NodeTraversal<'_>,
        _n: NodeId,
        _parent: Option<NodeId>,
    ) -> bool {
        true
    }

    // port: GatherGetterAndSetterProperties.GatherCallback#visit
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, _parent: Option<NodeId>) {
        match n.get_token(t) {
            Token::GETTER_DEF => self.record_getter_def(t, n),
            Token::SETTER_DEF => self.record_setter_def(t, n),
            Token::CALL => {
                if NodeUtil::is_object_define_property_definition(t, n) {
                    self.visit_define_property(t, n);
                } else if NodeUtil::is_object_define_properties_definition(t, n)
                    || NodeUtil::is_object_create_with_properties_definition(t, n)
                {
                    self.visit_define_properties(t, n);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Compiler, compiler_options::CompilerOptions, source_file::SourceFile};
    use closure_resources::compiler_options::Environment;
    use closure_rhino::ir::IR;

    fn gather_both(compiler: &mut Compiler, root: NodeId) -> Vec<(String, PropertyAccessKind)> {
        let selected = GatherGetterAndSetterProperties::gather(compiler, root);
        let mut full = GatherCallback::default();
        NodeTraversal::traverse(compiler, root, &mut full);
        assert!(selected.iter().eq(full.properties.iter()));
        selected
            .into_iter()
            .map(|(name, kind)| (name.to_string(), kind))
            .collect()
    }

    #[test]
    fn bundled_externs_have_no_getters_or_setters() {
        let mut compiler = Compiler::new();
        let externs: Vec<Arc<SourceFile>> = SourceFile::bundled_externs(Environment::BROWSER)
            .into_iter()
            .map(Arc::new)
            .collect();
        compiler.init(&externs, &[], CompilerOptions::new());
        compiler.parse();
        let externs_root = compiler.get_externs_root().unwrap();
        let mut full = GatherCallback::default();
        NodeTraversal::traverse(&mut compiler, externs_root, &mut full);
        assert!(
            full.properties.is_empty(),
            "Bundled browser externs unexpectedly contain getter/setter properties: {:?}",
            full.properties
        );
    }

    #[test]
    fn indexed_refresh_keeps_computed_member_order() {
        let mut compiler = Compiler::new();
        let script = compiler.parse_test_code(
            r#"
          const o = {get first() {}};
          class C {
            [Object.defineProperty({}, 'key1', {get() {}})]() {
              Object.defineProperty({}, 'body', {set(v) {}});
            }
            [Object.defineProperty({}, 'key2', {get() {}})]() {}
          }
          Object.create(null, {first: {set(v) {}}, last: {get() {}}});
          Object.defineProperties(o, {x: {get: f, set: g}});
          ignore(o);
        "#,
        );
        let root = IR::root(&mut compiler, &[script]);
        compiler.cached_subtree_size(root);
        use PropertyAccessKind::*;
        assert_eq!(
            gather_both(&mut compiler, root),
            [
                ("first".into(), GETTER_AND_SETTER),
                ("key1".into(), GETTER_ONLY),
                ("key2".into(), GETTER_ONLY),
                ("body".into(), SETTER_ONLY),
                ("last".into(), GETTER_ONLY),
                ("x".into(), GETTER_AND_SETTER)
            ]
        );
    }

    #[test]
    fn indexed_refresh_reads_unreported_edits_and_new_nodes() {
        let mut compiler = Compiler::new();
        let script = compiler.parse_test_code("Object.other({}, 'live', {get() {}});");
        let root = IR::root(&mut compiler, &[script]);
        let stmt = script.get_first_child(&compiler).unwrap();
        let call = stmt.get_first_child(&compiler).unwrap();
        let callee = call.get_first_child(&compiler).unwrap();
        compiler.cached_subtree_size(root);
        let old_name = IR::name(&mut compiler, "before");
        let other = IR::script(&mut compiler);
        assert!(gather_both(&mut compiler, root).is_empty());
        callee.set_string(&mut compiler, "defineProperty");
        assert_eq!(
            gather_both(&mut compiler, root),
            [("live".into(), PropertyAccessKind::GETTER_ONLY)]
        );
        old_name.set_token(&mut compiler, Token::SETTER_DEF);
        other.add_child_to_back(&mut compiler, old_name);
        root.add_child_to_front(&mut compiler, other);
        assert_eq!(gather_both(&mut compiler, root).len(), 2);
        old_name.set_string(&mut compiler, "live");
        assert_eq!(
            gather_both(&mut compiler, root),
            [("live".into(), PropertyAccessKind::GETTER_AND_SETTER)]
        );
        stmt.detach(&mut compiler);
        let new_site = compiler.new_string_with_token(Token::GETTER_DEF, "new");
        script.add_child_to_back(&mut compiler, new_site);
        assert_eq!(
            gather_both(&mut compiler, root),
            [
                ("live".into(), PropertyAccessKind::SETTER_ONLY),
                ("new".into(), PropertyAccessKind::GETTER_ONLY)
            ]
        );
    }
}
