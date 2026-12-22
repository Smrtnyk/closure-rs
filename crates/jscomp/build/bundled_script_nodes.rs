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
//! script, by what they are (`NodeTable`), so that the passes that act on some of them need not
//! walk the script.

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
                self.expression(ast, n.get_first_child(ast)?)?;
            }
            Token::VAR if n.has_one_child(ast) => {
                let name = n.get_first_child(ast)?;
                if !name.is_name(ast) || name.get_child_count(ast) > 1 {
                    return None;
                }
                self.globals.push(position(name)?);
                self.reference(ast, name)?;
                if let Some(value) = name.get_first_child(ast) {
                    self.expression(ast, value)?;
                }
            }
            Token::FUNCTION => {
                let name = n.get_first_child(ast)?;
                self.globals.push(position(name)?);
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

/// The tables of all scripts share the numbering of the parameter names and one list of the names
/// Normalize gives them (`$jscomp$1`, ... appended in the order of the occurrences).
#[derive(Default)]
pub(super) struct ParamNames(IndexMap<String, usize>);

impl ParamNames {
    /// The Rust source of a script's `NodeTable`, or `None` when a name is not in the bundle's
    /// string table.
    pub(super) fn table(
        &mut self,
        nodes: &ScriptNodes,
        string_id: impl Fn(&str) -> Option<u32>,
    ) -> Option<String> {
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
            let entry = self.0.entry(name.clone());
            let index = u16::try_from(entry.index()).ok()?;
            *entry.or_default() += 1;
            params.push((*position, index));
        }
        Some(format!(
            "NodeTable {{ root: {}, node_count: {}, globals: &{:?}, params: &{params:?}, reference_ids: &{ids:?}, reference_ends: &{ends:?}, references: &{positions:?} }}",
            nodes.root, nodes.node_count, nodes.globals,
        ))
    }

    /// The Rust source of the `RenamedParams`: for each parameter name, as many renamed ones as
    /// there are occurrences (the first keeps its name unless a global has it).
    pub(super) fn renamed(&self) -> String {
        let mut starts = vec![0u32];
        let mut keys: Vec<u32> = Vec::new();
        let mut ends = vec![0u32];
        let mut units: Vec<u16> = Vec::new();
        for (name, &count) in &self.0 {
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
}
