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

//! Build-time snapshot of one parsed, diagnostic-free extern file. Local node ids include
//! detached JSDoc type trees. Indexed tables preserve sharing of property lists, JSDoc,
//! expressions and strings. Only parser-produced values can be captured.

use super::{
    Ast, NodeCold, NodeId, NodeKind, NodeKindTag, NodeLinks, ObjectProp, OtherNodeKind,
    PreparsedIdMap, PresenceSummary, Prop, PropListItem, PropValue, TemplateLiteralStrings,
    try_inline_number,
};
use crate::{
    fast_hash::IndexMap,
    js_string::JsString,
    js_type_expression::{IMPLICIT_TEMPLATE_BOUND_SOURCE, JSTypeExpression},
    jsdoc_info::{
        IdGenerator, JSDocInfo, PerFileClosureUnawareMode, PropertyValue, SeenTags, Visibility,
    },
    rhino_string_pool::RhinoStringPool,
    static_source_file::StaticSourceFile,
};
use num_bigint::BigInt;
use serde::{Deserialize, Serialize};
use std::{
    num::NonZeroU32,
    sync::{Arc, Mutex},
};

#[derive(Serialize, Deserialize)]
pub struct AstSnapshot<F> {
    root: NodeId,
    bound_first_use: Option<u32>,
    presence: PresenceSummary,
    strings: Vec<(bool, Vec<u16>)>,
    features: Vec<F>,
    expression_roots: Vec<NodeId>,
    docs: Vec<Doc>,
    properties: Vec<Property>,
    nodes: Vec<Node>,
}

#[derive(Serialize, Deserialize)]
struct Node {
    links: NodeLinks,
    lineno_charno: i32,
    length: i32,
    original_name: Option<usize>,
    kind: Kind,
    head: Option<usize>,
}

#[derive(Serialize, Deserialize)]
enum Kind {
    Plain,
    Number(f64),
    BigInt(Vec<u8>),
    String(usize),
    Template { raw: usize, cooked: Option<usize> },
}

/// The built-in externs fit in 16-bit local node, string and property indices. Keep their
/// rows at a fixed stride so the target can read each one directly from the embedded bytes.
/// Zero represents an absent link, property or string. Non-string payloads and original
/// names are sparse. Larger inputs retain the ordinary snapshot encoding.
#[derive(Serialize, Deserialize)]
pub struct BundledAstSnapshot<F, B> {
    arena: AstSnapshot<F>,
    rows: Option<PackedRows<B>>,
}

#[derive(Serialize, Deserialize)]
struct PackedRows<B> {
    bytes: B,
    string_bytes: B,
    string_count: usize,
    tokens: Vec<crate::token::Token>,
    other_kinds: Vec<Kind>,
    original_names: Vec<(usize, usize)>,
}

const ROW_BYTES: usize = 21;
const OTHER_KIND: u16 = u16::MAX;

impl Kind {
    fn restore(self, strings: &[JsString]) -> NodeKind {
        let string = |id: usize| strings[id].clone();
        match self {
            Kind::Plain => NodeKind::Node,
            Kind::Number(number) => NodeKind::Number { number },
            Kind::BigInt(bytes) => NodeKind::BigInt {
                bigint: Arc::new(BigInt::from_signed_bytes_le(&bytes)),
            },
            Kind::String(id) => NodeKind::String { str: string(id) },
            Kind::Template { raw, cooked } => {
                NodeKind::TemplateLiteralSubstring(Box::new(TemplateLiteralStrings {
                    raw: string(raw),
                    cooked: cooked.map(string),
                }))
            }
        }
    }
}

impl<F: super::OpaqueProp + Clone> BundledAstSnapshot<F, &[u8]> {
    pub fn append(self, ast: &mut Ast, source: Arc<dyn StaticSourceFile>) -> NodeId {
        match self.rows {
            Some(rows) => {
                let strings = rows.strings();
                if self.arena.bound_first_use.is_some() && ast.implicit_template_bound.is_none() {
                    // This parse introduces the singleton in the middle of its local node IDs.
                    self.arena.append_rows(ast, source, rows.nodes(), strings)
                } else {
                    rows.append(ast, self.arena, source, strings)
                }
            }
            None => self.arena.append(ast, source),
        }
    }
}

impl PackedRows<&[u8]> {
    /// Decode code units into reusable scratch. Interned entries hit the pool by content
    /// without first allocating a temporary Java string. Non-interned entries remain
    /// separate allocations even if their code units are equal.
    fn strings(&self) -> Vec<JsString> {
        let mut bytes = self.string_bytes;
        let mut units = Vec::new();
        let mut strings = Vec::with_capacity(self.string_count);
        while let Some((header, rest)) = bytes.split_first_chunk::<4>() {
            let header = u32::from_le_bytes(*header);
            let len = (header >> 2) as usize;
            let narrow = header & 2 != 0;
            let (data, rest) = rest.split_at(if narrow { len } else { len * 2 });
            bytes = rest;
            units.clear();
            if narrow {
                units.extend(data.iter().copied().map(u16::from));
            } else {
                units.extend(
                    data.as_chunks::<2>()
                        .0
                        .iter()
                        .copied()
                        .map(u16::from_le_bytes),
                );
            }
            strings.push(if header & 1 != 0 {
                RhinoStringPool::add_or_get_units(&units)
            } else {
                JsString::from_slice(&units)
            });
        }
        assert!(bytes.is_empty() && strings.len() == self.string_count);
        strings
    }

    /// With no implicit bound to insert, each local link has the same relocation. Fill the
    /// arena columns in place and restore each shared property list's summary once.
    fn append<F: super::OpaqueProp + Clone>(
        self,
        ast: &mut Ast,
        arena: AstSnapshot<F>,
        source: Arc<dyn StaticSourceFile>,
        strings: Vec<JsString>,
    ) -> NodeId {
        let (rows, remainder) = self.bytes.as_chunks::<ROW_BYTES>();
        assert!(remainder.is_empty(), "incomplete bundled extern row");
        let base = ast.node_count();
        base.checked_add(u32::try_from(rows.len()).unwrap())
            .expect("Node arena capacity exceeded");
        let map = PreparsedIdMap {
            base,
            bound_at: None,
        };
        let root = map.map(arena.root);
        ast.presence.merge(&arena.presence);
        let source_name = source.get_name().to_owned();
        let source_id = ast.alloc_source_file_id(Arc::clone(&source));
        let lists = arena.property_lists(ast, source, map, &strings);
        // Packed property indices are one-based. Slot zero describes nodes without properties.
        let mut properties = Vec::with_capacity(lists.len() + 1);
        properties.push((None, 0u64, None, 0i32, 0u8, 0u16));
        properties.extend(
            lists
                .into_iter()
                .map(|head| super::split_inline_from_list(Some(head), source_id)),
        );
        let has_any_jsdoc = properties.iter().any(|p| p.2.is_some());
        let has_any_ct = properties.iter().any(|p| p.3 != 0);
        let has_any_se = properties.iter().any(|p| p.4 != 0);
        let word = |row: &[u8; ROW_BYTES], at| u16::from_le_bytes([row[at], row[at + 1]]);
        let link =
            |local| NonZeroU32::new(u32::from(local)).map(|n| NodeId(n.checked_add(base).unwrap()));
        let static_strings: Vec<Option<&'static JsString>> =
            strings.iter().map(JsString::as_static_ref).collect();
        if !self.other_kinds.is_empty() {
            ast.other_kinds.reserve(self.other_kinds.len());
        }
        let mut other_kinds = self.other_kinds.into_iter();
        ast.links.reserve(rows.len());
        ast.strings.reserve(rows.len());
        for (i, row) in rows.iter().enumerate() {
            let first_link = link(word(row, 2));
            let (packed_kind, str_slot) = match word(row, 18) {
                0 => (NodeLinks::pack_kind(NodeKindTag::Node), None),
                OTHER_KIND => {
                    let dst = map.node_at(i);
                    match other_kinds
                        .next()
                        .expect("bundled extern payload")
                        .restore(&strings)
                    {
                        NodeKind::Node => (NodeLinks::pack_kind(NodeKindTag::Node), None),
                        NodeKind::Number { number } => {
                            if first_link.is_none()
                                && let Some(small) = try_inline_number(number)
                            {
                                (NodeLinks::pack_inline_number(small), None)
                            } else {
                                ast.other_kinds.insert(dst, OtherNodeKind::Number(number));
                                (NodeLinks::pack_kind(NodeKindTag::Number), None)
                            }
                        }
                        NodeKind::BigInt { bigint } => {
                            ast.other_kinds.insert(dst, OtherNodeKind::BigInt(bigint));
                            (NodeLinks::pack_kind(NodeKindTag::BigInt), None)
                        }
                        NodeKind::String { str } => {
                            if let Some(static_s) = str.as_static_ref() {
                                (NodeLinks::pack_kind(NodeKindTag::String), Some(static_s))
                            } else {
                                ast.has_owned_strings = true;
                                ast.other_kinds
                                    .insert(dst, OtherNodeKind::OwnedString(Box::new(str)));
                                (NodeLinks::pack_kind(NodeKindTag::OwnedString), None)
                            }
                        }
                        NodeKind::TemplateLiteralSubstring(s) => {
                            ast.other_kinds
                                .insert(dst, OtherNodeKind::TemplateLiteralSubstring(s));
                            (
                                NodeLinks::pack_kind(NodeKindTag::TemplateLiteralSubstring),
                                None,
                            )
                        }
                    }
                }
                id => {
                    let str_idx = usize::from(id - 1);
                    if let Some(static_s) = static_strings[str_idx] {
                        (NodeLinks::pack_kind(NodeKindTag::String), Some(static_s))
                    } else {
                        let dst = map.node_at(i);
                        ast.has_owned_strings = true;
                        ast.other_kinds.insert(
                            dst,
                            OtherNodeKind::OwnedString(Box::new(strings[str_idx].clone())),
                        );
                        (NodeLinks::pack_kind(NodeKindTag::OwnedString), None)
                    }
                }
            };
            ast.links.push(NodeLinks {
                subtree_tokens: Default::default(),
                subtree_size_and_kind: packed_kind,
                token: self.tokens[usize::from(row[20])],
                parent: link(word(row, 0)),
                first: first_link,
                next: link(word(row, 4)),
                previous: link(word(row, 6)),
            });
            ast.strings.push(str_slot);
        }
        ast.cold.extend(rows.iter().map(|row| NodeCold {
            lineno_charno: i32::from_le_bytes(row[8..12].try_into().unwrap()),
            length: i32::from_le_bytes(row[12..16].try_into().unwrap()),
            original_name: None,
        }));
        ast.props.extend(
            rows.iter()
                .map(|row| properties[usize::from(word(row, 16))].0.clone()),
        );
        ast.prop_masks.extend(
            rows.iter()
                .map(|row| properties[usize::from(word(row, 16))].1),
        );
        ast.source_files.extend(
            rows.iter()
                .map(|row| properties[usize::from(word(row, 16))].5),
        );
        if has_any_jsdoc {
            for row in rows {
                if let Some(info) = &properties[usize::from(word(row, 16))].2 {
                    ast.presence.note_jsdoc(info);
                }
            }
        }
        for (i, name) in self.original_names {
            NodeId::store_original_name(ast, map.node_at(i), Some(strings[name].clone()));
        }
        if has_any_ct || has_any_se {
            for (i, row) in rows.iter().enumerate() {
                let p = &properties[usize::from(word(row, 16))];
                if p.3 != 0 {
                    ast.set_inline_change_time(map.node_at(i).arena_index(), p.3);
                }
                if p.4 != 0 {
                    ast.set_inline_side_effect_flags(map.node_at(i).arena_index(), p.4);
                }
            }
        }
        // Rust-only (performance divergence): what the nodes were loaded with, for
        // `Ast::prop_digest_range_since_load`.
        ast.snapshot_watches.pending_loaded = Some(Box::new(super::snapshot_watch::LoadedProps {
            start: base,
            lists: properties
                .iter()
                .map(|(list, mask, ..)| (list.clone(), *mask))
                .collect(),
            index: rows.iter().map(|row| word(row, 16)).collect(),
            source_name,
        }));
        root
    }

    fn nodes(self) -> impl ExactSizeIterator<Item = Node> {
        let (rows, remainder) = self.bytes.as_chunks::<ROW_BYTES>();
        assert!(remainder.is_empty(), "incomplete bundled extern row");
        let mut kinds = self.other_kinds.into_iter();
        let mut names = self.original_names.into_iter().peekable();
        rows.iter().enumerate().map(move |(i, row)| {
            let word = |at| u16::from_le_bytes([row[at], row[at + 1]]);
            let link = |at| NonZeroU32::new(u32::from(word(at))).map(NodeId);
            let kind = match word(18) {
                0 => Kind::Plain,
                OTHER_KIND => kinds.next().expect("bundled extern payload"),
                id => Kind::String(usize::from(id - 1)),
            };
            Node {
                links: NodeLinks {
                    subtree_tokens: Default::default(),
                    subtree_size_and_kind: 0,
                    token: self.tokens[usize::from(row[20])],
                    parent: link(0),
                    first: link(2),
                    next: link(4),
                    previous: link(6),
                },
                lineno_charno: i32::from_le_bytes(row[8..12].try_into().unwrap()),
                length: i32::from_le_bytes(row[12..16].try_into().unwrap()),
                head: word(16).checked_sub(1).map(usize::from),
                kind,
                original_name: names
                    .next_if(|(index, _)| *index == i)
                    .map(|(_, name)| name),
            }
        })
    }
}

#[derive(Serialize, Deserialize)]
struct Property {
    key: u8,
    next: Option<usize>,
    value: Value,
}

#[derive(Serialize, Deserialize)]
enum Value {
    Int(i32),
    Source,
    Features(usize),
    Doc(usize),
    Node(NodeId),
    SeenTags(u64),
}

