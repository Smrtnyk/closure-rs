/*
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
//   src/com/google/javascript/jscomp/GatherExternProperties.java.

//! Port of `GatherExternProperties.java`.

use crate::abstract_compiler::AbstractCompiler;
use crate::compiler_pass::CompilerPass;
use crate::node_traversal::{Callback, NodeTraversal};
use crate::node_util::NodeUtil;
use crate::source_file::bundled_externs::DefinitionFinder;
use crate::source_file::bundled_script::{BundledScript, gather_type_fields, property};
use closure_rhino::fast_hash::IndexSet;
use closure_rhino::node::{Ast, NodeId, SnapshotUse};
use closure_rhino::{js_string::JsString, rhino_string_pool::RhinoStringPool};

/// Gathers property names defined in externs.
///
/// The collection of these property names could easily happen during type checking. However,
/// when exporting local property definitions, the externs may be modified after type checking,
/// and we want to collect the new names as well.
///
/// Mode.CHECK is set when checksOnly=true and only collects the externs in the type expressions
/// in JSDoc. Mode.OPTIMIZE is set when checksOnly=false and only collects the externs in AST
/// properties.
///
/// To optimize build time, we collect only type expression externs in getChecks() and only AST
/// property externs in getOptimizations() instead of collecting all in both.
#[derive(Debug, Clone)]
pub struct GatherExternProperties {
    /// Java's `LinkedHashSet<String>`, kept in the form the optimizer reads.
    extern_properties: IndexSet<JsString>,
    mode: Mode,
}

#[allow(clippy::upper_case_acronyms)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Mode {
    CHECK,
    OPTIMIZE,
    CHECK_AND_OPTIMIZE,
}

impl Mode {
    // port: GatherExternProperties.Mode#Mode (field check)
    const fn check(self) -> bool {
        match self {
            Self::CHECK => true,
            Self::OPTIMIZE => false,
            Self::CHECK_AND_OPTIMIZE => true,
        }
    }

    // port: GatherExternProperties.Mode#Mode (field optimize)
    const fn optimize(self) -> bool {
        match self {
            Self::CHECK => false,
            Self::OPTIMIZE => true,
            Self::CHECK_AND_OPTIMIZE => true,
        }
    }
}

impl GatherExternProperties {
    fn record(&mut self, name: &JsString) {
        // Preserve the old UTF-8 round trip for strings with unpaired surrogates.
        let has_surrogate = name
            .as_units()
            .iter()
            .any(|u| (0xd800..=0xdfff).contains(u));
        let name = if has_surrogate {
            RhinoStringPool::add_or_get(name.to_string_lossy())
        } else if name.interned_pool_id().is_some() {
            name.clone()
        } else {
            RhinoStringPool::add_or_get(name)
        };
        self.extern_properties.insert(name);
    }

    /// Rust-only (performance divergence): fast-path an unchanged bundled extern script directly
    /// from its build-time `BundledScript` summary, avoiding per-script `NodeTraversal` setup and
    /// input lookups. Returns `true` when the script prefix was handled and only `record.rest` (if
    /// any) still needs traversal.
    fn try_record_bundled_script(&mut self, ast: &Ast, script: NodeId) -> Option<Option<NodeId>> {
        let usage = match self.mode {
            Mode::CHECK => SnapshotUse::SyntaxAndJsDoc,
            Mode::OPTIMIZE => SnapshotUse::Syntax,
            // This mode interleaves type and syntax fields in the same set.
            Mode::CHECK_AND_OPTIMIZE => return None,
        };
        let record = ast.parsed_script_record_with_generated::<BundledScript>(script, usage)?;
        let facts = record.data;
        let expected = DefinitionFinder::property_count();
        if self.mode == Mode::OPTIMIZE && self.extern_properties.capacity() < expected {
            // Only capacity: most compilations have all browser externs. The set starts with the
            // names that the checks collected.
            self.extern_properties
                .reserve(expected - self.extern_properties.len());
        }
        if self.mode == Mode::CHECK {
            self.extern_properties.extend(
                facts
                    .type_fields
                    .iter()
                    .copied()
                    .map(RhinoStringPool::add_or_get),
            );
            // The JSDoc of a generated statement holds types of the declaration it is made from.
        } else {
            self.extern_properties.extend(facts.property_names());
            // The value of a generated `window.X = Y.Z;` is the one of the script's `var X`.
            let mut statement = record.generated;
            while statement != record.rest
                && let Some(s) = statement
            {
                let expression = s.get_first_child(ast).unwrap();
                let target = if expression.is_assign(ast) {
                    expression.get_first_child(ast).unwrap()
                } else {
                    expression
                };
                self.record(target.get_string_ref(ast));
                statement = s.get_next(ast);
            }
        }
        Some(record.rest)
    }

    /// Rust-only (performance divergence): iterates `externs` root scripts directly so unchanged
    /// bundled externs skip `NodeTraversal` per-script setup, invoking `NodeTraversal` only for
    /// non-bundled scripts or appended `rest` statements.
    fn run_on_externs(&mut self, compiler: &mut AbstractCompiler, externs: NodeId) {
        if self.mode == Mode::CHECK_AND_OPTIMIZE
            || !externs.is_root(compiler)
            || compiler
                .get_options()
                .get_synthetic_block_start_marker()
                .is_some()
        {
            NodeTraversal::traverse(compiler, externs, self);
            return;
        }
        let mut child = externs.get_first_child(compiler);
        while let Some(script) = child {
            child = script.get_next(compiler);
            if !script.is_script(compiler) {
                NodeTraversal::traverse(compiler, script, self);
                continue;
            }
            if NodeUtil::is_from_type_summary(compiler, script) {
                continue;
            }
            if let Some(rest) = self.try_record_bundled_script(&compiler.ast, script) {
                let mut st = rest;
                while let Some(s) = st {
                    st = s.get_next(compiler);
                    NodeTraversal::traverse(compiler, s, self);
                }
            } else {
                NodeTraversal::traverse(compiler, script, self);
            }
        }
    }

    // port: GatherExternProperties#GatherExternProperties
    pub fn new(compiler: &AbstractCompiler, mode: Mode) -> Self {
        Self {
            extern_properties: compiler
                .get_extern_property_set_js()
                .map_or_else(IndexSet::default, |names| names.as_ref().clone()),
            mode,
        }
    }
}

impl CompilerPass for GatherExternProperties {
    // port: GatherExternProperties#process
    fn process(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, _root: NodeId) {
        self.run_on_externs(compiler, externs);
        compiler.set_extern_property_set_js(self.extern_properties.clone());
    }

    // Rust-only (performance divergence): a discarded pass can transfer the ordered
    // set to the compiler without copying every property name.
    fn process_once(
        mut self: Box<Self>,
        compiler: &mut AbstractCompiler,
        externs: NodeId,
        _root: NodeId,
    ) {
        self.run_on_externs(compiler, externs);
        compiler.set_extern_property_set_js(self.extern_properties);
    }
}

impl Callback for GatherExternProperties {
    // port: GatherExternProperties#shouldTraverse
    fn should_traverse(
        &mut self,
        t: &mut NodeTraversal<'_>,
        n: NodeId,
        _parent: Option<NodeId>,
    ) -> bool {
        !n.is_script(t) || !NodeUtil::is_from_type_summary(t, n)
    }

    fn should_traverse_script(
        &mut self,
        t: &mut NodeTraversal<'_>,
        script: NodeId,
        parent: Option<NodeId>,
    ) -> bool {
        if NodeUtil::is_from_type_summary(t, script) {
            return false;
        }
        let usage = match self.mode {
            Mode::CHECK => SnapshotUse::SyntaxAndJsDoc,
            Mode::OPTIMIZE => SnapshotUse::Syntax,
            // This mode interleaves type and syntax fields in the same set.
            Mode::CHECK_AND_OPTIMIZE => return true,
        };
        let Some(record) = t.bundled_script(script, usage) else {
            return true;
        };
        let facts = record.data;
        let expected = DefinitionFinder::property_count();
        if self.mode == Mode::OPTIMIZE && self.extern_properties.capacity() < expected {
            // Only capacity: most compilations have all browser externs. The set starts with the
            // names that the checks collected.
            self.extern_properties
                .reserve(expected - self.extern_properties.len());
        }
        if self.mode == Mode::CHECK {
            self.extern_properties.extend(
                facts
                    .type_fields
                    .iter()
                    .copied()
                    .map(RhinoStringPool::add_or_get),
            );
            // The JSDoc of a generated statement holds types of the declaration it is made from.
        } else {
            self.extern_properties.extend(facts.property_names());
            // The value of a generated `window.X = Y.Z;` is the one of the script's `var X`.
            let mut statement = record.generated;
            while statement != record.rest
                && let Some(s) = statement
            {
                let expression = s.get_first_child(t).unwrap();
                let target = if expression.is_assign(t) {
                    expression.get_first_child(t).unwrap()
                } else {
                    expression
                };
                self.record(target.get_string_ref(t));
                statement = s.get_next(t);
            }
        }
        t.traverse_script_suffix(script, parent, record.rest, self);
        false
    }

    // port: GatherExternProperties#visit
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, parent: Option<NodeId>) {
        if self.mode.optimize()
            && let Some(name) = property(t, n, parent)
        {
            self.record(name);
        }
        if self.mode.check()
            && let Some(js_doc_info) = n.get_jsdoc_info_ref(t)
        {
            js_doc_info.for_each_type_node(|root| {
                gather_type_fields(&mut |name| self.record(name), t, root)
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::Compiler;

    #[test]
    fn extern_property_views_preserve_order_and_reset_together() {
        let mut compiler = Compiler::new();
        assert!(compiler.get_extern_properties_js().is_none());
        compiler.set_extern_properties(["first".to_owned()].into_iter().collect());
        let mut pass = GatherExternProperties::new(&compiler, Mode::OPTIMIZE);
        pass.record(&JsString::from_units(vec![0xd800]));
        pass.record(&JsString::from("first"));
        pass.record(&JsString::from("�"));
        pass.record(&JsString::from("🚀"));
        compiler.set_extern_property_set_js(pass.extern_properties);
        let expected = ["first", "�", "🚀"];
        assert!(
            compiler
                .get_extern_properties()
                .unwrap()
                .iter()
                .eq(expected)
        );
        assert_eq!(
            compiler.get_extern_properties_js().unwrap(),
            expected.map(JsString::from)
        );
        compiler.set_extern_properties(["new".to_owned()].into_iter().collect());
        assert_eq!(
            compiler.get_extern_properties_js().unwrap(),
            &[JsString::from("new")]
        );
    }
}
