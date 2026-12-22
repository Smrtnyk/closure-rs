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

//! Rust-only (performance divergence): replaces the types and some properties of all nodes of a
//! loaded script by position, without walking its tree (closure-jscomp's `ConvertTypesToColors`
//! over the bundled externs).
use super::{
    Ast, INLINE_PROPS_MASK, NodeId, NodeType, ObjectProp, PROP_MASK_CONST_BITS, Prop, PropListItem,
    PropValue, TokenSet, snapshot_watch,
};
use crate::check_state;
use crate::fast_hash::LookupMap;
use crate::jscomp_colors::color::Color;
use crate::{jsdoc_info::JSDocInfo, jstype::TypeId};
use std::ops::Range;
use std::sync::Arc;

/// The types of the nodes whose types `Ast::replace_jstypes_in_postorder` replaced with the slots
/// of colors that are not known yet, and what else it found.
pub struct PendingColors {
    /// The distinct types in the order of their first node: the color of the i-th has the slot
    /// `first_slot + i`.
    pub types: Vec<TypeId>,
    first_slot: u32,
    /// By `TypeId`: the slot, or `NO_SLOT`.
    slots: Vec<u32>,
    /// The nodes with one of the tokens that were asked for.
    pub found: Vec<NodeId>,
    /// The nodes with one of the properties that were asked for.
    pub with_props: Vec<NodeId>,
}

const NO_SLOT: u32 = u32::MAX;

impl PendingColors {
    #[cold]
    #[inline(never)]
    fn add_type(&mut self, t: TypeId) -> u32 {
        let index = t.0 as usize;
        if index >= self.slots.len() {
            self.slots.resize(index + 1, NO_SLOT);
        }
        let slot = self.first_slot + self.types.len() as u32;
        self.slots[index] = slot;
        self.types.push(t);
        slot
    }
}

/// What `Ast::convert_props_in_range` makes of a JSDoc.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DocConversion {
    Drop,
    /// The result is the same for all JSDocs with this key.
    ByKey(u32),
    Other,
}

impl Ast {
    /// Whether some node of the arena has one of the properties in `mask`.
    pub fn any_node_has_prop(&self, mask: u64) -> bool {
        self.prop_masks.iter().fold(0, |all, props| all | props) & mask != 0
    }

    /// `type_count` is the number of types there are.
    pub fn pending_colors(&self, type_count: usize) -> PendingColors {
        PendingColors {
            types: Vec::new(),
            first_slot: self.colors.len() as u32,
            slots: vec![NO_SLOT; type_count],
            found: Vec::new(),
            with_props: Vec::new(),
        }
    }

