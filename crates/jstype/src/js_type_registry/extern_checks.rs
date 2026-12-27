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

//! Rust-only (performance divergence): the registry's part of taking what the type checks do with
//! the bundled externs from prepared data (`jscomp/typed_scope_creator/extern_checks.rs`): whether
//! the types of the externs are still the recorded ones, and the JSDoc that `InferJSDocInfo` puts
//! on them.

use super::{
    JSTypeRegistry,
    extern_changes::{added_properties, is_from_externs, same_property},
    extern_inference::{ExternIds, InferenceBefore},
    resolution::Fields,
};
use crate::{
    TypeId,
    function_type::{FunctionType, PropAccess},
    js_type::{JSType, JSTypeKind, object_data_of_mut},
    js_type_native::JSTypeNative,
    object_type::ObjectType,
    property::{Property, PropertyId, PropertyKey},
    template_type_replacer::SeenTypeCycleSet,
};
use closure_rhino::{
    fast_hash::IndexSet,
    js_string::JsString,
    jsdoc_info::JSDocInfo,
    node::{Ast, NodeId},
};
use std::sync::Arc;

/// The JSDoc of every type and property.
pub struct Docs {
    types: Vec<Option<Arc<JSDocInfo>>>,
    properties: Vec<Option<Arc<JSDocInfo>>>,
}

/// The types and properties that got JSDoc.
#[derive(Default)]
pub struct AddedDocs {
    pub types: Vec<(TypeId, Arc<JSDocInfo>)>,
    pub properties: Vec<(PropertyId, Arc<JSDocInfo>)>,
    /// The owners and nodes of the properties without a number (`ExternIds::property_number`)
    /// that got the JSDoc of their node: the scope creator defines those that are declared
    /// without a type (`Window.prototype.openDialog;`) after everything else.
    pub stubs: Vec<(TypeId, NodeId)>,
}

impl ExternIds {
    /// Whether `t` is a type of the externs.
    pub fn has_type(&self, t: TypeId) -> bool {
        t.0 < self.types || self.resolved_types.contains(&t.0)
    }

    /// Whether `p` is a property that the externs make in every compile.
    fn has_property(&self, p: PropertyId) -> bool {
        self.property_number(p).is_some()
    }

    /// The property's number in the data: those of the synthetic externs are not counted, and
    /// neither are those that the program made before the externs' types were resolved and before
    /// their inference.
    pub fn property_number(&self, p: PropertyId) -> Option<u32> {
        let (start, count) = self.synthetic;
        let restored = self.properties - count;
        let resolved = self.resolved_properties.len() as u32;
        match p.0 {
            p if p < start => Some(p),
            p if p < start + count => None,
            p if p < self.properties => Some(p - count),
            p if self.resolved_properties.contains(&p) => {
                Some(restored + p - self.resolved_properties.start)
            }
            p if self.inferred_properties.contains(&p) => {
                Some(restored + resolved + p - self.inferred_properties.start)
            }
            _ => None,
        }
    }

    /// The property with this number.
    #[inline]
    pub fn property_at(&self, number: u32) -> PropertyId {
        let (start, count) = self.synthetic;
        let restored = self.properties - count;
        PropertyId(if number < start {
            number
        } else if number < restored {
            number + count
        } else {
            let made = number - restored;
            let resolved = self.resolved_properties.len() as u32;
            if made < resolved {
                self.resolved_properties.start + made
            } else {
                self.inferred_properties.start + (made - resolved)
            }
        })
    }
}

impl JSTypeRegistry {
    /// The names of the properties that types of the bundled externs have now and not in every
    /// compile, or why the types are not as recorded otherwise. `types` tells that no type changed
    /// but for new properties (`extern_changes_take`). Those may be on:
    /// * the type of the global `this`, which no expression of the externs reads
    ///   (`extern_types_read_global_this`); they are not in the result;
    /// * instances of nominal classes. The checks look the properties of such a type up by name;
    ///   they go through all properties of an interface and of no other type.
    pub fn extern_check_additions(
        &self,
        types: impl Iterator<Item = TypeId>,
        in_externs: &dyn Fn(NodeId) -> bool,
    ) -> Result<Vec<JsString>, String> {
        let ids = self
            .extern_ids
            .as_deref()
            .ok_or("the types did not resolve from the data")?;
        let global_this = self.get_native_type(JSTypeNative::GLOBAL_THIS);
        let mut additions = Vec::new();
        for t in types {
            if t == global_this {
                continue;
            }
            let mut by_symbol = false;
            let before = additions.len();
            t.get_property_map(self).all_own_properties(|p| {
                if !ids.has_property(p) && !is_from_externs(self, t, p, in_externs) {
                    match &self.property(p).name {
                        PropertyKey::String(name) => additions.push(name.clone()),
                        PropertyKey::Symbol(_) => by_symbol = true,
                    }
                }
                true
            });
            if by_symbol {
                return Err(format!("type {} got a property named by a symbol", t.0));
            }
            let nominal = matches!(self.data(t).kind, JSTypeKind::InstanceObject(_))
                && t.get_constructor(self).is_some_and(|constructor| {
                    constructor.is_constructor(self) && constructor.has_reference_name(self)
                });
            if additions.len() > before && !nominal {
                return Err(format!(
                    "type {} got a property ({})",
                    t.0,
                    t.get_display_name(self).unwrap_or_default()
                ));
            }
        }
        Ok(additions)
    }

