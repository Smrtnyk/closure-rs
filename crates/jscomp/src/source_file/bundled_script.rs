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

//! Read-only pass inputs recorded for a parsed bundled script. GatherExternProperties
//! uses the same field selectors during the host build and ordinary target traversals.
use closure_rhino::{
    check_state,
    js_string::JsString,
    node::{Ast, NodeId},
    rhino_string_pool::RhinoStringPool,
    token::Token,
};
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug)]
pub(crate) struct BundledScript {
    pub(crate) declarations: &'static [u8],
    pub(crate) properties: &'static [&'static str],
    pub(crate) property_ids: Option<&'static [u32]>,
    pub(crate) type_fields: &'static [&'static str],
    pub(crate) side_effect_statements: &'static [usize],
    /// The functions without side effects in those of `side_effect_statements` that declare or
    /// assign just one function, and the other `side_effect_statements`
    /// (`no_side_effect_function` in `build/bundled_script_summary.rs`).
    pub(crate) no_side_effect_functions: &'static [&'static str],
    pub(crate) other_side_effect_statements: &'static [usize],
    pub(crate) may_have_calls: bool,
    pub(crate) may_have_module_syntax: bool,
    pub(crate) global_property_roots: Option<&'static [&'static str]>,
    pub(crate) declared_var_names: Option<&'static [&'static str]>,
    pub(crate) extern_referenced_names: Option<&'static [&'static str]>,
    pub(crate) normalize_clean: bool,
    pub(crate) name_hash_mask: u64,
    /// Where the script's NAMEs are, when it has only the shapes `build/bundled_script_nodes.rs`
    /// lists.
    pub(crate) nodes: Option<&'static NodeTable>,
}

/// Rust-only (performance divergence): the positions in the parse of the NAMEs of a bundled
/// script, made by `build/bundled_script_nodes.rs`, which says what a script with a table can
/// contain (see `Ast::parsed_script_nodes` for finding the nodes).
#[derive(Debug)]
pub(crate) struct NodeTable {
    /// The number of the script in `ScriptDefinitions`.
    pub(crate) script: u16,
    pub(crate) root: u16,
    pub(crate) node_count: u32,
    /// The names of the top-level `var` and function declarations, in order.
    pub(crate) globals: &'static [u16],
    /// The parameters of all functions in traversal order, with the index of their name in
    /// `RenamedParams`.
    pub(crate) params: &'static [(u16, u16)],
    /// The distinct names in the global scope (declarations included) as indices into the
    /// bundle's string table; the NAMEs of the i-th are `references[ends[i - 1]..ends[i]]`.
    pub(crate) reference_ids: &'static [u32],
    pub(crate) reference_ends: &'static [u16],
    pub(crate) references: &'static [u16],
}

impl BundledScript {
    /// Whether the script consists of declarations, empty function stubs and property
    /// assignments, or is one with a table (`build/bundled_script_nodes.rs`), which holds little
    /// more.
    pub(crate) fn has_plain_statements(&self) -> bool {
        self.normalize_clean || self.nodes.is_some()
    }
}

impl NodeTable {
    /// The positions of the NAMEs with the i-th name of `reference_ids`.
    pub(crate) fn positions(&self, i: usize) -> &'static [u16] {
        let start = i.checked_sub(1).map_or(0, |i| self.reference_ends[i]);
        &self.references[usize::from(start)..usize::from(self.reference_ends[i])]
    }
}

/// Rust-only (performance divergence): the NAMEs, GETPROPs and object literal keys in the bundled
/// scripts that may define a name or property, that is, those PureFunctionIdentifier does not take
/// for a value that is read, by the name. Parameters are not among them.
#[derive(Debug)]
pub(crate) struct ScriptDefinitions {
    pub(crate) scripts: usize,
    pub(crate) names: Definitions,
    pub(crate) properties: Definitions,
}

/// A hash table with linear probing.
#[derive(Debug)]
pub(crate) struct Definitions {
    /// One more than the index of the name, or zero.
    pub(crate) slots: &'static [u16],
    /// The names as indices into the bundle's string table.
    pub(crate) ids: &'static [u32],
    /// The definitions of the i-th name are `nodes[ends[i - 1]..ends[i]]`: the number of the
    /// script and the position in it.
    pub(crate) ends: &'static [u16],
    pub(crate) nodes: &'static [(u16, u16)],
}

impl Definitions {
    pub(crate) fn first_slot(hash: u32, slots: usize) -> usize {
        (hash.wrapping_mul(0x9E37_79B1) >> 7) as usize & (slots - 1)
    }

