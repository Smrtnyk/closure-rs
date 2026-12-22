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

//! Rust-only (performance divergence): the registry's part of taking the type inference of the
//! bundled externs from prepared data (`jscomp/typed_scope_creator/extern_inference.rs`): whether
//! their types are the recorded ones (`extern_inference_additions`), and what the inference
//! changes in the registry (`extern_inference_changes`).

use super::{
    JSTypeRegistry,
    extern_changes::{Before, added_properties, same_property},
    resolution::{Fields, set_known},
};
use crate::{
    TypeId,
    js_type::{JSType, JSTypeKind, prototype_data_opt},
    js_type_native::JSTypeNative,
    object_type::ObjectType,
    property::{PropertyData, PropertyKey},
    proxy_object_type::ProxyObjectType,
};
use closure_rhino::{js_string::JsString, node::NodeId};
use std::ops::Range;

/// The ids of the types and properties of the bundled externs after they resolved as recorded.
#[derive(Clone, Debug)]
pub struct ExternIds {
    /// The restore made the types with smaller ids.
    pub types: u32,
    pub properties: u32,
    /// Resolving them made these.
    pub resolved_types: Range<u32>,
    pub resolved_properties: Range<u32>,
    /// The first of the synthetic externs' properties and their number.
    pub synthetic: (u32, u32),
    /// Inferring the externs' statements made these.
    pub inferred_properties: Range<u32>,
}

/// The registry before the inference of the bundled externs.
pub struct InferenceBefore {
    pub(super) types: Vec<(Fields, Before)>,
    pub(super) properties: Vec<PropertyData>,
    pub(super) names: [usize; 3],
}

/// A declared property the inference of the bundled externs defines.
pub struct DefinedProperty {
    pub owner: TypeId,
    pub name: JsString,
    pub type_: TypeId,
    /// None: a property of an interface that its class does not declare.
    pub node: Option<NodeId>,
}

/// What the inference of the bundled externs changes in the registry.
pub struct InferenceChanges {
    /// The properties it defines, in order.
    pub defined: Vec<DefinedProperty>,
    /// The types it finds not to be unknown (a memo).
    pub known: Vec<TypeId>,
}

impl JSTypeRegistry {
    /// The ids of the externs' types, when they are the recorded ones.
    pub fn extern_ids(&self) -> Option<&ExternIds> {
        self.extern_ids.as_deref()
    }

    pub(super) fn extern_inference_name_counts(&self) -> [usize; 3] {
        [
            self.scoped_name_table.len(),
            self.properties_of_supertypes_in_unions.len(),
            self.dropped_properties_of_unions.len(),
        ]
    }

    /// The names and nodes of the properties the program gave types of the bundled externs, or why
    /// those are not as recorded otherwise. The types that may have more properties are:
    /// * instances of nominal classes. No interface is among them: `TypeInference` copies the
    ///   properties of interfaces to the classes that implement them
    ///   (`addMissingInterfaceProperties`);
    /// * the type of the global `this`, which has the program's global vars. Those are not in the
    ///   result: no expression of the externs reads that type (`extern_types_read_global_this`,
    ///   checked when the data is made).
    pub fn extern_inference_additions(
        &mut self,
    ) -> Result<Vec<(JsString, Option<NodeId>)>, String> {
        let Some(ids) = self.extern_ids.clone() else {
            return Err("the types did not resolve from the data".into());
        };
        if self.extern_changes.is_none() {
            return Err("changes of the types are not noted".into());
        }
        if !self.settle_extern_changes() {
            let other = self.extern_changes.as_ref().and_then(|c| c.other.clone());
            return Err(other.unwrap_or_default());
        }
        let global_this = self.get_native_type(JSTypeNative::GLOBAL_THIS);
        let mut additions = Vec::new();
        for &t in &self.extern_changes.as_ref().unwrap().extended {
            if t == global_this {
                continue;
            }
            let nominal = matches!(self.data(t).kind, JSTypeKind::InstanceObject(_))
                && t.get_constructor(self).is_some_and(|constructor| {
                    constructor.is_constructor(self) && constructor.has_reference_name(self)
                });
            if !nominal {
                return Err(format!(
                    "type {} got a property ({})",
                    t.0,
                    t.get_display_name(self).unwrap_or_default()
                ));
            }
            let named = t.get_property_map(self).all_own_properties(|p| {
                if p.0 < ids.properties || ids.resolved_properties.contains(&p.0) {
                    return true;
                }
                let property = self.property(p);
                let PropertyKey::String(name) = &property.name else {
                    return false;
                };
                additions.push((name.clone(), property.property_node));
                true
            });
            if !named {
                return Err(format!("type {} got a property named by a symbol", t.0));
            }
        }
        Ok(additions)
    }

    /// The number of properties made so far.
    pub fn property_count(&self) -> u32 {
        self.properties.len() as u32
    }

    /// The names of the global types declared since the bundled externs were typed; None when a
    /// name of theirs got another type.
    pub fn type_names_after_externs(&self) -> Option<impl Iterator<Item = &JsString> + Clone> {
        let (count, replaced) = self.extern_type_names;
        let added = self.scoped_name_table.iter().skip(count);
        (!replaced).then(|| {
            added
                .filter(|((root, _), _)| *root == self.name_table_global_root)
                .map(|((_, name), _)| name)
        })
    }

