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

//! Rust-only (performance divergence): the positions of the NAME nodes of a bundled extern
//! script, by what they are (`NodeTable`), and those of the definitions of each name and property
//! in all of them (`Definitions`), so that the passes that act on some of them need not walk the
//! script.

use super::bundled_script::Definitions;
use closure_rhino::{
    fast_hash::{IndexMap, IndexSet},
    node::{Ast, NodeId},
    token::Token,
};

/// The NAMEs of one script by position in the parse.
#[derive(Default)]
pub(super) struct ScriptNodes {
    root: u16,
    node_count: u32,
    globals: Vec<u16>,
    /// Position and parameter name.
    params: Vec<(u16, String)>,
    references: IndexMap<String, Vec<u16>>,
    /// The NAMEs, GETPROPs and keys that PureFunctionIdentifier does not take for a value that is
    /// read (`isDefinitelyRValue`), except the parameters.
    name_definitions: Vec<(String, u16)>,
    property_definitions: Vec<(String, u16)>,
}

/// The table of a script made only of declarations, properties, assignments and functions with
/// plain parameters whose bodies name nothing. The passes that read the table rely on that:
/// - every NAME outside a parameter list is in the global scope and is a reference or the only
///   name of a declaration;
/// - every parameter has a scope of its own, which no NAME refers to;
/// - no statement is one that Normalize rewrites, and none of the function expressions is named;
/// - no name is assigned, and the keys of an object literal are distinct.
///
/// Any other script has no table and is walked.
pub(super) fn generate(ast: &Ast, script: NodeId) -> Option<ScriptNodes> {
    let mut nodes = ScriptNodes {
        root: position(script)?,
        node_count: ast.node_count(),
        ..ScriptNodes::default()
    };
    for statement in script.children(ast) {
        nodes.statement(ast, statement)?;
    }
    Some(nodes)
}

fn position(n: NodeId) -> Option<u16> {
    u16::try_from(n.arena_index()).ok()
}

impl ScriptNodes {
    fn statement(&mut self, ast: &Ast, n: NodeId) -> Option<()> {
        match n.get_token(ast) {
            Token::EMPTY if !n.has_children(ast) => {}
            Token::EXPR_RESULT if n.has_one_child(ast) => {
                let value = n.get_first_child(ast)?;
                // A stub.
                self.definition(ast, value)?;
                self.expression(ast, value)?;
            }
            Token::VAR if n.has_one_child(ast) => {
                let name = n.get_first_child(ast)?;
                if !name.is_name(ast) || name.get_child_count(ast) > 1 {
                    return None;
                }
                self.globals.push(position(name)?);
                self.definition(ast, name)?;
                self.reference(ast, name)?;
                if let Some(value) = name.get_first_child(ast) {
                    self.expression(ast, value)?;
                }
            }
            Token::FUNCTION => {
                let name = n.get_first_child(ast)?;
                self.globals.push(position(name)?);
                self.definition(ast, name)?;
                self.reference(ast, name)?;
                self.function(ast, n)?;
            }
            _ => return None,
        }
        Some(())
    }

    fn reference(&mut self, ast: &Ast, n: NodeId) -> Option<()> {
        let name = n.get_string_ref(ast);
        if name.is_empty() || name == "arguments" {
            return None;
        }
        let name = String::from_utf16(name.as_units()).ok()?;
        let position = position(n)?;
        self.references.entry(name).or_default().push(position);
        Some(())
    }

    fn definition(&mut self, ast: &Ast, n: NodeId) -> Option<()> {
        let list = match n.get_token(ast) {
            Token::NAME => &mut self.name_definitions,
            Token::GETPROP | Token::STRING_KEY => &mut self.property_definitions,
            _ => return Some(()),
        };
        let name = String::from_utf16(n.get_string_ref(ast).as_units()).ok()?;
        list.push((name, position(n)?));
        Some(())
    }

