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

//! Rust-only, not in Java (crates/DESIGN.md, "Performance divergences"): finds the nodes of a
//! subtree that have one of a few tokens, reading nothing but the tree links. A pass that acts on
//! rare nodes only (async functions, `**`, imports) looks for them this way before, or instead of,
//! a full `NodeTraversal`.

use super::{Ast, NodeId};
use crate::token::Token;

/// A constant set of tokens, tested with one table lookup.
pub struct TokenSet([bool; 256]);

impl TokenSet {
    pub const ALL: Self = Self([true; 256]);

    pub const fn of(tokens: &[Token]) -> Self {
        let mut set = [false; 256];
        let mut i = 0;
        while i < tokens.len() {
            set[tokens[i] as usize] = true;
            i += 1;
        }
        Self(set)
    }

    /// The tokens for which `contains` is true.
    pub fn new(contains: impl Fn(Token) -> bool, tokens: &[Token]) -> Self {
        let mut set = [false; 256];
        for &token in tokens {
            set[token as usize] = contains(token);
        }
        Self(set)
    }

    #[inline]
    pub fn contains(&self, token: Token) -> bool {
        self.0[token as u8 as usize]
    }
}

impl NodeId {
    /// Calls `found` for every node of this node's subtree, itself included, that has a token of
    /// `tokens`, a parent before its children and siblings in order. The subtree of a node for
    /// which `found` returns false is passed over.
    pub fn skim_subtree(
        self,
        ast: &Ast,
        tokens: &TokenSet,
        mut found: impl FnMut(NodeId, Token) -> bool,
    ) {
        let links = &ast.links[..];
        let mut n = self;
        let mut link = &links[n.arena_index()];
        loop {
            if (!tokens.contains(link.token) || found(n, link.token))
                && let Some(first) = link.first
            {
                n = first;
                link = &links[n.arena_index()];
                continue;
            }
            // The next node in document order that is not below `n`.
            loop {
                if n == self {
                    return;
                }
                if let Some(next) = link.next {
                    n = next;
                    link = &links[n.arena_index()];
                    break;
                }
                n = link.parent.expect("a node below the root of a subtree");
                link = &links[n.arena_index()];
            }
        }
    }

    /// Calls `found` for every node of this node's subtree, itself included, that has a token of
    /// `tokens`, in the order in which a `NodeTraversal` from this node visits them: the children
    /// of a node before it, and in a class the computed names of all members before the members.
    /// (The name of a class counts as the child before its `extends`; it has no children itself.)
    pub fn skim_visits(self, ast: &Ast, tokens: &TokenSet, found: &mut impl FnMut(NodeId, Token)) {
        self.skim_after_children::<true>(ast, tokens, found);
    }

    /// `skim_visits`, but the members of a class come in their order like all other siblings: the
    /// order of a recursion that visits a node after its children.
    pub fn skim_postorder(
        self,
        ast: &Ast,
        tokens: &TokenSet,
        found: &mut impl FnMut(NodeId, Token),
    ) {
        self.skim_after_children::<false>(ast, tokens, found);
    }

    #[inline]
    fn skim_after_children<const COMPUTED_MEMBERS_FIRST: bool>(
        self,
        ast: &Ast,
        tokens: &TokenSet,
        found: &mut impl FnMut(NodeId, Token),
    ) {
        let links = &ast.links[..];
        let mut n = self;
        let mut link = &links[n.arena_index()];
        loop {
            if COMPUTED_MEMBERS_FIRST
                && link.token == Token::CLASS_MEMBERS
                && n.has_computed_member(ast)
            {
                n.skim_visits_of_computed_members(ast, tokens, found);
            } else if let Some(first) = link.first {
                n = first;
                link = &links[n.arena_index()];
                continue;
            }
            // `n` and everything before it in this order is done but for the visit of `n`.
            loop {
                if tokens.contains(link.token) {
                    found(n, link.token);
                }
                if n == self {
                    return;
                }
                if let Some(next) = link.next {
                    n = next;
                    link = &links[n.arena_index()];
                    break;
                }
                n = link.parent.expect("a node below the root of a subtree");
                link = &links[n.arena_index()];
            }
        }
    }

    fn has_computed_member(self, ast: &Ast) -> bool {
        self.children(ast)
            .any(|member| member.is_computed_prop(ast) || member.is_computed_field_def(ast))
    }

    /// The children of a CLASS_MEMBERS for `skim_visits`.
    #[cold]
    #[inline(never)]
    fn skim_visits_of_computed_members<F: FnMut(NodeId, Token)>(
        self,
        ast: &Ast,
        tokens: &TokenSet,
        found: &mut F,
    ) {
        let is_computed =
            |member: NodeId| member.is_computed_prop(ast) || member.is_computed_field_def(ast);
        for member in self.children(ast).filter(|&member| is_computed(member)) {
            let name = member.get_first_child(ast).unwrap();
            name.skim_visits(ast, tokens, found);
        }
        for member in self.children(ast) {
            if !is_computed(member) {
                member.skim_visits(ast, tokens, found);
                continue;
            }
            // A field without a value has a name alone.
            if member.has_two_children(ast) {
                let value = member.get_last_child(ast).unwrap();
                value.skim_visits(ast, tokens, found);
            }
            if tokens.contains(member.get_token(ast)) {
                found(member, member.get_token(ast));
            }
        }
    }

