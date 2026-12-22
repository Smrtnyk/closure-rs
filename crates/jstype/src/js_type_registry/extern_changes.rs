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

//! Rust-only (performance divergence): what the program changed in the types of the bundled
//! externs between their restore (`snapshot`) and `TypeCheck`.
//!
//! `TypeCheck` finds nothing in the bundled externs alone, so that it can pass over a statement of
//! theirs while every type that it would look at is as it was made. `JSTypeRegistry::data_mut` and
//! `property_mut` give out references that may change a type or property. For those of the externs
//! they first call this module, which keeps what the type or property was before
//! (`ExternChanges`). `extern_changes_take` compares: usually a program changes nothing but adds
//! properties to a few types, first of all to the type of the global object. Such a property
//! matters to the statements about the type itself and its subtypes, and through structural
//! interfaces (`may_match_differently`). After any other change `TypeCheck` looks at everything.
//!
//! Resolution changes most types. `resolution` applies the recorded changes, or compares the
//! changes it makes with the recorded ones.

use super::{
    JSTypeRegistry,
    snapshot::{Reader, SnapshotEnv, SnapshotResult, Writer, write_type},
};
use crate::{
    TypeId,
    js_type::{JSType, JSTypeKind, TypeValidator},
    js_type_native::JSTypeNative,
    object_type::ObjectType,
    property::{PropertyData, PropertyId, PropertyKey},
    property_map::PropertyMap,
    static_typed_scope::StaticTypedScope,
    template_type_replacer::SeenTypeCycleSet,
};
use closure_rhino::{
    fast_hash::{IndexMap, IndexSet},
    js_string::JsString,
    jsdoc_info::JSDocInfo,
    node::{Ast, NodeId},
};
use std::{ops::Range, sync::Arc};

/// The types and properties of the externs, and the changed ones as they were.
#[derive(Debug, Default)]
pub(crate) struct ExternChanges {
    /// The ids of the types and properties that the restore made.
    restored: (u32, u32),
    /// The ids of those that the resolution of the restored types made.
    resolved: (Range<u32>, Range<u32>),
    /// The ids of the properties that the inference of the externs defined.
    inferred: Range<u32>,
    types: IndexMap<TypeId, Before>,
    properties: IndexMap<PropertyId, PropertyData>,
    /// The types that got properties and did not change otherwise.
    pub(super) extended: IndexSet<TypeId>,
    /// What else changed first.
    pub(super) other: Option<String>,
}

#[derive(Debug)]
pub(super) struct Before {
    /// The type without its properties; None when it cannot be written.
    pub(super) data: Option<Vec<u8>>,
    /// Keeps the objects that `data` has the addresses of.
    _objects: IdentityEnv,
    pub(super) properties: Option<PropertyMap>,
}

/// The types of the bundled externs after everything that may change them before `TypeCheck`.
#[derive(Debug)]
pub struct ExternTypes {
    restored: u32,
    resolved: Range<u32>,
    /// The types that the program gave properties, and that did not change otherwise. No other
    /// type changed.
    extended: IndexSet<TypeId>,
}

impl ExternTypes {
    /// The types that got properties the externs do not give them.
    pub fn extended(&self) -> &IndexSet<TypeId> {
        &self.extended
    }

    /// Whether `t` is a type of the bundled externs. The program may have given it properties.
    #[inline]
    pub fn contains(&self, t: TypeId) -> bool {
        t.0 < self.restored || self.resolved.contains(&t.0)
    }

    /// Whether `t` is a type of the bundled externs that is as they made it.
    #[inline]
    pub fn unchanged(&self, t: TypeId) -> bool {
        self.contains(t) && !self.extended.contains(&t)
    }