    fn expression(&mut self, ast: &Ast, n: NodeId) -> Option<()> {
        match n.get_token(ast) {
            Token::NAME if !n.has_children(ast) => self.reference(ast, n)?,
            Token::GETPROP if n.has_one_child(ast) => {
                self.expression(ast, n.get_first_child(ast)?)?;
            }
            Token::GETELEM if n.has_two_children(ast) => {
                self.expression(ast, n.get_first_child(ast)?)?;
                self.expression(ast, n.get_second_child(ast)?)?;
            }
            Token::ASSIGN if n.has_two_children(ast) => {
                let target = n.get_first_child(ast)?;
                if !matches!(target.get_token(ast), Token::GETPROP | Token::GETELEM) {
                    return None;
                }
                self.definition(ast, target)?;
                self.expression(ast, target)?;
                self.expression(ast, n.get_second_child(ast)?)?;
            }
            Token::OBJECTLIT => {
                let mut seen: IndexSet<&[u16]> = IndexSet::default();
                for key in n.children(ast) {
                    if !key.is_string_key(ast)
                        || !key.has_one_child(ast)
                        || key.is_shorthand_property(ast)
                        || !seen.insert(key.get_string_ref(ast).as_units())
                    {
                        return None;
                    }
                    self.definition(ast, key)?;
                    self.expression(ast, key.get_first_child(ast)?)?;
                }
            }
            Token::FUNCTION => {
                if !n.get_first_child(ast)?.get_string_ref(ast).is_empty() {
                    return None;
                }
                self.function(ast, n)?;
            }
            _ => literal(ast, n)?,
        }
        Some(())
    }

    fn function(&mut self, ast: &Ast, n: NodeId) -> Option<()> {
        let name = n.get_first_child(ast)?;
        let params = name.get_next(ast)?;
        let body = params.get_next(ast)?;
        if n.is_arrow_function(ast)
            || !name.is_name(ast)
            || name.has_children(ast)
            || !params.is_param_list(ast)
            || !body.is_block(ast)
            || body.get_next(ast).is_some()
        {
            return None;
        }
        let mut seen: IndexSet<String> = IndexSet::default();
        for param in params.children(ast) {
            // An inline JSDoc could make the parameter constant.
            if !param.is_name(ast)
                || param.has_children(ast)
                || param.get_jsdoc_info_ref(ast).is_some()
            {
                return None;
            }
            let text = String::from_utf16(param.get_string_ref(ast).as_units()).ok()?;
            if text.is_empty()
                || text == "arguments"
                || text.contains("$jscomp$")
                || name.get_string_ref(ast) == text.as_str()
                || !seen.insert(text.clone())
            {
                return None;
            }
            self.params.push((position(param)?, text));
        }
        for statement in body.children(ast) {
            if !statement.is_return(ast) || !statement.has_one_child(ast) {
                return None;
            }
            literal(ast, statement.get_first_child(ast)?)?;
        }
        Some(())
    }
}

/// A value without names, functions or side effects.
fn literal(ast: &Ast, n: NodeId) -> Option<()> {
    match n.get_token(ast) {
        Token::NULL
        | Token::TRUE
        | Token::FALSE
        | Token::NUMBER
        | Token::STRINGLIT
        | Token::ARRAYLIT
        | Token::OBJECTLIT
            if !n.has_children(ast) => {}
        Token::NEG => literal(ast, n.get_first_child(ast)?)?,
        _ => return None,
    }
    Some(())
}

/// What the tables of all scripts share.
#[derive(Default)]
pub(super) struct SharedTables {
    scripts: u16,
    /// The parameter names in their numbering, with the count of their occurrences.
    param_names: IndexMap<String, usize>,
    names: DefinitionLists,
    properties: DefinitionLists,
}

/// By name: its index in the bundle's string table, and the definitions as script and position.
type DefinitionLists = IndexMap<String, (u32, Vec<(u16, u16)>)>;

