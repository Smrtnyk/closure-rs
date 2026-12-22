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

//! Tracks edits to contiguous, freshly loaded parser snapshots, including their detached
//! JSDoc type trees. Every child insertion or removal marks its parent. Moving a tree
//! across ranges therefore marks both its old and new owners.
use super::{Ast, NodeId};
use crate::token::Token;
use std::any::Any;

pub(super) const STRUCTURE: u8 = 1;
pub(super) const NAME: u8 = 2;
pub(super) const DOC: u8 = 4;
pub(super) const PARAM_NAME: u8 = 8;

/// Which inputs a build-time script record depends on. Syntax includes tokens, child
/// links and property spellings. An identifier rename or a JSDoc replacement affects only
/// consumers that inspect those values. `SyntaxAndNonParamNames` tolerates plain function
/// parameter renames (such as `MakeDeclaredNamesUnique` during `Normalize`) while still
/// invalidating on any global/body identifier rename.
#[derive(Clone, Copy)]
pub enum SnapshotUse {
    Syntax,
    SyntaxAndNames,
    SyntaxAndNonParamNames,
    SyntaxAndJsDoc,
    SyntaxNamesAndJsDoc,
}

#[derive(Debug)]
pub(super) struct Range {
    pub(super) start: u32,
    pub(super) end: u32,
    pub(super) root: NodeId,
    last_statement: Option<NodeId>,
    data: &'static (dyn Any + Send + Sync),
    pub(super) changes: u8,
    /// The properties the range's nodes were loaded with, when the loader recorded them.
    pub(super) loaded: Option<Box<LoadedProps>>,
    /// The statements `Ast::watch_generated_statements` registered for this script.
    generated: Option<Generated>,
}

/// Rust-only (performance divergence): statements that a pass appended to a watched script right
/// after its parsed ones, made from those alone (DeclaredGlobalExternsOnWindow). Edits to their
/// nodes are tracked like edits to the parsed ones.
#[derive(Clone, Copy, Debug)]
struct Generated {
    start: u32,
    end: u32,
    first: NodeId,
    last: NodeId,
    changes: u8,
}

/// Rust-only (performance divergence): finds the nodes of a parsed snapshot by their position in
/// the parse, which the build recorded (`Ast::parsed_script_nodes`).
#[derive(Clone, Copy, Debug)]
pub struct ParsedNodes {
    start: u32,
    /// The position of the implicit template bound, when this parse introduced it: it is not part
    /// of the build's parse, whose later nodes follow it here.
    bound_at: u32,
}

impl ParsedNodes {
    #[inline]
    pub fn node(self, position: u16) -> NodeId {
        let position = u32::from(position);
        let slot = self.start + position + u32::from(position >= self.bound_at);
        NodeId(std::num::NonZeroU32::new(slot + 1).unwrap())
    }
}

/// The record of an unchanged parsed script with the statements after the parsed ones
/// (`Ast::parsed_script_record_with_generated`).
#[derive(Clone, Copy, Debug)]
pub struct ScriptRecord<T: 'static> {
    pub data: &'static T,
    /// The first of the unchanged statements `Ast::watch_generated_statements` registered; they
    /// end before `rest`.
    pub generated: Option<NodeId>,
    /// The first statement after the parsed and the generated ones.
    pub rest: Option<NodeId>,
}

/// Rust-only (performance divergence): the property state a packed bundled snapshot gave the
/// nodes of its range (see `Ast::prop_digest_range_since_load`). Property lists are immutable and
/// replaced, never edited, and this record keeps the loaded lists alive, so a node whose list is
/// still the loaded one (by address) and whose presence bits are the loaded ones has exactly the
/// properties it was loaded with.
#[derive(Debug)]
pub(super) struct LoadedProps {
    pub(super) start: u32,
    /// The distinct lists with their presence bits; nodes refer to them by `index`.
    pub(super) lists: Vec<(Option<std::sync::Arc<super::PropListItem>>, u64)>,
    pub(super) index: Vec<u16>,
    pub(super) source_name: String,
}