#[derive(Serialize, Deserialize)]
struct Doc {
    bits: u64,
    keys: u64,
    values: Vec<DocValue>,
}

// Expression zero is Java's implicit template bound. Other expression ids are one-based.
#[derive(Serialize, Deserialize)]
enum DocValue {
    Null,
    Visibility(Visibility),
    Type(Option<usize>),
    Types(Vec<usize>),
    TypeMap(Vec<(usize, Option<usize>)>),
    NodeMap(Vec<(usize, NodeId)>),
    Int(i32),
    IdGenerator(IdGenerator),
    String(usize),
    Strings(Vec<usize>),
    StringMap(Vec<(usize, usize)>),
    Suppressions(Vec<(Vec<usize>, usize)>),
    StringSet(Vec<usize>),
    ClosureUnawareMode(PerFileClosureUnawareMode),
}

struct Encoder<'a, F> {
    source: &'a Arc<dyn StaticSourceFile>,
    features: IndexMap<usize, F>,
    bound: &'a Arc<JSTypeExpression>,
    strings: IndexMap<(bool, *const u16, usize), JsString>,
    expressions: IndexMap<usize, NodeId>,
    docs: IndexMap<usize, Doc>,
    properties: IndexMap<usize, Property>,
}

impl<F: super::OpaqueProp + Clone> AstSnapshot<F> {
    /// Capture only a parse whose object graph can be faithfully represented. Files with other
    /// property kinds continue to use the source parser when the bundled externs change.
    pub fn capture(ast: &Ast, root: NodeId, source: &Arc<dyn StaticSourceFile>) -> Option<Self> {
        if !ast.preparse || ast.types.iter().any(Option::is_some) {
            return None;
        }
        let mut enc = Encoder {
            source,
            features: IndexMap::default(),
            bound: ast.implicit_template_bound.as_ref()?,
            strings: IndexMap::default(),
            expressions: IndexMap::default(),
            docs: IndexMap::default(),
            properties: IndexMap::default(),
        };
        let mut nodes = Vec::with_capacity(ast.links.len());
        // Keep materialized inline-property heads alive for the entire capture and memoize inline
        // SOURCE_FILE tails so `Encoder::properties` (keyed by `Arc::as_ptr`) preserves exact
        // property list sharing and build-time snapshot fingerprints.
        let mut source_items: crate::fast_hash::LookupMap<u16, Arc<PropListItem>> =
            crate::fast_hash::LookupMap::default();
        let mut with_source_cache: crate::fast_hash::LookupMap<(usize, u16), Arc<PropListItem>> =
            crate::fast_hash::LookupMap::default();
        let mut kept_materialized = Vec::new();
        for (idx, ((&links, cold), prop_head)) in
            ast.links.iter().zip(&ast.cold).zip(&ast.props).enumerate()
        {
            let node_id = NodeId(NonZeroU32::new(idx as u32 + 1).unwrap());
            let kind = match links.kind_tag() {
                NodeKindTag::Node => Kind::Plain,
                NodeKindTag::Number | NodeKindTag::InlineNumber => {
                    Kind::Number(node_id.get_double(ast))
                }
                NodeKindTag::BigInt => Kind::BigInt(node_id.get_big_int(ast).to_signed_bytes_le()),
                NodeKindTag::String | NodeKindTag::OwnedString => {
                    Kind::String(enc.string(node_id.get_string_ref(ast)))
                }
                NodeKindTag::TemplateLiteralSubstring => {
                    let Some(OtherNodeKind::TemplateLiteralSubstring(s)) =
                        ast.other_kinds.get(&node_id)
                    else {
                        unreachable!()
                    };
                    Kind::Template {
                        raw: enc.string(&s.raw),
                        cooked: s.cooked.as_ref().map(|v| enc.string(v)),
                    }
                }
            };
            let mask = ast.prop_masks[idx];
            let mut full_head = prop_head.clone();
            let inline_candidates = mask & super::INLINE_PROPS_MASK;
            if inline_candidates != 0 {
                let mut list_mask = 0u64;
                if mask & super::PROP_MASK_SPILLED_INLINE != 0 {
                    let mut x = full_head.as_deref();
                    while let Some(item) = x {
                        list_mask |= 1u64 << item.prop_type;
                        x = item.next.as_deref();
                    }
                }
                let sf_id = ast.source_files[idx];
                if sf_id != 0 && ((inline_candidates & !list_mask) & super::SOURCE_FILE_BIT != 0) {
                    let sf_item = source_items.entry(sf_id).or_insert_with(|| {
                        let f = &ast.source_file_table[usize::from(sf_id) - 1];
                        PropListItem::object(
                            Prop::SOURCE_FILE as u8,
                            ObjectProp::StaticSourceFile(Arc::clone(f)),
                            None,
                        )
                    });
                    full_head = match full_head.as_ref() {
                        None => Some(Arc::clone(sf_item)),
                        Some(h) => {
                            let key = (Arc::as_ptr(h) as usize, sf_id);
                            let chained = with_source_cache.entry(key).or_insert_with(|| {
                                Ast::chain_prop_tail(Some(h), Arc::clone(sf_item))
                            });
                            Some(Arc::clone(chained))
                        }
                    };
                }
                let mut bits = (inline_candidates & super::INLINE_INT_PROPS_MASK) & !list_mask;
                while bits != 0 {
                    let p = bits.trailing_zeros() as u8;
                    bits &= bits - 1;
                    let prop = Prop::VALUES[p as usize];
                    let val = node_id.get_int_prop(ast, prop);
                    if val != 0 {
                        let next = full_head;
                        let item = PropListItem::int(p, val, next);
                        kept_materialized.push(Arc::clone(&item));
                        full_head = Some(item);
                    }
                }
            }
            let head = match full_head {
                Some(head) => Some(enc.property(&head)?),
                None => None,
            };
            nodes.push(Node {
                links,
                lineno_charno: cold.lineno_charno,
                length: cold.length,
                original_name: cold
                    .original_name
                    .map(|id| enc.string(ast.original_name(id))),
                kind,
                head,
            });
        }
        Some(Self {
            root,
            bound_first_use: ast.preparse_bound_first_use,
            presence: ast.presence,
            strings: enc
                .strings
                .into_values()
                .map(|s| (RhinoStringPool::is_pool_entry(&s), s.as_units().to_vec()))
                .collect(),
            features: enc.features.into_values().collect(),
            expression_roots: enc.expressions.into_values().collect(),
            docs: enc.docs.into_values().collect(),
            properties: enc.properties.into_values().collect(),
            nodes,
        })
    }

    /// Use the compact row and string representation when all local indices fit. Larger
    /// files still carry their complete captured representation.
    pub fn for_bundle(mut self) -> BundledAstSnapshot<F, Vec<u8>> {
        let rows = self.take_packed_rows();
        BundledAstSnapshot { arena: self, rows }
    }

    fn take_packed_rows(&mut self) -> Option<PackedRows<Vec<u8>>> {
        if self.nodes.len() > u16::MAX as usize
            || self.strings.len() >= OTHER_KIND as usize
            || self.properties.len() > u16::MAX as usize
            || self
                .strings
                .iter()
                .any(|(_, units)| units.len() > (u32::MAX >> 2) as usize)
        {
            return None;
        }
        let mut bytes = Vec::with_capacity(self.nodes.len() * ROW_BYTES);
        let string_count = self.strings.len();
        let mut string_bytes = Vec::new();
        for (interned, units) in self.strings.drain(..) {
            let narrow = units.iter().all(|unit| *unit <= u16::from(u8::MAX));
            let header = (units.len() as u32) << 2 | (u32::from(narrow) << 1) | u32::from(interned);
            string_bytes.extend_from_slice(&header.to_le_bytes());
            if narrow {
                string_bytes.extend(units.into_iter().map(|unit| unit as u8));
            } else {
                string_bytes.extend(units.into_iter().flat_map(u16::to_le_bytes));
            }
        }
        let mut tokens = IndexMap::<_, _>::default();
        let mut other_kinds = Vec::new();
        let mut original_names = Vec::new();
        for (i, node) in self.nodes.drain(..).enumerate() {
            let link = node.links;
            for id in [link.parent, link.first, link.next, link.previous] {
                bytes.extend_from_slice(&(id.map_or(0, |n| n.0.get()) as u16).to_le_bytes());
            }
            bytes.extend_from_slice(&node.lineno_charno.to_le_bytes());
            bytes.extend_from_slice(&node.length.to_le_bytes());
            bytes.extend_from_slice(&(node.head.map_or(0, |i| i + 1) as u16).to_le_bytes());
            let kind = match node.kind {
                Kind::Plain => 0,
                Kind::String(i) => (i + 1) as u16,
                kind => {
                    other_kinds.push(kind);
                    OTHER_KIND
                }
            };
            bytes.extend_from_slice(&kind.to_le_bytes());
            let entry = tokens.entry(link.token);
            bytes.push(u8::try_from(entry.index()).expect("number of Rhino tokens"));
            entry.or_insert(());
            if let Some(name) = node.original_name {
                original_names.push((i, name));
            }
        }
        Some(PackedRows {
            bytes,
            string_bytes,
            string_count,
            tokens: tokens.into_keys().collect(),
            other_kinds,
            original_names,
        })
    }

    /// Instantiate in the destination arena at the point where the compiler asks for this file.
    pub fn append(mut self, ast: &mut Ast, source: Arc<dyn StaticSourceFile>) -> NodeId {
        let nodes = std::mem::take(&mut self.nodes);
        let strings = std::mem::take(&mut self.strings)
            .into_iter()
            .map(|(interned, units)| {
                let s = JsString::from_units(units);
                if interned {
                    RhinoStringPool::add_or_get(s)
                } else {
                    s
                }
            })
            .collect();
        self.append_rows(ast, source, nodes.into_iter(), strings)
    }

    fn append_rows(
        self,
        ast: &mut Ast,
        source: Arc<dyn StaticSourceFile>,
        nodes: impl ExactSizeIterator<Item = Node>,
        strings: Vec<JsString>,
    ) -> NodeId {
        let string = |id: usize| strings[id].clone();
        ast.presence.merge(&self.presence);
        // The bundled parses normally carry no original names. Collect only the populated
        // slots so they can be installed with their final node ids after the append.
        let mut original_names = Vec::new();
        let rows = nodes.enumerate().map(|(i, node)| {
            if let Some(name) = node.original_name {
                original_names.push((i, name));
            }
            let kind = node.kind.restore(&strings);
            (
                kind,
                node.links,
                NodeCold {
                    lineno_charno: node.lineno_charno,
                    length: node.length,
                    original_name: None,
                },
                node.head,
            )
        });
        let (map, heads) = ast.append_preparsed_nodes(self.bound_first_use, rows);
        for (i, name) in original_names {
            NodeId::store_original_name(ast, map.node_at(i), Some(string(name)));
        }
        let root = map.map(self.root);
        let source_id = ast.alloc_source_file_id(Arc::clone(&source));
        let properties: Vec<_> = self
            .property_lists(ast, source, map, &strings)
            .into_iter()
            .map(|head| super::split_inline_from_list(Some(head), source_id))
            .collect();
        for (i, head) in heads.into_iter().enumerate() {
            if let Some(index) = head {
                let (ref list, mask, ref doc, ct, se, sf_id) = properties[index];
                let dst = map.node_at(i);
                let slot = dst.arena_index();
                if let Some(info) = doc {
                    ast.presence.note_jsdoc(info);
                }
                ast.props[slot] = list.clone();
                ast.prop_masks[slot] = mask;
                ast.source_files[slot] = sf_id;
                if ct != 0 {
                    ast.set_inline_change_time(slot, ct);
                }
                if se != 0 {
                    ast.set_inline_side_effect_flags(slot, se);
                }
            }
        }
        root
    }
    fn property_lists(
        self,
        ast: &Ast,
        source: Arc<dyn StaticSourceFile>,
        map: PreparsedIdMap,
        strings: &[JsString],
    ) -> Vec<Arc<PropListItem>> {
        let string = |id: usize| strings[id].clone();
        let mut expression_source: Option<Arc<String>> = None;
        let expressions: Vec<_> = self
            .expression_roots
            .into_iter()
            .map(|root| {
                let name =
                    expression_source.get_or_insert_with(|| Arc::new(source.get_name().to_owned()));
                Arc::new(JSTypeExpression::with_shared_source(
                    map.map(root),
                    name.clone(),
                ))
            })
            .collect();
        let expr = |id: usize| match id.checked_sub(1) {
            Some(i) => expressions[i].clone(),
            None => ast
                .implicit_template_bound
                .clone()
                .expect("parsed template bound"),
        };
        let docs: Vec<_> = self
            .docs
            .into_iter()
            .map(|doc| {
                let values = doc.values.into_iter().map(|v| match v {
                    DocValue::Null => PropertyValue::Null,
                    DocValue::Visibility(v) => PropertyValue::Visibility(v),
                    DocValue::Type(e) => PropertyValue::TypeExpr(e.map(expr)),
                    DocValue::Types(v) => {
                        PropertyValue::TypeList(v.into_iter().map(expr).collect())
                    }
                    DocValue::TypeMap(v) => PropertyValue::TypeMap(Box::new(
                        v.into_iter()
                            .map(|(k, e)| (string(k), e.map(expr)))
                            .collect(),
                    )),
                    DocValue::NodeMap(v) => PropertyValue::NodeMap(Box::new(
                        v.into_iter()
                            .map(|(k, n)| (string(k), map.map(n)))
                            .collect(),
                    )),
                    DocValue::Int(n) => PropertyValue::Int(n),
                    DocValue::IdGenerator(g) => PropertyValue::IdGenerator(g),
                    DocValue::String(s) => PropertyValue::Str(string(s)),
                    DocValue::Strings(v) => {
                        PropertyValue::StrList(v.into_iter().map(string).collect())
                    }
                    DocValue::StringMap(v) => PropertyValue::StrMap(Box::new(
                        v.into_iter().map(|(k, s)| (string(k), string(s))).collect(),
                    )),
                    DocValue::Suppressions(v) => PropertyValue::Suppressions(
                        v.into_iter()
                            .map(|(keys, s)| (keys.into_iter().map(string).collect(), string(s)))
                            .collect(),
                    ),
                    DocValue::StringSet(v) => {
                        PropertyValue::StrSet(Box::new(v.into_iter().map(string).collect()))
                    }
                    DocValue::ClosureUnawareMode(m) => PropertyValue::ClosureUnawareMode(m),
                });
                Arc::new(JSDocInfo::from_snapshot_properties(
                    doc.bits, doc.keys, values,
                ))
            })
            .collect();
        let features: Vec<_> = self
            .features
            .into_iter()
            .map(|f| ObjectProp::Opaque(Arc::new(f)))
            .collect();
        let mut properties: Vec<Arc<PropListItem>> = Vec::with_capacity(self.properties.len());
        for prop in self.properties {
            let value = match prop.value {
                Value::Int(n) => PropValue::Int(n),
                Value::Source => PropValue::Object(ObjectProp::StaticSourceFile(source.clone())),
                Value::Features(i) => PropValue::Object(features[i].clone()),
                Value::Doc(i) => PropValue::Object(ObjectProp::JSDocInfo(docs[i].clone())),
                Value::Node(n) => PropValue::Object(ObjectProp::Node(map.map(n))),
                Value::SeenTags(bits) => {
                    PropValue::Object(ObjectProp::SeenTags(SeenTags::new(bits)))
                }
            };
            let next = prop.next.map(|i| properties[i].clone());
            properties.push(Arc::new(PropListItem {
                prop_type: prop.key,
                value,
                next,
            }));
        }
        properties
    }
}