impl SharedTables {
    /// The Rust source of a script's `NodeTable`, or `None` when a name is not in the bundle's
    /// string table.
    pub(super) fn table(
        &mut self,
        nodes: &ScriptNodes,
        string_id: impl Fn(&str) -> Option<u32>,
    ) -> Option<String> {
        let script = self.scripts;
        let with_ids = |definitions: &[(String, u16)]| {
            definitions
                .iter()
                .map(|(name, position)| Some((name.clone(), string_id(name)?, *position)))
                .collect::<Option<Vec<_>>>()
        };
        let names = with_ids(&nodes.name_definitions)?;
        let properties = with_ids(&nodes.property_definitions)?;
        let ids = nodes
            .references
            .keys()
            .map(|name| string_id(name))
            .collect::<Option<Vec<_>>>()?;
        let mut ends = Vec::new();
        let mut positions: Vec<u16> = Vec::new();
        for list in nodes.references.values() {
            positions.extend(list);
            ends.push(u16::try_from(positions.len()).ok()?);
        }
        let mut params = Vec::new();
        for (position, name) in &nodes.params {
            let entry = self.param_names.entry(name.clone());
            let index = u16::try_from(entry.index()).ok()?;
            *entry.or_default() += 1;
            params.push((*position, index));
        }
        for (lists, definitions) in [(&mut self.names, names), (&mut self.properties, properties)] {
            for (name, id, position) in definitions {
                let (_, list) = lists.entry(name).or_insert_with(|| (id, Vec::new()));
                list.push((script, position));
            }
        }
        self.scripts += 1;
        Some(format!(
            "NodeTable {{ script: {script}, root: {}, node_count: {}, globals: &{:?}, params: &{params:?}, reference_ids: &{ids:?}, reference_ends: &{ends:?}, references: &{positions:?} }}",
            nodes.root, nodes.node_count, nodes.globals,
        ))
    }

    /// The Rust source of the `RenamedParams`: for each parameter name, as many renamed ones as
    /// there are occurrences (the first keeps its name unless a global has it).
    /// These are the names Normalize gives them (`$jscomp$1`, ... appended in the order of the
    /// occurrences).
    pub(super) fn renamed_params(&self) -> String {
        let mut starts = vec![0u32];
        let mut keys: Vec<u32> = Vec::new();
        let mut ends = vec![0u32];
        let mut units: Vec<u16> = Vec::new();
        for (name, &count) in &self.param_names {
            for id in 1..=count {
                let renamed: Vec<u16> = format!("{name}$jscomp${id}").encode_utf16().collect();
                keys.push(closure_rhino::js_string::JsString::from_slice(&renamed).hash_bits_u32());
                units.extend(&renamed);
                ends.push(units.len() as u32);
            }
            starts.push(keys.len() as u32);
        }
        format!(
            "RenamedParams {{ starts: &{starts:?}, keys: &{keys:?}, ends: &{ends:?}, units: &{units:?} }}"
        )
    }

    /// The Rust source of the `ScriptDefinitions` of the names and the properties.
    pub(super) fn definitions(&self) -> String {
        format!(
            "ScriptDefinitions {{ scripts: {}, names: {}, properties: {} }}",
            self.scripts,
            definitions(&self.names),
            definitions(&self.properties)
        )
    }
}

fn definitions(lists: &DefinitionLists) -> String {
    let mut slots = vec![0u16; (lists.len() * 2).next_power_of_two()];
    let mut ids: Vec<u32> = Vec::new();
    let mut ends: Vec<u16> = Vec::new();
    let mut nodes: Vec<(u16, u16)> = Vec::new();
    for (name, (id, list)) in lists {
        let hash = closure_rhino::js_string::JsString::from(name.as_str()).hash_bits_u32();
        let mut slot = Definitions::first_slot(hash, slots.len());
        while slots[slot] != 0 {
            slot = (slot + 1) % slots.len();
        }
        ids.push(*id);
        nodes.extend(list);
        ends.push(u16::try_from(nodes.len()).unwrap());
        slots[slot] = u16::try_from(ids.len()).unwrap();
    }
    format!(
        "Definitions {{ slots: &{slots:?}, ids: &{ids:?}, ends: &{ends:?}, nodes: &{nodes:?} }}"
    )
}