    /// Visits the nodes of the subtree `root`, a node after its children: gives each node with a
    /// type the slot of the type's color, which `set_pending_colors` has to define before anything
    /// reads colors, and lists the nodes with a token in `tokens` and those with a property in
    /// `mask` outside of the slots `without_props`.
    pub fn replace_jstypes_in_postorder(
        &mut self,
        root: NodeId,
        tokens: &TokenSet,
        mask: u64,
        without_props: Range<u32>,
        pending: &mut PendingColors,
    ) {
        let without_props = without_props.start as usize..without_props.end as usize;
        let mut changed = Vec::new();
        let tracking = self.tracking_data_changes;
        let links = &self.links[..];
        let props = &self.prop_masks[..];
        let types = &mut self.types[..];
        let mut n = root;
        let mut link = &links[n.arena_index()];
        loop {
            while let Some(first) = link.first {
                n = first;
                link = &links[n.arena_index()];
            }
            loop {
                let index = n.arena_index();
                if tokens.contains(link.token) {
                    pending.found.push(n);
                }
                if let Some(node_type) = types.get_mut(index)
                    && let Some(NodeType::JSType(t)) = *node_type
                {
                    let slot = match pending.slots.get(t.0 as usize) {
                        Some(&slot) if slot != NO_SLOT => slot,
                        _ => pending.add_type(t),
                    };
                    *node_type = Some(NodeType::Color(slot));
                    if tracking {
                        changed.push(n);
                    }
                }
                if props[index] & mask != 0 && !without_props.contains(&index) {
                    pending.with_props.push(n);
                }
                if n == root {
                    for n in changed {
                        self.record_data_change_now(n);
                    }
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

    /// Defines the colors of `pending.types`.
    pub fn set_pending_colors<'a>(
        &mut self,
        pending: &PendingColors,
        colors: impl ExactSizeIterator<Item = &'a Color>,
    ) {
        check_state!(self.colors.len() == pending.first_slot as usize);
        check_state!(colors.len() == pending.types.len());
        for color in colors {
            let slot = self.colors.len() as u32;
            self.color_slots.entry(color.address()).or_insert(slot);
            self.colors.push(color.clone());
        }
    }

    /// Gives each node in slots `[start, end)` that has a type the color in the slot
    /// `color_slot_of` tells (see `color_slot_of`), or none.
    pub fn replace_jstypes_in_range(
        &mut self,
        start: u32,
        end: u32,
        mut color_slot_of: impl FnMut(&mut Ast, TypeId) -> Option<u32>,
    ) {
        let mut types = std::mem::take(&mut self.types);
        let end = (end as usize).min(types.len());
        let start = (start as usize).min(end);
        for (index, node_type) in types[start..end].iter_mut().enumerate() {
            if let Some(NodeType::JSType(old)) = *node_type {
                *node_type = color_slot_of(self, old).map(NodeType::Color);
                if self.tracking_data_changes {
                    self.record_data_change_now(NodeId::from_arena_index(start + index));
                }
            }
        }
        self.types = types;
    }

    /// Converts the JSDoc of the nodes in slots `[start, end)`, those of a loaded script, that
    /// have no other property kept in a list, as `conversion` says, and calls `convert` for each
    /// other node there with a property in `mask`, which includes JSDoc. `convert` has to do the
    /// same to JSDoc. For a node whose property list is one that its loader gave to several nodes
    /// and that was converted before, the result is copied. So `convert` may change only properties
    /// outside of `Prop::TYPE_BEFORE_CAST` that are kept in lists, in a way that depends only on the
    /// list.
    ///
    /// The lists that this takes from nodes are kept for `take_replaced_props`, unless the loader
    /// kept them itself: they are the last references to most of the externs' JSDoc.
    pub fn convert_props_in_range(
        &mut self,
        (start, end): (u32, u32),
        mask: u64,
        conversion: impl Fn(&JSDocInfo) -> DocConversion,
        mut convert: impl FnMut(&mut Ast, NodeId),
    ) {
        const DOC: u64 = 1 << Prop::JSDOC_INFO as u8;
        check_state!(mask & DOC != 0);
        let ranges = &mut self.snapshot_watches.ranges;
        let position = ranges.partition_point(|range| range.end <= start);
        let range = &mut ranges[position];
        check_state!(range.start == start && range.end == end);
        range.changes |= snapshot_watch::DOC;
        let loaded = range.loaded.take();
        let mut converted: Vec<Option<Arc<PropListItem>>> = Vec::new();
        // Whether `converted` has the result for the list; it may be the empty list.
        let mut is_converted: Vec<bool> = Vec::new();
        let mut by_key: LookupMap<u32, Arc<PropListItem>> = LookupMap::default();
        let mut replaced = std::mem::take(&mut self.replaced_props);
        if let Some(loaded) = &loaded {
            converted.resize(loaded.lists.len(), None);
            is_converted.resize(loaded.lists.len(), false);
        }
        for slot in start as usize..end as usize {
            let present = self.prop_masks[slot];
            if present & mask == 0 {
                continue;
            }
            let n = NodeId::from_arena_index(slot);
            if present & !(INLINE_PROPS_MASK | PROP_MASK_CONST_BITS) == DOC
                && let Some(list) = &self.props[slot]
                && list.next.is_none()
                && let PropValue::Object(ObjectProp::JSDocInfo(info)) = &list.value
            {
                match conversion(info) {
                    DocConversion::Drop => {
                        self.record_flag_change(n);
                        let list = self.props[slot].take();
                        replaced.extend(list.filter(|_| loaded.is_none()));
                        self.prop_masks[slot] = present & !DOC;
                        continue;
                    }
                    DocConversion::ByKey(key) => {
                        if let Some(converted) = by_key.get(&key) {
                            let converted = Some(Arc::clone(converted));
                            self.record_flag_change(n);
                            let list = std::mem::replace(&mut self.props[slot], converted);
                            replaced.extend(list.filter(|_| loaded.is_none()));
                        } else {
                            convert(self, n);
                            // The JSDoc is still all there is in the list, unless it is gone.
                            if let Some(list) = &self.props[slot]
                                && list.next.is_none()
                                && self.prop_masks[slot] == present
                            {
                                by_key.insert(key, Arc::clone(list));
                            }
                        }
                        continue;
                    }
                    DocConversion::Other => {}
                }
            }
            let list = loaded.as_deref().and_then(|loaded| {
                let list = usize::from(loaded.index[slot - start as usize]);
                let as_loaded = matches!(
                    (&loaded.lists[list].0, &self.props[slot]),
                    (Some(a), Some(b)) if Arc::ptr_eq(a, b)
                );
                (as_loaded && present & (1 << Prop::TYPE_BEFORE_CAST as u8) == 0).then_some(list)
            });
            match list {
                Some(list) if is_converted[list] => {
                    self.record_flag_change(n);
                    self.set_prop_list_preserving_inline(n, converted[list].clone());
                }
                Some(list) => {
                    convert(self, n);
                    converted[list] = self.props[slot].clone();
                    is_converted[list] = true;
                }
                None => convert(self, n),
            }
        }
        self.snapshot_watches.ranges[position].loaded = loaded;
        self.replaced_props = replaced;
    }

    /// The property lists that `convert_props_in_range` has replaced since the last call, for the
    /// caller to drop where it likes.
    pub fn take_replaced_props(&mut self) -> Vec<Arc<PropListItem>> {
        std::mem::take(&mut self.replaced_props)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::token::Token;

    #[test]
    fn types_become_the_slots_of_colors_to_come() {
        use crate::jscomp_colors::standard_colors::{NUMBER, STRING};
        let mut ast = Ast::new();
        let nodes: Vec<_> = (0..5).map(|_| ast.new_node(Token::EMPTY)).collect();
        // 4 (0 (1, 2)), and 3 apart.
        let block = ast.new_node_with_children2(Token::BLOCK, nodes[1], nodes[2]);
        nodes[0].add_child_to_back(&mut ast, block);
        nodes[4].add_child_to_back(&mut ast, nodes[0]);
        for (n, t) in [(1, 7), (2, 3), (0, 7), (3, 7)] {
            nodes[n].set_jstype(&mut ast, Some(TypeId(t)));
        }
        nodes[2].put_boolean_prop(&mut ast, Prop::ADDED_BLOCK, true);
        nodes[4].put_boolean_prop(&mut ast, Prop::ADDED_BLOCK, true);
        let mask = 1 << Prop::ADDED_BLOCK as u8;
        assert!(ast.any_node_has_prop(mask));
        assert!(!ast.any_node_has_prop(1 << Prop::JSDOC_INFO as u8));
        // The number of types is only a hint.
        let mut pending = ast.pending_colors(4);
        let tokens = TokenSet::of(&[Token::BLOCK]);
        let skipped = nodes[4].arena_index() as u32;
        let without_props = skipped..skipped + 1;
        ast.replace_jstypes_in_postorder(nodes[4], &tokens, mask, without_props, &mut pending);
        assert_eq!(pending.types, [TypeId(7), TypeId(3)]);
        assert_eq!(pending.found, [block]);
        assert_eq!(pending.with_props, [nodes[2]]);
        ast.set_pending_colors(&pending, [&*STRING, &*NUMBER].into_iter());
        let color = |n: usize| nodes[n].get_color(&ast);
        assert_eq!(color(0).as_ref(), Some(&*STRING));
        assert_eq!(color(1).as_ref(), Some(&*STRING));
        assert_eq!(color(2).as_ref(), Some(&*NUMBER));
        assert_eq!(color(4), None);
        assert_eq!(nodes[3].get_jstype(&ast), Some(TypeId(7)));
        assert_eq!(ast.color_slot_of(&NUMBER), 1);
    }

    #[test]
    fn types_in_a_range_become_colors() {
        let mut ast = Ast::new();
        let nodes: Vec<_> = (0..5).map(|_| ast.new_node(Token::EMPTY)).collect();
        for (i, n) in nodes.iter().enumerate().skip(1) {
            n.set_jstype(&mut ast, Some(TypeId(i as u32)));
        }
        let color = crate::jscomp_colors::standard_colors::STRING.clone();
        ast.replace_jstypes_in_range(0, 3, |ast, old| {
            (old == TypeId(1)).then(|| ast.color_slot_of(&color))
        });
        assert!(!nodes[0].has_color(&ast) && !nodes[0].has_jstype(&ast));
        assert_eq!(nodes[1].get_color(&ast), Some(color));
        assert!(!nodes[2].has_color(&ast) && !nodes[2].has_jstype(&ast));
        assert_eq!(nodes[3].get_jstype(&ast), Some(TypeId(3)));
        // The column of types may end before the range does.
        ast.replace_jstypes_in_range(3, 100, |_, _| None);
        assert!(!nodes[4].has_jstype(&ast));
    }

    #[test]
    fn a_property_list_shared_by_loaded_nodes_is_converted_once() {
        let mut ast = Ast::new();
        let doc = || {
            let mut doc = JSDocInfo::builder();
            doc.record_no_side_effects();
            doc.build()
        };
        let nodes: Vec<_> = (0..4).map(|_| ast.new_node(Token::EMPTY)).collect();
        nodes[0].set_jsdoc_info(&mut ast, doc());
        nodes[2].set_jsdoc_info(&mut ast, doc());
        let shared = ast.props[0].clone();
        ast.set_prop_list_preserving_inline(nodes[1], shared.clone());
        nodes[1].put_boolean_prop(&mut ast, Prop::IS_PARENTHESIZED, true);
        let mask = 1u64 << Prop::JSDOC_INFO as u8;
        ast.snapshot_watches.pending_loaded = Some(Box::new(snapshot_watch::LoadedProps {
            start: 0,
            lists: vec![(None, 0), (shared, mask)],
            // The list of the third node is no longer the loaded one.
            index: vec![1, 1, 1, 0],
            source_name: String::new(),
        }));
        ast.watch_parsed_nodes(0, nodes[3], &0u8);
        let mut calls = Vec::new();
        let keep = |_: &JSDocInfo| DocConversion::Other;
        ast.convert_props_in_range((0, 4), mask, keep, |ast, n| {
            calls.push(n);
            n.set_jsdoc_info(ast, None);
        });
        assert_eq!(calls, [nodes[0], nodes[2]]);
        for n in &nodes {
            assert!(n.get_jsdoc_info(&ast).is_none());
            assert!(ast.props[n.arena_index()].is_none());
        }
        assert!(nodes[1].get_boolean_prop(&ast, Prop::IS_PARENTHESIZED));
        assert_eq!(ast.loaded_prop_records(), 1);
        assert!(
            ast.parsed_script_record::<u8>(nodes[3], super::super::SnapshotUse::SyntaxAndJsDoc)
                .is_none()
        );
    }

    #[test]
    fn a_dropped_doc_takes_no_other_property_along() {
        let mut ast = Ast::new();
        let nodes: Vec<_> = (0..4).map(|_| ast.new_node(Token::EMPTY)).collect();
        for (i, n) in nodes.iter().enumerate() {
            let mut doc = JSDocInfo::builder();
            doc.record_no_side_effects();
            if i == 3 {
                doc.record_no_inline();
            }
            let doc = doc.build();
            n.set_jsdoc_info(&mut ast, doc);
        }
        nodes[1].put_boolean_prop(&mut ast, Prop::IS_PARENTHESIZED, true);
        nodes[2].set_typedef_type_prop(&mut ast, Some(TypeId(1)));
        ast.watch_parsed_nodes(0, nodes[3], &0u8);
        let mut calls = Vec::new();
        ast.convert_props_in_range(
            (0, 4),
            1 << Prop::JSDOC_INFO as u8,
            |doc| {
                if doc.is_no_inline() {
                    DocConversion::Other
                } else {
                    DocConversion::Drop
                }
            },
            |_, n| calls.push(n),
        );
        assert_eq!(calls, [nodes[2], nodes[3]]);
        for n in &nodes[..2] {
            assert!(n.get_jsdoc_info(&ast).is_none());
            assert!(ast.props[n.arena_index()].is_none());
        }
        assert!(nodes[1].get_boolean_prop(&ast, Prop::IS_PARENTHESIZED));
        assert_eq!(nodes[2].get_typedef_type_prop(&ast), Some(TypeId(1)));
        assert!(nodes[2].get_jsdoc_info(&ast).is_some());
    }

    #[test]
    fn docs_with_the_same_key_get_one_property_list() {
        let mut ast = Ast::new();
        let nodes: Vec<_> = (0..6).map(|_| ast.new_node(Token::EMPTY)).collect();
        for n in &nodes[..5] {
            let mut doc = JSDocInfo::builder();
            doc.record_no_side_effects();
            let doc = doc.build();
            n.set_jsdoc_info(&mut ast, doc);
        }
        nodes[2].put_boolean_prop(&mut ast, Prop::IS_PARENTHESIZED, true);
        // Another property in the list, and one that `convert` removes.
        nodes[3].set_typedef_type_prop(&mut ast, Some(TypeId(1)));
        ast.watch_parsed_nodes(0, nodes[5], &0u8);
        let mut calls = Vec::new();
        ast.convert_props_in_range(
            (0, 6),
            1 << Prop::JSDOC_INFO as u8,
            |_| DocConversion::ByKey(4),
            |ast, n| {
                calls.push(n);
                let mut doc = JSDocInfo::builder();
                doc.record_no_inline();
                let doc = doc.build();
                n.set_jsdoc_info(ast, doc);
            },
        );
        assert_eq!(calls, [nodes[0], nodes[3]]);
        for n in &nodes[..5] {
            assert!(n.get_jsdoc_info(&ast).unwrap().is_no_inline());
        }
        for n in [1, 2, 4] {
            let lists = (
                &ast.props[nodes[0].arena_index()],
                &ast.props[nodes[n].arena_index()],
            );
            assert!(matches!(lists, (Some(a), Some(b)) if Arc::ptr_eq(a, b)));
        }
        assert!(nodes[2].get_boolean_prop(&ast, Prop::IS_PARENTHESIZED));
        assert!(!nodes[1].get_boolean_prop(&ast, Prop::IS_PARENTHESIZED));
        assert_eq!(nodes[3].get_typedef_type_prop(&ast), Some(TypeId(1)));
        assert!(nodes[5].get_jsdoc_info(&ast).is_none());
    }
}