    /// Whether this node's subtree, itself included, has a node with a token of `tokens` for which
    /// `matches` is true.
    pub fn subtree_has(
        self,
        ast: &Ast,
        tokens: &TokenSet,
        mut matches: impl FnMut(NodeId, Token) -> bool,
    ) -> bool {
        let mut any = false;
        // Nothing stops the walk early: callers expect no match.
        self.skim_subtree(ast, tokens, |n, token| {
            any = any || matches(n, token);
            !any
        });
        any
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::IR;

    #[test]
    fn visits_matching_nodes_in_document_order() {
        let mut ast = Ast::new();
        let a = IR::name(&mut ast, "a");
        let b = IR::name(&mut ast, "b");
        let c = IR::name(&mut ast, "c");
        let sum = IR::add(&mut ast, a, b);
        let not = IR::not(&mut ast, c);
        let comma = IR::comma(&mut ast, sum, not);
        let outside = IR::expr_result(&mut ast, comma);
        static NAMES: TokenSet = TokenSet::of(&[Token::NAME]);
        static SUMS: TokenSet = TokenSet::of(&[Token::ADD, Token::NAME]);
        let collect = |root: NodeId, set: &TokenSet, below_sums: bool| {
            let mut nodes = Vec::new();
            root.skim_subtree(&ast, set, |n, token| {
                nodes.push(n);
                token != Token::ADD || below_sums
            });
            nodes
        };
        assert_eq!(collect(outside, &NAMES, true), [a, b, c]);
        assert_eq!(collect(comma, &SUMS, true), [sum, a, b, c]);
        assert_eq!(collect(comma, &SUMS, false), [sum, c]);
        // The walk stays below its root.
        assert_eq!(collect(sum, &NAMES, true), [a, b]);
        assert_eq!(collect(a, &NAMES, true), [a]);
        assert!(comma.subtree_has(&ast, &NAMES, |n, _| n == c));
        assert!(!sum.subtree_has(&ast, &NAMES, |n, _| n == c));
    }

    #[test]
    fn skims_the_visits_of_a_class_in_traversal_order() {
        let mut ast = Ast::new();
        let n: Vec<NodeId> = ["Name", "Super", "key", "value", "plain", "field", "late"]
            .iter()
            .map(|&name| IR::name(&mut ast, name))
            .collect();
        // class Name extends Super { plain(plain) {} [key] = value; [field]; } late
        let plain = ast.new_string_with_token(Token::MEMBER_FUNCTION_DEF, "plain");
        plain.add_child_to_back(&mut ast, n[4]);
        let with_value = ast.new_node_with_children2(Token::COMPUTED_FIELD_DEF, n[2], n[3]);
        let without_value = ast.new_node_with_child(Token::COMPUTED_FIELD_DEF, n[5]);
        let members =
            ast.new_node_with_children3(Token::CLASS_MEMBERS, plain, with_value, without_value);
        let class = ast.new_node_with_children3(Token::CLASS, n[0], n[1], members);
        let root = ast.new_node_with_children2(Token::COMMA, class, n[6]);

        let collect = |root: NodeId, tokens: &TokenSet| {
            let mut nodes = Vec::new();
            root.skim_visits(&ast, tokens, &mut |n, token| {
                assert_eq!(n.get_token(&ast), token);
                nodes.push(n);
            });
            nodes
        };
        let expected = [
            n[0],
            n[1],
            n[2],
            n[5],
            n[4],
            plain,
            n[3],
            with_value,
            without_value,
            members,
            class,
            n[6],
            root,
        ];
        assert_eq!(collect(root, &TokenSet::ALL), expected);
        assert_eq!(collect(members, &TokenSet::ALL), expected[2..10]);
        assert_eq!(collect(n[3], &TokenSet::ALL), [n[3]]);
        let mut in_order = Vec::new();
        members.skim_postorder(&ast, &TokenSet::ALL, &mut |n, _| in_order.push(n));
        assert_eq!(
            in_order,
            [
                n[4],
                plain,
                n[2],
                n[3],
                with_value,
                n[5],
                without_value,
                members
            ]
        );
        assert_eq!(
            collect(
                root,
                &TokenSet::of(&[Token::COMPUTED_FIELD_DEF, Token::COMMA])
            ),
            [with_value, without_value, root]
        );
        let names = TokenSet::new(|token| token == Token::NAME, &[Token::NAME, Token::CLASS]);
        assert!(names.contains(Token::NAME) && !names.contains(Token::CLASS));
    }
}