    /// Whether the new properties may change which types of the externs match a structural
    /// interface of theirs. `TypeCheck` compares few types of the bundled externs with such an
    /// interface, and never the type of `Window` or of the global `this`, which get most of the
    /// properties (test `extern_types_compared_structurally`).
    fn may_match_differently(
        &self,
        reg: &JSTypeRegistry,
        in_externs: &dyn Fn(NodeId) -> bool,
    ) -> bool {
        let global_this = reg.get_native_type(JSTypeNative::GLOBAL_THIS);
        let mut added: IndexSet<JsString> = IndexSet::default();
        for &t in self.extended.iter().filter(|&&t| t != global_this) {
            if t.is_function_prototype_type(reg) || t.is_function_type(reg) {
                let function = if t.is_function_type(reg) {
                    Some(t)
                } else {
                    t.get_owner_function(reg)
                };
                if function.is_none_or(|f| f.is_structural_interface(reg)) {
                    return true;
                }
            } else if t.is_structural_type(reg) {
                return true;
            } else if t
                .get_constructor(reg)
                .and_then(|ctor| ctor.get_reference_name(reg))
                .is_some_and(|name| name == "Window")
            {
                continue;
            }
            let map = t.get_property_map(reg);
            if map.known_symbols.as_ref().is_some_and(|symbols| {
                symbols
                    .iter()
                    .any(|&(_, p)| !is_from_externs(reg, t, p, in_externs))
            }) {
                return true;
            }
            map.properties.for_each_entry(|name, p| {
                if !is_from_externs(reg, t, p, in_externs) {
                    added.insert(name.clone());
                }
            });
        }
        !added.is_empty()
            && (0..self.restored)
                .chain(self.resolved.clone())
                .map(TypeId)
                .filter(|t| t.is_structural_type(reg) || t.is_function_prototype_type(reg))
                .any(|t| {
                    let structural = t.is_structural_type(reg)
                        || t.get_owner_function(reg)
                            .is_some_and(|f| f.is_structural_interface(reg));
                    let properties = &t.get_property_map(reg).properties;
                    structural && added.iter().any(|name| properties.get(name).is_some())
                })
    }
}

/// Whether a type `t` of the externs has the property `p` in every compile that changes no
/// interface of `t`: the externs declare it, or the compiler derived it from them.
pub(super) fn is_from_externs(
    reg: &JSTypeRegistry,
    t: TypeId,
    p: PropertyId,
    in_externs: &dyn Fn(NodeId) -> bool,
) -> bool {
    let property = reg.property(p);
    if let Some(node) = property.property_node {
        return in_externs(node);
    }
    let PropertyKey::String(name) = &property.name else {
        return false;
    };
    // `FunctionType#getPropertyType` makes these when it is asked for them.
    if t.is_function_type(reg) {
        return ["call", "bind", "apply"].iter().any(|made| *name == *made);
    }
    // `TypeInference#addMissingInterfaceProperties` declares the properties of the interfaces that
    // a class implements.
    let mut class = t
        .is_function_prototype_type(reg)
        .then(|| t.get_owner_function(reg))
        .flatten();
    while let Some(function) = class {
        if reg
            .function_data(function)
            .implemented_interfaces
            .iter()
            .any(|&interface| interface_declares(reg, interface, name, property.type_))
        {
            return true;
        }
        class = superclass(reg, function).filter(|&superclass| superclass != function);
    }
    false
}

fn superclass(reg: &JSTypeRegistry, function: TypeId) -> Option<TypeId> {
    let prototype = reg.function_data(function).prototype_slot?;
    let parent = reg
        .prototype_data_opt(reg.property(prototype).type_)?
        .implicit_prototype_fallback?;
    parent.get_constructor(reg)
}

/// Whether the interface with the instance type `interface`, or one that it extends, declares the
/// property `name` of the type `ty`.
fn interface_declares(
    reg: &JSTypeRegistry,
    interface: TypeId,
    name: &JsString,
    ty: TypeId,
) -> bool {
    let Some(function) = interface.get_constructor(reg) else {
        return false;
    };
    let data = reg.function_data(function);
    data.prototype_slot
        .and_then(|slot| {
            let prototype = reg.property(slot).type_;
            prototype.get_property_map(reg).properties.get(name)
        })
        .is_some_and(|p| reg.property(p).type_ == ty)
        || data
            .extended_interfaces
            .iter()
            .any(|&extended| interface_declares(reg, extended, name, ty))
}

impl JSTypeRegistry {
    /// Starts noting changes of the types and properties made so far.
    pub(super) fn extern_changes_start(&mut self) {
        let made = (self.types.len() as u32, self.properties.len() as u32);
        self.extern_changes = Some(Box::new(ExternChanges {
            restored: made,
            ..ExternChanges::default()
        }));
        (self.noted_types, self.noted_properties) = made;
    }

    /// Gives up: `TypeCheck` looks at everything.
    pub fn extern_changes_stop(&mut self) {
        self.extern_changes = None;
        (self.noted_types, self.noted_properties) = (0, 0);
    }

    /// Looks at the changes before the externs' types resolve, and stops noting while they do.
    /// Returns whether the program did nothing but add properties.
    pub(super) fn extern_changes_before_resolution(&mut self) -> bool {
        (self.noted_types, self.noted_properties) = (0, 0);
        self.settle_extern_changes()
    }

