/*
 * Copyright 2026 The closure-rs Authors.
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

//! Rust-only (performance divergence): the part of a `ReferenceMap` that PureFunctionIdentifier
//! needs from the bundled externs, found without walking them.
//!
//! Java collects every reference in the externs. PureFunctionIdentifier then ignores those that
//! read a value (`isDefinitelyRValue`), makes a summary for each name from the others, and asks for
//! the summary of a name that is called in the program, or is the value of a definition of such a
//! name. The names that the program (or another extern file) does not mention, and that are not
//! such a value, change nothing.

use super::ReferenceMap;
use crate::{
    node_util::NodeUtil,
    source_file::{
        bundled_externs::{DefinitionFinder, ScriptNames},
        bundled_script::BundledScript,
    },
};
use closure_rhino::{
    fast_hash::LookupMap,
    js_string::JsString,
    node::{Ast, NodeId, SnapshotUse},
    token::Token,
};

pub(super) struct BundledReferences {
    finder: DefinitionFinder,
    /// The properties of the statements DeclaredGlobalExternsOnWindow added.
    window_properties: Vec<NodeId>,
}

impl BundledReferences {
    pub(super) fn new() -> Self {
        Self {
            finder: DefinitionFinder::new(),
            window_properties: Vec::new(),
        }
    }

    /// Takes the references of `script` that the build recorded, and returns the first statement
    /// that has others: `None` for a script to walk as a whole.
    pub(super) fn add_script(&mut self, ast: &Ast, script: NodeId) -> Option<Option<NodeId>> {
        let record = ast.parsed_script_record_with_generated::<BundledScript>(
            script,
            SnapshotUse::SyntaxAndNonParamNames,
        )?;
        if !self.finder.add(ScriptNames::of(ast, script, record.data)?) {
            return None;
        }
        let mut statement = record.generated;
        while let Some(s) = statement
            && statement != record.rest
        {
            // `window.X;`, `window.X = X;` or `window.X = Y.Z;`
            let expression = s.get_first_child(ast).unwrap();
            self.window_properties.push(if expression.is_assign(ast) {
                expression.get_first_child(ast).unwrap()
            } else {
                expression
            });
            statement = s.get_next(ast);
        }
        Some(record.rest)
    }

    /// Adds the references that define a name or property which `references` has, or which is the
    /// value of such a definition. They follow those of the program.
    pub(super) fn add_definitions(
        &self,
        ast: &Ast,
        references: &mut ReferenceMap,
        is_global_name: impl Fn(&JsString) -> bool,
    ) {
        let ReferenceMap { names, props, .. } = references;
        // Normalize names a parameter unlike any global, but a later pass may add a global.
        for script in self.finder.scripts() {
            for (param, _) in script.params() {
                let name = param.get_string_ref(ast);
                if is_global_name(name) {
                    names.entry(name.clone()).or_default().push(param);
                }
            }
        }
        // By name the last property, and for each the one with the same name before it.
        let mut last_window_property = LookupMap::<&JsString, usize>::default();
        last_window_property.reserve(self.window_properties.len());
        let earlier: Vec<Option<usize>> = self
            .window_properties
            .iter()
            .enumerate()
            .map(|(i, property)| last_window_property.insert(property.get_string_ref(ast), i))
            .collect();

        // New names come last, so the two loops see all of them.
        let (mut next_name, mut next_prop) = (0, 0);
        let mut found = Vec::new();
        loop {
            if let Some((name, list)) = names.get_index_mut(next_name) {
                next_name += 1;
                found.extend(self.finder.names(name));
                list.extend(&found);
            } else if let Some((name, list)) = props.get_index_mut(next_prop) {
                next_prop += 1;
                found.extend(
                    self.finder
                        .properties(name)
                        .filter(|n| !n.is_quoted_string_key(ast)),
                );
                let mut property = last_window_property.get(name).copied();
                while let Some(i) = property {
                    found.push(self.window_properties[i]);
                    property = earlier[i];
                }
                list.extend(&found);
            } else {
                break;
            }
            for definition in found.drain(..) {
                let mut value = NodeUtil::get_r_value_of_l_value(ast, definition);
                while let Some(v) = value {
                    value = None;
                    match v.get_token(ast) {
                        Token::ASSIGN => value = v.get_second_child(ast),
                        Token::NAME if is_global_name(v.get_string_ref(ast)) => {
                            if !names.contains_key(v.get_string_ref(ast)) {
                                names.insert(v.get_string(ast), Vec::new());
                            }
                        }
                        Token::GETPROP if !props.contains_key(v.get_string_ref(ast)) => {
                            props.insert(v.get_string(ast), Vec::new());
                        }
                        // The scripts with a table have no other value that can be called, except
                        // functions.
                        _ => {}
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        compiler::Compiler,
        compiler_options::{CompilerOptions, LanguageMode},
        pure_function_identifier::PureFunctionIdentifier,
        source_file::SourceFile,
    };
    use closure_resources::compiler_options::Environment;
    use closure_rhino::{
        fast_hash::{IndexMap, IndexSet},
        static_source_file::StaticSourceFile,
    };
    use std::sync::Arc;

    /// By kind and name: the nodes that PureFunctionIdentifier takes for definitions.
    type Expected = IndexMap<(bool, JsString), IndexSet<NodeId>>;

    fn walk(ast: &Ast, n: NodeId, expected: &mut Expected) {
        let is_name = n.is_name(ast);
        if (is_name || n.is_get_prop(ast) || n.is_string_key(ast))
            && !n.get_string_ref(ast).is_empty()
            && !PureFunctionIdentifier::is_definitely_r_value(ast, n)
        {
            let list = expected.entry((is_name, n.get_string(ast))).or_default();
            list.insert(n);
        }
        if !n.is_param_list(ast) {
            for child in n.children(ast) {
                walk(ast, child, expected);
            }
        }
    }

    #[test]
    fn the_definitions_are_those_a_walk_finds() {
        let externs: Vec<Arc<SourceFile>> = SourceFile::bundled_externs(Environment::BROWSER)
            .into_iter()
            .map(Arc::new)
            .collect();
        let mut compiler = Compiler::new();
        let mut options = CompilerOptions::new();
        options.set_language_in(LanguageMode::ECMASCRIPT_NEXT);
        compiler.init(&externs, &[], options);
        compiler.parse_inputs();
        let ast: &Ast = &compiler;
        let mut bundled = BundledReferences::new();
        let mut expected = Expected::default();
        let mut without_table = 0;
        for file in &externs {
            let script = compiler.get_script_node(file.get_name()).unwrap();
            match bundled.add_script(ast, script) {
                Some(rest) => assert_eq!(rest, None),
                None => {
                    without_table += 1;
                    continue;
                }
            }
            // The same file again would be walked.
            assert_eq!(bundled.add_script(ast, script), None);
            walk(ast, script, &mut expected);
        }
        assert_eq!(without_table, 3);
        assert!(expected.len() > 5000);
        for ((is_name, name), nodes) in &expected {
            let found: IndexSet<NodeId> = if *is_name {
                bundled.finder.names(name).collect()
            } else {
                bundled.finder.properties(name).collect()
            };
            assert_eq!(found, *nodes, "{name}");
        }
        for name in ["noSuchName", ""] {
            assert_eq!(bundled.finder.names(&name.into()).count(), 0);
            assert_eq!(bundled.finder.properties(&name.into()).count(), 0);
        }
        // Names and properties are told apart.
        assert_eq!(
            bundled.finder.properties(&"HTMLDivElement".into()).count(),
            0
        );
    }
}