impl<F: super::OpaqueProp + Clone> Encoder<'_, F> {
    fn string(&mut self, s: &JsString) -> usize {
        let units = s.as_units();
        let entry = self
            .strings
            .entry((s.is_interned(), units.as_ptr(), units.len()));
        let index = entry.index();
        entry.or_insert_with(|| s.clone());
        index
    }

    fn expression(&mut self, e: &Arc<JSTypeExpression>) -> Option<usize> {
        if Arc::ptr_eq(e, self.bound) {
            return Some(0);
        }
        if e.get_source_name() != self.source.get_name() {
            return None;
        }
        let key = Arc::as_ptr(e) as usize;
        let entry = self.expressions.entry(key);
        let id = entry.index() + 1;
        entry.or_insert(e.get_root());
        Some(id)
    }

    fn doc(&mut self, info: &Arc<JSDocInfo>) -> Option<usize> {
        let key = Arc::as_ptr(info) as usize;
        if let Some(id) = self.docs.get_index_of(&key) {
            return Some(id);
        }
        let (bits, keys, props) = info.snapshot_properties();
        let values = props
            .iter()
            .map(|v| self.doc_value(v))
            .collect::<Option<_>>()?;
        Some(self.docs.insert_full(key, Doc { bits, keys, values }).0)
    }

    fn optional_expr(&mut self, e: &Option<Arc<JSTypeExpression>>) -> Option<Option<usize>> {
        match e {
            Some(e) => Some(Some(self.expression(e)?)),
            None => Some(None),
        }
    }

    fn doc_value(&mut self, v: &PropertyValue) -> Option<DocValue> {
        Some(match v {
            PropertyValue::Null => DocValue::Null,
            PropertyValue::Visibility(v) => DocValue::Visibility(*v),
            PropertyValue::TypeExpr(e) => DocValue::Type(self.optional_expr(e)?),
            PropertyValue::TypeList(v) => DocValue::Types(
                v.iter()
                    .map(|e| self.expression(e))
                    .collect::<Option<_>>()?,
            ),
            PropertyValue::TypeMap(v) => DocValue::TypeMap(
                v.iter()
                    .map(|(s, e)| Some((self.string(s), self.optional_expr(e)?)))
                    .collect::<Option<_>>()?,
            ),
            PropertyValue::NodeMap(v) => {
                DocValue::NodeMap(v.iter().map(|(s, n)| (self.string(s), *n)).collect())
            }
            PropertyValue::Int(n) => DocValue::Int(*n),
            PropertyValue::IdGenerator(g) => DocValue::IdGenerator(*g),
            PropertyValue::Str(s) => DocValue::String(self.string(s)),
            PropertyValue::StrList(v) => {
                DocValue::Strings(v.iter().map(|s| self.string(s)).collect())
            }
            PropertyValue::StrMap(v) => DocValue::StringMap(
                v.iter()
                    .map(|(k, s)| (self.string(k), self.string(s)))
                    .collect(),
            ),
            PropertyValue::Suppressions(v) => DocValue::Suppressions(
                v.iter()
                    .map(|(keys, s)| {
                        (
                            keys.iter().map(|k| self.string(k)).collect(),
                            self.string(s),
                        )
                    })
                    .collect(),
            ),
            PropertyValue::StrSet(v) => {
                DocValue::StringSet(v.iter().map(|s| self.string(s)).collect())
            }
            PropertyValue::ClosureUnawareMode(m) => DocValue::ClosureUnawareMode(*m),
            PropertyValue::Markers(_) => return None,
        })
    }

    fn property(&mut self, prop: &Arc<PropListItem>) -> Option<usize> {
        let key = Arc::as_ptr(prop) as usize;
        if let Some(id) = self.properties.get_index_of(&key) {
            return Some(id);
        }
        let next = match &prop.next {
            Some(next) => Some(self.property(next)?),
            None => None,
        };
        let value = match &prop.value {
            PropValue::Int(v) => Value::Int(*v),
            PropValue::Object(ObjectProp::StaticSourceFile(f)) if Arc::ptr_eq(f, self.source) => {
                Value::Source
            }
            PropValue::Object(ObjectProp::Opaque(obj))
                if prop.prop_type == Prop::FEATURE_SET as u8 =>
            {
                let value = obj.as_ref().as_any().downcast_ref::<F>()?;
                let entry = self.features.entry(Arc::as_ptr(obj) as *const () as usize);
                let index = entry.index();
                entry.or_insert_with(|| value.clone());
                Value::Features(index)
            }
            PropValue::Object(ObjectProp::JSDocInfo(doc)) => Value::Doc(self.doc(doc)?),
            PropValue::Object(ObjectProp::Node(n)) => Value::Node(*n),
            PropValue::Object(ObjectProp::SeenTags(tags)) => Value::SeenTags(tags.bits()),
            _ => return None,
        };
        Some(
            self.properties
                .insert_full(
                    key,
                    Property {
                        key: prop.prop_type,
                        next,
                        value,
                    },
                )
                .0,
        )
    }
}

// ---------------------------------------------------------------------------------------------
// Rust-only (performance divergence): merged zero-serde binary format for bundled browser externs.
// Combines all bundled extern scripts into one blob with a single deduplicated interned string
// table (batch-interned once per process), build-time pre-split property profiles, and precomputed
// PresenceSummary (including all JSDoc bits).

const FAST_BUNDLE_MAGIC: &[u8; 8] = b"CRSBEX03";
/// Bytes per node in the columns of a script (`Rows`).
const FAST_ROW_BYTES: usize = 21;
const LOCAL_STRING_BIT: u32 = 1u32 << 31;

const ALL_TOKENS: &[crate::token::Token] = {
    use crate::token::Token::*;
    &[
        RETURN,
        BITOR,
        BITXOR,
        BITAND,
        EQ,
        NE,
        LT,
        LE,
        GT,
        GE,
        LSH,
        RSH,
        URSH,
        ADD,
        SUB,
        MUL,
        DIV,
        MOD,
        EXPONENT,
        NOT,
        BITNOT,
        POS,
        NEG,
        NEW,
        DELPROP,
        TYPEOF,
        GETPROP,
        GETELEM,
        CALL,
        OPTCHAIN_GETPROP,
        OPTCHAIN_GETELEM,
        OPTCHAIN_CALL,
        NAME,
        NUMBER,
        BIGINT,
        STRINGLIT,
        NULL,
        THIS,
        FALSE,
        TRUE,
        SHEQ,
        SHNE,
        REGEXP,
        THROW,
        IN,
        INSTANCEOF,
        ARRAYLIT,
        OBJECTLIT,
        TRY,
        PARAM_LIST,
        COMMA,
        ASSIGN,
        ASSIGN_BITOR,
        ASSIGN_BITXOR,
        ASSIGN_BITAND,
        ASSIGN_LSH,
        ASSIGN_RSH,
        ASSIGN_URSH,
        ASSIGN_ADD,
        ASSIGN_SUB,
        ASSIGN_MUL,
        ASSIGN_DIV,
        ASSIGN_MOD,
        ASSIGN_EXPONENT,
        ASSIGN_OR,
        ASSIGN_AND,
        ASSIGN_COALESCE,
        HOOK,
        OR,
        AND,
        COALESCE,
        INC,
        DEC,
        FUNCTION,
        IF,
        SWITCH,
        CASE,
        DEFAULT_CASE,
        WHILE,
        DO,
        FOR,
        FOR_IN,
        BREAK,
        CONTINUE,
        VAR,
        WITH,
        CATCH,
        VOID,
        EMPTY,
        ROOT,
        BLOCK,
        SWITCH_BODY,
        LABEL,
        EXPR_RESULT,
        SCRIPT,
        GETTER_DEF,
        SETTER_DEF,
        CONST,
        DEBUGGER,
        LABEL_NAME,
        STRING_KEY,
        CAST,
        ARRAY_PATTERN,
        OBJECT_PATTERN,
        DESTRUCTURING_LHS,
        CLASS,
        CLASS_MEMBERS,
        MEMBER_FUNCTION_DEF,
        MEMBER_FIELD_DEF,
        COMPUTED_FIELD_DEF,
        SUPER,
        LET,
        FOR_OF,
        FOR_AWAIT_OF,
        YIELD,
        AWAIT,
        IMPORT,
        IMPORT_SPECS,
        IMPORT_SPEC,
        IMPORT_STAR,
        EXPORT,
        EXPORT_SPECS,
        EXPORT_SPEC,
        MODULE_BODY,
        DYNAMIC_IMPORT,
        ITER_REST,
        OBJECT_REST,
        ITER_SPREAD,
        OBJECT_SPREAD,
        COMPUTED_PROP,
        TAGGED_TEMPLATELIT,
        TEMPLATELIT,
        TEMPLATELIT_SUB,
        TEMPLATELIT_STRING,
        DEFAULT_VALUE,
        NEW_TARGET,
        IMPORT_META,
        STRING_TYPE,
        BOOLEAN_TYPE,
        NUMBER_TYPE,
        FUNCTION_TYPE,
        PARAMETERIZED_TYPE,
        UNION_TYPE,
        ANY_TYPE,
        NULLABLE_TYPE,
        VOID_TYPE,
        REST_PARAMETER_TYPE,
        NAMED_TYPE,
        OPTIONAL_PARAMETER,
        RECORD_TYPE,
        UNDEFINED_TYPE,
        ARRAY_TYPE,
        GENERIC_TYPE,
        GENERIC_TYPE_LIST,
        ANNOTATION,
        PIPE,
        STAR,
        EOC,
        QMARK,
        BANG,
        EQUALS,
        LB,
        LC,
        COLON,
        INTERFACE,
        INTERFACE_EXTENDS,
        INTERFACE_MEMBERS,
        ENUM,
        ENUM_MEMBERS,
        IMPLEMENTS,
        TYPE_ALIAS,
        DECLARE,
        MEMBER_VARIABLE_DEF,
        INDEX_SIGNATURE,
        CALL_SIGNATURE,
        NAMESPACE,
        NAMESPACE_ELEMENTS,
        PLACEHOLDER1,
        PLACEHOLDER2,
        PLACEHOLDER3,
    ]
};
const _: () = assert!(ALL_TOKENS.len() == crate::token::Token::PLACEHOLDER3 as usize + 1);

#[inline]
fn write_varint_u32(out: &mut Vec<u8>, mut v: u32) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[derive(Clone, Copy)]
struct BinReader<'a> {
    bytes: &'a [u8],
}

impl<'a> BinReader<'a> {
    #[inline]
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes }
    }
    #[inline]
    fn u8(&mut self) -> u8 {
        let (&b, rest) = self.bytes.split_first().expect("bundle u8");
        self.bytes = rest;
        b
    }
    #[inline]
    fn u16(&mut self) -> u16 {
        let (chunk, rest) = self.bytes.split_first_chunk::<2>().expect("bundle u16");
        self.bytes = rest;
        u16::from_le_bytes(*chunk)
    }
    #[inline]
    fn u32(&mut self) -> u32 {
        let (chunk, rest) = self.bytes.split_first_chunk::<4>().expect("bundle u32");
        self.bytes = rest;
        u32::from_le_bytes(*chunk)
    }
    #[inline]
    fn i32(&mut self) -> i32 {
        let (chunk, rest) = self.bytes.split_first_chunk::<4>().expect("bundle i32");
        self.bytes = rest;
        i32::from_le_bytes(*chunk)
    }
    #[inline]
    fn u64(&mut self) -> u64 {
        let (chunk, rest) = self.bytes.split_first_chunk::<8>().expect("bundle u64");
        self.bytes = rest;
        u64::from_le_bytes(*chunk)
    }
    #[inline]
    fn f64(&mut self) -> f64 {
        let (chunk, rest) = self.bytes.split_first_chunk::<8>().expect("bundle f64");
        self.bytes = rest;
        f64::from_le_bytes(*chunk)
    }
    #[inline]
    fn varint_u32(&mut self) -> u32 {
        let b0 = self.u8();
        if b0 < 0x80 {
            return u32::from(b0);
        }
        let mut v = u32::from(b0 & 0x7f);
        let mut shift = 7u32;
        loop {
            let b = self.u8();
            v |= u32::from(b & 0x7f) << shift;
            if b < 0x80 {
                return v;
            }
            shift += 7;
        }
    }
    #[inline]
    fn slice(&mut self, len: usize) -> &'a [u8] {
        let (head, rest) = self.bytes.split_at(len);
        self.bytes = rest;
        head
    }
    #[inline]
    fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

