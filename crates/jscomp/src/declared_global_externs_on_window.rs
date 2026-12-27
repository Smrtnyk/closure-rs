/*
 * Copyright 2004 The Closure Compiler Authors.
 * Copyright 2014 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/DeclaredGlobalExternsOnWindow.java,
//   src/com/google/javascript/jscomp/NodeTraversal.java.

//! Port of `DeclaredGlobalExternsOnWindow.java`.

use crate::abstract_compiler::AbstractCompiler;
use crate::compiler_pass::CompilerPass;
use crate::node_traversal::{Callback, NodeTraversal};
use crate::node_util::NodeUtil;
use crate::source_file::{bundled_externs::ScriptNames, bundled_script::BundledScript};
use closure_rhino::fast_hash::{IndexSet, LookupMap};
use closure_rhino::ir::IR;
use closure_rhino::js_string::JsString;
use closure_rhino::jsdoc_info::{Builder, JSDocInfo};
use closure_rhino::node::{Ast, NodeId, SnapshotUse};
use closure_rhino::rhino_string_pool::RhinoStringPool;
use std::ops::Range;
use std::sync::{Arc, LazyLock};

// port: DeclaredGlobalExternsOnWindow#WINDOW_NAME
const WINDOW_NAME: &str = "window";

static WINDOW_JS_STRING: LazyLock<JsString> =
    LazyLock::new(|| RhinoStringPool::add_or_get(WINDOW_NAME));

static WINDOW_EXTERNS_SUPPRESSIONS: LazyLock<IndexSet<JsString>> = LazyLock::new(|| {
    ["const", "duplicate"]
        .into_iter()
        .map(RhinoStringPool::add_or_get)
        .collect()
});

/// What is assigned to the property that `DeclaredGlobalExternsOnWindow` adds for a name.
enum NewValue {
    None,
    /// The name itself.
    Name,
    CloneOf(NodeId),
}

/// Rust-only (performance divergence): the JSDoc of the `window` properties for constructors and
/// interfaces, by their annotations.
#[derive(Default)]
struct ConstructorDocs([Option<Arc<JSDocInfo>>; 8]);

impl ConstructorDocs {
    fn get(&mut self, old_jsdoc_info: &JSDocInfo) -> Option<Arc<JSDocInfo>> {
        let index = usize::from(old_jsdoc_info.is_constructor())
            | usize::from(old_jsdoc_info.is_interface()) << 1
            | usize::from(old_jsdoc_info.uses_implicit_match()) << 2;
        let doc = &mut self.0[index];
        if doc.is_none() {
            let mut builder = DeclaredGlobalExternsOnWindow::constructor_doc(old_jsdoc_info);
            builder.record_suppressions(&WINDOW_EXTERNS_SUPPRESSIONS);
            *doc = builder.build_once();
        }
        doc.clone()
    }
}

/// Rust-only (performance divergence): caches copied `JSDocInfo`s (with `const`/`duplicate`
/// suppressions added) by source `Arc<JSDocInfo>` pointer identity so repeated shared bundled
/// extern docs (e.g. `@const`, `@type`) avoid rebuilding identical `JSDocInfo` objects.
#[derive(Default)]
struct WindowDocCache {
    constructors: ConstructorDocs,
    copied: LookupMap<usize, (Arc<JSDocInfo>, Option<Arc<JSDocInfo>>)>,
}

impl WindowDocCache {
    fn get_non_constructor(
        &mut self,
        old: &Arc<JSDocInfo>,
        is_enum: bool,
    ) -> Option<Arc<JSDocInfo>> {
        if !is_enum {
            let key = Arc::as_ptr(old) as usize;
            if let Some((_, cached)) = self.copied.get(&key) {
                return cached.clone();
            }
            let mut builder = Builder::copy_from(old);
            builder.record_suppressions(&WINDOW_EXTERNS_SUPPRESSIONS);
            let built = builder.build_once();
            self.copied.insert(key, (Arc::clone(old), built.clone()));
            return built;
        }
        let mut builder = DeclaredGlobalExternsOnWindow::constructor_doc(old);
        builder.record_enum_parameter_type(old.get_enum_parameter_type());
        builder.record_suppressions(&WINDOW_EXTERNS_SUPPRESSIONS);
        builder.build_once()
    }
}

/// A compiler pass to normalize externs by declaring global names on the "window" object, if it
/// is declared in externs. The new declarations are added to the window instance, not to
/// Window.prototype.
pub struct DeclaredGlobalExternsOnWindow {
    nodes: Vec<NodeId>,

    /// Rust-only (performance divergence): the unchanged bundled scripts whose declarations were
    /// found without a walk, each with its part of `nodes`.
    bundled_scripts: Vec<(NodeId, Range<usize>)>,

    // Whether there is a "var window" declaration in the externs.
    window_in_externs: bool,
}

impl DeclaredGlobalExternsOnWindow {
    // port: DeclaredGlobalExternsOnWindow#DeclaredGlobalExternsOnWindow
    pub fn new(_compiler: &AbstractCompiler) -> Self {
        Self {
            nodes: Vec::new(),
            bundled_scripts: Vec::new(),
            window_in_externs: false,
        }
    }

    // port: DeclaredGlobalExternsOnWindow#addWindowProperties
    fn add_window_properties(&mut self, compiler: &mut AbstractCompiler) {
        if !self.nodes.is_empty() {
            let preserve_detailed_source_info =
                compiler.get_options().preserves_detailed_source_info();
            let mut docs = WindowDocCache::default();
            let mut add =
                |compiler: &mut AbstractCompiler, i: usize, known_script: Option<NodeId>| {
                    let node = self.nodes[i];
                    let known_shape = Self::add_extern(
                        compiler,
                        node,
                        self.window_in_externs,
                        preserve_detailed_source_info,
                        &mut docs,
                    );
                    if let Some(script) = known_script {
                        let parent = node.get_parent(compiler).unwrap();
                        let change_scope = if parent.is_function(compiler) {
                            parent
                        } else {
                            script
                        };
                        compiler.report_change_to_change_scope(change_scope);
                    } else {
                        compiler.report_change_to_enclosing_scope(node);
                    }
                    known_shape
                };
            let mut next = 0;
            for (script, part) in &self.bundled_scripts {
                for i in next..part.start {
                    add(compiler, i, None);
                }
                next = part.end;
                let first_node = compiler.ast.node_count();
                let last_statement = script.get_last_child(compiler);
                let mut known_shapes = self.window_in_externs;
                for i in part.clone() {
                    known_shapes &= add(compiler, i, Some(*script));
                }
                // Rust-only (performance divergence): later passes know these statements from the
                // unchanged declarations of the script (`NodeTraversal::bundled_script`).
                if known_shapes
                    && !part.is_empty()
                    && let Some(first) = last_statement.and_then(|last| last.get_next(compiler))
                {
                    compiler
                        .ast
                        .watch_generated_statements(*script, first_node, first);
                }
            }
            for i in next..self.nodes.len() {
                add(compiler, i, None);
            }
        }
    }

    // port: DeclaredGlobalExternsOnWindow#addExtern
    /// Rust-only: returns whether the value of the new statement, if any, is a name or a property
    /// of one.
    fn add_extern(
        ast: &mut Ast,
        node: NodeId,
        define_on_window: bool,
        preserve_detailed_source_info: bool,
        docs: &mut WindowDocCache,
    ) -> bool {
        let mut known_shape = true;
        let old_jsdoc_node = NodeUtil::get_best_jsdoc_info_node(ast, node);
        let (has_jsdoc, is_constructor, is_enum, has_const) = old_jsdoc_node
            .and_then(|n| n.get_jsdoc_info_ref(ast))
            .map_or((false, false, false, false), |doc| {
                (
                    true,
                    doc.is_constructor_or_interface(),
                    doc.has_enum_parameter_type(),
                    doc.has_const_annotation(),
                )
            });

        let mut value = NewValue::None;
        if is_constructor || is_enum {
            value = NewValue::Name;
        } else if has_jsdoc {
            if NodeUtil::is_namespace_decl(ast, node) {
                value = NewValue::Name;
            } else if has_const
                // Type-aliasing definition
                && let Some(rhs) = NodeUtil::get_r_value_of_l_value(ast, node)
                && rhs.is_qualified_name(ast)
            {
                let mut root = rhs;
                while root.is_get_prop(ast) {
                    root = root.get_first_child(ast).unwrap();
                }
                known_shape = root.is_name(ast);
                value = NewValue::CloneOf(rhs);
            }
        }

        // Rust-only (performance divergence): the usual statements are made at once.
        let made = match value {
            NewValue::CloneOf(_) => None,
            _ if !define_on_window => None,
            _ => {
                let is_assigned = matches!(value, NewValue::Name);
                ast.new_property_declaration(&WINDOW_JS_STRING, node, is_assigned)
            }
        };
        let new_node = made.map_or_else(
            || {
                let name = node.get_string(ast);
                let global_ref = if define_on_window {
                    IR::name(ast, WINDOW_JS_STRING.clone())
                } else {
                    IR::this_node(ast)
                };
                let getprop = IR::getprop(ast, global_ref, name.clone());
                let new_value = match value {
                    NewValue::None => return getprop,
                    NewValue::Name => IR::name(ast, name),
                    NewValue::CloneOf(rhs) => rhs.clone_tree(ast),
                };
                IR::assign(ast, getprop, new_value)
            },
            |(_, expression)| expression,
        );

        if let Some(old_jsdoc_info) = old_jsdoc_node.and_then(|n| n.get_jsdoc_info_ref(ast)) {
            // Rust-only (performance divergence): the new JSDoc of a constructor or interface
            // depends on three annotations, so its (immutable) JSDocInfo is shared; other repeated
            // docs are cached by source `Arc<JSDocInfo>` identity.
            let jsdoc_info = if is_constructor && !is_enum {
                docs.constructors.get(old_jsdoc_info)
            } else {
                docs.get_non_constructor(old_jsdoc_info, is_enum)
            };
            new_node.set_jsdoc_info(ast, jsdoc_info);
        }

        if made.is_none() {
            new_node.srcref_tree(ast, node);
            let name = node.get_string(ast);
            new_node.set_original_name(ast, Some(name));
        }
        if preserve_detailed_source_info {
            new_node.make_non_indexable_recursive(ast);
        }
        let expr_result = made.map_or_else(
            || IR::expr_result(ast, new_node),
            |(statement, _)| statement,
        );
        node.get_grandparent(ast)
            .unwrap()
            .add_child_to_back(ast, expr_result);
        known_shape
    }

    // port: DeclaredGlobalExternsOnWindow#addExtern
    /// The part of the Java method that copies annotations of a constructor or interface.
    fn constructor_doc(old_jsdoc_info: &JSDocInfo) -> Builder {
        let mut builder = JSDocInfo::builder();
        if old_jsdoc_info.is_constructor() {
            builder.record_constructor();
        }
        if old_jsdoc_info.is_interface() {
            builder.record_interface();
        }
        if old_jsdoc_info.uses_implicit_match() {
            builder.record_implicit_match();
        }
        builder
    }

    /// Rust-only (performance divergence): `collect_shallow` for `script`, a child of the externs
    /// root. The declarations of an unchanged bundled script are found by the positions the
    /// build recorded.
    fn collect_script(&mut self, ast: &Ast, script: NodeId, externs: NodeId) {
        // The new statements are made from the names, the JSDoc and the values.
        if let Some((facts, None)) =
            ast.parsed_script_record::<BundledScript>(script, SnapshotUse::SyntaxNamesAndJsDoc)
            && let Some(names) = ScriptNames::of(ast, script, facts)
        {
            let start = self.nodes.len();
            for name in names.globals() {
                if name.get_parent(ast).is_some_and(|p| p.is_var(ast)) {
                    self.add_var(ast, name);
                } else {
                    self.nodes.push(name);
                }
            }
            self.bundled_scripts.push((script, start..self.nodes.len()));
        } else {
            self.collect_shallow(ast, script, Some(externs));
        }
    }

    fn add_var(&mut self, ast: &Ast, name: NodeId) {
        let s = name.get_string_ref(ast);
        if s == WINDOW_NAME {
            self.window_in_externs = true;
        } else if s != "location" {
            // Skip 'location' since there is an existing definition
            // for window.location which conflicts with the "var location" one.
            self.nodes.push(name);
        }
    }

    /// Rust-only (performance divergence): direct shallow-statement walk mirroring
    /// `NodeTraversal::traverse` with `AbstractShallowStatementCallback`, avoiding `NodeTraversal`
    /// dispatch and skipping children of non-container top-level statements (`FUNCTION`, `VAR`,
    /// `EXPR_RESULT`).
    fn collect_shallow(&mut self, ast: &Ast, n: NodeId, parent: Option<NodeId>) {
        if !NodeUtil::is_shallow_statement_tree(ast, parent) {
            return;
        }
        if NodeUtil::is_shallow_statement_tree(ast, Some(n)) {
            let mut child = n.get_first_child(ast);
            while let Some(c) = child {
                self.collect_shallow(ast, c, Some(n));
                child = c.get_next(ast);
            }
        }
        if n.is_function(ast) {
            self.nodes.push(n.get_first_child(ast).unwrap());
        } else if n.is_var(ast) {
            let mut c = n.get_first_child(ast);
            while let Some(cur) = c {
                self.add_var(ast, cur);
                c = cur.get_next(ast);
            }
        }
    }
}

impl CompilerPass for DeclaredGlobalExternsOnWindow {
    // port: DeclaredGlobalExternsOnWindow#process
    fn process(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, _root: NodeId) {
        if externs.is_root(compiler) {
            self.nodes.reserve(2048);
            self.bundled_scripts.reserve(128);
            let mut child = externs.get_first_child(compiler);
            while let Some(script) = child {
                self.collect_script(compiler, script, externs);
                child = script.get_next(compiler);
            }
        } else {
            self.collect_shallow(compiler, externs, None);
        }
        self.add_window_properties(compiler);
    }
}

impl Callback for DeclaredGlobalExternsOnWindow {
    // port: NodeTraversal.AbstractShallowStatementCallback#shouldTraverse
    fn should_traverse(
        &mut self,
        t: &mut NodeTraversal<'_>,
        _n: NodeId,
        parent: Option<NodeId>,
    ) -> bool {
        NodeUtil::is_shallow_statement_tree(t, parent)
    }

    // port: DeclaredGlobalExternsOnWindow#visit
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, _parent: Option<NodeId>) {
        if n.is_function(t) {
            self.nodes.push(n.get_first_child(t).unwrap());
        } else if n.is_var(t) {
            let mut c = n.get_first_child(t);
            while let Some(cur) = c {
                if cur.get_string(t) == WINDOW_NAME {
                    self.window_in_externs = true;
                    c = cur.get_next(t);
                    continue;
                }
                // Skip 'location' since there is an existing definition
                // for window.location which conflicts with the "var location" one.
                if cur.get_string_ref(t) != "location" {
                    self.nodes.push(cur);
                }
                c = cur.get_next(t);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::Compiler;
    use crate::compiler_options::CompilerOptions;
    use crate::source_file::SourceFile;
    use closure_rhino::node::Prop;

    #[test]
    fn window_doc_cache_and_change_scope_preserve_semantics() {
        let ext_src = r#"
            var window;
            /** @const {number} */ var A;
            /** @const {number} */ var B;
            /** @constructor */ function Ctor() {}
            /** @enum {number} */ var E = {X: 1};
            function plainFn() {}
        "#;
        let mut compiler = Compiler::new();
        let ext = Arc::new(SourceFile::from_code("externs.js", ext_src));
        compiler.init(&[ext], &[], CompilerOptions::new());
        compiler.parse_inputs();
        let externs = compiler.get_externs_root().unwrap();
        let root = compiler.get_js_root().unwrap();

        // Share the exact same Arc<JSDocInfo> on A and B to exercise WindowDocCache hit path.
        let script = externs.get_first_child(&compiler).unwrap();
        let var_a = script.get_second_child(&compiler).unwrap();
        let var_b = var_a.get_next(&compiler).unwrap();
        let shared_doc = var_a.get_jsdoc_info(&compiler).unwrap();
        var_b.set_jsdoc_info(&mut compiler, Some(Arc::clone(&shared_doc)));

        let mut pass = DeclaredGlobalExternsOnWindow::new(&compiler);
        pass.process(&mut compiler, externs, root);

        // Verify `plainFn` (FUNCTION node) received CHANGE_TIME on itself (for typed_externs).
        let mut child = script.get_first_child(&compiler);
        let mut found_fn = false;
        let mut found_window_a = false;
        let mut found_window_b = false;
        while let Some(st) = child {
            if st.is_function(&compiler)
                && st
                    .get_first_child(&compiler)
                    .is_some_and(|n| n.get_string_ref(&compiler) == "plainFn")
            {
                assert!(st.get_change_time(&compiler) > 0);
                found_fn = true;
            }
            if st.is_expr_result(&compiler)
                && let Some(expr) = st.get_first_child(&compiler)
                && expr.is_get_prop(&compiler)
            {
                let prop = expr.get_string_ref(&compiler);
                if prop == "A" || prop == "B" {
                    let doc = expr.get_jsdoc_info(&compiler).expect("copied jsdoc");
                    assert!(doc.get_suppressions().contains(&JsString::from("const")));
                    assert!(
                        doc.get_suppressions()
                            .contains(&JsString::from("duplicate"))
                    );
                    if prop == "A" {
                        found_window_a = true;
                    } else {
                        found_window_b = true;
                    }
                }
            }
            child = st.get_next(&compiler);
        }
        assert!(found_fn && found_window_a && found_window_b);
        assert!(script.get_int_prop(&compiler, Prop::CHANGE_TIME) > 0);
    }
}