    /// Goes on noting: the externs' types have resolved as recorded, which made the `types` and
    /// `properties`.
    pub(super) fn extern_changes_after_resolution(
        &mut self,
        types: Range<u32>,
        properties: Range<u32>,
    ) {
        if let Some(changes) = &mut self.extern_changes {
            let largest = |restored: u32, made: &Range<u32>| {
                if made.is_empty() { restored } else { made.end }
            };
            self.noted_types = largest(changes.restored.0, &types);
            self.noted_properties = largest(changes.restored.1, &properties);
            changes.resolved = (types, properties);
        }
    }

    /// Notes changes of the `properties` that the inference of the externs has just defined, too.
    pub fn extern_changes_after_inference(&mut self, properties: Range<u32>) {
        if let Some(changes) = &mut self.extern_changes {
            self.noted_properties = self.noted_properties.max(properties.end);
            changes.inferred = properties.clone();
        }
        if let Some(ids) = &mut self.extern_ids {
            ids.inferred_properties = properties;
        }
    }

    /// Starts noting again, after `extern_changes_take`: the types of the externs are as recorded
    /// but for properties that do not matter.
    pub fn extern_changes_restart(&mut self) {
        let Some(ids) = self.extern_ids.as_deref() else {
            return;
        };
        self.noted_types = ids.types.max(ids.resolved_types.end);
        self.noted_properties = ids
            .properties
            .max(ids.resolved_properties.end)
            .max(ids.inferred_properties.end);
        self.extern_changes = Some(Box::new(ExternChanges {
            restored: (ids.types, ids.properties),
            resolved: (ids.resolved_types.clone(), ids.resolved_properties.clone()),
            inferred: ids.inferred_properties.clone(),
            ..ExternChanges::default()
        }));
    }

    /// Stops noting and returns what the changes left of the externs' types, or why not when the
    /// program did more than adding properties that matter to nobody but the types that have them.
    /// `in_externs` tells the nodes of the externs: properties appear in their types without the
    /// program, too.
    pub fn extern_changes_take(
        &mut self,
        in_externs: &dyn Fn(NodeId) -> bool,
    ) -> Result<ExternTypes, String> {
        (self.noted_types, self.noted_properties) = (0, 0);
        self.settle_extern_changes();
        let changes = self
            .extern_changes
            .take()
            .ok_or("changes of the types are not noted")?;
        if let Some(other) = changes.other {
            return Err(other);
        }
        let mut types = ExternTypes {
            restored: changes.restored.0,
            resolved: changes.resolved.0,
            extended: changes.extended,
        };
        types.extended.retain(|&t| {
            !t.get_property_map(self)
                .all_own_properties(|p| is_from_externs(self, t, p, in_externs))
        });
        match types.may_match_differently(self, in_externs) {
            true => Err("a new property matters to a structural interface".into()),
            false => Ok(types),
        }
    }

    /// Keeps what a type was before its first change.
    pub(super) fn keep_extern_type(&mut self, t: TypeId) {
        let Some(changes) = &self.extern_changes else {
            return;
        };
        if (t.0 < changes.restored.0 || changes.resolved.0.contains(&t.0))
            && !changes.types.contains_key(&t)
        {
            let before = self.extern_type_now(t);
            self.extern_changes
                .as_mut()
                .unwrap()
                .types
                .insert(t, before);
        }
    }

    /// Keeps what a property was before its first change.
    pub(super) fn keep_extern_property(&mut self, p: PropertyId) {
        let Some(changes) = &mut self.extern_changes else {
            return;
        };
        if p.0 < changes.restored.1
            || changes.resolved.1.contains(&p.0)
            || changes.inferred.contains(&p.0)
        {
            changes
                .properties
                .entry(p)
                .or_insert_with(|| self.properties[p.0 as usize].clone());
        }
    }

    pub(super) fn extern_type_now(&mut self, t: TypeId) -> Before {
        let d = &mut self.types[t.0 as usize];
        let properties = crate::js_type::prototype_data_of_mut(&mut d.kind)
            .map(|d| std::mem::take(&mut d.properties));
        // What using the replacer leaves there changes nothing that others see.
        let replacer = match &mut d.kind {
            JSTypeKind::Templatized(d) => Some((
                std::mem::take(&mut d.replacer.has_made_replacement),
                std::mem::replace(&mut d.replacer.seen_types, SeenTypeCycleSet::new()),
            )),
            _ => None,
        };
        let mut w = Writer::without_memos();
        let mut objects = IdentityEnv::default();
        let data = write_type(&mut w, &mut objects, d)
            .is_ok()
            .then(|| w.finish());
        if let Some(d) = crate::js_type::prototype_data_of_mut(&mut d.kind) {
            d.properties = properties.clone().unwrap();
        }
        if let JSTypeKind::Templatized(d) = &mut d.kind {
            (d.replacer.has_made_replacement, d.replacer.seen_types) = replacer.unwrap();
        }
        Before {
            data,
            _objects: objects,
            properties,
        }
    }