fn write_packed_units(out: &mut Vec<u8>, units: &[u16]) {
    let narrow = units.iter().all(|&u| u <= u16::from(u8::MAX));
    let header = (u32::try_from(units.len()).expect("string len") << 1) | u32::from(narrow);
    out.extend_from_slice(&header.to_le_bytes());
    if narrow {
        out.extend(units.iter().map(|&u| u as u8));
    } else {
        for &u in units {
            out.extend_from_slice(&u.to_le_bytes());
        }
    }
}

fn visibility_to_u8(v: Visibility) -> u8 {
    match v {
        Visibility::PRIVATE => 0,
        Visibility::PACKAGE => 1,
        Visibility::PROTECTED => 2,
        Visibility::PUBLIC => 3,
        Visibility::INHERITED => 4,
    }
}
fn visibility_from_u8(v: u8) -> Visibility {
    match v {
        0 => Visibility::PRIVATE,
        1 => Visibility::PACKAGE,
        2 => Visibility::PROTECTED,
        3 => Visibility::PUBLIC,
        4 => Visibility::INHERITED,
        _ => panic!("invalid visibility tag {v}"),
    }
}
fn id_generator_to_u8(g: IdGenerator) -> u8 {
    match g {
        IdGenerator::XID => 0,
        IdGenerator::CONSISTENT => 1,
        IdGenerator::UNIQUE => 2,
        IdGenerator::STABLE => 3,
        IdGenerator::MAPPED => 4,
    }
}
fn id_generator_from_u8(g: u8) -> IdGenerator {
    match g {
        0 => IdGenerator::XID,
        1 => IdGenerator::CONSISTENT,
        2 => IdGenerator::UNIQUE,
        3 => IdGenerator::STABLE,
        4 => IdGenerator::MAPPED,
        _ => panic!("invalid id generator tag {g}"),
    }
}
fn closure_unaware_to_u8(m: PerFileClosureUnawareMode) -> u8 {
    match m {
        PerFileClosureUnawareMode::UNSPECIFIED => 0,
        PerFileClosureUnawareMode::SIMPLE => 1,
        PerFileClosureUnawareMode::WHITESPACE => 2,
    }
}
fn closure_unaware_from_u8(m: u8) -> PerFileClosureUnawareMode {
    match m {
        0 => PerFileClosureUnawareMode::UNSPECIFIED,
        1 => PerFileClosureUnawareMode::SIMPLE,
        2 => PerFileClosureUnawareMode::WHITESPACE,
        _ => panic!("invalid closure unaware mode tag {m}"),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum SpilledValKey {
    Int(i32),
    Source,
    Features(u32),
    Doc(u32),
    Node(u32),
    SeenTags(u64),
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct ProfileKey {
    prop_mask: u64,
    has_inline_source: bool,
    spilled_head: Option<u32>,
    change_time: i32,
    side_effect_flags: u8,
}

/// How the script blobs of a bundle refer to a type expression, a JSDoc or a property list.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SnapshotRef {
    Unused,
    /// The only reference holds the value.
    Inline,
    /// An entry of the table of the values with several references.
    Shared(u32),
}
impl SnapshotRef {
    /// Counts a reference; returns whether it is the first.
    fn count(&mut self) -> bool {
        let first = *self == Self::Unused;
        *self = if first { Self::Inline } else { Self::Shared(0) };
        first
    }
    /// Numbers the shared entries.
    fn number(all: &mut [Self]) {
        let shared = all.iter_mut().filter_map(|r| match r {
            Self::Shared(id) => Some(id),
            _ => None,
        });
        for (number, id) in (0..).zip(shared) {
            *id = number;
        }
    }
}

/// The type expressions, JSDocs and property lists of a snapshot, as `FastBundleBuilder` writes
/// them.
struct SnapshotRefs<'a, F> {
    snapshot: &'a AstSnapshot<F>,
    strings: &'a [u32],
    lists: &'a crate::fast_hash::IndexSet<(u8, Option<u32>, SpilledValKey)>,
    list_ids: Vec<SnapshotRef>,
    doc_ids: Vec<SnapshotRef>,
    /// By `DocValue`'s index, whose entry 0 is the implicit template bound.
    expression_ids: Vec<SnapshotRef>,
}
impl<F> SnapshotRefs<'_, F> {
    /// Counts the references reachable from the lists `heads` and numbers the shared values.
    fn number(&mut self, heads: impl Iterator<Item = u32>) {
        self.expression_ids[0] = SnapshotRef::Shared(0);
        for head in heads {
            let mut list = Some(head);
            // The rest of a list that was seen before is counted already.
            while let Some(id) = list.filter(|&id| self.list_ids[id as usize].count()) {
                let (_, next, value) = self.lists[id as usize];
                if let SpilledValKey::Doc(doc) = value
                    && self.doc_ids[doc as usize].count()
                {
                    for value in &self.snapshot.docs[doc as usize].values {
                        let ids = &mut self.expression_ids;
                        match value {
                            DocValue::Type(e) => e.iter().for_each(|&e| {
                                ids[e].count();
                            }),
                            DocValue::Types(list) => list.iter().for_each(|&e| {
                                ids[e].count();
                            }),
                            DocValue::TypeMap(map) => {
                                map.iter().filter_map(|&(_, e)| e).for_each(|e| {
                                    ids[e].count();
                                });
                            }
                            _ => {}
                        }
                    }
                }
                list = next;
            }
        }
        SnapshotRef::number(&mut self.expression_ids);
        SnapshotRef::number(&mut self.doc_ids);
        SnapshotRef::number(&mut self.list_ids);
    }

    /// The tables of the shared values: roots of expressions, JSDocs, lists. An entry refers to
    /// earlier tables and, in the last one, to earlier entries.
    fn write_shared(&self, buf: &mut Vec<u8>) {
        let shared = |ids: &[SnapshotRef]| -> Vec<usize> {
            (0..ids.len())
                .filter(|&i| matches!(ids[i], SnapshotRef::Shared(_)))
                .collect()
        };
        // Entry 0 is the implicit template bound, which has no local root.
        let expressions = shared(&self.expression_ids);
        write_varint_u32(buf, expressions.len() as u32 - 1);
        for &e in &expressions[1..] {
            write_varint_u32(buf, self.snapshot.expression_roots[e - 1].0.get());
        }
        let docs = shared(&self.doc_ids);
        write_varint_u32(buf, docs.len() as u32);
        for doc in docs {
            self.write_doc(buf, doc);
        }
        let lists = shared(&self.list_ids);
        write_varint_u32(buf, lists.len() as u32);
        for list in lists {
            self.write_list(buf, list);
        }
    }

    /// 0 for none, an odd number for a shared expression, else twice the local root.
    fn write_expression_ref(&self, buf: &mut Vec<u8>, e: Option<usize>) {
        let r = e.map_or(0, |e| match self.expression_ids[e] {
            SnapshotRef::Shared(id) => id << 1 | 1,
            _ => self.snapshot.expression_roots[e - 1].0.get() << 1,
        });
        write_varint_u32(buf, r);
    }

    /// 0 for none, 1 for a list that follows, else a shared one.
    fn write_list_ref(&self, buf: &mut Vec<u8>, list: Option<u32>) {
        let Some(list) = list else {
            return write_varint_u32(buf, 0);
        };
        if let SnapshotRef::Shared(id) = self.list_ids[list as usize] {
            write_varint_u32(buf, id + 2);
        } else {
            write_varint_u32(buf, 1);
            self.write_list(buf, list as usize);
        }
    }

    fn write_list(&self, buf: &mut Vec<u8>, list: usize) {
        let (key, next, value) = self.lists[list];
        buf.push(key);
        match value {
            SpilledValKey::Int(v) => {
                buf.push(0);
                buf.extend_from_slice(&v.to_le_bytes());
            }
            SpilledValKey::Source => buf.push(1),
            SpilledValKey::Features(fi) => {
                buf.push(2);
                write_varint_u32(buf, fi);
            }
            SpilledValKey::Doc(doc) => {
                if let SnapshotRef::Shared(id) = self.doc_ids[doc as usize] {
                    buf.push(3);
                    write_varint_u32(buf, id);
                } else {
                    buf.push(6);
                    self.write_doc(buf, doc as usize);
                }
            }
            SpilledValKey::Node(n) => {
                buf.push(4);
                write_varint_u32(buf, n);
            }
            SpilledValKey::SeenTags(bits) => {
                buf.push(5);
                buf.extend_from_slice(&bits.to_le_bytes());
            }
        }
        self.write_list_ref(buf, next);
    }

    fn write_doc(&self, buf: &mut Vec<u8>, doc: usize) {
        let doc = &self.snapshot.docs[doc];
        buf.extend_from_slice(&doc.bits.to_le_bytes());
        buf.extend_from_slice(&doc.keys.to_le_bytes());
        write_varint_u32(buf, doc.values.len() as u32);
        for v in &doc.values {
            match v {
                DocValue::Null => buf.push(0),
                DocValue::Visibility(vis) => {
                    buf.push(1);
                    buf.push(visibility_to_u8(*vis));
                }
                DocValue::Type(opt) => {
                    buf.push(2);
                    self.write_expression_ref(buf, *opt);
                }
                DocValue::Types(list) => {
                    buf.push(3);
                    write_varint_u32(buf, list.len() as u32);
                    for &e in list {
                        self.write_expression_ref(buf, Some(e));
                    }
                }
                DocValue::TypeMap(list) => {
                    buf.push(4);
                    write_varint_u32(buf, list.len() as u32);
                    for &(k, e) in list {
                        write_varint_u32(buf, self.strings[k]);
                        self.write_expression_ref(buf, e);
                    }
                }
                DocValue::NodeMap(list) => {
                    buf.push(5);
                    write_varint_u32(buf, list.len() as u32);
                    for &(k, n) in list {
                        write_varint_u32(buf, self.strings[k]);
                        write_varint_u32(buf, n.0.get());
                    }
                }
                DocValue::Int(n) => {
                    buf.push(6);
                    buf.extend_from_slice(&n.to_le_bytes());
                }
                DocValue::IdGenerator(g) => {
                    buf.push(7);
                    buf.push(id_generator_to_u8(*g));
                }
                DocValue::String(s) => {
                    buf.push(8);
                    write_varint_u32(buf, self.strings[*s]);
                }
                DocValue::Strings(list) => {
                    buf.push(9);
                    write_varint_u32(buf, list.len() as u32);
                    for &s in list {
                        write_varint_u32(buf, self.strings[s]);
                    }
                }
                DocValue::StringMap(list) => {
                    buf.push(10);
                    write_varint_u32(buf, list.len() as u32);
                    for &(k, s) in list {
                        write_varint_u32(buf, self.strings[k]);
                        write_varint_u32(buf, self.strings[s]);
                    }
                }
                DocValue::Suppressions(list) => {
                    buf.push(11);
                    write_varint_u32(buf, list.len() as u32);
                    for (keys, desc) in list {
                        write_varint_u32(buf, keys.len() as u32);
                        for &k in keys {
                            write_varint_u32(buf, self.strings[k]);
                        }
                        write_varint_u32(buf, self.strings[*desc]);
                    }
                }
                DocValue::StringSet(list) => {
                    buf.push(12);
                    write_varint_u32(buf, list.len() as u32);
                    for &s in list {
                        write_varint_u32(buf, self.strings[s]);
                    }
                }
                DocValue::ClosureUnawareMode(m) => {
                    buf.push(13);
                    buf.push(closure_unaware_to_u8(*m));
                }
            }
        }
    }
}

/// Build-time accumulator merging many bundled extern snapshots into one direct zero-serde blob.
pub struct FastBundleBuilder<F> {
    tokens: crate::fast_hash::IndexSet<crate::token::Token>,
    features: crate::fast_hash::IndexSet<F>,
    interned_strings: IndexMap<Vec<u16>, u32>,
    scripts: Vec<Vec<u8>>,
}

impl<F: super::OpaqueProp + Clone + Eq + std::hash::Hash> Default for FastBundleBuilder<F> {
    fn default() -> Self {
        Self::new()
    }
}

impl<F: super::OpaqueProp + Clone + Eq + std::hash::Hash> FastBundleBuilder<F> {
    pub fn new() -> Self {
        Self {
            tokens: crate::fast_hash::IndexSet::default(),
            features: crate::fast_hash::IndexSet::default(),
            interned_strings: IndexMap::default(),
            scripts: Vec::new(),
        }
    }

    fn intern_feature(&mut self, f: &F) -> u32 {
        let (idx, _) = self.features.insert_full(f.clone());
        u32::try_from(idx).expect("feature table overflow")
    }

    fn intern_token(&mut self, t: crate::token::Token) -> u8 {
        let (idx, _) = self.tokens.insert_full(t);
        u8::try_from(idx).expect("token table fits in u8")
    }

    /// Index in the bundle's shared string table, independent of process-local pool IDs.
    pub fn interned_string_id(&self, units: &[u16]) -> Option<u32> {
        self.interned_strings.get(units).copied()
    }

    fn intern_global_string(&mut self, units: &[u16]) -> u32 {
        if let Some(&id) = self.interned_strings.get(units) {
            return id;
        }
        let id = u32::try_from(self.interned_strings.len()).expect("interned string count");
        assert!(id < (LOCAL_STRING_BIT - 1), "global string table overflow");
        self.interned_strings.insert(units.to_vec(), id);
        id
    }