#[derive(Default, Debug)]
pub(super) struct Watches {
    pub(super) ranges: Vec<Range>,
    end: u32,
    /// Index into `ranges` by the start of the generated nodes, which follow each other.
    generated: Vec<(u32, u32)>,
    /// All generated nodes are from here on. The program's nodes, whose edits are the most, come
    /// before.
    generated_start: u32,
    generated_end: u32,
    /// What the last packed bundled load recorded, until its range is watched.
    pub(super) pending_loaded: Option<Box<LoadedProps>>,
}

impl Watches {
    #[inline]
    pub(super) fn change(&mut self, n: NodeId, changes: u8) {
        self.mark(n, changes, false);
    }

    #[inline]
    pub(super) fn append_child(&mut self, parent: NodeId) {
        self.mark(parent, STRUCTURE, true);
    }

    #[inline]
    fn mark(&mut self, n: NodeId, changes: u8, append: bool) {
        let i = n.0.get() - 1;
        if i < self.end {
            let range = self.ranges.partition_point(|range| range.end <= i);
            let range = &mut self.ranges[range];
            if i >= range.start && !(append && n == range.root) {
                range.changes |= changes;
            }
        } else if i >= self.generated_start && i < self.generated_end {
            self.mark_generated(i, changes);
        }
    }

    #[cold]
    fn mark_generated(&mut self, i: u32, changes: u8) {
        let Some(index) = self
            .generated
            .partition_point(|&(start, _)| start <= i)
            .checked_sub(1)
        else {
            return;
        };
        let range = &mut self.ranges[self.generated[index].1 as usize];
        if let Some(generated) = &mut range.generated
            && i < generated.end
        {
            generated.changes |= changes;
        }
    }
}

impl Ast {
    /// Associate a build-time record with this exact script and its freshly loaded
    /// nodes. Detached parse nodes such as JSDoc field types belong to the same range.
    pub fn watch_parsed_nodes<T: Any + Send + Sync>(
        &mut self,
        start: u32,
        root: NodeId,
        data: &'static T,
    ) {
        let end = self.node_count();
        assert!(self.snapshot_watches.end <= start && (start..end).contains(&(root.0.get() - 1)));
        let loaded = self
            .snapshot_watches
            .pending_loaded
            .take()
            .filter(|loaded| loaded.start == start && loaded.index.len() == (end - start) as usize);
        self.snapshot_watches.ranges.push(Range {
            start,
            end,
            root,
            last_statement: root.get_last_child(self),
            data,
            changes: 0,
            loaded,
            generated: None,
        });
        self.snapshot_watches.end = end;
    }

    /// Rust-only (performance divergence): registers the statements from `first` to the last one
    /// of `script`, whose nodes are the arena's nodes from `start` on, as made from the parsed
    /// statements of the script alone. Nothing happens when they do not follow the unchanged
    /// parsed statements of a watched script directly.
    pub fn watch_generated_statements(&mut self, script: NodeId, start: u32, first: NodeId) {
        let i = script.0.get() - 1;
        let end = self.node_count();
        if i >= self.snapshot_watches.end
            || start < self.snapshot_watches.end
            || start < self.snapshot_watches.generated_end
            || start >= end
        {
            return;
        }
        let index = self
            .snapshot_watches
            .ranges
            .partition_point(|range| range.end <= i);
        let range = &self.snapshot_watches.ranges[index];
        let next = match range.last_statement {
            Some(last) => last.get_next(self),
            None => script.get_first_child(self),
        };
        if range.root != script
            || range.changes != 0
            || range.generated.is_some()
            || next != Some(first)
        {
            return;
        }
        let last = script.get_last_child(self).unwrap();
        self.snapshot_watches.ranges[index].generated = Some(Generated {
            start,
            end,
            first,
            last,
            changes: 0,
        });
        if self.snapshot_watches.generated.is_empty() {
            self.snapshot_watches.generated_start = start;
        }
        self.snapshot_watches.generated.push((start, index as u32));
        self.snapshot_watches.generated_end = end;
    }