    /// The names of the Closure namespaces.
    pub fn closure_namespace_names(&self) -> impl Iterator<Item = &JsString> {
        self.closure_namespaces.keys()
    }

    /// The names of the properties of the externs' types.
    pub fn extern_property_names(&self) -> impl Iterator<Item = &JsString> {
        let ids = self.extern_ids.as_deref();
        ids.into_iter()
            .flat_map(|ids| (0..ids.properties).chain(ids.resolved_properties.clone()))
            .filter_map(|p| match &self.properties[p as usize].name {
                PropertyKey::String(name) => Some(name),
                PropertyKey::Symbol(_) => None,
            })
    }

    /// Whether looking up a property of one of `types`, or of the prototype of one that is a
    /// constructor or of its interfaces, may read the type of the global `this`.
    pub fn extern_types_read_global_this(&self, mut types: Vec<TypeId>) -> bool {
        let global_this = self.get_native_type(JSTypeNative::GLOBAL_THIS);
        let mut seen = vec![false; self.types.len()];
        while let Some(t) = types.pop() {
            if t == global_this {
                return true;
            }
            if std::mem::replace(&mut seen[t.0 as usize], true) {
                continue;
            }
            match &self.data(t).kind {
                JSTypeKind::Union(d) => types.extend(d.alternates.iter()),
                JSTypeKind::Named(_)
                | JSTypeKind::Template(_)
                | JSTypeKind::Templatized(_)
                | JSTypeKind::ProxyObject(_) => types.push(t.get_referenced_type_internal(self)),
                JSTypeKind::EnumElement(d) => types.push(d.primitive_type),
                JSTypeKind::Function(d) => {
                    types.extend(d.prototype_slot.map(|p| self.property(p).type_));
                    types.extend(d.prototype.implicit_prototype_fallback);
                    types.extend(&d.implemented_interfaces);
                    types.extend(&d.extended_interfaces);
                }
                JSTypeKind::InstanceObject(d) => types.push(d.constructor),
                _ => types.extend(
                    prototype_data_opt(t, self).and_then(|d| d.implicit_prototype_fallback),
                ),
            }
        }
        false
    }

    /// Keeps what `extern_inference_changes` compares.
    pub fn extern_inference_before(&mut self) -> InferenceBefore {
        InferenceBefore {
            types: (0..self.types.len() as u32)
                .map(|t| {
                    let fields = Fields::of(&self.types[t as usize]);
                    (fields, self.extern_type_now(TypeId(t)))
                })
                .collect(),
            properties: self.properties.clone(),
            names: self.extern_inference_name_counts(),
        }
    }

    /// What changed since `before`; an error when that cannot be written.
    pub fn extern_inference_changes(
        &mut self,
        before: &InferenceBefore,
    ) -> Result<InferenceChanges, String> {
        if self.types.len() != before.types.len() {
            return Err("the inference made types".into());
        }
        if self.extern_inference_name_counts() != before.names {
            return Err("the inference changed names".into());
        }
        if let Some(p) = before
            .properties
            .iter()
            .zip(&self.properties)
            .position(|(before, now)| !same_property(before, now))
        {
            return Err(format!("the inference changed property {p}"));
        }
        let first = before.properties.len();
        let mut owners: Vec<Option<TypeId>> = vec![None; self.properties.len() - first];
        let mut known = Vec::new();
        for (t, (fields, before)) in before.types.iter().enumerate() {
            let t = TypeId(t as u32);
            let mut now = Fields::of(&self.types[t.0 as usize]);
            if fields.unknown && !now.unknown {
                known.push(t);
                now.unknown = true;
            }
            let after = self.extern_type_now(t);
            if now != *fields || before.data.is_none() || before.data != after.data {
                return Err(format!("the inference changed type {}", t.0));
            }
            let added = match (&before.properties, &after.properties) {
                (Some(before), Some(after)) => added_properties(before, after),
                (None, None) => Some(false),
                _ => None,
            };
            match added {
                Some(false) => {}
                Some(true) => {
                    for p in t.get_property_map(self).values() {
                        if p.0 as usize >= first {
                            owners[p.0 as usize - first] = Some(t);
                        }
                    }
                }
                None => {
                    return Err(format!(
                        "the inference changed the properties of type {}",
                        t.0
                    ));
                }
            }
        }
        let defined = owners
            .into_iter()
            .zip(&self.properties[first..])
            .map(|(owner, p)| match (owner, &p.name) {
                (Some(owner), PropertyKey::String(name)) if !p.inferred && p.doc_info.is_none() => {
                    Ok(DefinedProperty {
                        owner,
                        name: name.clone(),
                        type_: p.type_,
                        node: p.property_node,
                    })
                }
                _ => Err(format!("the inference made the property {:?}", p.name)),
            })
            .collect::<Result<_, _>>()?;
        Ok(InferenceChanges { defined, known })
    }

    /// Notes, as asking does, that types are not the unknown type.
    pub fn extern_inference_set_known(&mut self, types: impl Iterator<Item = TypeId>) {
        for t in types {
            set_known(&mut self.types[t.0 as usize]);
        }
    }
}