    /// Encode one captured snapshot into the merged bundle, returning its 0-based script index.
    /// Returns `None` if local node or profile counts exceed 16-bit packed limits.
    pub fn push_snapshot(&mut self, snapshot: &AstSnapshot<F>, script_feature: F) -> Option<u16> {
        if snapshot.nodes.len() > u16::MAX as usize
            || self.scripts.len() >= u16::MAX as usize
            || snapshot
                .strings
                .iter()
                .any(|(_, u)| u.len() > (u32::MAX >> 1) as usize)
        {
            return None;
        }
        let script_feature_idx = u16::try_from(self.intern_feature(&script_feature)).ok()?;
        let feature_remap: Vec<u32> = snapshot
            .features
            .iter()
            .map(|f| self.intern_feature(f))
            .collect();

        // Map each per-snapshot string id to either global interned id (bit 31 = 0) or
        // script-local non-interned id (bit 31 = 1).
        let mut local_strings: Vec<&[u16]> = Vec::new();
        let mut string_remap: Vec<u32> = Vec::with_capacity(snapshot.strings.len());
        for (interned, units) in &snapshot.strings {
            if *interned {
                string_remap.push(self.intern_global_string(units));
            } else {
                let local_id = u32::try_from(local_strings.len()).ok()?;
                if local_id >= (LOCAL_STRING_BIT - 1) {
                    return None;
                }
                local_strings.push(units.as_slice());
                string_remap.push(LOCAL_STRING_BIT | local_id);
            }
        }

        // Fold every doc's JSDoc flags/keys into PresenceSummary at build time so runtime skips
        // per-node `note_jsdoc` completely.
        let mut presence = snapshot.presence;
        for doc in &snapshot.docs {
            let tmp = JSDocInfo::from_snapshot_properties(
                doc.bits,
                doc.keys,
                (0..doc.values.len()).map(|_| PropertyValue::Null),
            );
            presence.note_jsdoc(&tmp);
        }

        // Pre-split every property chain into `(prop_mask, spilled_props, jsdoc, inline fields)`.
        let mut spilled_props: crate::fast_hash::IndexSet<(u8, Option<u32>, SpilledValKey)> =
            crate::fast_hash::IndexSet::default();
        let mut profiles: crate::fast_hash::IndexSet<ProfileKey> =
            crate::fast_hash::IndexSet::default();
        let mut prop_to_profile: Vec<u16> = Vec::with_capacity(snapshot.properties.len());

        for prop_idx in 0..snapshot.properties.len() {
            let mut chain: Vec<&Property> = Vec::new();
            let mut cur = Some(prop_idx);
            while let Some(idx) = cur {
                let p = &snapshot.properties[idx];
                chain.push(p);
                cur = p.next;
            }
            let mut seen_mask = 0u64;
            let mut keep = vec![false; chain.len()];
            for (i, item) in chain.iter().enumerate() {
                let bit = 1u64 << item.key;
                if seen_mask & bit == 0 {
                    seen_mask |= bit;
                    keep[i] = true;
                }
            }
            let mut inline_mask = 0u64;
            let mut list_mask = 0u64;
            let mut has_inline_source = false;
            let mut spilled_head: Option<u32> = None;
            let mut change_time = 0i32;
            let mut side_effect_flags = 0u8;

            for (i, item) in chain.into_iter().enumerate().rev() {
                if !keep[i] {
                    continue;
                }
                let bit = 1u64 << item.key;
                let hoisted = match &item.value {
                    Value::Int(1) if super::INLINE_BOOL_PROPS_MASK & bit != 0 => {
                        inline_mask |= bit;
                        true
                    }
                    Value::Int(v)
                        if item.key == Prop::CONSTANT_VAR_FLAGS as u8 && (1..=3).contains(v) =>
                    {
                        inline_mask |= bit | ((*v as u64) << super::PROP_MASK_CONST_SHIFT);
                        true
                    }
                    Value::Int(v) if item.key == Prop::CHANGE_TIME as u8 && *v != 0 => {
                        inline_mask |= bit;
                        change_time = *v;
                        true
                    }
                    Value::Int(v)
                        if item.key == Prop::SIDE_EFFECT_FLAGS as u8 && (1..=255).contains(v) =>
                    {
                        inline_mask |= bit;
                        side_effect_flags = *v as u8;
                        true
                    }
                    Value::Source if item.key == Prop::SOURCE_FILE as u8 => {
                        inline_mask |= bit;
                        has_inline_source = true;
                        true
                    }
                    _ => false,
                };
                if !hoisted {
                    let val_key = match &item.value {
                        Value::Int(v) => SpilledValKey::Int(*v),
                        Value::Source => SpilledValKey::Source,
                        Value::Features(fi) => SpilledValKey::Features(feature_remap[*fi]),
                        Value::Doc(di) => SpilledValKey::Doc(u32::try_from(*di).expect("doc idx")),
                        Value::Node(n) => SpilledValKey::Node(n.0.get()),
                        Value::SeenTags(bits) => SpilledValKey::SeenTags(*bits),
                    };
                    list_mask |= bit;
                    let (spilled_id, _) =
                        spilled_props.insert_full((item.key, spilled_head, val_key));
                    spilled_head = Some(u32::try_from(spilled_id).expect("spilled prop id"));
                }
            }
            let prop_mask = list_mask
                | inline_mask
                | if list_mask & super::INLINE_PROPS_MASK != 0 {
                    super::PROP_MASK_SPILLED_INLINE
                } else {
                    0
                };
            let key = ProfileKey {
                prop_mask,
                has_inline_source,
                spilled_head,
                change_time,
                side_effect_flags,
            };
            let profile_id = if key.prop_mask == 0
                && !key.has_inline_source
                && key.spilled_head.is_none()
                && key.change_time == 0
                && key.side_effect_flags == 0
            {
                0u16
            } else {
                let (idx, _) = profiles.insert_full(key);
                u16::try_from(idx + 1).ok()?
            };
            prop_to_profile.push(profile_id);
        }

        // Encode script blob.
        let mut buf = Vec::with_capacity(snapshot.nodes.len() * FAST_ROW_BYTES + 256);
        buf.extend_from_slice(&script_feature_idx.to_le_bytes());
        buf.extend_from_slice(&snapshot.root.0.get().to_le_bytes());
        buf.extend_from_slice(&snapshot.bound_first_use.unwrap_or(u32::MAX).to_le_bytes());
        for w in presence.tokens {
            buf.extend_from_slice(&w.to_le_bytes());
        }
        buf.extend_from_slice(&presence.names.to_le_bytes());
        buf.extend_from_slice(&presence.jsdoc_bits.to_le_bytes());

        // Fixed-width rows come right after the fixed header so fast-load can either skip straight
        // to properties (no bound) or materialize nodes first (when creating implicit_template_bound).
        let node_count = u32::try_from(snapshot.nodes.len()).ok()?;
        buf.extend_from_slice(&node_count.to_le_bytes());
        let mut other_kinds: Vec<(u32, &Kind)> = Vec::new();
        let mut original_names: Vec<(u32, u32)> = Vec::new();
        let mut listed: Vec<(u16, u16)> = Vec::new();
        for node in &snapshot.nodes {
            let link = node.links;
            for id in [link.parent, link.first, link.next, link.previous] {
                buf.extend_from_slice(&(id.map_or(0, |n| n.0.get()) as u16).to_le_bytes());
            }
        }
        for node in &snapshot.nodes {
            buf.extend_from_slice(&node.lineno_charno.to_le_bytes());
            buf.extend_from_slice(&node.length.to_le_bytes());
        }
        for (i, node) in snapshot.nodes.iter().enumerate() {
            let profile_id = node.head.map_or(0, |h| prop_to_profile[h]);
            buf.extend_from_slice(&profile_id.to_le_bytes());
            if profile_id != 0 && profiles[usize::from(profile_id) - 1].spilled_head.is_some() {
                listed.push((i as u16, profile_id));
            }
        }
        for (i, node) in snapshot.nodes.iter().enumerate() {
            let string = match &node.kind {
                Kind::Plain => 0u16,
                Kind::String(s)
                    if string_remap[*s] & LOCAL_STRING_BIT == 0
                        && string_remap[*s] < u32::from(u16::MAX) =>
                {
                    (string_remap[*s] + 1) as u16
                }
                kind => {
                    other_kinds.push((i as u32, kind));
                    0
                }
            };
            buf.extend_from_slice(&string.to_le_bytes());
            if let Some(name) = node.original_name {
                original_names.push((i as u32, string_remap[name]));
            }
        }
        for node in &snapshot.nodes {
            buf.push(self.intern_token(node.links.token));
        }
        buf.extend_from_slice(&(listed.len() as u32).to_le_bytes());
        for (row, profile) in listed {
            buf.extend_from_slice(&row.to_le_bytes());
            buf.extend_from_slice(&profile.to_le_bytes());
        }

        // other_kinds
        write_varint_u32(&mut buf, u32::try_from(other_kinds.len()).ok()?);
        for (row, kind) in other_kinds {
            write_varint_u32(&mut buf, row);
            match kind {
                Kind::Plain => unreachable!("a plain node has no kind record"),
                Kind::Number(n) => {
                    buf.push(1);
                    buf.extend_from_slice(&n.to_le_bytes());
                }
                Kind::BigInt(bytes) => {
                    buf.push(2);
                    write_varint_u32(&mut buf, u32::try_from(bytes.len()).ok()?);
                    buf.extend_from_slice(bytes);
                }
                Kind::String(s) => {
                    buf.push(3);
                    buf.extend_from_slice(&string_remap[*s].to_le_bytes());
                }
                Kind::Template { raw, cooked } => {
                    buf.push(4);
                    buf.extend_from_slice(&string_remap[*raw].to_le_bytes());
                    buf.extend_from_slice(
                        &cooked.map_or(u32::MAX, |c| string_remap[c]).to_le_bytes(),
                    );
                }
            }
        }

        // original_names
        write_varint_u32(&mut buf, u32::try_from(original_names.len()).ok()?);
        for (node_idx, str_ref) in original_names {
            write_varint_u32(&mut buf, node_idx);
            buf.extend_from_slice(&str_ref.to_le_bytes());
        }

        // local non-interned strings
        write_varint_u32(&mut buf, u32::try_from(local_strings.len()).ok()?);
        for units in local_strings {
            write_packed_units(&mut buf, units);
        }

        // The type expressions, JSDocs and property lists with several references; any other is
        // written at its reference.
        let mut refs = SnapshotRefs {
            snapshot,
            strings: &string_remap,
            lists: &spilled_props,
            list_ids: vec![SnapshotRef::Unused; spilled_props.len()],
            doc_ids: vec![SnapshotRef::Unused; snapshot.docs.len()],
            expression_ids: vec![SnapshotRef::Unused; snapshot.expression_roots.len() + 1],
        };
        refs.number(profiles.iter().filter_map(|p| p.spilled_head));
        refs.write_shared(&mut buf);

        // profiles (1..=profiles.len()): the presence masks, then the rest
        write_varint_u32(&mut buf, u32::try_from(profiles.len()).ok()?);
        for p in &profiles {
            buf.extend_from_slice(&p.prop_mask.to_le_bytes());
        }
        for p in &profiles {
            let flags = u8::from(p.has_inline_source)
                | (u8::from(p.change_time != 0) << 3)
                | (u8::from(p.side_effect_flags != 0) << 4);
            buf.push(flags);
            refs.write_list_ref(&mut buf, p.spilled_head);
            if p.change_time != 0 {
                buf.extend_from_slice(&p.change_time.to_le_bytes());
            }
            if p.side_effect_flags != 0 {
                buf.push(p.side_effect_flags);
            }
        }

        let script_idx = u16::try_from(self.scripts.len()).ok()?;
        self.scripts.push(buf);
        Some(script_idx)
    }