    /// Whether the properties that the inference of the externs defined are still those of their
    /// owners. (`extern_changes` notes when one of them changes.)
    pub fn has_inferred_properties(&self, owners: impl Iterator<Item = TypeId>) -> bool {
        let Some(ids) = self.extern_ids.as_deref() else {
            return false;
        };
        let mut properties = ids.inferred_properties.clone();
        owners.zip(&mut properties).all(|(owner, p)| {
            let PropertyKey::String(name) = &self.properties[p as usize].name else {
                return false;
            };
            owner.get_property_map(self).properties.get(name) == Some(PropertyId(p))
        }) && properties.is_empty()
    }

    /// Whether the types of the externs changed since `extern_changes_restart`: those that got
    /// properties and did not change otherwise.
    pub fn extern_changes_since_restart(&mut self) -> Result<IndexSet<TypeId>, String> {
        (self.noted_types, self.noted_properties) = (0, 0);
        self.settle_extern_changes();
        let changes = self
            .extern_changes
            .take()
            .ok_or("changes of the types are not noted")?;
        match changes.other {
            Some(other) => Err(other),
            None => Ok(changes.extended),
        }
    }

    /// Whether nothing changed since `before` that a later pass could see: types that evaluating
    /// a JSDoc again made do not count, and neither do the memos of `isUnknownType` and
    /// `makesStructs`.
    pub fn unchanged_since(&mut self, before: &InferenceBefore) -> Result<(), String> {
        if self.extern_inference_name_counts() != before.names {
            return Err("names changed".into());
        }
        if let Some(p) = before
            .properties
            .iter()
            .zip(&self.properties)
            .position(|(before, now)| !same_property(before, now))
        {
            return Err(format!("property {p} changed"));
        }
        for (t, (fields, before)) in before.types.iter().enumerate() {
            let mut now = Fields::of(&self.types[t]);
            now.unknown = fields.unknown;
            let mut after = self.extern_type_now(TypeId(t as u32));
            if before.data != after.data
                && let JSTypeKind::Function(f) = &mut self.types[t].kind
                && f.prop_access == Some(PropAccess::STRUCT)
            {
                // A subclass of a class with `@struct` has a note of that once it was asked for.
                f.prop_access = Some(PropAccess::ANY);
                after = self.extern_type_now(TypeId(t as u32));
                TypeId(t as u32).set_struct(self);
            }
            let same_properties = match (&before.properties, &after.properties) {
                (Some(before), Some(after)) => added_properties(before, after) == Some(false),
                (None, None) => true,
                _ => false,
            };
            if now != *fields
                || before.data.is_none()
                || before.data != after.data
                || !same_properties
            {
                return Err(format!("type {t} changed"));
            }
        }
        Ok(())
    }

    /// The JSDoc of all types and properties.
    pub fn docs(&self) -> Docs {
        Docs {
            types: (0..self.types.len() as u32)
                .map(|t| match self.types[t as usize].kind {
                    // These have the JSDoc of the type they refer to.
                    JSTypeKind::Named(_)
                    | JSTypeKind::ProxyObject(_)
                    | JSTypeKind::Template(_)
                    | JSTypeKind::Templatized(_) => None,
                    _ => TypeId(t).get_jsdoc_info(self),
                })
                .collect(),
            properties: self.properties.iter().map(|p| p.doc_info.clone()).collect(),
        }
    }

