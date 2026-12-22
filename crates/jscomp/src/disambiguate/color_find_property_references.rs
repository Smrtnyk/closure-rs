/*
 * Copyright 2004 The Closure Compiler Authors.
 * Copyright 2008 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/NodeTraversal.java,
//   src/com/google/javascript/jscomp/disambiguate/ColorFindPropertyReferences.java.

//! Port of `disambiguate/ColorFindPropertyReferences.java`.

use super::{
    color_graph_node::{
        ColorGraphNodeId, DisambiguateArena, PropAssociation, PropertyClusteringId,
    },
    color_graph_node_factory::{ColorGraphNodeFactoryMethods, simplify_color_with_registry},
    disambiguate_properties::may_have_property_in_registry,
    invalidation::Invalidation,
    property_clustering::PropertyClustering,
};
use crate::{
    AbstractCompiler,
    colors::{Color, ColorId, color_registry::ColorRegistry, standard_colors},
    graph::union_find::UnionFind,
    node_traversal::{Callback, NodeTraversal},
    node_util::NodeUtil,
};
use closure_rhino::fast_hash::{IndexMap, LookupMap, LookupSet};
use closure_rhino::{
    check_state,
    js_string::JsString,
    node::{Ast, NodeId, TokenSet},
    token::Token,
};

/// Tests whether the named JS function is a "property reflector"; a function that treats a string
/// literal as a property name.
///
/// Such a function is assumed to have the following signature:
///
/// 1. A string literal that is the name being reflected.
/// 2. An object on which the property is referenced. (Optional)
/// 3. Var args.
///
/// Java `boolean test(Node nameNode)`; the compiler the traversal runs on is passed along so a
/// reflector can consult its coding convention.
pub type IsPropertyReflector<'a> = Box<dyn Fn(&AbstractCompiler, NodeId) -> bool + 'a>;

/// `DisambiguateProperties#invalidateWellKnownProperties`.
pub(super) const WELL_KNOWN_PROPERTIES: [&str; 3] = ["prototype", "constructor", "then"];

/// Status of a JS property name observed during the pre-graph JS-only scan in `compact` mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum JsPropStatus {
    /// Every JS use site seen so far has `keep_original == true` (extern/enum/boxable) and
    /// none triggered AST invalidation.
    AllKeepOriginal,
    /// At least one JS use site has `keep_original == false`, and none triggered AST invalidation.
    Candidate,
    /// Guaranteed invalidated (well-known name, invalidating simplified owner, or undeclared access).
    Invalidated,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct JsPropInfo {
    pub(super) status: JsPropStatus,
    pub(super) first_owner: Option<ColorId>,
    pub(super) multiple_js_owners: bool,
}

/// Rust-only (performance divergence): compact post-order event recorded while scanning `root`
/// so `compact` mode never walks `root` a second time.
pub(super) enum JsRefEvent {
    PropUse {
        prop_id: u32,
        site: NodeId,
        owner: Option<Color>,
        from_externs: bool,
    },
    CreateNode(Color),
}

/// Result of scanning only the user JS AST (`root`) before touching externs or `ColorGraph`.
pub(super) struct JsCandidateScan {
    pub(super) name_to_id: LookupMap<JsString, u32>,
    pub(super) prop_names: Vec<JsString>,
    pub(super) prop_info: Vec<JsPropInfo>,
    pub(super) events: Vec<JsRefEvent>,
    pub(super) has_candidate: bool,
    pub(super) js_has_potential_accessor: bool,
}

/// The nodes that refer to properties, or whose color has a node in the graph.
static REFERENCE_TOKENS: TokenSet = TokenSet::of(&[
    Token::GETTER_DEF,
    Token::SETTER_DEF,
    Token::GETPROP,
    Token::OPTCHAIN_GETPROP,
    Token::OBJECTLIT,
    Token::CALL,
    Token::CLASS,
    Token::OBJECT_PATTERN,
    Token::FUNCTION,
]);

/// Rust-only (performance divergence): calls `visit` for the nodes below `root`, the externs or the
/// JS root, that have one of `REFERENCE_TOKENS`, a node after its children, and with whether they
/// are in an extern script.
fn for_each_reference(
    compiler: &AbstractCompiler,
    root: NodeId,
    mut visit: impl FnMut(NodeId, Token, bool),
) {
    for script in root.children(compiler) {
        let from_externs = script.is_script(compiler) && script.is_from_externs(compiler);
        script.skim_postorder(compiler, &REFERENCE_TOKENS, &mut |n, token| {
            visit(n, token, from_externs);
        });
    }
}

/// Rust-only (performance divergence): the properties of `compact` mode that keep their name
/// everywhere, those of the externs and `JsPropStatus::AllKeepOriginal`, as far as they can matter.
/// Nothing renames them, but where a type gets one from its supertype the type is visited again,
/// and the order of visits decides which type names a cluster of another property. Only those that
/// a node of the graph has take part in that, so that only they are given an id.
#[derive(Default)]
pub(super) struct ExternOnlyTracker {
    pub(super) names: Vec<JsString>,
    pub(super) invalidated: Vec<bool>,
    pub(super) node_props: Vec<Vec<u32>>,
}

impl ExternOnlyTracker {
    /// `uses` are all references to such properties with the node of their receiver's color,
    /// `nodes` those of the full graph and whether they are in the one that is built (`needed`).
    pub(super) fn new(
        ast: &Ast,
        arena: &DisambiguateArena,
        uses: &[(NodeId, ColorGraphNodeId)],
        nodes: &[ColorGraphNodeId],
        needed: &[bool],
        has_out_edge: &[bool],
    ) -> Self {
        let mut ids: LookupMap<JsString, u32> = LookupMap::default();
        let mut names = Vec::new();
        let mut id_of = |name: &JsString| {
            if let Some(&id) = ids.get(name) {
                return id;
            }
            let id = names.len() as u32;
            names.push(name.clone());
            ids.insert(name.clone(), id);
            id
        };
        let is_invalidating = |node: ColorGraphNodeId| node.get_color(arena).is_invalidating();
        for &(site, owner) in uses {
            if needed[owner.0 as usize] && !is_invalidating(owner) {
                id_of(site.get_string_ref(ast));
            }
        }
        let declares = |node: ColorGraphNodeId| {
            has_out_edge[node.0 as usize] && !node.get_color(arena).is_union()
        };
        let mut declared = Vec::new();
        for &node in nodes {
            if needed[node.0 as usize] && declares(node) && !is_invalidating(node) {
                let color = node.get_color(arena);
                color.visit_own_properties(&|_| true, &mut |name| {
                    declared.push((node, id_of(name)));
                });
            }
        }
        let mut this = Self {
            // Until there is a reference to it: a property that is only declared does not count.
            invalidated: vec![true; names.len()],
            names,
            node_props: Vec::new(),
        };
        if this.names.is_empty() {
            return this;
        }
        this.node_props.resize_with(needed.len(), Vec::new);
        let mut has_invalidating_owner = vec![false; this.names.len()];
        for &(site, owner) in uses {
            if let Some(&id) = ids.get(site.get_string_ref(ast)) {
                this.invalidated[id as usize] = false;
                if is_invalidating(owner) {
                    has_invalidating_owner[id as usize] = true;
                } else {
                    this.node_props[owner.0 as usize].push(id);
                }
            }
        }
        for (node, id) in declared {
            this.node_props[node.0 as usize].push(id);
        }
        for &node in nodes {
            if declares(node) && is_invalidating(node) {
                let color = node.get_color(arena);
                color.visit_own_properties(&|name| ids.contains_key(name), &mut |name| {
                    has_invalidating_owner[*ids.get(name).unwrap() as usize] = true;
                });
            }
        }
        for (invalidated, by_type) in this.invalidated.iter_mut().zip(has_invalidating_owner) {
            *invalidated |= by_type;
        }
        this
    }
}

/// Rust-only (performance divergence): fast `compact`-mode collector that walks only `externs`
/// and replays `JsCandidateScan::events` for `root`, allocating `PropertyClustering` structs only
/// for JS `Candidate` properties and listing the uses of extern-only / `AllKeepOriginal` names for
/// [`ExternOnlyTracker`].
pub(super) struct CompactExternCollector<'a> {
    js_name_to_id: LookupMap<JsString, u32>,
    js_prop_to_cand: Vec<Option<PropertyClusteringId>>,
    js_prop_status: Vec<JsPropStatus>,
    prop_index: IndexMap<JsString, PropertyClusteringId>,
    pending_uses: Vec<PropertyUse>,
    extern_only_uses: Vec<(NodeId, ColorGraphNodeId)>,
    /// The graph nodes of colors by the color's slot (`NodeId::get_color_slot`).
    node_of_color_slot: Vec<Option<ColorGraphNodeId>>,
    flattener: &'a mut dyn ColorGraphNodeFactoryMethods,
    arena: &'a mut DisambiguateArena,
    is_property_reflector: &'a dyn Fn(&AbstractCompiler, NodeId) -> bool,
}

impl<'a> CompactExternCollector<'a> {
    pub(super) fn new(
        mut js_scan: JsCandidateScan,
        flattener: &'a mut dyn ColorGraphNodeFactoryMethods,
        arena: &'a mut DisambiguateArena,
        is_property_reflector: &'a dyn Fn(&AbstractCompiler, NodeId) -> bool,
    ) -> (Self, Vec<JsRefEvent>) {
        // `invalidateWellKnownProperties` for those that the JS does not refer to.
        for name in WELL_KNOWN_PROPERTIES {
            let next = js_scan.prop_names.len() as u32;
            js_scan.name_to_id.entry(name.into()).or_insert_with(|| {
                js_scan.prop_names.push(name.into());
                js_scan.prop_info.push(JsPropInfo {
                    status: JsPropStatus::Invalidated,
                    first_owner: None,
                    multiple_js_owners: false,
                });
                next
            });
        }
        let num_js_props = js_scan.prop_names.len();
        let mut js_prop_to_cand = vec![None; num_js_props];
        let mut js_prop_status = vec![JsPropStatus::Invalidated; num_js_props];
        let mut prop_index = IndexMap::default();
        for (idx, (name, info)) in js_scan
            .prop_names
            .iter()
            .zip(&js_scan.prop_info)
            .enumerate()
        {
            js_prop_status[idx] = info.status;
            if info.status == JsPropStatus::Candidate {
                let prop = PropertyClustering::new(arena, name.clone());
                prop_index.insert(name.clone(), prop);
                js_prop_to_cand[idx] = Some(prop);
            }
        }
        let collector = Self {
            js_name_to_id: js_scan.name_to_id,
            js_prop_to_cand,
            js_prop_status,
            prop_index,
            pending_uses: Vec::new(),
            extern_only_uses: Vec::new(),
            node_of_color_slot: Vec::new(),
            flattener,
            arena,
            is_property_reflector,
        };
        (collector, js_scan.events)
    }

    pub(super) fn traverse_externs(&mut self, compiler: &AbstractCompiler, externs: NodeId) {
        for_each_reference(compiler, externs, |n, token, from_externs| {
            self.visit_node(compiler, n, token, from_externs);
        });
    }

    pub(super) fn replay_js_events(&mut self, events: Vec<JsRefEvent>) {
        for event in events {
            match event {
                JsRefEvent::CreateNode(color) => {
                    self.flattener.create_node(self.arena, Some(&color));
                }
                JsRefEvent::PropUse {
                    prop_id,
                    site,
                    owner,
                    from_externs,
                } => {
                    let flat_owner = self.flattener.create_node(self.arena, owner.as_ref());
                    let idx = prop_id as usize;
                    match self.js_prop_status[idx] {
                        JsPropStatus::Invalidated => {}
                        JsPropStatus::Candidate => {
                            let prop = self.js_prop_to_cand[idx].unwrap();
                            if flat_owner.get_color(self.arena).is_invalidating() {
                                if !prop.is_invalidated(self.arena) {
                                    let node_idx = flat_owner.get_index(self.arena);
                                    prop.invalidate(
                                        self.arena,
                                        Invalidation::invalidating_type(node_idx),
                                    );
                                }
                                continue;
                            }
                            if prop.is_invalidated(self.arena) {
                                continue;
                            }
                            flat_owner
                                .get_associated_props_mut(self.arena)
                                .insert(prop, PropAssociation::AST);
                            self.pending_uses.push(PropertyUse {
                                property: prop,
                                owner: flat_owner,
                                site,
                                keep_original: from_externs
                                    || owner
                                        .as_ref()
                                        .is_some_and(|c| c.get_properties_keep_original_name()),
                            });
                        }
                        JsPropStatus::AllKeepOriginal => {
                            self.extern_only_uses.push((site, flat_owner));
                        }
                    }
                }
            }
        }
    }

    /// The properties that may be renamed, and the uses of the others for [`ExternOnlyTracker`].
    #[allow(clippy::type_complexity)]
    pub(super) fn finish(
        self,
    ) -> (
        IndexMap<JsString, PropertyClusteringId>,
        Vec<(NodeId, ColorGraphNodeId)>,
    ) {
        for usage in self.pending_uses {
            if !usage.property.is_extern_only(self.arena)
                && !usage.property.is_invalidated(self.arena)
            {
                usage.record(self.arena);
            }
        }
        (self.prop_index, self.extern_only_uses)
    }

    fn visit_node(
        &mut self,
        compiler: &AbstractCompiler,
        n: NodeId,
        token: Token,
        from_externs: bool,
    ) {
        match token {
            Token::GETPROP | Token::OPTCHAIN_GETPROP => {
                let object = n.get_first_child(compiler).unwrap();
                let owner = object.get_color_ref(compiler);
                self.register_extern_use(compiler, from_externs, n, owner, Some(object));
            }
            Token::OBJECTLIT => {
                let parent = n.get_parent(compiler).unwrap();
                if parent.is_call(compiler)
                    && NodeUtil::is_object_define_properties_definition(compiler, parent)
                {
                    return;
                }
                let owner = n.get_color_ref(compiler);
                self.traverse_objectlit_uniform(compiler, from_externs, n, owner);
            }
            Token::CALL => {
                let target = n.get_first_child(compiler).unwrap();
                if !target.is_qualified_name(compiler) {
                    return;
                }
                if (self.is_property_reflector)(compiler, target) {
                    let Some(name) = n
                        .get_second_child(compiler)
                        .filter(|name| name.is_string_lit(compiler))
                    else {
                        return;
                    };
                    let obj_color = name
                        .get_next(compiler)
                        .and_then(|obj| obj.get_color_ref(compiler));
                    self.register_extern_use(compiler, from_externs, name, obj_color, None);
                } else if NodeUtil::is_object_define_properties_definition(compiler, n) {
                    let type_obj = n.get_second_child(compiler).unwrap();
                    let object_literal = type_obj.get_next(compiler).unwrap();
                    if !object_literal.is_object_lit(compiler) {
                        return;
                    }
                    let r#type = type_obj.get_color_ref(compiler);
                    self.traverse_objectlit_uniform(compiler, from_externs, object_literal, r#type);
                }
            }
            Token::CLASS => {
                let class_type = n.get_color_ref(compiler);
                let class_members = NodeUtil::get_class_members(compiler, n);
                let mut child = class_members.get_first_child(compiler);
                while let Some(c) = child {
                    match c.get_token(compiler) {
                        Token::BLOCK
                        | Token::COMPUTED_PROP
                        | Token::COMPUTED_FIELD_DEF
                        | Token::OBJECT_REST
                        | Token::OBJECT_SPREAD => {}
                        Token::STRING_KEY
                        | Token::MEMBER_FUNCTION_DEF
                        | Token::MEMBER_FIELD_DEF
                        | Token::GETTER_DEF
                        | Token::SETTER_DEF => {
                            if !c.is_quoted_string_key(compiler) {
                                if c.is_static_member(compiler) {
                                    self.register_extern_use(
                                        compiler,
                                        from_externs,
                                        c,
                                        class_type,
                                        None,
                                    );
                                } else if c.is_member_field_def(compiler) {
                                    let class_instance_type =
                                        class_type.unwrap().get_instance_colors();
                                    let owner = if class_instance_type.is_empty() {
                                        standard_colors::UNKNOWN.clone()
                                    } else {
                                        Color::create_union(class_instance_type)
                                    };
                                    self.register_extern_use(
                                        compiler,
                                        from_externs,
                                        c,
                                        Some(&owner),
                                        None,
                                    );
                                } else {
                                    check_state!(
                                        c.is_member_function_def(compiler)
                                            || c.is_getter_def(compiler)
                                            || c.is_setter_def(compiler),
                                        "%s",
                                        c.to_string(compiler)
                                    );
                                    let class_prototype_type = class_type.unwrap().get_prototypes();
                                    let owner = if class_prototype_type.is_empty() {
                                        standard_colors::UNKNOWN.clone()
                                    } else {
                                        Color::create_union(class_prototype_type)
                                    };
                                    self.register_extern_use(
                                        compiler,
                                        from_externs,
                                        c,
                                        Some(&owner),
                                        None,
                                    );
                                }
                            }
                        }
                        _ => panic!(
                            "Unexpected child of {}: {}",
                            class_members.get_token(compiler),
                            c.to_string_tree(compiler)
                        ),
                    }
                    child = c.get_next(compiler);
                }
                self.flattener.create_node(self.arena, class_type);
            }
            Token::OBJECT_PATTERN => {
                let owner = n.get_color_ref(compiler);
                self.traverse_objectlit_uniform(compiler, from_externs, n, owner);
            }
            Token::FUNCTION => {
                if let Some(fn_type) = n.get_color_ref(compiler)
                    && !fn_type.get_instance_colors().is_empty()
                {
                    self.flattener.create_node(self.arena, Some(fn_type));
                }
            }
            _ => {}
        }
    }

    fn traverse_objectlit_uniform(
        &mut self,
        compiler: &AbstractCompiler,
        from_externs: bool,
        n: NodeId,
        owner: Option<&Color>,
    ) {
        let mut child = n.get_first_child(compiler);
        while let Some(c) = child {
            match c.get_token(compiler) {
                Token::BLOCK
                | Token::COMPUTED_PROP
                | Token::COMPUTED_FIELD_DEF
                | Token::OBJECT_REST
                | Token::OBJECT_SPREAD => {}
                Token::STRING_KEY
                | Token::MEMBER_FUNCTION_DEF
                | Token::MEMBER_FIELD_DEF
                | Token::GETTER_DEF
                | Token::SETTER_DEF => {
                    if !c.is_quoted_string_key(compiler) {
                        self.register_extern_use(compiler, from_externs, c, owner, None);
                    }
                }
                _ => panic!(
                    "Unexpected child of {}: {}",
                    n.get_token(compiler),
                    c.to_string_tree(compiler)
                ),
            }
            child = c.get_next(compiler);
        }
    }

    /// `flattener.create_node(owner)`, where `owner` is the color of `of_node`, if that is given.
    #[inline]
    fn create_node(
        &mut self,
        ast: &Ast,
        owner: Option<&Color>,
        of_node: Option<NodeId>,
    ) -> ColorGraphNodeId {
        let Some(slot) = of_node.and_then(|n| n.get_color_slot(ast)) else {
            return self.flattener.create_node(self.arena, owner);
        };
        let slot = slot as usize;
        if slot >= self.node_of_color_slot.len() {
            self.node_of_color_slot.resize(slot + 1, None);
        }
        *self.node_of_color_slot[slot]
            .get_or_insert_with(|| self.flattener.create_node(self.arena, owner))
    }

    #[inline]
    fn register_extern_use(
        &mut self,
        ast: &Ast,
        from_externs: bool,
        site: NodeId,
        owner: Option<&Color>,
        of_node: Option<NodeId>,
    ) {
        let site_string = site.get_string_ref(ast);
        if NodeId::is_private_name(site_string) && site.is_private_identifier(ast) {
            return;
        }
        // Always register `owner` in the factory first so `ColorGraphNode::index` matches the
        // full pass identically.
        let flat_owner = self.create_node(ast, owner, of_node);
        match self
            .js_name_to_id
            .get(site_string)
            .map(|&id| (id as usize, self.js_prop_status[id as usize]))
        {
            Some((_, JsPropStatus::Invalidated)) => {}
            Some((idx, JsPropStatus::Candidate)) => {
                let prop = self.js_prop_to_cand[idx].unwrap();
                if flat_owner.get_color(self.arena).is_invalidating() {
                    if !prop.is_invalidated(self.arena) {
                        let node_idx = flat_owner.get_index(self.arena);
                        prop.invalidate(self.arena, Invalidation::invalidating_type(node_idx));
                    }
                    return;
                }
                if prop.is_invalidated(self.arena) {
                    return;
                }
                flat_owner
                    .get_associated_props_mut(self.arena)
                    .insert(prop, PropAssociation::AST);
                self.pending_uses.push(PropertyUse {
                    property: prop,
                    owner: flat_owner,
                    site,
                    keep_original: from_externs
                        || owner.is_some_and(|c| c.get_properties_keep_original_name()),
                });
            }
            None | Some((_, JsPropStatus::AllKeepOriginal)) => {
                self.extern_only_uses.push((site, flat_owner));
            }
        }
    }
}

struct PropertyUse {
    property: PropertyClusteringId,
    owner: ColorGraphNodeId,
    site: NodeId,
    keep_original: bool,
}

impl PropertyUse {
    fn record(self, arena: &mut DisambiguateArena) {
        self.property.get_clusters_mut(arena).add(self.owner);
        self.property
            .get_use_sites_mut(arena)
            .insert(self.site, self.owner);
        if self.keep_original {
            self.property.register_original_name_type(arena, self.owner);
        }
    }
}

/// Traverses the AST, collecting connections between {@link JSType}s, property accesses, and
/// their accociated {@link Node}s.
///
/// Also collects declarations of constructors even if no property accesses are visible.
///
/// This callback is intended for both source and externs.
pub struct ColorFindPropertyReferences<'a> {
    prop_index: Option<IndexMap<JsString, PropertyClusteringId>>,
    pending_uses: Option<Vec<PropertyUse>>,
    color_graph_node_factory: &'a mut dyn ColorGraphNodeFactoryMethods,
    arena: &'a mut DisambiguateArena,
    is_property_reflector: IsPropertyReflector<'a>,
}

impl<'a> ColorFindPropertyReferences<'a> {
    // port: ColorFindPropertyReferences#ColorFindPropertyReferences
    pub fn new(
        color_graph_node_factory: &'a mut dyn ColorGraphNodeFactoryMethods,
        arena: &'a mut DisambiguateArena,
        is_property_reflector: IsPropertyReflector<'a>,
    ) -> Self {
        Self {
            prop_index: Some(IndexMap::<_, _>::default()),
            pending_uses: None,
            color_graph_node_factory,
            arena,
            is_property_reflector,
        }
    }

    /// Rust-only (performance divergence): room for `names` property names in the index and the
    /// arena, so that they are not copied each time they double; only capacity changes.
    pub(super) fn reserve_property_names(&mut self, names: usize) {
        self.prop_index.as_mut().unwrap().reserve(names);
        self.arena.props.reserve(names);
    }

    /// The ordinary disambiguation pass only consumes renames visible in source. Defer
    /// collecting cluster members until every script has supplied its property uses.
    pub(super) fn defer_extern_only_renames(&mut self) {
        self.pending_uses = Some(Vec::new());
    }

    // port: ColorFindPropertyReferences#getPropertyIndex
    pub fn get_property_index(&mut self) -> IndexMap<JsString, PropertyClusteringId> {
        if let Some(uses) = self.pending_uses.take() {
            for usage in uses {
                if !usage.property.is_extern_only(self.arena)
                    && !usage.property.is_invalidated(self.arena)
                {
                    usage.record(self.arena);
                }
            }
        }
        self.prop_index.take().unwrap()
    }

    /// Rust-only (performance divergence): walk `root` directly in post-order without creating
    /// a `NodeTraversal`, tracking `from_externs` once per `SCRIPT`.
    pub(super) fn traverse_ast(&mut self, compiler: &AbstractCompiler, root: NodeId) {
        self.traverse_subtree(compiler, root, false);
    }

    fn traverse_subtree(&mut self, compiler: &AbstractCompiler, n: NodeId, from_externs: bool) {
        let token = n.get_token(compiler);
        let from_externs = if token == Token::SCRIPT {
            n.is_from_externs(compiler)
        } else {
            from_externs
        };
        let mut child = n.get_first_child(compiler);
        while let Some(c) = child {
            self.traverse_subtree(compiler, c, from_externs);
            child = c.get_next(compiler);
        }
        self.visit_node(compiler, from_externs, n, token);
    }

    #[inline]
    fn visit_node(
        &mut self,
        compiler: &AbstractCompiler,
        from_externs: bool,
        n: NodeId,
        token: Token,
    ) {
        match token {
            Token::GETPROP | Token::OPTCHAIN_GETPROP => {
                // Rust-only (performance divergence): the owner's color is lent, not copied.
                let owner = n.get_first_child(compiler).unwrap().get_color_ref(compiler);
                self.register_property_use_direct(compiler, from_externs, n, owner)
            }
            Token::OBJECTLIT => self.handle_object_lit(compiler, from_externs, n),
            Token::CALL => self.handle_call(compiler, from_externs, n),
            Token::CLASS => self.handle_class(compiler, from_externs, n),
            Token::OBJECT_PATTERN => self.handle_object_pattern(compiler, from_externs, n),
            Token::FUNCTION => self.handle_function(compiler, n),
            _ => {}
        }
    }

    // port: ColorFindPropertyReferences#handleObjectLit
    fn handle_object_lit(&mut self, compiler: &AbstractCompiler, from_externs: bool, n: NodeId) {
        // Object.defineProperties literals are handled at the CALL node.
        let parent = n.get_parent(compiler).unwrap();
        if parent.is_call(compiler)
            && NodeUtil::is_object_define_properties_definition(compiler, parent)
        {
            return;
        }

        let owner = n.get_color(compiler);
        self.traverse_objectlit_like(compiler, from_externs, n, &|_ast, _m| owner.clone());
    }

    /// Examines calls in case they are Object.defineProperties calls
    // port: ColorFindPropertyReferences#handleCall
    fn handle_call(&mut self, compiler: &AbstractCompiler, from_externs: bool, call: NodeId) {
        let target = call.get_first_child(compiler).unwrap();
        if !target.is_qualified_name(compiler) {
            return;
        }

        if (self.is_property_reflector)(compiler, target) {
            self.handle_property_reflector_call(compiler, from_externs, call);
        } else if NodeUtil::is_object_define_properties_definition(compiler, call) {
            self.handle_object_define_properties(compiler, from_externs, call);
        }
    }

    // port: ColorFindPropertyReferences#handleClass
    fn handle_class(
        &mut self,
        compiler: &AbstractCompiler,
        from_externs: bool,
        class_node: NodeId,
    ) {
        let class_type = class_node.get_color(compiler);
        let class_members = NodeUtil::get_class_members(compiler, class_node);
        self.traverse_objectlit_like(compiler, from_externs, class_members, &|ast, m| {
            if m.is_static_member(ast) {
                class_type.clone()
            } else if m.is_member_field_def(ast) {
                let class_instance_type = class_type.as_ref().unwrap().get_instance_colors();
                Some(if class_instance_type.is_empty() {
                    standard_colors::UNKNOWN.clone()
                } else {
                    Color::create_union(class_instance_type)
                })
            } else {
                check_state!(
                    m.is_member_function_def(ast) || m.is_getter_def(ast) || m.is_setter_def(ast),
                    "%s",
                    m.to_string(ast)
                );
                let class_prototype_type = class_type.as_ref().unwrap().get_prototypes();
                Some(if class_prototype_type.is_empty() {
                    standard_colors::UNKNOWN.clone()
                } else {
                    Color::create_union(class_prototype_type)
                })
            }
        });
        self.color_graph_node_factory
            .create_node(self.arena, class_type.as_ref());
    }

    // port: ColorFindPropertyReferences#handleFunction
    fn handle_function(&mut self, ast: &Ast, fn_node: NodeId) {
        // Ensure the flattener knows about the class constructor and instance. Even if we don't
        // see any direct property references off either type, it's possible that a property is
        // referenced via a superclass or implemented interface.
        // e.g. `const /** !FooInterface */ x = new Foo(); x.method();`
        let fn_type = fn_node.get_color_ref(ast);
        if let Some(fn_type) = fn_type
            && !fn_type.get_instance_colors().is_empty()
        {
            self.color_graph_node_factory
                .create_node(self.arena, Some(fn_type));
        }
    }

    // port: ColorFindPropertyReferences#handleObjectPattern
    fn handle_object_pattern(
        &mut self,
        compiler: &AbstractCompiler,
        from_externs: bool,
        pattern: NodeId,
    ) {
        let owner = pattern.get_color(compiler);
        self.traverse_objectlit_like(compiler, from_externs, pattern, &|_ast, _m| owner.clone());
    }

    // port: ColorFindPropertyReferences#handlePropertyReflectorCall
    fn handle_property_reflector_call(
        &mut self,
        compiler: &AbstractCompiler,
        from_externs: bool,
        call: NodeId,
    ) {
        let name = call.get_second_child(compiler);
        let Some(name) = name.filter(|name| name.is_string_lit(compiler)) else {
            return;
        };

        let obj = name.get_next(compiler);
        let obj_color = obj.and_then(|obj| obj.get_color_ref(compiler));
        self.register_property_use_direct(compiler, from_externs, name, obj_color);
    }

    // port: ColorFindPropertyReferences#handleObjectDefineProperties
    fn handle_object_define_properties(
        &mut self,
        compiler: &AbstractCompiler,
        from_externs: bool,
        call: NodeId,
    ) {
        let type_obj = call.get_second_child(compiler).unwrap();
        let object_literal = type_obj.get_next(compiler).unwrap();
        if !object_literal.is_object_lit(compiler) {
            return;
        }

        let r#type = type_obj.get_color(compiler);
        self.traverse_objectlit_like(compiler, from_externs, object_literal, &|_ast, _m| {
            r#type.clone()
        });
    }

    // port: ColorFindPropertyReferences#traverseObjectlitLike
    fn traverse_objectlit_like(
        &mut self,
        compiler: &AbstractCompiler,
        from_externs: bool,
        n: NodeId,
        member_owner_fn: &dyn Fn(&Ast, NodeId) -> Option<Color>,
    ) {
        // The keys in an object pattern are r-values, not l-values, but they are still accesses.
        check_state!(
            n.is_object_lit(compiler)
                || n.is_object_pattern(compiler)
                || n.is_class_members(compiler)
        );

        let mut child = n.get_first_child(compiler);
        while let Some(c) = child {
            match c.get_token(compiler) {
                Token::BLOCK
                | Token::COMPUTED_PROP
                | Token::COMPUTED_FIELD_DEF
                | Token::OBJECT_REST
                | Token::OBJECT_SPREAD => {
                    child = c.get_next(compiler);
                    continue;
                }
                Token::STRING_KEY
                | Token::MEMBER_FUNCTION_DEF
                | Token::MEMBER_FIELD_DEF
                | Token::GETTER_DEF
                | Token::SETTER_DEF => {
                    if c.is_quoted_string_key(compiler) {
                        child = c.get_next(compiler);
                        continue; // These won't be renamed due to our assumptions. Ignore them.
                    }

                    let owner = member_owner_fn(compiler, c);
                    self.register_property_use_direct(compiler, from_externs, c, owner.as_ref());
                }
                _ => panic!(
                    "Unexpected child of {}: {}",
                    n.get_token(compiler),
                    c.to_string_tree(compiler)
                ),
            }
            child = c.get_next(compiler);
        }
    }

    /// Update all datastructures as necessary to consider property use {@code site} from type
    /// {@code owner}.
    // port: ColorFindPropertyReferences#registerPropertyUse
    fn register_property_use_direct(
        &mut self,
        ast: &Ast,
        from_externs: bool,
        site: NodeId,
        owner: Option<&Color>,
    ) {
        if site.is_private_identifier(ast) {
            return; // Private names are lexically scoped to their class; renaming them is unsafe.
        }
        let site_string = site.get_string_ref(ast);
        let prop_index = self.prop_index.as_mut().unwrap();
        let prop = match prop_index.get(site_string) {
            Some(&prop) => {
                if !from_externs && prop.is_extern_only(self.arena) {
                    prop.set_extern_only(self.arena, false);
                }
                prop
            }
            None => {
                let prop = PropertyClustering::new(self.arena, site_string.clone());
                if from_externs && self.pending_uses.is_some() {
                    prop.set_extern_only(self.arena, true);
                }
                prop_index.insert(site_string.clone(), prop);
                prop
            }
        };
        let flat_owner = self.color_graph_node_factory.create_node(self.arena, owner);

        // Set the initial condition for flowing this property along the graph.
        flat_owner
            .get_associated_props_mut(self.arena)
            .insert(prop, PropAssociation::AST);

        let usage = PropertyUse {
            property: prop,
            owner: flat_owner,
            site,
            keep_original: from_externs
                || owner.is_some_and(|c| c.get_properties_keep_original_name()),
        };
        if let Some(uses) = &mut self.pending_uses {
            uses.push(usage);
        } else {
            usage.record(self.arena);
        }
    }

    /// Rust-only (performance divergence): scans only user JS (`root`) before touching externs
    /// or `ColorGraph`, classifying every JS property name as `Invalidated`, `AllKeepOriginal`,
    /// or `Candidate`, tracking distinct simplified JS owners per property, and recording
    /// post-order [`JsRefEvent`]s so `root` is never traversed a second time.
    pub(super) fn scan_js_candidates(
        compiler: &AbstractCompiler,
        registry: &ColorRegistry,
        root: NodeId,
        is_property_reflector: &dyn Fn(&AbstractCompiler, NodeId) -> bool,
    ) -> JsCandidateScan {
        let mut scanner = JsCandidateScanner {
            registry,
            is_property_reflector,
            name_to_id: LookupMap::default(),
            prop_names: Vec::new(),
            prop_info: Vec::new(),
            events: Vec::new(),
            candidate_count: 0,
            saw_potential_accessor: false,
            simplified_cache: LookupMap::default(),
            may_have_cache: LookupSet::default(),
            seen_scratch: Vec::new(),
        };
        for_each_reference(compiler, root, |n, token, from_externs| {
            scanner.visit_node(compiler, n, token, from_externs);
        });
        JsCandidateScan {
            name_to_id: scanner.name_to_id,
            prop_names: scanner.prop_names,
            prop_info: scanner.prop_info,
            events: scanner.events,
            has_candidate: scanner.candidate_count > 0,
            js_has_potential_accessor: scanner.saw_potential_accessor,
        }
    }
}

struct JsCandidateScanner<'a> {
    registry: &'a ColorRegistry,
    is_property_reflector: &'a dyn Fn(&AbstractCompiler, NodeId) -> bool,
    name_to_id: LookupMap<JsString, u32>,
    prop_names: Vec<JsString>,
    prop_info: Vec<JsPropInfo>,
    events: Vec<JsRefEvent>,
    candidate_count: usize,
    saw_potential_accessor: bool,
    simplified_cache: LookupMap<ColorId, Color>,
    may_have_cache: LookupSet<(ColorId, u32)>,
    seen_scratch: Vec<ColorId>,
}

impl JsCandidateScanner<'_> {
    fn visit_node(
        &mut self,
        compiler: &AbstractCompiler,
        n: NodeId,
        token: Token,
        from_externs: bool,
    ) {
        match token {
            Token::GETTER_DEF | Token::SETTER_DEF => {
                self.saw_potential_accessor = true;
            }
            Token::GETPROP | Token::OPTCHAIN_GETPROP => {
                if token == Token::GETPROP
                    && !self.saw_potential_accessor
                    && n.string_payload(compiler).is_some_and(|name| {
                        name == "defineProperty" || name == "defineProperties" || name == "create"
                    })
                {
                    self.saw_potential_accessor = true;
                }
                let owner = n.get_first_child(compiler).unwrap().get_color_ref(compiler);
                self.note_use(compiler, from_externs, n, owner);
            }
            Token::OBJECTLIT => {
                let parent = n.get_parent(compiler).unwrap();
                if parent.is_call(compiler)
                    && NodeUtil::is_object_define_properties_definition(compiler, parent)
                {
                    return;
                }
                let owner = n.get_color_ref(compiler);
                self.traverse_objectlit_uniform(compiler, from_externs, n, owner);
            }
            Token::CALL => {
                let target = n.get_first_child(compiler).unwrap();
                if !target.is_qualified_name(compiler) {
                    return;
                }
                if (self.is_property_reflector)(compiler, target) {
                    let Some(name) = n
                        .get_second_child(compiler)
                        .filter(|name| name.is_string_lit(compiler))
                    else {
                        return;
                    };
                    let obj_color = name
                        .get_next(compiler)
                        .and_then(|obj| obj.get_color_ref(compiler));
                    self.note_use(compiler, from_externs, name, obj_color);
                } else if NodeUtil::is_object_define_properties_definition(compiler, n) {
                    let type_obj = n.get_second_child(compiler).unwrap();
                    let object_literal = type_obj.get_next(compiler).unwrap();
                    if !object_literal.is_object_lit(compiler) {
                        return;
                    }
                    let r#type = type_obj.get_color_ref(compiler);
                    self.traverse_objectlit_uniform(compiler, from_externs, object_literal, r#type);
                }
            }
            Token::CLASS => {
                let class_type = n.get_color_ref(compiler);
                let class_members = NodeUtil::get_class_members(compiler, n);
                let mut child = class_members.get_first_child(compiler);
                while let Some(c) = child {
                    match c.get_token(compiler) {
                        Token::BLOCK
                        | Token::COMPUTED_PROP
                        | Token::COMPUTED_FIELD_DEF
                        | Token::OBJECT_REST
                        | Token::OBJECT_SPREAD => {}
                        Token::STRING_KEY
                        | Token::MEMBER_FUNCTION_DEF
                        | Token::MEMBER_FIELD_DEF
                        | Token::GETTER_DEF
                        | Token::SETTER_DEF => {
                            if !c.is_quoted_string_key(compiler) {
                                if c.is_static_member(compiler) {
                                    self.note_use(compiler, from_externs, c, class_type);
                                } else if c.is_member_field_def(compiler) {
                                    let class_instance_type =
                                        class_type.unwrap().get_instance_colors();
                                    let owner = if class_instance_type.is_empty() {
                                        standard_colors::UNKNOWN.clone()
                                    } else {
                                        Color::create_union(class_instance_type)
                                    };
                                    self.note_use(compiler, from_externs, c, Some(&owner));
                                } else {
                                    check_state!(
                                        c.is_member_function_def(compiler)
                                            || c.is_getter_def(compiler)
                                            || c.is_setter_def(compiler),
                                        "%s",
                                        c.to_string(compiler)
                                    );
                                    let class_prototype_type = class_type.unwrap().get_prototypes();
                                    let owner = if class_prototype_type.is_empty() {
                                        standard_colors::UNKNOWN.clone()
                                    } else {
                                        Color::create_union(class_prototype_type)
                                    };
                                    self.note_use(compiler, from_externs, c, Some(&owner));
                                }
                            }
                        }
                        _ => panic!(
                            "Unexpected child of {}: {}",
                            class_members.get_token(compiler),
                            c.to_string_tree(compiler)
                        ),
                    }
                    child = c.get_next(compiler);
                }
                if let Some(c) = class_type {
                    self.events.push(JsRefEvent::CreateNode(c.clone()));
                }
            }
            Token::OBJECT_PATTERN => {
                let owner = n.get_color_ref(compiler);
                self.traverse_objectlit_uniform(compiler, from_externs, n, owner);
            }
            Token::FUNCTION => {
                if let Some(fn_type) = n.get_color_ref(compiler)
                    && !fn_type.get_instance_colors().is_empty()
                {
                    self.events.push(JsRefEvent::CreateNode(fn_type.clone()));
                }
            }
            _ => {}
        }
    }

    fn traverse_objectlit_uniform(
        &mut self,
        compiler: &AbstractCompiler,
        from_externs: bool,
        n: NodeId,
        owner: Option<&Color>,
    ) {
        let mut child = n.get_first_child(compiler);
        while let Some(c) = child {
            match c.get_token(compiler) {
                Token::BLOCK
                | Token::COMPUTED_PROP
                | Token::COMPUTED_FIELD_DEF
                | Token::OBJECT_REST
                | Token::OBJECT_SPREAD => {}
                Token::STRING_KEY
                | Token::MEMBER_FUNCTION_DEF
                | Token::MEMBER_FIELD_DEF
                | Token::GETTER_DEF
                | Token::SETTER_DEF => {
                    if !c.is_quoted_string_key(compiler) {
                        self.note_use(compiler, from_externs, c, owner);
                    }
                }
                _ => panic!(
                    "Unexpected child of {}: {}",
                    n.get_token(compiler),
                    c.to_string_tree(compiler)
                ),
            }
            child = c.get_next(compiler);
        }
    }

    fn note_use(&mut self, ast: &Ast, from_externs: bool, site: NodeId, owner: Option<&Color>) {
        if site.is_private_identifier(ast) {
            return;
        }
        let name = site.get_string_ref(ast);
        let prop_id = match self.name_to_id.get(name) {
            Some(&id) => {
                if self.prop_info[id as usize].status == JsPropStatus::Invalidated {
                    if let Some(c) = owner {
                        self.events.push(JsRefEvent::CreateNode(c.clone()));
                    }
                    return;
                }
                id
            }
            None => {
                let id = self.prop_names.len() as u32;
                let init = if WELL_KNOWN_PROPERTIES.iter().any(|&known| *name == known) {
                    JsPropStatus::Invalidated
                } else {
                    JsPropStatus::AllKeepOriginal
                };
                let owned = name.clone();
                self.prop_names.push(owned.clone());
                self.prop_info.push(JsPropInfo {
                    status: init,
                    first_owner: None,
                    multiple_js_owners: false,
                });
                self.name_to_id.insert(owned, id);
                if init == JsPropStatus::Invalidated {
                    if let Some(c) = owner {
                        self.events.push(JsRefEvent::CreateNode(c.clone()));
                    }
                    return;
                }
                id
            }
        };

        let Some(raw_owner) = owner else {
            // `None` simplifies to `UNKNOWN` (index 0, already registered), which is invalidating.
            let info = &mut self.prop_info[prop_id as usize];
            if info.status == JsPropStatus::Candidate {
                self.candidate_count -= 1;
            }
            info.status = JsPropStatus::Invalidated;
            return;
        };

        let (simplified_id, invalidated) = if !raw_owner.is_union()
            && raw_owner.get_box_id().is_none()
            && *raw_owner != *standard_colors::NULL_OR_VOID
        {
            let sid = raw_owner.get_id();
            let inv = if raw_owner.is_invalidating() {
                true
            } else if self.may_have_cache.insert((sid, prop_id)) {
                !may_have_property_in_registry(
                    self.registry,
                    &mut self.seen_scratch,
                    raw_owner,
                    name,
                )
            } else {
                false
            };
            (sid, inv)
        } else {
            let simplified = self
                .simplified_cache
                .entry(raw_owner.get_id())
                .or_insert_with(|| simplify_color_with_registry(self.registry, Some(raw_owner)));
            let sid = simplified.get_id();
            let inv = if simplified.is_invalidating() {
                true
            } else if self.may_have_cache.insert((sid, prop_id)) {
                !may_have_property_in_registry(
                    self.registry,
                    &mut self.seen_scratch,
                    simplified,
                    name,
                )
            } else {
                false
            };
            (sid, inv)
        };

        let info = &mut self.prop_info[prop_id as usize];
        if invalidated {
            if info.status == JsPropStatus::Candidate {
                self.candidate_count -= 1;
            }
            info.status = JsPropStatus::Invalidated;
            self.events.push(JsRefEvent::CreateNode(raw_owner.clone()));
            return;
        }

        match info.first_owner {
            None => info.first_owner = Some(simplified_id),
            Some(prev) if prev != simplified_id => info.multiple_js_owners = true,
            Some(_) => {}
        }

        if info.status == JsPropStatus::AllKeepOriginal
            && !from_externs
            && !raw_owner.get_properties_keep_original_name()
        {
            info.status = JsPropStatus::Candidate;
            self.candidate_count += 1;
        }
        self.events.push(JsRefEvent::PropUse {
            prop_id,
            site,
            owner: Some(raw_owner.clone()),
            from_externs,
        });
    }
}

impl Callback for ColorFindPropertyReferences<'_> {
    // port: NodeTraversal.AbstractPostOrderCallback#shouldTraverse
    fn should_traverse(
        &mut self,
        _t: &mut NodeTraversal<'_>,
        _n: NodeId,
        _parent: Option<NodeId>,
    ) -> bool {
        true
    }

    // port: ColorFindPropertyReferences#visit
    fn visit(&mut self, t: &mut NodeTraversal<'_>, n: NodeId, _parent: Option<NodeId>) {
        let token = n.get_token(t);
        if matches!(
            token,
            Token::GETPROP
                | Token::OPTCHAIN_GETPROP
                | Token::OBJECTLIT
                | Token::CALL
                | Token::CLASS
                | Token::OBJECT_PATTERN
                | Token::FUNCTION
        ) {
            let from_externs = if token == Token::FUNCTION {
                false
            } else {
                t.get_current_script().unwrap().is_from_externs(t)
            };
            self.visit_node(t.get_compiler(), from_externs, n, token);
        }
    }
}