    pub fn finish(self, encode_features: impl FnOnce(&[F]) -> Vec<u8>) -> Vec<u8> {
        let features_vec: Vec<F> = self.features.into_iter().collect();
        let features_bytes = encode_features(&features_vec);
        let interned_bytes = RhinoStringPool::pack_unique(self.interned_strings.keys());
        let total_scripts_len: usize = self.scripts.iter().map(Vec::len).sum();
        let mut out = Vec::with_capacity(
            64 + self.tokens.len() * 2
                + features_bytes.len()
                + interned_bytes.len()
                + self.scripts.len() * 8
                + total_scripts_len,
        );
        out.extend_from_slice(FAST_BUNDLE_MAGIC);
        // Tokens (each stored as u16 discriminant indexing ALL_TOKENS).
        out.extend_from_slice(&(self.tokens.len() as u32).to_le_bytes());
        for token in self.tokens {
            out.extend_from_slice(&(token as u16).to_le_bytes());
        }
        // Features (encoded by caller once per bundle).
        out.extend_from_slice(&(features_bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(&features_bytes);
        // Global deduplicated interned string table.
        out.extend_from_slice(&(interned_bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(&interned_bytes);
        // Script table + concatenated script blobs.
        out.extend_from_slice(&(self.scripts.len() as u32).to_le_bytes());
        let mut offset = 0u32;
        for s in &self.scripts {
            let len = u32::try_from(s.len()).expect("script len");
            out.extend_from_slice(&offset.to_le_bytes());
            out.extend_from_slice(&len.to_le_bytes());
            offset = offset.checked_add(len).expect("bundle size overflow");
        }
        for s in self.scripts {
            out.extend_from_slice(&s);
        }
        out
    }
}

/// The property states of a script's nodes; a node refers to one by index (0: no properties).
struct LoadedProfiles {
    heads: Vec<Option<Arc<PropListItem>>>,
    masks: Vec<u64>,
    sources: Vec<u16>,
    /// The profiles with a change time or side effect flags.
    marks: Vec<(u16, i32, u8)>,
}
impl LoadedProfiles {
    /// Sets the change time and side effect flags of the nodes whose profile has them.
    fn mark(&self, ast: &mut Ast, rows: Rows<'_>, map: PreparsedIdMap) {
        if self.marks.is_empty() {
            return;
        }
        for (i, &profile) in rows.profiles.iter().enumerate() {
            let profile = u16::from_le_bytes(profile);
            if let Some(&(_, change_time, flags)) = self.marks.iter().find(|m| m.0 == profile) {
                let slot = map.node_at(i).arena_index();
                if change_time != 0 {
                    ast.set_inline_change_time(slot, change_time);
                }
                if flags != 0 {
                    ast.set_inline_side_effect_flags(slot, flags);
                }
            }
        }
    }
}

enum FastOtherKind {
    Number(f64),
    BigInt(Arc<BigInt>),
    String(u32),
    Template { raw: u32, cooked: Option<u32> },
}

/// The columns of a script's nodes, with one fixed-width entry per node in each but the last.
///
/// Rust-only (performance divergence): separate columns, like the arena's, so that each arena
/// column is filled by one loop over exact-length slices, without a branch or a bounds check per
/// field.
#[derive(Clone, Copy)]
struct Rows<'a> {
    /// Parent, first child, next and previous sibling, as local ids (0: none).
    links: &'a [[u8; 8]],
    /// Position and length.
    cold: &'a [[u8; 8]],
    profiles: &'a [[u8; 2]],
    /// The bundle's interned string (1-based); 0 for a node with no string and for the nodes
    /// listed in the script's other kinds.
    strings: &'a [[u8; 2]],
    tokens: &'a [u8],
    /// The nodes whose profile has a property list, with the profile.
    listed: &'a [[u8; 4]],
}
impl<'a> Rows<'a> {
    fn read(r: &mut BinReader<'a>, nodes: usize) -> Self {
        let rows = Self {
            links: r.slice(nodes * 8).as_chunks().0,
            cold: r.slice(nodes * 8).as_chunks().0,
            profiles: r.slice(nodes * 2).as_chunks().0,
            strings: r.slice(nodes * 2).as_chunks().0,
            tokens: r.slice(nodes),
            listed: &[],
        };
        let listed = r.u32() as usize;
        Self {
            listed: r.slice(listed * 4).as_chunks().0,
            ..rows
        }
    }
    /// The two parts of the columns read by `append_nodes`, split before node `at`.
    fn split_at(self, at: usize) -> (Self, Self) {
        let at = at.min(self.links.len());
        let part = |range: std::ops::Range<usize>| Self {
            links: &self.links[range.clone()],
            cold: &self.cold[range.clone()],
            profiles: &self.profiles[range.clone()],
            strings: &self.strings[range.clone()],
            tokens: &self.tokens[range],
            listed: &[],
        };
        (part(0..at), part(at..self.links.len()))
    }
}

/// Reads what `SnapshotRefs` writes: the property lists of one script.
struct PropsReader<'a, F> {
    bundle: &'a FastBundle<F>,
    /// `None`: read ahead (`FastBundle::read_ahead`), where no list may name its source file.
    source: Option<&'a Arc<dyn StaticSourceFile>>,
    source_name: Arc<String>,
    bound: Option<&'a Arc<JSTypeExpression>>,
    map: PreparsedIdMap,
    local_strings: &'a [JsString],
    // The values with several references.
    expressions: Vec<Arc<JSTypeExpression>>,
    docs: Vec<Arc<JSDocInfo>>,
    lists: Vec<Arc<PropListItem>>,
}
impl<F: super::OpaqueProp + Clone> PropsReader<'_, F> {
    fn read_shared(&mut self, r: &mut BinReader<'_>) {
        for _ in 0..r.varint_u32() {
            let expression = self.new_expression(r.varint_u32());
            self.expressions.push(expression);
        }
        for _ in 0..r.varint_u32() {
            let doc = self.doc(r);
            self.docs.push(doc);
        }
        for _ in 0..r.varint_u32() {
            let list = self.list(r);
            self.lists.push(list);
        }
    }

    #[inline]
    fn string(&self, r: &mut BinReader<'_>) -> JsString {
        self.bundle.get_string(self.local_strings, r.varint_u32())
    }

    #[inline]
    fn new_expression(&self, local_root: u32) -> Arc<JSTypeExpression> {
        let local_root = NodeId(NonZeroU32::new(local_root).expect("expr root"));
        Arc::new(JSTypeExpression::with_shared_source(
            self.map.map(local_root),
            Arc::clone(&self.source_name),
        ))
    }

    #[inline]
    fn expression(&self, r: &mut BinReader<'_>) -> Option<Arc<JSTypeExpression>> {
        let e = r.varint_u32();
        if e & 1 == 0 {
            return (e != 0).then(|| self.new_expression(e >> 1));
        }
        Some(Arc::clone(match (e >> 1).checked_sub(1) {
            Some(i) => &self.expressions[i as usize],
            None => self.bound.expect("parsed template bound"),
        }))
    }

    fn doc(&self, r: &mut BinReader<'_>) -> Arc<JSDocInfo> {
        let bits = r.u64();
        let keys = r.u64();
        let count = r.varint_u32();
        // Rust-only (performance divergence): straight into the document's own storage.
        let values = (0..count).map(|_| self.doc_value(r));
        Arc::new(JSDocInfo::from_snapshot_properties(bits, keys, values))
    }

    fn doc_value(&self, r: &mut BinReader<'_>) -> PropertyValue {
        match r.u8() {
            0 => PropertyValue::Null,
            1 => PropertyValue::Visibility(visibility_from_u8(r.u8())),
            2 => PropertyValue::TypeExpr(self.expression(r)),
            3 => {
                let len = r.varint_u32() as usize;
                let mut v = Vec::with_capacity(len);
                for _ in 0..len {
                    v.extend(self.expression(r));
                }
                PropertyValue::TypeList(v)
            }
            4 => {
                let len = r.varint_u32() as usize;
                let mut m = IndexMap::with_capacity_and_hasher(len, Default::default());
                for _ in 0..len {
                    let k = self.string(r);
                    let e = self.expression(r);
                    m.insert(k, e);
                }
                PropertyValue::TypeMap(Box::new(m))
            }
            5 => {
                let len = r.varint_u32() as usize;
                let mut m = IndexMap::with_capacity_and_hasher(len, Default::default());
                for _ in 0..len {
                    let k = self.string(r);
                    let n = NodeId(NonZeroU32::new(r.varint_u32()).expect("node id"));
                    m.insert(k, self.map.map(n));
                }
                PropertyValue::NodeMap(Box::new(m))
            }
            6 => PropertyValue::Int(r.i32()),
            7 => PropertyValue::IdGenerator(id_generator_from_u8(r.u8())),
            8 => PropertyValue::Str(self.string(r)),
            9 => {
                let len = r.varint_u32() as usize;
                let mut v = Vec::with_capacity(len);
                for _ in 0..len {
                    v.push(self.string(r));
                }
                PropertyValue::StrList(v)
            }
            10 => {
                let len = r.varint_u32() as usize;
                let mut m = IndexMap::with_capacity_and_hasher(len, Default::default());
                for _ in 0..len {
                    let k = self.string(r);
                    let s = self.string(r);
                    m.insert(k, s);
                }
                PropertyValue::StrMap(Box::new(m))
            }
            11 => {
                let len = r.varint_u32() as usize;
                let mut v = Vec::with_capacity(len);
                for _ in 0..len {
                    let klen = r.varint_u32() as usize;
                    let mut set = crate::fast_hash::IndexSet::with_capacity_and_hasher(
                        klen,
                        Default::default(),
                    );
                    for _ in 0..klen {
                        set.insert(self.string(r));
                    }
                    let desc = self.string(r);
                    v.push((set, desc));
                }
                PropertyValue::Suppressions(v)
            }
            12 => {
                let len = r.varint_u32() as usize;
                let mut set =
                    crate::fast_hash::IndexSet::with_capacity_and_hasher(len, Default::default());
                for _ in 0..len {
                    set.insert(self.string(r));
                }
                PropertyValue::StrSet(Box::new(set))
            }
            13 => PropertyValue::ClosureUnawareMode(closure_unaware_from_u8(r.u8())),
            tag => panic!("invalid JSDoc value tag {tag}"),
        }
    }

    #[inline]
    fn list_ref(&self, r: &mut BinReader<'_>) -> Option<Arc<PropListItem>> {
        match r.varint_u32() {
            0 => None,
            1 => Some(self.list(r)),
            id => Some(Arc::clone(&self.lists[id as usize - 2])),
        }
    }

    /// Recursive in the length of the list, at most one entry per property.
    fn list(&self, r: &mut BinReader<'_>) -> Arc<PropListItem> {
        let prop_type = r.u8();
        let value = match r.u8() {
            0 => PropValue::Int(r.i32()),
            1 => PropValue::Object(ObjectProp::StaticSourceFile(Arc::clone(
                self.source.expect("source file of a list"),
            ))),
            2 => PropValue::Object(self.bundle.features[r.varint_u32() as usize].1.clone()),
            3 => PropValue::Object(ObjectProp::JSDocInfo(Arc::clone(
                &self.docs[r.varint_u32() as usize],
            ))),
            4 => {
                let n = NodeId(NonZeroU32::new(r.varint_u32()).expect("prop node"));
                PropValue::Object(ObjectProp::Node(self.map.map(n)))
            }
            5 => PropValue::Object(ObjectProp::SeenTags(SeenTags::new(r.u64()))),
            6 => PropValue::Object(ObjectProp::JSDocInfo(self.doc(r))),
            tag => panic!("invalid list value tag {tag}"),
        };
        Arc::new(PropListItem {
            prop_type,
            value,
            next: self.list_ref(r),
        })
    }
}

/// Runtime view of the merged bundled externs blob. Constructed once per process in a `OnceLock`:
/// decodes the token/feature tables and batch-interns the deduplicated string table once.
pub struct FastBundle<F> {
    /// By the bundle's token number; the unused numbers never occur.
    tokens: [crate::token::Token; 256],
    features: Vec<(F, ObjectProp)>,
    /// The interned strings, 1-based (the first entry stands for no string).
    interned: Vec<Option<&'static JsString>>,
    /// The interned strings when the pool keeps reference-counted ones (then `interned` has none).
    refcounted: Vec<JsString>,
    script_table: Vec<(u32, u32)>,
    scripts_bytes: &'static [u8],
    /// Rust-only (performance divergence): sum of node counts across all scripts in the bundle,
    /// used to pre-reserve the 6 AST columns in one shot on the first bundled extern script.
    total_nodes: usize,
    ahead: Ahead<F>,
}

/// One script of the bundle without what depends on the arena it goes to.
struct ReadScript<F> {
    feature: F,
    local_root: NodeId,
    bound_first_use: Option<u32>,
    presence: PresenceSummary,
    rows: Rows<'static>,
    other_kinds: Vec<(u32, FastOtherKind)>,
    original_names: Vec<(u32, u32)>,
    local_strings: Vec<JsString>,
    /// What follows: the property profiles.
    profiles: BinReader<'static>,
}

/// Rust-only (performance divergence): the scripts as another thread reads them while the compiler
/// thread gets ready to load them (`FastBundle::read_ahead`). Half of the time of a load goes into
/// the JSDoc infos and property lists. They depend on the arena only through the ids of the nodes
/// they refer to, and those can be told beforehand: a compilation loads all the scripts, in their
/// order, before anything else. `FastBundle::append_script` compares, and reads a script itself
/// when it comes to another place.
struct Ahead<F> {
    /// The implicit template bound that the infos refer to; it becomes the arena's.
    bound: Option<Arc<JSTypeExpression>>,
    scripts: Vec<AheadScript<F>>,
}
struct AheadScript<F> {
    /// The source file's name.
    name: Arc<String>,
    /// Where the script's nodes go.
    map: PreparsedIdMap,
    /// Whether the infos refer to the implicit template bound.
    has_bound: bool,
    state: Mutex<AheadState<F>>,
}
enum AheadState<F> {
    Unread,
    /// The `sources` of the profiles are 0 or 1 here: whether they have the script's source file.
    Read(Box<(ReadScript<F>, LoadedProfiles)>),
    /// The compiler has come to the script, or a reader has failed.
    Taken,
}

/// How many nodes a compiler has made when it loads the first extern. Only a prediction.
const NODES_BEFORE_EXTERNS: u32 = 3;

impl<F: super::OpaqueProp + Clone> FastBundle<F> {
    /// `names`: the names of the scripts' source files, in the bundle's order.
    pub fn parse(
        bytes: &'static [u8],
        names: &[&str],
        decode_features: impl FnOnce(&[u8]) -> Vec<F>,
    ) -> Self {
        let mut r = BinReader::new(bytes);
        assert_eq!(r.slice(8), FAST_BUNDLE_MAGIC, "invalid fast extern bundle");
        let token_count = r.u32() as usize;
        let mut tokens = [crate::token::Token::EMPTY; 256];
        for token in &mut tokens[..token_count] {
            *token = ALL_TOKENS[usize::from(r.u16())];
        }
        let features_len = r.u32() as usize;
        let features_raw = decode_features(r.slice(features_len));
        let features = features_raw
            .into_iter()
            .map(|f| {
                let prop = ObjectProp::Opaque(Arc::new(f.clone()));
                (f, prop)
            })
            .collect();
        let interned_len = r.u32() as usize;
        let (interned, refcounted) = RhinoStringPool::intern_unique_packed(r.slice(interned_len));
        let script_count = r.u32() as usize;
        let mut script_table = Vec::with_capacity(script_count);
        for _ in 0..script_count {
            let off = r.u32();
            let len = r.u32();
            script_table.push((off, len));
        }
        let scripts_bytes = r.bytes;
        let mut total_nodes = 0usize;
        let mut ahead = Ahead {
            bound: None,
            scripts: Vec::with_capacity(names.len()),
        };
        let mut base = NODES_BEFORE_EXTERNS;
        for (i, &(off, len)) in script_table.iter().enumerate() {
            let sb = &scripts_bytes[off as usize..(off + len) as usize];
            if sb.len() >= 48 {
                let u32_at = |i: usize| u32::from_le_bytes(sb[i..i + 4].try_into().unwrap());
                let nodes = u32_at(44);
                total_nodes += nodes as usize;
                let Some(&name) = names.get(i) else {
                    continue;
                };
                let first_use = Some(u32_at(6)).filter(|&at| at != u32::MAX);
                let bound_at = first_use.filter(|_| ahead.bound.is_none());
                let map = PreparsedIdMap { base, bound_at };
                if let Some(at) = bound_at {
                    ahead.bound = Some(Arc::new(JSTypeExpression::new(
                        NodeId::from_arena_index((base + at) as usize),
                        IMPLICIT_TEMPLATE_BOUND_SOURCE,
                    )));
                }
                ahead.scripts.push(AheadScript {
                    name: Arc::new(name.to_owned()),
                    map,
                    has_bound: first_use.is_some(),
                    state: Mutex::new(AheadState::Unread),
                });
                base += nodes + u32::from(bound_at.is_some());
            }
        }
        Self {
            tokens,
            features,
            interned,
            refcounted,
            script_table,
            scripts_bytes,
            total_nodes,
            ahead,
        }
    }