    /// Rust-only (performance divergence): how to find the nodes of the parse of `script` by
    /// their positions in the build's parse of the same file, which made `node_count` nodes with
    /// the SCRIPT at position `root`. `None` unless the parses correspond.
    pub fn parsed_script_nodes(
        &self,
        script: NodeId,
        root: u16,
        node_count: u32,
    ) -> Option<ParsedNodes> {
        let i = script.0.get() - 1;
        if i >= self.snapshot_watches.end {
            return None;
        }
        let index = self
            .snapshot_watches
            .ranges
            .partition_point(|range| range.end <= i);
        let range = &self.snapshot_watches.ranges[index];
        let bound = self
            .implicit_template_bound
            .as_ref()
            .map(|bound| bound.get_root().arena_index() as u32)
            .filter(|bound| (range.start..range.end).contains(bound));
        let nodes = ParsedNodes {
            start: range.start,
            bound_at: bound.map_or(u32::MAX, |bound| bound - range.start),
        };
        (range.root == script
            && range.end - range.start == node_count + u32::from(bound.is_some())
            && nodes.node(root) == script)
            .then_some(nodes)
    }

    /// Retrieve the record only for its own script in this arena while the specified
    /// inputs remain unchanged. Other parses and active source overrides have no record.
    pub fn parsed_script_record<T: Any>(
        &self,
        script: NodeId,
        usage: SnapshotUse,
    ) -> Option<(&'static T, Option<NodeId>)> {
        let (range, _) = self.unchanged_range(script, usage)?;
        Some((
            range.data.downcast_ref()?,
            self.first_new_statement(range, script),
        ))
    }

    /// Rust-only (performance divergence): `parsed_script_record` with the statements that
    /// `watch_generated_statements` registered told apart from the ones after them, while the
    /// specified inputs of both remain unchanged.
    pub fn parsed_script_record_with_generated<T: Any>(
        &self,
        script: NodeId,
        usage: SnapshotUse,
    ) -> Option<ScriptRecord<T>> {
        let (range, mask) = self.unchanged_range(script, usage)?;
        let data = range.data.downcast_ref()?;
        let first = self.first_new_statement(range, script);
        // A statement removed from or inserted before the end of the script's list marks the
        // script, whose record is then gone.
        Some(match &range.generated {
            Some(generated) if generated.changes & mask == 0 && first == Some(generated.first) => {
                ScriptRecord {
                    data,
                    generated: first,
                    rest: generated.last.get_next(self),
                }
            }
            _ => ScriptRecord {
                data,
                generated: None,
                rest: first,
            },
        })
    }

    /// Rust-only (performance divergence): whether `validateProperties` has nothing to look at in
    /// the parsed and the generated nodes below the watched `script`. (A constant-variable flag is
    /// valid on a NAME, the only node here that its setters accept.)
    pub fn parsed_nodes_have_no_validated_props(&self, script: NodeId) -> bool {
        const MASK: u64 = super::VALIDATED_MASK & !(1u64 << super::Prop::CONSTANT_VAR_FLAGS as u8);
        let Some((range, _)) = self.unchanged_range(script, SnapshotUse::Syntax) else {
            return false;
        };
        let none = |start: u32, end: u32| {
            self.prop_masks[start as usize..end as usize]
                .iter()
                .fold(0, |all, mask| all | mask)
                & MASK
                == 0
        };
        let root = script.0.get() - 1;
        none(range.start, root)
            && none(root + 1, range.end)
            && range
                .generated
                .is_none_or(|generated| none(generated.start, generated.end))
    }

    /// Rust-only (performance divergence): the arena index from which on all nodes are the
    /// program's, made by passes, or generated statements (`watch_generated_statements`): the end
    /// of the last watched snapshot.
    #[inline]
    pub fn watched_nodes_end(&self) -> usize {
        self.snapshot_watches.end as usize
    }

    /// Rust-only (performance divergence): the arena indexes the statements registered by
    /// `watch_generated_statements` lie in.
    #[inline]
    pub fn generated_nodes(&self) -> std::ops::Range<usize> {
        self.snapshot_watches.generated_start as usize..self.snapshot_watches.generated_end as usize
    }