    /// Moves the kept types to `extended` or notes that something else changed.
    pub(super) fn settle_extern_changes(&mut self) -> bool {
        let Some(changes) = &mut self.extern_changes else {
            return false;
        };
        let types = std::mem::take(&mut changes.types);
        let properties = std::mem::take(&mut changes.properties);
        let mut other = changes.other.take();
        let mut extended = Vec::new();
        for (t, before) in types {
            if other.is_some() {
                break;
            }
            let now = self.extern_type_now(t);
            if before.data.is_none() || before.data != now.data {
                other = Some(format!("type {} changed", t.0));
                continue;
            }
            match (&before.properties, &now.properties) {
                (Some(before), Some(now)) => match added_properties(before, now) {
                    Some(false) => {}
                    Some(true) => extended.push(t),
                    None => other = Some(format!("the properties of type {} changed", t.0)),
                },
                (None, None) => {}
                _ => other = Some(format!("type {} changed", t.0)),
            }
        }
        for (p, before) in properties {
            if other.is_some() {
                break;
            }
            let now = &self.properties[p.0 as usize];
            if !same_property(&before, now) {
                other = Some(format!("property {} changed ({:?})", p.0, before.name));
            }
        }
        let changes = self.extern_changes.as_mut().unwrap();
        changes.extended.extend(extended);
        changes.other = other;
        changes.other.is_none()
    }
}

/// Whether `now` has more properties than `before`; None when it differs otherwise.
pub(super) fn added_properties(before: &PropertyMap, now: &PropertyMap) -> Option<bool> {
    if before.parent_source != now.parent_source {
        return None;
    }
    let symbols = |m: &PropertyMap| m.known_symbols.as_ref().map_or(0, |s| s.len());
    let (old, new) = (symbols(before), symbols(now));
    if old != 0
        && !before.known_symbols.as_ref().unwrap().iter().all(|entry| {
            now.known_symbols
                .as_ref()
                .is_some_and(|s| s.contains(entry))
        })
    {
        return None;
    }
    let mut kept = true;
    before
        .properties
        .for_each_entry(|name, p| kept &= now.properties.get(name) == Some(p));
    kept.then(|| new > old || now.properties.len() > before.properties.len())
}

pub(super) fn same_property(a: &PropertyData, b: &PropertyData) -> bool {
    let same_name = match (&a.name, &b.name) {
        (PropertyKey::String(a), PropertyKey::String(b)) => a == b,
        (PropertyKey::Symbol(a), PropertyKey::Symbol(b)) => a == b,
        _ => false,
    };
    same_name
        && a.type_ == b.type_
        && a.inferred == b.inferred
        && a.property_node == b.property_node
        && match (&a.doc_info, &b.doc_info) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        }
}

/// Writes the addresses of the compiler's objects.
#[derive(Default)]
struct IdentityEnv {
    docs: Vec<Arc<JSDocInfo>>,
    scopes: Vec<Arc<dyn StaticTypedScope>>,
}

impl std::fmt::Debug for IdentityEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} and {} objects", self.docs.len(), self.scopes.len())
    }
}

impl SnapshotEnv for IdentityEnv {
    fn write_node(&mut self, w: &mut Writer, n: NodeId) -> SnapshotResult<()> {
        w.u(n.arena_index() as u64);
        Ok(())
    }
    fn read_node(&mut self, _: &mut Reader<'_>) -> NodeId {
        unreachable!("a node")
    }
    fn write_jsdoc(&mut self, w: &mut Writer, info: &Arc<JSDocInfo>) -> SnapshotResult<()> {
        w.u(Arc::as_ptr(info) as usize as u64);
        self.docs.push(Arc::clone(info));
        Ok(())
    }
    fn read_jsdoc(&mut self, _: &mut Reader<'_>, _: &Ast) -> Arc<JSDocInfo> {
        unreachable!("a JSDoc")
    }
    fn write_scope(
        &mut self,
        w: &mut Writer,
        scope: &Arc<dyn StaticTypedScope>,
    ) -> SnapshotResult<()> {
        w.u(Arc::as_ptr(scope).cast::<()>() as usize as u64);
        self.scopes.push(Arc::clone(scope));
        Ok(())
    }
    fn read_scope(&mut self, _: &mut Reader<'_>) -> Arc<dyn StaticTypedScope> {
        unreachable!("a scope")
    }
    fn write_validator(&mut self, _: &mut Writer, _: &TypeValidator) -> SnapshotResult<()> {
        Ok(())
    }
    fn read_validator(&mut self, _: &mut Reader<'_>) -> TypeValidator {
        unreachable!("a validator")
    }
}