    /// Rust-only (performance divergence): reads the scripts that the compiler has not come to yet,
    /// see `Ahead`. For a thread that runs beside the compiler's.
    pub fn read_ahead(&self) {
        for (i, script) in self.ahead.scripts.iter().enumerate() {
            // The compiler waits for a script that is being read here.
            let Ok(mut state) = script.state.lock() else {
                continue;
            };
            if matches!(*state, AheadState::Unread) {
                *state = AheadState::Taken;
                let read = self.read_script(i);
                let profiles = self.read_profiles(
                    read.profiles,
                    self.ahead.bound.as_ref(),
                    (None, Arc::clone(&script.name)),
                    Some(1),
                    script.map,
                    &read.local_strings,
                );
                *state = AheadState::Read(Box::new((read, profiles)));
            }
        }
    }

    /// How many scripts `read_ahead` has read that the compiler has not taken.
    pub fn scripts_read_ahead(&self) -> usize {
        let read = |script: &&AheadScript<F>| {
            matches!(&*script.state.lock().unwrap(), AheadState::Read(_))
        };
        self.ahead.scripts.iter().filter(read).count()
    }

    /// The script `i` as `read_ahead` read it, if it was made for this place in the arena.
    fn take_ahead(
        &self,
        i: usize,
        ast: &Ast,
        source: &dyn StaticSourceFile,
    ) -> Option<(ReadScript<F>, LoadedProfiles)> {
        let script = self.ahead.scripts.get(i)?;
        let at = script.map.bound_at;
        let same_bound = match (&ast.implicit_template_bound, &self.ahead.bound) {
            // The script brings the bound, or it does not need one.
            (None, _) => at.is_some() == script.has_bound,
            // The nodes of the script that brings it have other ids without it.
            (Some(bound), Some(ahead)) => at.is_none() && Arc::ptr_eq(bound, ahead),
            (Some(_), None) => false,
        };
        if !same_bound
            || script.map.base != ast.node_count()
            || script.name.as_str() != source.get_name()
        {
            return None;
        }
        let state = std::mem::replace(&mut *script.state.lock().ok()?, AheadState::Taken);
        match state {
            AheadState::Read(read) => Some(*read),
            AheadState::Unread | AheadState::Taken => None,
        }
    }

    fn read_script(&self, i: usize) -> ReadScript<F> {
        let (off, len) = self.script_table[i];
        let mut r = BinReader::new(&self.scripts_bytes[off as usize..(off + len) as usize]);
        let feature = self.features[usize::from(r.u16())].0.clone();
        let local_root = NodeId(NonZeroU32::new(r.u32()).expect("script root"));
        let bound_first_use = match r.u32() {
            u32::MAX => None,
            v => Some(v),
        };
        let presence = PresenceSummary {
            tokens: [r.u64(), r.u64(), r.u64()],
            names: r.u16(),
            jsdoc_bits: r.u64(),
        };
        let node_count = r.u32() as usize;
        ReadScript {
            feature,
            local_root,
            bound_first_use,
            presence,
            rows: Rows::read(&mut r, node_count),
            other_kinds: Self::read_other_kinds(&mut r),
            original_names: Self::read_original_names(&mut r),
            local_strings: Self::read_local_strings(&mut r),
            profiles: r,
        }
    }

    #[inline]
    pub fn interned_string(&self, id: u32) -> &JsString {
        match self.interned[id as usize + 1] {
            Some(s) => s,
            None => &self.refcounted[id as usize],
        }
    }

    #[inline]
    fn get_string(&self, local_strings: &[JsString], str_ref: u32) -> JsString {
        if str_ref & LOCAL_STRING_BIT == 0 {
            self.interned_string(str_ref).clone()
        } else {
            local_strings[(str_ref & !LOCAL_STRING_BIT) as usize].clone()
        }
    }

    /// The kinds that are neither plain nor a string of `Rows::strings`, with their nodes.
    fn read_other_kinds(r: &mut BinReader<'_>) -> Vec<(u32, FastOtherKind)> {
        let count = r.varint_u32() as usize;
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            let row = r.varint_u32();
            let kind = match r.u8() {
                1 => FastOtherKind::Number(r.f64()),
                2 => {
                    let len = r.varint_u32() as usize;
                    let bytes = r.slice(len);
                    FastOtherKind::BigInt(Arc::new(BigInt::from_signed_bytes_le(bytes)))
                }
                3 => FastOtherKind::String(r.u32()),
                4 => {
                    let raw = r.u32();
                    let cooked = r.u32();
                    FastOtherKind::Template {
                        raw,
                        cooked: (cooked != u32::MAX).then_some(cooked),
                    }
                }
                tag => panic!("invalid fast extern kind tag {tag}"),
            };
            out.push((row, kind));
        }
        out
    }

    fn read_original_names(r: &mut BinReader<'_>) -> Vec<(u32, u32)> {
        let count = r.varint_u32() as usize;
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            let idx = r.varint_u32();
            let str_ref = r.u32();
            out.push((idx, str_ref));
        }
        out
    }

    fn read_local_strings(r: &mut BinReader<'_>) -> Vec<JsString> {
        let count = r.varint_u32() as usize;
        if count == 0 {
            return Vec::new();
        }
        let mut units = Vec::new();
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            let header = r.u32();
            let narrow = header & 1 != 0;
            let len = (header >> 1) as usize;
            let data = r.slice(if narrow { len } else { len * 2 });
            units.clear();
            if narrow {
                units.extend(data.iter().copied().map(u16::from));
            } else {
                units.extend(
                    data.as_chunks::<2>()
                        .0
                        .iter()
                        .copied()
                        .map(u16::from_le_bytes),
                );
            }
            out.push(JsString::from_slice(&units));
        }
        out
    }

    fn read_profiles(
        &self,
        mut r: BinReader<'_>,
        bound: Option<&Arc<JSTypeExpression>>,
        (source, source_name): (Option<&Arc<dyn StaticSourceFile>>, Arc<String>),
        source_id: Option<u16>,
        map: PreparsedIdMap,
        local_strings: &[JsString],
    ) -> LoadedProfiles {
        let r = &mut r;
        let mut props = PropsReader {
            bundle: self,
            source,
            source_name,
            bound,
            map,
            local_strings,
            expressions: Vec::new(),
            docs: Vec::new(),
            lists: Vec::new(),
        };
        props.read_shared(r);

        let profile_count = r.varint_u32() as usize;
        let (masks, _) = r.slice(profile_count * 8).as_chunks::<8>();
        let mut profiles = LoadedProfiles {
            heads: Vec::with_capacity(profile_count + 1),
            masks: Vec::with_capacity(profile_count + 1),
            sources: Vec::with_capacity(profile_count + 1),
            marks: Vec::new(),
        };
        profiles.heads.push(None);
        profiles.masks.push(0);
        profiles.sources.push(0);
        profiles
            .masks
            .extend(masks.iter().map(|&mask| u64::from_le_bytes(mask)));
        let spilled_source_tail = source.filter(|_| source_id.is_none()).map(|source| {
            PropListItem::object(
                Prop::SOURCE_FILE as u8,
                ObjectProp::StaticSourceFile(Arc::clone(source)),
                None,
            )
        });
        for id in 1..=profile_count {
            let flags = r.u8();
            let mut spilled_head = props.list_ref(r);
            if flags & (8 | 16) != 0 {
                let change_time = if flags & 8 != 0 { r.i32() } else { 0 };
                let side_effect_flags = if flags & 16 != 0 { r.u8() } else { 0 };
                profiles
                    .marks
                    .push((id as u16, change_time, side_effect_flags));
            }
            let mut inline_source_id = 0;
            if flags & 1 != 0 {
                match (source_id, &spilled_source_tail) {
                    (Some(source_id), _) => inline_source_id = source_id,
                    (None, tail) => {
                        let tail = Arc::clone(tail.as_ref().unwrap());
                        spilled_head = Some(Ast::chain_prop_tail(spilled_head.as_ref(), tail));
                        profiles.masks[id] |= super::PROP_MASK_SPILLED_INLINE;
                    }
                }
            }
            profiles.heads.push(spilled_head);
            profiles.sources.push(inline_source_id);
        }
        assert!(r.is_empty(), "trailing bytes in fast extern script");
        profiles
    }

    /// Appends the nodes of `rows` to the arena's links, strings and positions, each local id
    /// mapped by `link`.
    #[inline]
    fn append_nodes(
        &self,
        ast: &mut Ast,
        rows: Rows<'_>,
        link: impl Fn(u16) -> Option<NodeId> + Copy,
    ) {
        let plain = NodeLinks::pack_kind(NodeKindTag::Node);
        let string = NodeLinks::pack_kind(NodeKindTag::String);
        ast.links
            .extend(rows.links.iter().zip(rows.tokens).zip(rows.strings).map(
                |((links, &token), &s)| {
                    let at = |i: usize| link(u16::from_le_bytes([links[i], links[i + 1]]));
                    NodeLinks {
                        token: self.tokens[usize::from(token)],
                        subtree_tokens: Default::default(),
                        subtree_size_and_kind: if s == [0, 0] { plain } else { string },
                        parent: at(0),
                        first: at(2),
                        next: at(4),
                        previous: at(6),
                    }
                },
            ));
        ast.strings.extend(
            rows.strings
                .iter()
                .map(|&s| self.interned[usize::from(u16::from_le_bytes(s))]),
        );
        ast.cold.extend(rows.cold.iter().map(|cold| {
            let [a, b, c, d, e, f, g, h] = *cold;
            NodeCold {
                lineno_charno: i32::from_le_bytes([a, b, c, d]),
                length: i32::from_le_bytes([e, f, g, h]),
                original_name: None,
            }
        }));
    }

    /// Completes the nodes `append_nodes` made: the kinds listed apart, and every string when
    /// the string pool's entries are reference counted.
    fn set_other_kinds(
        &self,
        ast: &mut Ast,
        rows: Rows<'_>,
        other_kinds: Vec<(u32, FastOtherKind)>,
        local_strings: &[JsString],
        map: PreparsedIdMap,
    ) {
        let owned = |ast: &mut Ast, n: NodeId, s: JsString| {
            ast.has_owned_strings = true;
            ast.other_kinds
                .insert(n, OtherNodeKind::OwnedString(Box::new(s)));
            NodeLinks::pack_kind(NodeKindTag::OwnedString)
        };
        if !self.refcounted.is_empty() {
            for (i, &s) in rows.strings.iter().enumerate() {
                if let Some(id) = u16::from_le_bytes(s).checked_sub(1) {
                    let n = map.node_at(i);
                    let kind = owned(ast, n, self.interned_string(u32::from(id)).clone());
                    ast.links[n.arena_index()].subtree_size_and_kind = kind;
                }
            }
        }
        ast.other_kinds.reserve(other_kinds.len());
        for (row, kind) in other_kinds {
            let n = map.node_at(row as usize);
            let slot = n.arena_index();
            let kind = match kind {
                FastOtherKind::Number(number) => match try_inline_number(number) {
                    Some(small) if ast.links[slot].first.is_none() => {
                        NodeLinks::pack_inline_number(small)
                    }
                    _ => {
                        ast.other_kinds.insert(n, OtherNodeKind::Number(number));
                        NodeLinks::pack_kind(NodeKindTag::Number)
                    }
                },
                FastOtherKind::BigInt(bigint) => {
                    ast.other_kinds.insert(n, OtherNodeKind::BigInt(bigint));
                    NodeLinks::pack_kind(NodeKindTag::BigInt)
                }
                FastOtherKind::String(str_ref) => {
                    let interned = (str_ref & LOCAL_STRING_BIT == 0)
                        .then(|| self.interned[str_ref as usize + 1])
                        .flatten();
                    if interned.is_some() {
                        ast.strings[slot] = interned;
                        NodeLinks::pack_kind(NodeKindTag::String)
                    } else {
                        owned(ast, n, self.get_string(local_strings, str_ref))
                    }
                }
                FastOtherKind::Template { raw, cooked } => {
                    ast.other_kinds.insert(
                        n,
                        OtherNodeKind::TemplateLiteralSubstring(Box::new(TemplateLiteralStrings {
                            raw: self.get_string(local_strings, raw),
                            cooked: cooked.map(|c| self.get_string(local_strings, c)),
                        })),
                    );
                    NodeLinks::pack_kind(NodeKindTag::TemplateLiteralSubstring)
                }
            };
            ast.links[slot].subtree_size_and_kind = kind;
        }
    }

    pub fn append_script(
        &self,
        script_index: u16,
        ast: &mut Ast,
        source: Arc<dyn StaticSourceFile>,
        record_loaded_props: bool,
    ) -> (NodeId, F) {
        let (script, ahead) = match self.take_ahead(usize::from(script_index), ast, &*source) {
            Some((script, profiles)) => (script, Some(profiles)),
            None => (self.read_script(usize::from(script_index)), None),
        };
        let ReadScript {
            feature: script_feature,
            local_root,
            bound_first_use,
            presence,
            rows,
            other_kinds,
            original_names,
            local_strings,
            profiles,
        } = script;
        let node_count = rows.links.len();

        ast.presence.merge(&presence);
        // Rust-only (performance divergence): pre-reserve all 6 arena columns once for the
        // full 128-file browser extern bundle instead of growing/copying incrementally per script.
        if self.script_table.len() >= 64 && ast.links.capacity() < self.total_nodes {
            let need = (self.total_nodes + 1).saturating_sub(ast.links.len());
            ast.links.reserve(need);
            ast.strings.reserve(need);
            ast.cold.reserve(need);
            ast.props.reserve(need);
            ast.prop_masks.reserve(need);
            ast.source_files.reserve(need);
        }
        let base = ast.node_count();
        // `append_nodes` adds local ids to `base` without a check.
        base.checked_add(u32::try_from(node_count).unwrap() + 1)
            .expect("Node arena capacity exceeded");
        let bound_at = bound_first_use.filter(|_| ast.implicit_template_bound.is_none());
        let map = PreparsedIdMap { base, bound_at };
        let set_original_names = |ast: &mut Ast| {
            for (i, str_ref) in original_names {
                NodeId::store_original_name(
                    ast,
                    map.node_at(i as usize),
                    Some(self.get_string(&local_strings, str_ref)),
                );
            }
        };
        let read_profiles = |ast: &Ast, source_id: Option<u16>| match (ahead, source_id) {
            (Some(mut ahead), Some(source_id)) => {
                for source in &mut ahead.sources {
                    *source *= source_id;
                }
                ahead
            }
            _ => self.read_profiles(
                profiles,
                ast.implicit_template_bound.as_ref(),
                (Some(&source), Arc::new(source.get_name().to_owned())),
                source_id,
                map,
                &local_strings,
            ),
        };
        let Some(at) = bound_at else {
            // 127 of 128 scripts: every link moves by the same distance.
            let source_id = ast.alloc_source_file_id(Arc::clone(&source));
            let profiles = read_profiles(ast, source_id);

            self.append_nodes(ast, rows, |local| {
                let id = u32::from(local).wrapping_add(base);
                NonZeroU32::new(if local != 0 { id } else { 0 }).map(NodeId)
            });
            let start = ast.props.len();
            ast.props
                .extend(std::iter::repeat_with(|| None).take(node_count));
            if source_id.is_some() {
                for &[a, b, c, d] in rows.listed {
                    let profile = usize::from(u16::from_le_bytes([c, d]));
                    ast.props[start + usize::from(u16::from_le_bytes([a, b]))] =
                        profiles.heads[profile].clone();
                }
            } else {
                // The source file is in the lists then, so any node can have one.
                for (props, &profile) in ast.props[start..].iter_mut().zip(rows.profiles) {
                    *props = profiles.heads[usize::from(u16::from_le_bytes(profile))].clone();
                }
            }
            let ids = rows
                .profiles
                .iter()
                .map(|&profile| usize::from(u16::from_le_bytes(profile)));
            ast.prop_masks
                .extend(ids.clone().map(|id| profiles.masks[id]));
            ast.source_files.extend(ids.map(|id| profiles.sources[id]));
            self.set_other_kinds(ast, rows, other_kinds, &local_strings, map);
            set_original_names(ast);
            profiles.mark(ast, rows, map);
            if record_loaded_props {
                ast.snapshot_watches.pending_loaded =
                    Some(Box::new(super::snapshot_watch::LoadedProps {
                        start: base,
                        lists: profiles.heads.into_iter().zip(profiles.masks).collect(),
                        index: rows
                            .profiles
                            .iter()
                            .map(|&profile| u16::from_le_bytes(profile))
                            .collect(),
                        source_name: source.get_name().to_owned(),
                    }));
            }
            return (map.map(local_root), script_feature);
        };
        // The script that introduces the implicit template bound (1 of 128): its nodes come
        // first, because the bound's node lies among them and the JSDoc type expressions
        // decoded with the properties refer to it.
        let link = |local: u16| NonZeroU32::new(u32::from(local)).map(|n| map.map(NodeId(n)));
        let (before, after) = rows.split_at(at as usize);
        for (part, then_bound) in [(before, true), (after, false)] {
            self.append_nodes(ast, part, link);
            let nodes = ast.links.len();
            ast.props.resize_with(nodes, || None);
            ast.prop_masks.resize(nodes, 0);
            ast.source_files.resize(nodes, 0);
            if then_bound {
                let root = JSTypeExpression::implicit_template_bound(ast).get_root();
                // What was read ahead refers to an equal expression made for this node, which takes
                // the place of the new one before anything can refer to that.
                if let Some(bound) = self.ahead.bound.as_ref().filter(|b| b.get_root() == root) {
                    ast.implicit_template_bound = Some(Arc::clone(bound));
                }
            }
        }
        self.set_other_kinds(ast, rows, other_kinds, &local_strings, map);
        set_original_names(ast);
        let source_id = ast.alloc_source_file_id(Arc::clone(&source));
        let profiles = read_profiles(ast, source_id);
        for (i, &profile) in rows.profiles.iter().enumerate() {
            let profile = usize::from(u16::from_le_bytes(profile));
            let slot = map.node_at(i).arena_index();
            ast.props[slot] = profiles.heads[profile].clone();
            ast.prop_masks[slot] = profiles.masks[profile];
            ast.source_files[slot] = profiles.sources[profile];
        }
        profiles.mark(ast, rows, map);
        (map.map(local_root), script_feature)
    }
}