    /// Rust-only (performance divergence): the arena indexes of the watched snapshots, in order,
    /// to which no other node belongs: no node of the snapshot gained or lost a child or has
    /// another token than when it was loaded, except that the generated statements follow the
    /// parsed ones of the script, where the same holds for their nodes. So a node outside of these
    /// ranges has no ancestor in them, unless it is one of `generated_nodes`.
    pub fn sealed_snapshots(&self) -> impl Iterator<Item = std::ops::Range<usize>> + '_ {
        self.snapshot_watches
            .ranges
            .iter()
            .filter(|range| {
                range.changes & STRUCTURE == 0
                    && match (
                        self.first_new_statement(range, range.root),
                        &range.generated,
                    ) {
                        (None, _) => true,
                        (Some(first), Some(generated)) => {
                            generated.changes & STRUCTURE == 0
                                && first == generated.first
                                && generated.last.get_next(self).is_none()
                        }
                        (Some(_), None) => false,
                    }
            })
            .map(|range| range.start as usize..range.end as usize)
    }

    fn first_new_statement(&self, range: &Range, script: NodeId) -> Option<NodeId> {
        match range.last_statement {
            Some(last) => last.get_next(self),
            None => script.get_first_child(self),
        }
    }

    fn unchanged_range(&self, script: NodeId, usage: SnapshotUse) -> Option<(&Range, u8)> {
        let i = script.0.get() - 1;
        if i >= self.snapshot_watches.end {
            return None;
        }
        let index = self
            .snapshot_watches
            .ranges
            .partition_point(|range| range.end <= i);
        let range = &self.snapshot_watches.ranges[index];
        if range.root != script {
            return None;
        }
        let mask = match usage {
            SnapshotUse::Syntax => STRUCTURE,
            SnapshotUse::SyntaxAndNames => STRUCTURE | NAME | PARAM_NAME,
            SnapshotUse::SyntaxAndNonParamNames => STRUCTURE | NAME,
            SnapshotUse::SyntaxAndJsDoc => {
                // Each parse may use the same out-of-range template bound. It contributes
                // no fields while it is still the ordinary leaf QMARK.
                if let Some(bound) = &self.implicit_template_bound {
                    let root = bound.get_root();
                    if root.arena_index() >= self.links.len()
                        || root.get_token(self) != Token::QMARK
                        || root.has_children(self)
                    {
                        return None;
                    }
                }
                STRUCTURE | DOC
            }
            SnapshotUse::SyntaxNamesAndJsDoc => STRUCTURE | NAME | PARAM_NAME | DOC,
        };
        (range.changes & mask == 0).then_some((range, mask))
    }
}

#[cfg(test)]
mod tests {
    use super::{super::Prop, *};
    use crate::{js_type_expression::JSTypeExpression, jsdoc_info::JSDocInfo};

    #[test]
    fn records_belong_to_the_original_nodes_and_track_only_their_inputs() {
        let mut ast = Ast::new();
        let bound = JSTypeExpression::implicit_template_bound(&mut ast).get_root();
        let start = ast.node_count();
        let name = ast.new_string_with_token(Token::NAME, "x");
        let script = ast.new_node_with_child(Token::SCRIPT, name);
        ast.watch_parsed_nodes(start, script, &7u8);
        let gap = ast.new_node(Token::SCRIPT);
        let start = ast.node_count();
        let empty = ast.new_node(Token::SCRIPT);
        ast.watch_parsed_nodes(start, empty, &9u8);
        assert!(
            ast.parsed_script_record::<u8>(gap, SnapshotUse::Syntax)
                .is_none()
        );
        assert!(
            ast.parsed_script_record::<usize>(script, SnapshotUse::Syntax)
                .is_none()
        );

        let added = ast.new_node(Token::EMPTY);
        script.add_child_to_back(&mut ast, added);
        let other = ast.new_node(Token::EMPTY);
        empty.add_child_to_back(&mut ast, other);
        name.set_string(&mut ast, "renamed");
        assert_eq!(
            ast.parsed_script_record::<u8>(script, SnapshotUse::Syntax),
            Some((&7, Some(added)))
        );
        assert!(
            ast.parsed_script_record::<u8>(script, SnapshotUse::SyntaxAndNames)
                .is_none()
        );
        assert!(
            ast.parsed_script_record::<u8>(script, SnapshotUse::SyntaxAndJsDoc)
                .is_some()
        );

        let mut doc = JSDocInfo::builder();
        doc.record_no_side_effects();
        name.set_jsdoc_info(&mut ast, doc.build());
        assert!(
            ast.parsed_script_record::<u8>(script, SnapshotUse::SyntaxAndJsDoc)
                .is_none()
        );
        assert!(
            ast.parsed_script_record::<u8>(script, SnapshotUse::Syntax)
                .is_some()
        );
        name.detach(&mut ast);
        assert!(
            ast.parsed_script_record::<u8>(script, SnapshotUse::Syntax)
                .is_none()
        );

        assert_eq!(
            ast.parsed_script_record::<u8>(empty, SnapshotUse::SyntaxNamesAndJsDoc),
            Some((&9, Some(other)))
        );
        bound.set_token(&mut ast, Token::LB);
        assert!(
            ast.parsed_script_record::<u8>(empty, SnapshotUse::SyntaxAndJsDoc)
                .is_none()
        );
        assert!(
            ast.parsed_script_record::<u8>(empty, SnapshotUse::Syntax)
                .is_some()
        );
    }