    pub(crate) fn get<'a>(
        &self,
        name: &JsString,
        interned_string: impl Fn(u32) -> &'a JsString,
    ) -> &'static [(u16, u16)] {
        let mut slot = Self::first_slot(name.hash_bits_u32(), self.slots.len());
        while let Some(i) = usize::from(self.slots[slot]).checked_sub(1) {
            if interned_string(self.ids[i]) == name {
                let start = i.checked_sub(1).map_or(0, |i| self.ends[i]);
                return &self.nodes[usize::from(start)..usize::from(self.ends[i])];
            }
            slot = (slot + 1) % self.slots.len();
        }
        &[]
    }
}

/// Rust-only (performance divergence): the names Normalize gives the parameters of the bundled
/// externs (`<name>$jscomp$<id>`), so that making them takes no formatting or copying.
#[derive(Debug)]
pub(crate) struct RenamedParams {
    /// By parameter name: the index of its name with id 1; those with the following ids follow.
    pub(crate) starts: &'static [u32],
    pub(crate) keys: &'static [u32],
    /// The code units of the i-th are `units[ends[i]..ends[i + 1]]`.
    pub(crate) ends: &'static [u32],
    pub(crate) units: &'static [u16],
}

/// The names of the only `RenamedParams`, `RENAMED_PARAMS`, once `RenamedParams::prepare` has run.
static INTERNED_PARAMS: OnceLock<Vec<JsString>> = OnceLock::new();

impl RenamedParams {
    /// The interned name of parameter name `name` with `id`, when the table has it.
    pub(crate) fn get(&self, name: u16, id: i32) -> Option<JsString> {
        let name = usize::from(name);
        let index = self.starts[name] as usize + usize::try_from(id).ok()?.checked_sub(1)?;
        (index < self.starts[name + 1] as usize).then(|| match INTERNED_PARAMS.get() {
            Some(names) => names[index].clone(),
            None => self.intern(index),
        })
    }

    fn intern(&self, index: usize) -> JsString {
        RhinoStringPool::add_or_get_static(
            self.keys[index],
            &self.units[self.ends[index] as usize..self.ends[index + 1] as usize],
        )
    }

    /// Interns all the names, for `head_start`: Normalize asks for nearly every one of them.
    pub(super) fn prepare(&'static self) {
        INTERNED_PARAMS.get_or_init(|| (0..self.keys.len()).map(|i| self.intern(i)).collect());
    }
}

// port: GatherExternProperties#visit
pub(crate) fn property(ast: &Ast, n: NodeId, parent: Option<NodeId>) -> Option<&JsString> {
    match n.get_token(ast) {
        Token::GETPROP
        | Token::MEMBER_FUNCTION_DEF
        | Token::MEMBER_FIELD_DEF
        | Token::GETTER_DEF
        | Token::SETTER_DEF => Some(n.get_string_ref(ast)),
        Token::STRING_KEY if parent.unwrap().is_object_lit(ast) => Some(n.get_string_ref(ast)),
        _ => None,
    }
}

// port: GatherExternProperties#gatherPropertiesFromJsTypeExpressionNode
pub(crate) fn gather_type_fields(
    names: &mut impl FnMut(&JsString),
    ast: &Ast,
    js_type_expression_node: NodeId,
) {
    match js_type_expression_node.get_token(ast) {
        Token::LB => gather_record_fields(names, ast, js_type_expression_node),
        _ => {
            let mut child = js_type_expression_node.get_first_child(ast);
            while let Some(c) = child {
                gather_type_fields(names, ast, c);
                child = c.get_next(ast);
            }
        }
    }
}

// port: GatherExternProperties#gatherPropertiesFromJsDocRecordType
fn gather_record_fields(names: &mut impl FnMut(&JsString), ast: &Ast, js_doc_record_node: NodeId) {
    check_state!(
        js_doc_record_node.get_token(ast) == Token::LB,
        &js_doc_record_node.to_string(ast)
    );
    let mut field_node = js_doc_record_node.get_first_child(ast);
    while let Some(field) = field_node {
        let field_name_node: NodeId;
        let field_type_node: Option<NodeId>;
        if field.get_token(ast) == Token::COLON {
            field_name_node = field.get_first_child(ast).unwrap();
            field_type_node = field_name_node.get_next(ast);
        } else {
            field_name_node = field;
            field_type_node = None;
        }
        check_state!(
            field_name_node.is_string_key(ast),
            &field_name_node.to_string(ast)
        );
        let mut field_name = field_name_node.get_string(ast);
        // TODO(bradfordcsmith): The JSDoc parser should do this.
        if field_name.starts_with("'") || field_name.starts_with("\"") {
            field_name = field_name.substring(1, field_name.length() - 1);
        }
        names(&field_name);
        if let Some(field_type_node) = field_type_node {
            gather_type_fields(names, ast, field_type_node);
        }
        field_node = field.get_next(ast);
    }
}