/// Rust-only verification helper for `CLOSURE_RS_FAST_EXTERN_LOAD=verify`: asserts that a fast
/// bundled extern load into `fast_ast` at `[start, end)` matches a legacy snapshot load into
/// `legacy_ast` node-by-node, plus `PresenceSummary` and `prop_digest`.
pub fn verify_loaded_range(
    fast_ast: &Ast,
    legacy_ast: &Ast,
    start: u32,
    fast_root: NodeId,
    legacy_root: NodeId,
    check_since_load_digest: bool,
    source_name: &str,
) {
    assert_eq!(fast_root, legacy_root, "{source_name}: root mismatch");
    assert_eq!(
        fast_ast.node_count(),
        legacy_ast.node_count(),
        "{source_name}: node_count mismatch"
    );
    assert_eq!(
        fast_ast.presence_summary(),
        legacy_ast.presence_summary(),
        "{source_name}: PresenceSummary mismatch"
    );
    let end = fast_ast.node_count();
    for idx in start as usize..end as usize {
        let n = NodeId::from_arena_index(idx);
        let lf = fast_ast.links[idx];
        let ll = legacy_ast.links[idx];
        assert_eq!(lf.token, ll.token, "{source_name} node {idx}: token");
        assert_eq!(
            lf.kind_tag().normalized(),
            ll.kind_tag().normalized(),
            "{source_name} node {idx}: kind_tag"
        );
        assert_eq!(
            (lf.parent, lf.first, lf.next, lf.previous),
            (ll.parent, ll.first, ll.next, ll.previous),
            "{source_name} node {idx}: links"
        );
        match lf.kind_tag() {
            NodeKindTag::Node => {}
            NodeKindTag::Number | NodeKindTag::InlineNumber => assert_eq!(
                n.get_double(fast_ast).to_bits(),
                n.get_double(legacy_ast).to_bits(),
                "{source_name} node {idx}: number"
            ),
            NodeKindTag::BigInt => assert_eq!(
                n.get_big_int(fast_ast),
                n.get_big_int(legacy_ast),
                "{source_name} node {idx}: bigint"
            ),
            NodeKindTag::String | NodeKindTag::OwnedString => {
                let sf = n.get_string_ref(fast_ast);
                let sl = n.get_string_ref(legacy_ast);
                assert_eq!(sf, sl, "{source_name} node {idx}: string");
                assert_eq!(
                    RhinoStringPool::is_pool_entry(sf),
                    RhinoStringPool::is_pool_entry(sl),
                    "{source_name} node {idx}: string intern status"
                );
                if RhinoStringPool::is_pool_entry(sf) {
                    assert!(sf.ptr_eq(sl), "{source_name} node {idx}: intern ptr_eq");
                }
            }
            NodeKindTag::TemplateLiteralSubstring => {
                assert_eq!(
                    n.get_raw_string(fast_ast),
                    n.get_raw_string(legacy_ast),
                    "{source_name} node {idx}: template raw"
                );
                assert_eq!(
                    n.get_cooked_string(fast_ast),
                    n.get_cooked_string(legacy_ast),
                    "{source_name} node {idx}: template cooked"
                );
            }
        }
        assert_eq!(
            (
                fast_ast.cold[idx].lineno_charno,
                fast_ast.cold[idx].length,
                n.get_original_name(fast_ast)
            ),
            (
                legacy_ast.cold[idx].lineno_charno,
                legacy_ast.cold[idx].length,
                n.get_original_name(legacy_ast)
            ),
            "{source_name} node {idx}: cold"
        );
        assert_eq!(
            fast_ast.prop_masks[idx], legacy_ast.prop_masks[idx],
            "{source_name} node {idx}: prop_mask"
        );
        match (
            n.get_static_source_file_ref(fast_ast),
            n.get_static_source_file_ref(legacy_ast),
        ) {
            (None, None) => {}
            (Some(a), Some(b)) => {
                if fast_ast.implicit_template_bound_root() == Some(n) {
                    assert_eq!(
                        a.get_name(),
                        b.get_name(),
                        "{source_name} node {idx}: bound source file name"
                    );
                } else {
                    assert!(
                        Arc::ptr_eq(a, b),
                        "{source_name} node {idx}: source file ptr"
                    );
                }
            }
            _ => panic!("{source_name} node {idx}: source file presence mismatch"),
        }
        assert_eq!(
            n.get_change_time(fast_ast),
            n.get_change_time(legacy_ast),
            "{source_name} node {idx}: change_time"
        );
        assert_eq!(
            n.get_side_effect_flags(fast_ast),
            n.get_side_effect_flags(legacy_ast),
            "{source_name} node {idx}: side_effect_flags"
        );
        let jf = n.get_jsdoc_info_ref(fast_ast);
        let jl = n.get_jsdoc_info_ref(legacy_ast);
        assert!(
            JSDocInfo::are_equivalent_across(
                fast_ast,
                legacy_ast,
                jf.map(Arc::as_ref),
                jl.map(Arc::as_ref),
            ),
            "{source_name} node {idx}: jsdoc equivalence"
        );
        if let (Some(a), Some(b)) = (jf, jl) {
            let mut da = super::typed_snapshot::Digest::default();
            let mut db = super::typed_snapshot::Digest::default();
            let mut id_rel = |node: NodeId| u64::from(node.0.get());
            a.digest(&mut id_rel, &mut da);
            b.digest(&mut id_rel, &mut db);
            assert_eq!(da.0, db.0, "{source_name} node {idx}: jsdoc digest");
        }
    }
    let mut id_rel = |node: NodeId| u64::from(node.0.get());
    let mut df = super::typed_snapshot::Digest::default();
    let mut dl = super::typed_snapshot::Digest::default();
    fast_ast.prop_digest_range(start, end, &mut id_rel, &mut df);
    legacy_ast.prop_digest_range(start, end, &mut id_rel, &mut dl);
    assert_eq!(df.0, dl.0, "{source_name}: prop_digest_range mismatch");
    if check_since_load_digest {
        let mut df2 = super::typed_snapshot::Digest::default();
        let mut dl2 = super::typed_snapshot::Digest::default();
        fast_ast.prop_digest_range_since_load(start, end, &mut id_rel, &mut df2);
        legacy_ast.prop_digest_range_since_load(start, end, &mut id_rel, &mut dl2);
        assert_eq!(
            df2.0, dl2.0,
            "{source_name}: prop_digest_range_since_load mismatch"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        simple_source_file::SimpleSourceFile, static_source_file::SourceKind, token::Token,
    };

    #[test]
    fn all_tokens_table_matches_discriminants() {
        for (i, &tok) in ALL_TOKENS.iter().enumerate() {
            assert_eq!(tok as usize, i, "ALL_TOKENS mismatch at {i}: {tok:?}");
        }
    }

    #[test]
    fn packed_indices_stop_before_a_string_or_link_would_wrap() {
        let source: Arc<dyn StaticSourceFile> =
            Arc::new(SimpleSourceFile::new("test", SourceKind::EXTERN));
        let mut ast = Ast::new_for_preparse();
        let root = ast.new_node(Token::BLOCK);
        let empty = || Node {
            links: NodeLinks {
                subtree_tokens: Default::default(),
                subtree_size_and_kind: 0,
                token: Token::EMPTY,
                parent: None,
                first: None,
                next: None,
                previous: None,
            },
            lineno_charno: -1,
            length: 0,
            original_name: None,
            kind: Kind::Plain,
            head: None,
        };
        let mut snapshot = AstSnapshot::<String>::capture(&ast, root, &source).unwrap();
        snapshot.nodes.resize_with(u16::MAX as usize + 1, empty);
        assert!(snapshot.take_packed_rows().is_none());
        snapshot.nodes.pop();
        snapshot
            .strings
            .resize_with(OTHER_KIND as usize, || (false, Vec::new()));
        assert!(snapshot.take_packed_rows().is_none());
        snapshot.strings.pop();
        let max_id = NodeId(NonZeroU32::new(u32::from(u16::MAX)).unwrap());
        snapshot.nodes[0].links.first = Some(max_id);
        snapshot.nodes[0].kind = Kind::String(snapshot.strings.len() - 1);
        let packed = snapshot.take_packed_rows().unwrap();
        let packed = PackedRows {
            bytes: packed.bytes.as_slice(),
            string_bytes: packed.string_bytes.as_slice(),
            string_count: packed.string_count,
            tokens: packed.tokens,
            other_kinds: packed.other_kinds,
            original_names: packed.original_names,
        };
        let first = packed.nodes().next().unwrap();
        assert_eq!(first.links.first, Some(max_id));
        assert!(matches!(first.kind, Kind::String(i) if i == OTHER_KIND as usize - 2));
    }
}