    /// A watched script with one parsed statement, then `count` generated ones.
    fn generated(count: usize) -> (Ast, NodeId, Vec<NodeId>) {
        let mut ast = Ast::new();
        let start = ast.node_count();
        let script = ast.new_node(Token::SCRIPT);
        let parsed = ast.new_node(Token::EMPTY);
        script.add_child_to_back(&mut ast, parsed);
        ast.watch_parsed_nodes(start, script, &7u8);
        let start = ast.node_count();
        let statements: Vec<_> = (0..count)
            .map(|_| {
                let name = ast.new_string_with_token(Token::NAME, "a");
                let statement = ast.new_node_with_child(Token::EXPR_RESULT, name);
                script.add_child_to_back(&mut ast, statement);
                statement
            })
            .collect();
        if let Some(&first) = statements.first() {
            ast.watch_generated_statements(script, start, first);
        }
        (ast, script, statements)
    }

    fn record(ast: &Ast, script: NodeId) -> Option<(Option<NodeId>, Option<NodeId>)> {
        ast.parsed_script_record_with_generated::<u8>(script, SnapshotUse::SyntaxAndNames)
            .map(|record| (record.generated, record.rest))
    }

    #[test]
    fn generated_statements_are_told_apart_while_unchanged() {
        let (mut ast, script, statements) = generated(2);
        assert_eq!(record(&ast, script), Some((Some(statements[0]), None)));
        assert_eq!(
            ast.parsed_script_record::<u8>(script, SnapshotUse::Syntax),
            Some((&7, Some(statements[0])))
        );
        // Another appended statement follows them.
        let added = ast.new_node(Token::EMPTY);
        script.add_child_to_back(&mut ast, added);
        assert_eq!(
            record(&ast, script),
            Some((Some(statements[0]), Some(added)))
        );
        // Only the first call for a script counts, and only for statements after the parsed ones.
        let start = ast.node_count();
        let more = ast.new_node(Token::EMPTY);
        script.add_child_to_back(&mut ast, more);
        ast.watch_generated_statements(script, start, more);
        assert_eq!(
            record(&ast, script),
            Some((Some(statements[0]), Some(added)))
        );
        // An edit in one leaves the parsed statements known.
        let name = statements[1].get_first_child(&ast).unwrap();
        name.set_string(&mut ast, "b");
        assert_eq!(record(&ast, script), Some((None, Some(statements[0]))));
        let syntax = ast.parsed_script_record_with_generated::<u8>(script, SnapshotUse::Syntax);
        assert_eq!(syntax.unwrap().generated, Some(statements[0]));
        name.detach(&mut ast);
        let syntax = ast.parsed_script_record_with_generated::<u8>(script, SnapshotUse::Syntax);
        assert_eq!(syntax.unwrap().generated, None);
    }

    #[test]
    fn a_snapshot_is_sealed_while_no_other_node_is_in_it() {
        let sealed = |ast: &Ast| ast.sealed_snapshots().count() == 1;
        let (mut ast, _, statements) = generated(2);
        assert_eq!(ast.watched_nodes_end(), 2);
        assert_eq!(ast.generated_nodes(), 2..6);
        assert!(sealed(&ast));
        // Another spelling is no other tree.
        let name = statements[1].get_first_child(&ast).unwrap();
        name.set_string(&mut ast, "b");
        assert!(sealed(&ast));
        // A node in a generated statement.
        let child = ast.new_node(Token::EMPTY);
        statements[1].add_child_to_back(&mut ast, child);
        assert!(!sealed(&ast));
        // A statement after the generated ones, or after the parsed ones.
        for count in [2, 0] {
            let (mut ast, script, _) = generated(count);
            assert!(sealed(&ast));
            let added = ast.new_node(Token::EMPTY);
            script.add_child_to_back(&mut ast, added);
            assert!(!sealed(&ast));
        }
        // A node below a parsed one, or a parsed one that is elsewhere now.
        let (mut ast, script, _) = generated(0);
        let parsed = script.get_first_child(&ast).unwrap();
        let added = ast.new_node(Token::EMPTY);
        parsed.add_child_to_back(&mut ast, added);
        assert!(!sealed(&ast));
        let (mut ast, script, _) = generated(0);
        let parsed = script.get_first_child(&ast).unwrap();
        parsed.detach(&mut ast);
        assert!(!sealed(&ast));
    }

