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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit ab8910a:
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
};
use closure_rhino::fast_hash::IndexMap;
use closure_rhino::{
    check_state,
    js_string::JsString,
    node::{Ast, NodeId, SnapshotUse},
    token::Token,
};
use std::sync::Arc;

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
        let accessor_summary = if compiler
            .get_options()
            .get_assume_properties_are_statically_analyzable()
        {
            let parent = externs.get_parent(compiler).unwrap();
            AccessorSummary::create(Self::gather(compiler, parent))
        } else {
            AccessorSummary::create_assuming_always_getter_and_setter()
        };
        compiler.set_accessor_summary(Arc::new(accessor_summary));
    }

    /// Rust-only (performance divergence): updates the `AccessorSummary` using JS-root accessors
    /// already collected by `ConvertToDottedProperties` during its own walk of `root` (when zero
    /// `COMPUTED_PROP` or `Object.{defineProperty,defineProperties,create}` `GETELEM` nodes
    /// changed), scanning only `externs` (skipping unchanged bundled extern prefixes in O(1)).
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
        let properties = Self::gather_direct(&compiler.ast, root);
        if mode == QuickPassFastMode::Verify {
            let mut legacy = GatherCallback::default();
            NodeTraversal::traverse(compiler, root, &mut legacy);
            assert!(
                properties.iter().eq(legacy.properties.iter()),
                "CLOSURE_RS_QUICK_PASSES_FAST=verify: GatherGetterAndSetterProperties mismatch"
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
        if let Some(getprop) = n.get_first_child(ast)
            && getprop.is_get_prop(ast)
        {
            let units = getprop.get_string_ref(ast).as_units();
            if matches!(units.first().copied(), Some(0x64 /* d */ | 0x63 /* c */)) {
                if NodeUtil::is_object_define_property_definition(ast, n) {
                    Self::emit_define_property(ast, n, emit);
                } else if NodeUtil::is_object_define_properties_definition(ast, n)
                    || NodeUtil::is_object_create_with_properties_definition(ast, n)
                {
                    Self::emit_define_properties(ast, n, emit);
                }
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

    fn walk_subtree(ast: &Ast, n: NodeId, out: &mut Vec<(JsString, PropertyAccessKind)>) {
        let tok = n.get_token(ast);
        if tok == Token::SCRIPT {
            if Platform::is_thread_interrupted() {
                panic!("java.lang.InterruptedException");
            }
            // All embedded bundled browser externs are statically verified (and tested in
            // `bundled_externs_have_no_getters_or_setters`) to contain zero `GETTER_DEF`,
            // `SETTER_DEF`, or `Object.{defineProperty,defineProperties,create}` calls, so an
            // unchanged bundled extern prefix contributes zero entries.
            if let Some((_facts, suffix)) =
                ast.parsed_script_record::<BundledScript>(n, SnapshotUse::SyntaxAndNames)
            {
                let mut child = suffix;
                while let Some(c) = child {
                    let next = c.get_next(ast);
                    Self::walk_subtree(ast, c, out);
                    child = next;
                }
                return;
            }
        }
        if tok == Token::CLASS_MEMBERS {
            // Exact `NodeTraversal::handle_class_members` order: computed keys first, then
            // member values and other members.
            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                let next = c.get_next(ast);
                if c.is_computed_prop(ast) || c.is_computed_field_def(ast) {
                    Self::walk_subtree(ast, c.get_first_child(ast).unwrap(), out);
                }
                child = next;
            }
            let mut child = n.get_first_child(ast);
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
        let mut child = n.get_first_child(ast);
        while let Some(c) = child {
            let next = c.get_next(ast);
            Self::walk_subtree(ast, c, out);
            child = next;
        }
        match tok {
            Token::GETTER_DEF => out.push((n.get_string(ast), PropertyAccessKind::GETTER_ONLY)),
            Token::SETTER_DEF => out.push((n.get_string(ast), PropertyAccessKind::SETTER_ONLY)),
            Token::CALL => Self::collect_accessors_from_call(ast, n, &mut |k, v| out.push((k, v))),
            _ => {}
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
            if let Some((_facts, suffix)) =
                ast.parsed_script_record::<BundledScript>(node, SnapshotUse::SyntaxAndNames)
            {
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
                    Self::walk_subtree(ast, item.node, out);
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
        "#,
        );
        let root = IR::root(&mut compiler, &[script]);
        use PropertyAccessKind::*;
        assert_eq!(
            gather_both(&mut compiler, root),
            [
                ("first".into(), GETTER_AND_SETTER),
                ("key1".into(), GETTER_ONLY),
                ("key2".into(), GETTER_ONLY),
                ("body".into(), SETTER_ONLY),
                ("last".into(), GETTER_ONLY)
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