    /// The types and properties of the externs that got JSDoc since `before`; an error when
    /// something else did. A type may have had another JSDoc: the instance type of a constructor
    /// gets that of the constructor in any case.
    pub fn docs_added(&self, ast: &Ast, before: &Docs) -> Result<AddedDocs, String> {
        let ids = self.extern_ids.as_deref().ok_or("no recorded types")?;
        let now = self.docs();
        let mut added = AddedDocs::default();
        for (t, doc) in now.types.into_iter().enumerate() {
            let t = TypeId(t as u32);
            let old = before.types.get(t.0 as usize).and_then(Option::as_ref);
            match (old, doc) {
                (None, None) => {}
                (Some(old), Some(doc)) if Arc::ptr_eq(old, &doc) => {}
                (_, Some(doc)) if ids.has_type(t) => added.types.push((t, doc)),
                _ => return Err(format!("the JSDoc of type {}", t.0)),
            }
        }
        for (p, doc) in now.properties.into_iter().enumerate() {
            let p = PropertyId(p as u32);
            let old = before.properties.get(p.0 as usize).and_then(Option::as_ref);
            match (old, doc) {
                (None, None) => {}
                (Some(old), Some(doc)) if Arc::ptr_eq(old, &doc) => {}
                (None, Some(doc)) if ids.has_property(p) => added.properties.push((p, doc)),
                (None, Some(doc)) => {
                    let node = self.property(p).property_node.filter(|node| {
                        node.get_jsdoc_info_ref(ast)
                            .is_some_and(|other| Arc::ptr_eq(other, &doc))
                    });
                    let stub = node.and_then(|node| {
                        (0..ids.types)
                            .chain(ids.resolved_types.clone())
                            .map(TypeId)
                            .find(|&t| self.extern_stub(ast, t, node) == Some(p))
                            .map(|owner| (owner, node))
                    });
                    added
                        .stubs
                        .push(stub.ok_or_else(|| format!("the JSDoc of property {}", p.0))?);
                }
                _ => return Err(format!("the JSDoc of property {}", p.0)),
            }
        }
        Ok(added)
    }

    /// The property that `owner` has for its declaration `node`.
    #[inline]
    pub fn extern_stub(&self, ast: &Ast, owner: TypeId, node: NodeId) -> Option<PropertyId> {
        let properties = &self.prototype_data_opt(owner)?.properties.properties;
        let p = properties.get(node.get_string_ref(ast))?;
        (self.property(p).property_node == Some(node)).then_some(p)
    }

    /// `InferJSDocInfo` for a type of the externs.
    #[inline]
    pub fn set_extern_type_doc(&mut self, t: TypeId, doc: Arc<JSDocInfo>) {
        object_data_of_mut(&mut self.types[t.0 as usize].kind).doc_info = Some(doc);
    }

    /// `InferJSDocInfo` for a property of the externs without JSDoc (updates access annotations).
    #[inline]
    pub fn set_extern_property_doc(&mut self, p: PropertyId, doc: Arc<JSDocInfo>) {
        p.set_jsdoc_info(self, Some(doc));
    }

    /// Rust-only (performance divergence): `InferJSDocInfo` for a property of the externs whose
    /// `PropertyAccessAnnotations` are applied separately (or known to be empty), skipping
    /// `PropertyAccessAnnotations::from_info` and `property_mut` per property.
    #[inline]
    pub fn set_extern_property_doc_plain(&mut self, p: PropertyId, doc: Arc<JSDocInfo>) {
        self.properties[p.0 as usize].doc_info = Some(doc);
    }

    /// Rust-only (performance divergence): records precomputed `PropertyAccessAnnotations` for an
    /// extern property during `extern_checks::infer_jsdoc`.
    #[inline]
    pub fn note_extern_property_access_annotations(
        &mut self,
        p: PropertyId,
        annotations: crate::property::PropertyAccessAnnotations,
    ) {
        self.note_property_access_annotations_for_prop(p, annotations);
    }

    /// Tests: the first `types` types and the first `properties` properties with their JSDoc. The
    /// ordinary checks of the externs make further types that nothing refers to.
    pub fn checks_test_state(&mut self, ast: &Ast, types: usize, properties: usize) -> Vec<String> {
        // Fill the memos that `unchanged_since` disregards.
        for t in (0..types as u32).map(TypeId) {
            t.is_unknown_type(self, ast);
            if t.is_function_type(self) {
                t.makes_structs(self, ast);
            }
        }
        let made = |line: &String| {
            let mut words = line.split(' ');
            let kind = words.next();
            let index = words.next().and_then(|index| index.parse::<usize>().ok());
            match (kind, index) {
                (Some("type"), Some(index)) => index >= types,
                (Some("property"), Some(index)) => index >= properties,
                _ => false,
            }
        };
        // What using a replacer leaves there, too (see `extern_type_now`).
        let mut replacers = Vec::new();
        for d in &mut self.types[..types] {
            if let JSTypeKind::Templatized(d) = &mut d.kind {
                replacers.push((
                    std::mem::take(&mut d.replacer.has_made_replacement),
                    std::mem::replace(&mut d.replacer.seen_types, SeenTypeCycleSet::new()),
                ));
            }
        }
        let mut out = self.resolution_test_state();
        let mut replacers = replacers.into_iter();
        for d in &mut self.types[..types] {
            if let JSTypeKind::Templatized(d) = &mut d.kind {
                (d.replacer.has_made_replacement, d.replacer.seen_types) =
                    replacers.next().unwrap();
            }
        }
        out.retain(|line| !made(line));
        let docs = self.docs();
        for (what, docs, count) in [
            ("type", &docs.types, types),
            ("property", &docs.properties, properties),
        ] {
            for (index, doc) in docs.iter().take(count).enumerate() {
                if let Some(doc) = doc {
                    out.push(format!("JSDoc of {what} {index} {doc:?}"));
                }
            }
        }
        out
    }
}