    #[test]
    fn moving_or_inserting_statements_forgets_the_generated_ones() {
        let (mut ast, script, statements) = generated(2);
        statements[0].detach(&mut ast);
        assert_eq!(record(&ast, script), None);

        let (mut ast, script, statements) = generated(2);
        let added = ast.new_node(Token::EMPTY);
        added.insert_after(&mut ast, statements[0]);
        assert_eq!(record(&ast, script), None);

        // A statement between the parsed and the generated ones keeps them from being registered.
        let mut ast = Ast::new();
        let start = ast.node_count();
        let script = ast.new_node(Token::SCRIPT);
        ast.watch_parsed_nodes(start, script, &7u8);
        let before = ast.new_node(Token::EMPTY);
        script.add_child_to_back(&mut ast, before);
        let start = ast.node_count();
        let statement = ast.new_node(Token::EMPTY);
        script.add_child_to_back(&mut ast, statement);
        ast.watch_generated_statements(script, start, statement);
        assert_eq!(record(&ast, script), Some((None, Some(before))));
    }

    #[test]
    fn parsed_nodes_are_found_by_position_while_the_parse_corresponds() {
        let (ast, script, _) = generated(1);
        let nodes = ast.parsed_script_nodes(script, 0, 2).unwrap();
        assert_eq!(nodes.node(0), script);
        assert_eq!(Some(nodes.node(1)), script.get_first_child(&ast));
        assert!(ast.parsed_script_nodes(script, 0, 3).is_none());
        assert!(ast.parsed_script_nodes(script, 1, 2).is_none());

        // The implicit template bound that a parse introduces is not among the build's nodes.
        let mut ast = Ast::new();
        let start = ast.node_count();
        let first = ast.new_node(Token::EMPTY);
        JSTypeExpression::implicit_template_bound(&mut ast);
        let script = ast.new_node_with_child(Token::SCRIPT, first);
        ast.watch_parsed_nodes(start, script, &7u8);
        let nodes = ast.parsed_script_nodes(script, 1, 2).unwrap();
        assert_eq!((nodes.node(0), nodes.node(1)), (first, script));
    }

    #[test]
    fn validated_properties_below_the_script_are_noticed() {
        let (mut ast, script, statements) = generated(1);
        assert!(ast.parsed_nodes_have_no_validated_props(script));
        let name = statements[0].get_first_child(&ast).unwrap();
        name.set_declared_constant_var(&mut ast, true);
        assert!(ast.parsed_nodes_have_no_validated_props(script));
        name.set_is_parenthesized(&mut ast, true);
        assert!(!ast.parsed_nodes_have_no_validated_props(script));
        let (mut ast, script, _) = generated(0);
        let parsed = script.get_first_child(&ast).unwrap();
        parsed.put_boolean_prop(&mut ast, Prop::IS_PARENTHESIZED, true);
        assert!(!ast.parsed_nodes_have_no_validated_props(script));
    }

    #[test]
    fn an_empty_parameter_name_is_a_change_of_a_name() {
        let mut ast = Ast::new();
        let start = ast.node_count();
        let param = ast.new_string_with_token(Token::NAME, "a");
        let params = ast.new_node_with_child(Token::PARAM_LIST, param);
        let script = ast.new_node_with_child(Token::SCRIPT, params);
        ast.watch_parsed_nodes(start, script, &7u8);
        let known = |ast: &Ast| {
            ast.parsed_script_record::<u8>(script, SnapshotUse::SyntaxAndNonParamNames)
                .is_some()
        };
        param.set_string(&mut ast, "b");
        assert!(known(&ast));
        param.set_string(&mut ast, "");
        assert!(!known(&ast));
    }
}
