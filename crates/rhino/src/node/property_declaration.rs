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

//! Rust-only (performance divergence): makes the statements that declare global names as properties
//! (closure-jscomp's `DeclaredGlobalExternsOnWindow`, about 1,800 in every compilation) at once
//! instead of node by node.
use super::{
    Ast, INLINE_PROPS_MASK, NodeCold, NodeId, NodeKindTag, NodeLinks, OriginalNameId,
    PROP_MASK_SPILLED_INLINE, SOURCE_FILE_BIT,
};
use crate::js_string::JsString;
use crate::token::Token;

impl Ast {
    /// Makes the detached statement `object.x;`, or `object.x = x;` if `is_assigned`, for the NAME
    /// `name` with the string `x`, and returns it and its expression. The nodes are those that
    /// `IR::name`, `IR::getprop`, `IR::assign` and `IR::expr_result` make, in the same order, with
    /// what `NodeId::srcref_tree` copies from `name` to the expression and what
    /// `NodeId::set_original_name` stores in it for `x`. Makes nothing if a node is not as
    /// parsers make them or changes of data are being recorded.
    pub fn new_property_declaration(
        &mut self,
        object: &JsString,
        name: NodeId,
        is_assigned: bool,
    ) -> Option<(NodeId, NodeId)> {
        let slot = name.arena_index();
        let props = self.prop_masks[slot];
        let source_file = self.source_files[slot];
        let first = self.links.len();
        if self.links[slot].token != Token::NAME
            || self.links[slot].kind_tag() != NodeKindTag::String
            || props & SOURCE_FILE_BIT == 0
            || props & PROP_MASK_SPILLED_INLINE != 0
            || source_file == 0
            || self.tracking_data_changes
            || self.preparse
            || u32::try_from(first + 5).is_err()
        {
            return None;
        }
        let object = object.as_static_ref()?;
        let text = self.strings[slot]?;
        let text_id = OriginalNameId::from_interned_pool_id(text.interned_pool_id()?);
        // `IR` rejects qualified names and marks private ones.
        let is_special = |&unit: &u16| unit == u16::from(b'.') || unit == u16::from(b'#');
        if object.as_units().iter().any(is_special) || text.as_units().iter().any(is_special) {
            return None;
        }

        let id = |index: usize| NodeId::from_arena_index(first + index);
        let node = |token| NodeLinks {
            token,
            subtree_tokens: Default::default(),
            subtree_size_and_kind: 0,
            parent: None,
            first: None,
            next: None,
            previous: None,
        };
        let string_node = |token, parent, next, previous| {
            let mut node = NodeLinks {
                parent: Some(parent),
                next,
                previous: Some(previous),
                ..node(token)
            };
            node.set_kind_tag(NodeKindTag::String);
            node
        };
        let expression = id(if is_assigned { 3 } else { 1 });
        let statement = id(if is_assigned { 4 } else { 2 });
        let property_parent = if is_assigned { expression } else { statement };
        let (next, previous) = if is_assigned {
            (Some(id(2)), id(2))
        } else {
            (None, id(1))
        };
        self.links
            .push(string_node(Token::NAME, id(1), None, id(0)));
        self.links.push(NodeLinks {
            first: Some(id(0)),
            ..string_node(Token::GETPROP, property_parent, next, previous)
        });
        self.strings.push(Some(object));
        self.strings.push(Some(text));
        if is_assigned {
            self.links
                .push(string_node(Token::NAME, expression, None, id(1)));
            self.links.push(NodeLinks {
                parent: Some(statement),
                first: Some(id(1)),
                previous: Some(expression),
                ..node(Token::ASSIGN)
            });
            self.strings.push(Some(text));
            self.strings.push(None);
            self.presence.note_token(Token::ASSIGN);
        }
        self.links.push(NodeLinks {
            first: Some(expression),
            ..node(Token::EXPR_RESULT)
        });
        self.strings.push(None);
        for token in [Token::NAME, Token::GETPROP, Token::EXPR_RESULT] {
            self.presence.note_token(token);
        }
        // The other string is one of the arena's already.
        self.presence.note_string(object);

        let NodeCold {
            lineno_charno,
            length,
            original_name,
        } = self.cold[slot];
        let (count, statement_index) = (self.links.len(), statement.arena_index());
        for index in first..count {
            let is_statement = index == statement_index;
            self.cold.push(if is_statement {
                NodeCold {
                    lineno_charno: -1,
                    length: 0,
                    original_name: None,
                }
            } else {
                NodeCold {
                    lineno_charno,
                    length,
                    original_name: if index == expression.arena_index() {
                        Some(text_id)
                    } else {
                        original_name
                    },
                }
            });
            self.prop_masks
                .push(if is_statement { 0 } else { SOURCE_FILE_BIT });
            self.source_files
                .push(if is_statement { 0 } else { source_file });
        }
        self.props.resize(count, None);
        if self.tracking_changes {
            // `record_scope_change` of the nodes with a string.
            let with_string = if is_assigned { 3 } else { 2 };
            self.changed_nodes.extend((0..with_string).map(id));
        }
        const { assert!(SOURCE_FILE_BIT & INLINE_PROPS_MASK != 0) };
        Some((statement, expression))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::IR;
    use crate::node::Prop;
    use crate::rhino_string_pool::RhinoStringPool;
    use crate::simple_source_file::SimpleSourceFile;
    use crate::static_source_file::SourceKind;
    use std::sync::Arc;

    /// What `new_property_declaration` stands for.
    fn one_by_one(ast: &mut Ast, object: &JsString, n: NodeId, is_assigned: bool) -> NodeId {
        let text = n.get_string(ast);
        let target = IR::name(ast, object.clone());
        let mut expression = IR::getprop(ast, target, text.clone());
        if is_assigned {
            let value = IR::name(ast, text.clone());
            expression = IR::assign(ast, expression, value);
        }
        expression.srcref_tree(ast, n);
        expression.set_original_name(ast, Some(text));
        IR::expr_result(ast, expression)
    }

    /// The columns of the nodes from `first` on, with the links relative to it.
    fn columns(ast: &Ast, first: usize) -> Vec<String> {
        (first..ast.links.len())
            .map(|i| {
                let link = ast.links[i];
                let near = |n: Option<NodeId>| n.map(|n| n.arena_index() as i64 - first as i64);
                format!(
                    "{:?} {} {:?} {:?} {:?} {:?} {:?} {:?} {} {} {:?} {:x} {}",
                    link.token,
                    link.subtree_size_and_kind,
                    near(link.parent),
                    near(link.first),
                    near(link.next),
                    near(link.previous),
                    ast.strings[i].map(|s| (s, std::ptr::from_ref(s))),
                    ast.props[i].is_some(),
                    ast.cold[i].lineno_charno,
                    ast.cold[i].length,
                    ast.cold[i].original_name.map(|id| id.0),
                    ast.prop_masks[i],
                    ast.source_files[i],
                )
            })
            .collect()
    }

    fn name(ast: &mut Ast, text: &str) -> NodeId {
        let n = IR::name(ast, text);
        let file = SimpleSourceFile::new("externs", SourceKind::EXTERN);
        n.set_static_source_file(ast, Some(Arc::new(file)));
        n.set_lineno_charno(ast, 7, 3);
        n.set_length(ast, 5);
        n
    }

    #[test]
    fn a_property_declaration_is_what_ir_makes() {
        let window = RhinoStringPool::add_or_get("window");
        for original_name in [None, Some("before")] {
            for is_assigned in [false, true] {
                let mut ast = Ast::new();
                let n = name(&mut ast, "someGlobal");
                n.set_original_name(&mut ast, original_name.map(RhinoStringPool::add_or_get));
                ast.track_changes();
                ast.changed_nodes.clear();
                let first = ast.links.len();
                let expected = one_by_one(&mut ast, &window, n, is_assigned);
                let second = ast.links.len();
                let relative = |changed: Vec<NodeId>, start: usize| -> Vec<usize> {
                    let indices = changed.iter().map(|n| n.arena_index() - start);
                    indices.collect()
                };
                let changed = relative(std::mem::take(&mut ast.changed_nodes), first);
                let (statement, expression) = ast
                    .new_property_declaration(&window, n, is_assigned)
                    .unwrap();
                let made = relative(std::mem::take(&mut ast.changed_nodes), second);
                assert_eq!(changed, made);
                assert_eq!(statement.get_first_child(&ast), Some(expression));
                assert_eq!(
                    columns(&ast, first)[..second - first],
                    columns(&ast, second)
                );
                assert!(statement.is_equivalent_to(&ast, expected));
                assert_eq!(ast.types.len().max(second), second);
            }
        }
    }

    #[test]
    fn unusual_names_are_left_to_ir() {
        let window = RhinoStringPool::add_or_get("window");
        let mut ast = Ast::new();
        let without_file = IR::name(&mut ast, "a");
        let private = name(&mut ast, "a");
        private.set_string(&mut ast, RhinoStringPool::add_or_get("#a"));
        let string = IR::string(&mut ast, "a");
        let count = ast.node_count();
        for n in [without_file, private, string] {
            assert_eq!(ast.new_property_declaration(&window, n, true), None);
        }
        let n = name(&mut ast, "b");
        assert!(!n.get_boolean_prop(&ast, Prop::IS_PARENTHESIZED));
        assert_eq!(count + 1, ast.node_count());
        let qualified = RhinoStringPool::add_or_get("a.b");
        assert_eq!(ast.new_property_declaration(&qualified, n, false), None);
        assert!(ast.new_property_declaration(&window, n, false).is_some());
    }
}
