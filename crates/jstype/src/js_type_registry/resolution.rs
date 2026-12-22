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

//! Rust-only (performance divergence): what resolving the types of the bundled externs changes,
//! recorded when closure-rs is built and applied in place of resolving them.
//!
//! Java's `JSTypeResolver.Closer#close` resolves every queued type in the order they were made.
//! The bundled externs' types are the first ones in the queue (`snapshot` restored them), so they
//! resolve before any type of the program, and what their resolution reads is what the restore
//! made: their own fields, the type names and the global vars they mention. While none of that
//! changed since the restore, the result is the same in every compile: the recorded fields
//! (`Fields`), property types and new types. `JSTypeRegistry::data_mut` and `property_mut` note
//! the first change of a restored type or property that is not a memo of a pure computation
//! (`ExternWatch`); `resolution_check` compares the names and vars. Types of the program keep the
//! ids they have after an ordinary resolution, since the new types are made at the same point.
//!
//! Externs of the user give the type of `window` a property for each global they declare. Resolving
//! that instance type resolves the property's type early, which makes no difference when that comes
//! to primitive and native types and to types of the program that resolve to themselves
//! (`resolves_alone`), and nothing else in the resolution asks for a property whose name no extern
//! property and no type name has (`additions_are_harmless`).

use super::{
    JSTypeRegistry,
    extern_inference::ExternIds,
    snapshot::{BlindEnv, NoEnv, Reader, Writer, read_type, write_template_map, write_type},
};
use crate::{
    TypeId,
    function_type::FunctionTypeData,
    js_type::{JSType, JSTypeData, JSTypeKind},
    js_type_native::JSTypeNative,
    object_type::{ObjectType, ObjectTypeData},
    property::{PropertyData, PropertyId, PropertyKey},
    proxy_object_type::ProxyObjectTypeData,
    template_type_replacer::SeenTypeCycleSet,
    union_type::UnionAlternates,
};
use closure_rhino::{
    error_reporter::ErrorReporter,
    fast_hash::{IndexMap, IndexSet},
    js_string::JsString,
    node::{Ast, NodeId},
};
use std::sync::Arc;

/// The types and properties a restore of the bundled externs made, and whether one changed since.
#[derive(Debug, Default)]
pub(crate) struct ExternWatch {
    /// The types with smaller ids are watched (0: none).
    pub(crate) types: u32,
    /// The properties with smaller ids are watched.
    pub(crate) properties: u32,
    /// How many of the queued types are theirs.
    queue: usize,
    /// The type names registered.
    names: usize,
    /// The first of the synthetic externs' properties and their number (see `SyntheticEntries`).
    synthetic: (u32, u32),
    /// While a deferred declaration of the externs runs: its number.
    deferred: Option<u32>,
    /// The types the externs' deferred declarations changed.
    deferred_changes: Vec<(u32, TypeId)>,
    /// The names of the properties they gave them.
    deferred_names: Vec<JsString>,
    /// The new properties the program gave watched types.
    additions: Vec<(TypeId, JsString)>,
    change: Option<WatchedChange>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WatchedChange {
    Type(TypeId),
    Property(PropertyId),
}

/// The names resolution looked up (part of `LookupLog`).
#[derive(Debug, Default, Clone)]
pub struct TypeLookups {
    /// The names found in the type name table.
    pub(crate) registered: IndexMap<(NodeId, JsString), TypeId>,
    /// The names looked up through the properties of a var.
    pub(crate) through_vars: IndexSet<JsString>,
    /// The names of `typeof` types.
    pub(crate) type_of: IndexSet<JsString>,
}

/// Instead of the number of a deferred declaration: the function scopes of the externs, which are
/// made after the global scope.
pub const EXTERN_SCOPES: u32 = u32::MAX;

/// The type of a global var and whether it is inferred.
pub type SlotState = Option<(Option<TypeId>, bool)>;

/// Reads a global var.
pub type GlobalSlot<'f> = &'f dyn Fn(&JSTypeRegistry, &JsString) -> SlotState;

/// The fields of a type that resolving it, or a type referring to it, may change.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Fields {
    resolve_result: Option<TypeId>,
    pub(super) unknown: bool,
    ids: [Option<TypeId>; 3],
    lists: [Vec<TypeId>; 2],
    flags: u8,
}

/// The parts of a `Fields` that differ, as bits of the mask written for a changed type.
const RESULT: u64 = 1;
const ID_0: u64 = 1 << 1;
const LIST_0: u64 = 1 << 4;
const FLAGS: u64 = 1 << 6;

/// `Fields::flags` of a named type.
const HAS_SCOPE: u8 = 1;
const HAS_CONTINUATIONS: u8 = 2;
/// What using the replacer of a templatized type leaves there (`replacer_flags`).
const HAS_REPLACED: u8 = 1;
const HAS_SEEN_TYPES: u8 = 2;

fn object_data_opt(d: &JSTypeData) -> Option<&ObjectTypeData> {
    Some(match &d.kind {
        JSTypeKind::Enum(d) => &d.prototype.object,
        JSTypeKind::EnumElement(d) => &d.object,
        JSTypeKind::Function(d) => &d.prototype.object,
        JSTypeKind::InstanceObject(d) => &d.prototype.object,
        JSTypeKind::Named(d) => &d.proxy.object,
        JSTypeKind::No(d) => &d.no_object.function.prototype.object,
        JSTypeKind::NoObject(d) => &d.function.prototype.object,
        JSTypeKind::NoResolved(d) => &d.object,
        JSTypeKind::PrototypeObject(d) => &d.object,
        JSTypeKind::ProxyObject(d) => &d.object,
        JSTypeKind::Record(d) => &d.prototype.object,
        JSTypeKind::Template(d) => &d.proxy.object,
        JSTypeKind::Templatized(d) => &d.proxy.object,
        JSTypeKind::Unknown(d) => &d.object,
        _ => return None,
    })
}

fn function_data_opt(d: &JSTypeData) -> Option<&FunctionTypeData> {
    match &d.kind {
        JSTypeKind::Function(d) => Some(d),
        JSTypeKind::No(d) => Some(&d.no_object.function),
        JSTypeKind::NoObject(d) => Some(&d.function),
        _ => None,
    }
}

impl Fields {
    pub(super) fn of(d: &JSTypeData) -> Self {
        let mut f = Self {
            resolve_result: d.resolve_result,
            unknown: object_data_opt(d).is_some_and(|o| o.unknown),
            ..Self::default()
        };
        match &d.kind {
            JSTypeKind::Arrow(d) => f.ids[0] = Some(d.return_type),
            JSTypeKind::Enum(d) => {
                f.ids[0] = d.element_type;
                f.ids[2] = d.prototype.implicit_prototype_fallback;
            }
            JSTypeKind::EnumElement(d) => {
                f.ids[0] = Some(d.primitive_type);
                f.ids[1] = d.primitive_object_type;
            }
            JSTypeKind::Function(d) => f.function(d),
            JSTypeKind::No(d) => f.function(&d.no_object.function),
            JSTypeKind::NoObject(d) => f.function(&d.function),
            JSTypeKind::InstanceObject(d) => {
                f.ids[2] = d.prototype.implicit_prototype_fallback;
            }
            JSTypeKind::PrototypeObject(d) => f.ids[2] = d.implicit_prototype_fallback,
            JSTypeKind::Record(d) => f.ids[2] = d.prototype.implicit_prototype_fallback,
            JSTypeKind::ProxyObject(d) => f.proxy(d),
            JSTypeKind::Template(d) => f.proxy(&d.proxy),
            JSTypeKind::Templatized(d) => f.proxy(&d.proxy),
            JSTypeKind::Named(d) => {
                f.proxy(&d.proxy);
                if d.resolution_scope.is_some() {
                    f.flags |= HAS_SCOPE;
                }
                if d.property_continuations.is_some() {
                    f.flags |= HAS_CONTINUATIONS;
                }
            }
            JSTypeKind::Union(d) => {
                f.lists[0] = d.alternates.to_vec();
                f.flags = u8::from(d.alternates_resolved_before_build);
            }
            _ => {}
        }
        f
    }

    fn function(&mut self, d: &FunctionTypeData) {
        self.ids = [
            d.call,
            d.type_of_this,
            d.prototype.implicit_prototype_fallback,
        ];
        self.lists = [
            d.implemented_interfaces.clone(),
            d.extended_interfaces.clone(),
        ];
    }

    fn proxy(&mut self, d: &ProxyObjectTypeData) {
        self.ids[0] = Some(d.referenced_type);
        self.ids[1] = d.referenced_obj_type;
    }

    /// The parts of `after` to record for the type `id` (its usual result is itself).
    fn changed_parts(&self, after: &Self, id: TypeId) -> u64 {
        let mut mask = 0;
        if after.resolve_result != self.resolve_result && after.resolve_result != Some(id) {
            mask |= RESULT;
        }
        for k in 0..3 {
            if after.ids[k] != self.ids[k] {
                mask |= ID_0 << k;
            }
        }
        for k in 0..2 {
            if after.lists[k] != self.lists[k] {
                mask |= LIST_0 << k;
            }
        }
        if after.flags != self.flags {
            mask |= FLAGS;
        }
        mask
    }

    fn write(&self, w: &mut Writer, mask: u64) {
        w.u(mask);
        if mask & RESULT != 0 {
            w.oty(self.resolve_result);
        }
        for (k, &id) in self.ids.iter().enumerate() {
            if mask & (ID_0 << k) != 0 {
                w.oty(id);
            }
        }
        for (k, list) in self.lists.iter().enumerate() {
            if mask & (LIST_0 << k) != 0 {
                w.tys(list);
            }
        }
        if mask & FLAGS != 0 {
            w.u(u64::from(self.flags));
        }
    }
}

/// Reads what `Fields::write` wrote for the type `d` into it.
fn read_fields(r: &mut Reader<'_>, d: &mut JSTypeData) {
    let mask = r.u();
    if mask & RESULT != 0 {
        d.resolve_result = r.oty();
    }
    let mut ids = [None; 3];
    for (k, id) in ids.iter_mut().enumerate() {
        if mask & (ID_0 << k) != 0 {
            *id = Some(r.oty());
        }
    }
    let [first, second] = [LIST_0, LIST_0 << 1].map(|part| (mask & part != 0).then(|| r.tys()));
    let flags = (mask & FLAGS != 0).then(|| r.u() as u8);
    fn set<T>(field: &mut T, value: Option<T>) {
        if let Some(value) = value {
            *field = value;
        }
    }
    let function = |f: &mut FunctionTypeData, first, second| {
        set(&mut f.call, ids[0]);
        set(&mut f.type_of_this, ids[1]);
        set(&mut f.prototype.implicit_prototype_fallback, ids[2]);
        set(&mut f.implemented_interfaces, first);
        set(&mut f.extended_interfaces, second);
    };
    let proxy = |p: &mut ProxyObjectTypeData| {
        set(&mut p.referenced_type, ids[0].flatten());
        set(&mut p.referenced_obj_type, ids[1]);
    };
    match &mut d.kind {
        JSTypeKind::Arrow(d) => set(&mut d.return_type, ids[0].flatten()),
        JSTypeKind::Enum(d) => {
            set(&mut d.element_type, ids[0]);
            set(&mut d.prototype.implicit_prototype_fallback, ids[2]);
        }
        JSTypeKind::EnumElement(d) => {
            set(&mut d.primitive_type, ids[0].flatten());
            set(&mut d.primitive_object_type, ids[1]);
        }
        JSTypeKind::Function(d) => function(d, first, second),
        JSTypeKind::No(d) => function(&mut d.no_object.function, first, second),
        JSTypeKind::NoObject(d) => function(&mut d.function, first, second),
        JSTypeKind::InstanceObject(d) => {
            set(&mut d.prototype.implicit_prototype_fallback, ids[2]);
        }
        JSTypeKind::PrototypeObject(d) => set(&mut d.implicit_prototype_fallback, ids[2]),
        JSTypeKind::Record(d) => set(&mut d.prototype.implicit_prototype_fallback, ids[2]),
        JSTypeKind::ProxyObject(d) => proxy(d),
        JSTypeKind::Template(d) => proxy(&mut d.proxy),
        JSTypeKind::Templatized(d) => proxy(&mut d.proxy),
        JSTypeKind::Named(d) => {
            proxy(&mut d.proxy);
            if let Some(flags) = flags {
                if flags & HAS_SCOPE == 0 {
                    d.resolution_scope = None;
                }
                if flags & HAS_CONTINUATIONS == 0 {
                    d.property_continuations = None;
                }
            }
        }
        JSTypeKind::Union(d) => {
            if let Some(alternates) = first {
                d.alternates = Arc::new(UnionAlternates::from_slice(&alternates));
            }
            set(
                &mut d.alternates_resolved_before_build,
                flags.map(|f| f != 0),
            );
        }
        _ => {}
    }
}

/// What using its replacer left in a templatized type. Nothing reads it (Java:
/// `hasMadeReplacement` is asked of other replacers only), and the program may have used the
/// replacer before, looking up a property.
fn replacer_flags(d: &JSTypeData) -> u8 {
    let JSTypeKind::Templatized(d) = &d.kind else {
        return 0;
    };
    let mut flags = 0;
    if d.replacer.has_made_replacement {
        flags |= HAS_REPLACED;
    }
    if d.replacer.seen_types.is_initialized() {
        flags |= HAS_SEEN_TYPES;
    }
    flags
}

fn add_replacer_flags(d: &mut JSTypeData, flags: u8) {
    if let JSTypeKind::Templatized(d) = &mut d.kind {
        d.replacer.has_made_replacement |= flags & HAS_REPLACED != 0;
        if flags & HAS_SEEN_TYPES != 0 && !d.replacer.seen_types.is_initialized() {
            d.replacer.seen_types = SeenTypeCycleSet::from_snapshot(true, []);
        }
    }
}

/// Clears the memo of `isUnknownType` as finding the type known does.
pub(super) fn set_known(d: &mut JSTypeData) {
    crate::js_type::object_data_of_mut(&mut d.kind).unknown = false;
    d.unknown_state = crate::js_type::UNKNOWN_FALSE;
}

/// `name` and the names of its owners.
fn dotted_prefixes(name: &JsString) -> impl Iterator<Item = JsString> + '_ {
    let units = name.as_units();
    (1..=units.len())
        .filter(move |&end| end == units.len() || units[end] == u16::from(b'.'))
        .map(move |end| name.substring(0, end))
}

fn write_slot(w: &mut Writer, slot: SlotState) {
    match slot {
        None => w.u(0),
        Some((t, inferred)) => {
            w.u(1 + u64::from(inferred));
            w.oty(t);
        }
    }
}

fn read_slot(r: &mut Reader<'_>) -> SlotState {
    match r.u() {
        0 => None,
        inferred => Some((r.oty(), inferred == 2)),
    }
}

/// Keeps what resolution reports: whether it is an error, the message, the file, line and column.
#[derive(Default)]
struct Reports(Vec<(bool, String, String, i32, i32)>);

impl ErrorReporter for Reports {
    fn warning(&mut self, message: &str, file: &str, line: i32, column: i32) {
        self.0
            .push((false, message.to_owned(), file.to_owned(), line, column));
    }
    fn error(&mut self, message: &str, file: &str, line: i32, column: i32) {
        self.0
            .push((true, message.to_owned(), file.to_owned(), line, column));
    }
}

/// What resolving the watched types changed.
pub struct Captured {
    /// The inputs and the changes, the same in every compile they apply to.
    changes: Vec<u8>,
    /// The types found not to be unknown (the program may have asked before).
    known: Vec<u32>,
    /// The names added to `properties_of_supertypes_in_unions` and
    /// `dropped_properties_of_unions` (the program may have added some before).
    names: [Vec<JsString>; 2],
    /// The templatized types whose replacer was used, and `replacer_flags` (the program may have
    /// used some before).
    replaced: Vec<(u32, u8)>,
}

impl Captured {
    /// The data `resolution_check` and `resolution_apply` read.
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.u(self.known.len() as u64);
        let mut last = 0;
        for &t in &self.known {
            w.u(u64::from(t - last));
            last = t;
        }
        for names in &self.names {
            w.u(names.len() as u64);
            for name in names {
                w.js(name);
            }
        }
        w.u(self.replaced.len() as u64);
        let mut last = 0;
        for &(t, flags) in &self.replaced {
            w.u(u64::from(t - last));
            last = t;
            w.u(u64::from(flags));
        }
        let memos = w.finish();
        let mut out = (self.changes.len() as u32).to_le_bytes().to_vec();
        out.extend_from_slice(&self.changes);
        out.extend_from_slice(&memos);
        out
    }
}

/// The two parts of `Captured::encode`.
fn split(data: &[u8]) -> (&[u8], &[u8]) {
    let len = u32::from_le_bytes(data[..4].try_into().unwrap()) as usize;
    data[4..].split_at(len)
}

/// A successful check: where the changes start.
pub struct Checked<'d> {
    /// The properties made since the restore that change, and their new types.
    properties: Vec<(PropertyId, TypeId)>,
    changes: Reader<'d>,
    memos: Reader<'d>,
}

impl JSTypeRegistry {
    /// Starts watching the types and properties made so far (see the module comment); every type
    /// queued for resolution is one of them. `synthetic`: see `ExternWatch`.
    pub fn resolution_watch_start(&mut self, synthetic: (u32, u32)) {
        self.extern_watch = ExternWatch {
            types: self.types.len() as u32,
            properties: self.properties.len() as u32,
            queue: self.resolver.resolution_queue.len(),
            names: self.scoped_name_table.len(),
            synthetic,
            ..ExternWatch::default()
        };
        self.extern_ids = None;
        self.extern_type_names = (self.scoped_name_table.len(), false);
        self.extern_changes_start();
    }

    /// Whether types are watched.
    pub fn resolution_watched(&self) -> bool {
        self.extern_watch.types > 0
    }

    /// Stops watching.
    pub fn resolution_watch_stop(&mut self) {
        self.extern_watch = ExternWatch::default();
        self.extern_changes_stop();
    }

    /// Says that the declaration the externs deferred to the end of the global scope with this
    /// number runs next (None: no more of them). What they change depends on the externs alone
    /// while nothing else changed; `resolution_check` compares the types.
    pub fn resolution_watch_deferred(&mut self, number: Option<u32>) {
        self.extern_watch.deferred = number;
    }

    /// Notes a change of a watched type. The global this type may get properties (every global
    /// declaration of the program is one): it was resolved when the registry was made, so no
    /// resolution visits them, and `resolution_capture` checks that no name leads through them
    /// and that no union of the externs compares it.
    #[cold]
    #[inline(never)]
    pub(crate) fn note_watched_type(&mut self, t: TypeId) {
        if self.extern_watch.deferred.is_none() {
            self.keep_extern_type(t);
        }
        let global_this = self.get_native_type_opt(JSTypeNative::GLOBAL_THIS);
        let watch = &mut self.extern_watch;
        if t.0 >= watch.types || global_this == Some(t) {
            return;
        }
        match watch.deferred {
            Some(number) => watch.deferred_changes.push((number, t)),
            None if watch.change.is_none() => watch.change = Some(WatchedChange::Type(t)),
            None => {}
        }
    }

    /// Notes that a type gets a property, `old` being its property with this name. Returns whether
    /// this is no other change of a watched type than a new property of the program.
    #[inline]
    pub(crate) fn note_watched_addition(
        &mut self,
        t: TypeId,
        name: &JsString,
        old: Option<PropertyId>,
    ) -> bool {
        t.0 < self.extern_watch.types && self.note_addition(t, name, old)
    }

    #[cold]
    #[inline(never)]
    fn note_addition(&mut self, t: TypeId, name: &JsString, old: Option<PropertyId>) -> bool {
        let global_this = self.get_native_type_opt(JSTypeNative::GLOBAL_THIS);
        let watch = &mut self.extern_watch;
        if watch.deferred.is_some() {
            watch.deferred_names.push(name.clone());
            return false;
        }
        if global_this == Some(t) || old.is_some_and(|old| old.0 < watch.properties) {
            return false;
        }
        watch.additions.push((t, name.clone()));
        self.keep_extern_type(t);
        true
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn note_watched_property(&mut self, p: PropertyId) {
        if self.extern_watch.deferred.is_none() {
            self.keep_extern_property(p);
        }
        let watch = &mut self.extern_watch;
        let (start, count) = watch.synthetic;
        if p.0 < watch.properties
            && watch.change.is_none()
            && !(start..start + count).contains(&p.0)
        {
            watch.change = Some(WatchedChange::Property(p));
        }
    }

    /// What changed first since `resolution_watch_start`, if anything did.
    fn watched_change(&self) -> Option<String> {
        self.extern_watch.change.map(|change| match change {
            WatchedChange::Type(t) => format!(
                "type {} changed ({})",
                t.0,
                t.get_display_name(self).unwrap_or_default()
            ),
            WatchedChange::Property(p) => format!(
                "property {} changed ({})",
                p.0,
                match &self.property(p).name {
                    PropertyKey::String(name) => name.to_string(),
                    PropertyKey::Symbol(_) => "a symbol".to_owned(),
                }
            ),
        })
    }

    /// Whether `t` is a watched type that needs no resolution.
    fn is_simple(&self, t: TypeId) -> bool {
        t.0 < self.extern_watch.types
            && matches!(
                self.data(t).kind,
                JSTypeKind::BigInt(_)
                    | JSTypeKind::Boolean(_)
                    | JSTypeKind::Null(_)
                    | JSTypeKind::Number(_)
                    | JSTypeKind::String(_)
                    | JSTypeKind::Template(_)
                    | JSTypeKind::Void(_)
            )
    }

    /// The types of the properties the function scopes of the externs gave a watched type. Resolving
    /// that type resolves them early, and they resolve to themselves whenever that is: they must
    /// be unions of types that need no resolution.
    fn types_of_extern_scopes(&self) -> Result<IndexSet<TypeId>, String> {
        let watch = &self.extern_watch;
        let mut types = IndexSet::default();
        for &(number, owner) in &watch.deferred_changes {
            if number != EXTERN_SCOPES {
                continue;
            }
            for p in owner.get_property_map(self).values() {
                let t = self.property(p).type_;
                if p.0 < watch.properties || t.0 < watch.types {
                    continue;
                }
                match &self.data(t).kind {
                    JSTypeKind::Union(d) if d.alternates.iter().all(|&t| self.is_simple(t)) => {
                        types.insert(t)
                    }
                    _ => return Err(format!("a property of type {} differs", owner.0)),
                };
            }
        }
        Ok(types)
    }

    /// `types_of_extern_scopes` and the types of the properties the program gave a watched type,
    /// with those they lead to (`resolves_alone`).
    fn types_resolved_early(&self) -> Result<IndexSet<TypeId>, String> {
        let mut types = self.types_of_extern_scopes()?;
        for (owner, name) in &self.extern_watch.additions {
            let Some(p) = owner.get_property_map(self).properties.get(name) else {
                return Err(format!("the program removes the property {name}"));
            };
            if !self.resolves_alone(self.property(p).type_, &mut types) {
                return Err(format!(
                    "the program gives an extern type the property {name}"
                ));
            }
        }
        Ok(types)
    }

    /// Whether resolving `t` has the same effect before, among and after the watched types: it
    /// resolves types of the program to themselves (added to `types`), looks up no name, makes no
    /// type and comes to watched types only that are resolved already, as the native ones are.
    fn resolves_alone(&self, t: TypeId, types: &mut IndexSet<TypeId>) -> bool {
        let mut pending = vec![t];
        while let Some(t) = pending.pop() {
            let data = self.data(t);
            if data.resolve_result.is_some() || self.is_simple(t) || types.contains(&t) {
                continue;
            }
            if t.0 < self.extern_watch.types {
                return false;
            }
            types.insert(t);
            // What `resolveInternal` of the kind resolves.
            let object = match &data.kind {
                JSTypeKind::Union(d) if d.alternates.iter().all(|&t| self.is_simple(t)) => continue,
                JSTypeKind::Arrow(d) => {
                    pending.push(d.return_type);
                    pending.extend(d.parameter_list.iter().map(|p| p.get_jstype()));
                    continue;
                }
                JSTypeKind::Function(d)
                    if d.implemented_interfaces.is_empty() && d.extended_interfaces.is_empty() =>
                {
                    match d.prototype_slot {
                        Some(slot) => pending.push(self.property(slot).type_),
                        // Resolving its instance type makes the prototype.
                        None if t.is_constructor(self) || t.is_interface(self) => return false,
                        None => {}
                    }
                    pending.extend(d.call);
                    pending.extend(d.type_of_this);
                    &d.prototype
                }
                JSTypeKind::InstanceObject(d) => {
                    pending.push(d.constructor);
                    &d.prototype
                }
                JSTypeKind::PrototypeObject(d) => d,
                _ => return false,
            };
            pending.extend(object.implicit_prototype_fallback);
            pending.extend(
                object
                    .properties
                    .values()
                    .into_iter()
                    .map(|p| self.property(p).type_),
            );
        }
        true
    }

    /// Whether resolving the externs is the same without the properties the program gave their
    /// types: they are properties of instances of nominal classes, whose properties equality,
    /// hash codes and the structural tests with that type on the right do not look at; and nothing
    /// looks one up: the names of structural types' and unions' properties are those of watched
    /// properties, `resolution_check` compares the parts of type names, and
    /// `types_resolved_early` that the instance type itself resolves them without an effect.
    fn additions_are_harmless(&self) -> Result<(), String> {
        let watch = &self.extern_watch;
        if watch.additions.is_empty() {
            return Ok(());
        }
        for (owner, name) in &watch.additions {
            let nominal = matches!(self.data(*owner).kind, JSTypeKind::InstanceObject(_))
                && owner.get_constructor(self).is_some_and(|constructor| {
                    constructor.is_constructor(self) && constructor.has_reference_name(self)
                });
            if !nominal {
                return Err(format!(
                    "type {} got the property {name} ({})",
                    owner.0,
                    owner.get_display_name(self).unwrap_or_default()
                ));
            }
        }
        let known = self.properties[..watch.properties as usize]
            .iter()
            .filter_map(|p| match &p.name {
                PropertyKey::String(name) => Some(name),
                PropertyKey::Symbol(_) => None,
            })
            .chain(&watch.deferred_names)
            .find(|known| watch.additions.iter().any(|(_, name)| name == *known));
        if let Some(known) = known {
            return Err(format!("the externs have the added property {known}"));
        }
        Ok(())
    }

    /// The functions that got the properties made since there were `start`, in order: resolution
    /// makes no other properties than the prototypes of the externs' functions without one.
    fn prototypes_made(&self, externs: usize, start: usize) -> Result<Vec<TypeId>, String> {
        let mut owners = vec![None; self.properties.len() - start];
        for (t, d) in self.types[..externs].iter().enumerate() {
            if let Some(slot) = function_data_opt(d).and_then(|f| f.prototype_slot)
                && slot.0 as usize >= start
            {
                owners[slot.0 as usize - start] = Some(TypeId(t as u32));
            }
        }
        owners
            .into_iter()
            .zip(&self.properties[start..])
            .map(|(owner, p)| {
                owner
                    .filter(|&t| {
                        p.inferred
                            && p.doc_info.is_none()
                            && p.property_node == self.function_data(t).source
                            && matches!(&p.name, PropertyKey::String(name) if *name == "prototype")
                    })
                    .ok_or_else(|| format!("resolution made the property {:?}", p.name))
            })
            .collect()
    }

    /// Resolves the watched types, which must be the first of the queue, and returns what that
    /// changed. Called while the resolver closes (`Closer::close_with`).
    pub fn resolution_capture(
        &mut self,
        ast: &Ast,
        slot: GlobalSlot<'_>,
    ) -> Result<Captured, String> {
        if let Some((owner, name)) = self.extern_watch.additions.first() {
            return Err(format!("type {} got the property {name}", owner.0));
        }
        self.capture_changes(ast, slot)
    }

    fn capture_changes(&mut self, ast: &Ast, slot: GlobalSlot<'_>) -> Result<Captured, String> {
        if let Some(change) = self.watched_change() {
            return Err(change);
        }
        if !self.extern_changes_before_resolution() {
            self.extern_changes_stop();
        }
        let resolved_early = self.types_resolved_early()?;
        let mut reports = Reports::default();
        let captured = self.resolve_and_capture(ast, slot, &mut reports, Some(resolved_early))?;
        if let Some(ids) = self.extern_ids.as_deref() {
            let made = (ids.resolved_types.clone(), ids.resolved_properties.clone());
            self.extern_changes_after_resolution(made.0, made.1);
        }
        Ok(captured)
    }

    /// `capture_changes` after the program changed watched types otherwise than
    /// `types_resolved_early` allows, when that is None: other types may then resolve with them.
    /// After an error the watched types may be in the queue still.
    fn resolve_and_capture(
        &mut self,
        ast: &Ast,
        slot: GlobalSlot<'_>,
        reports: &mut Reports,
        resolved_early: Option<IndexSet<TypeId>>,
    ) -> Result<Captured, String> {
        let watch = std::mem::take(&mut self.extern_watch);
        let externs = watch.types as usize;
        let total = self.types.len();
        let property_total = self.properties.len();
        let registrations = self.property_registration_epoch;
        let before: Vec<Fields> = self.types.iter().map(Fields::of).collect();
        let replaced_before: Vec<u8> = self.types[..externs].iter().map(replacer_flags).collect();
        let property_types: Vec<TypeId> = self.properties.iter().map(|p| p.type_).collect();
        let sets = [
            self.properties_of_supertypes_in_unions.len(),
            self.dropped_properties_of_unions.len(),
        ];
        let global_this = self.get_native_type(JSTypeNative::GLOBAL_THIS);
        for (t, fields) in before.iter().enumerate().take(externs) {
            if matches!(self.types[t].kind, JSTypeKind::Union(_))
                && fields.lists[0].contains(&global_this)
            {
                return Err(format!("the union {t} has the global this type"));
            }
        }
        self.snapshot_start_lookup_log();
        for _ in 0..watch.queue {
            let t = self.resolver.resolution_queue.pop_front().unwrap();
            t.resolve_with_reporter(self, ast, reports);
        }
        let log = self.snapshot_take_lookup_log().unwrap();
        if let Some((_, report, ..)) = reports.0.first() {
            return Err(format!("resolution reports: {report}"));
        }
        if !log.forward_declared.is_empty() {
            return Err(format!("unresolved names: {:?}", log.forward_declared));
        }
        if self.property_registration_epoch != registrations {
            return Err("resolution registered a property".into());
        }
        let made = self.prototypes_made(externs, property_total)?;
        let mut w = Writer::new();
        w.set_type_norm(watch.types, (total - externs) as u32);
        w.u(externs as u64);
        w.u(u64::from(watch.properties - watch.synthetic.1));
        w.u(watch.queue as u64);
        w.u(watch.names as u64);
        w.u(watch.deferred_changes.len() as u64);
        for &(number, t) in &watch.deferred_changes {
            w.u(u64::from(number));
            w.ty(t);
        }
        // The names found in the name table: their positions there and their types.
        let mut registered = Vec::new();
        for (key, t) in &log.types.registered {
            match self.scoped_name_table.get_full(key) {
                Some((index, _, _)) if index < watch.names => registered.push((index, *t)),
                _ => return Err(format!("the externs refer to {} of the program", key.1)),
            }
        }
        registered.sort_unstable_by_key(|&(index, _)| index);
        w.u(registered.len() as u64);
        let mut last = 0;
        for (index, t) in registered {
            w.u((index - last) as u64);
            last = index;
            w.ty(t);
        }
        // The names looked up through global vars: they are in no name table.
        w.u(log.types.through_vars.len() as u64);
        for name in &log.types.through_vars {
            w.js(name);
        }
        let slots: IndexMap<JsString, SlotState> = log
            .types
            .through_vars
            .iter()
            .chain(&log.types.type_of)
            .flat_map(dotted_prefixes)
            .map(|name| {
                let state = slot(self, &name);
                (name, state)
            })
            .collect();
        w.u(slots.len() as u64);
        for (name, state) in slots {
            if matches!(state, Some((Some(t), _)) if t == global_this) {
                return Err(format!("{name} leads through the global this type"));
            }
            w.js(&name);
            write_slot(&mut w, state);
        }
        // The properties the externs' deferred declarations and function scopes made that change:
        // their types before.
        let later: Vec<(TypeId, PropertyId)> = (watch.properties..property_total as u32)
            .map(PropertyId)
            .filter(|&p| self.property(p).type_ != property_types[p.0 as usize])
            .filter_map(|p| {
                let owner = watch
                    .deferred_changes
                    .iter()
                    .map(|&(_, t)| t)
                    .find(|t| t.get_property_map(self).values().contains(&p));
                match owner {
                    Some(owner) => Some(Ok((owner, p))),
                    None if resolved_early.is_none() => None,
                    None => Some(Err(format!(
                        "resolution changed the program's property {:?}",
                        self.property(p).name
                    ))),
                }
            })
            .collect::<Result<_, _>>()?;
        w.u(later.len() as u64);
        for &(owner, p) in &later {
            w.ty(owner);
            match &self.property(p).name {
                PropertyKey::String(name) => w.js(name),
                PropertyKey::Symbol(_) => return Err("a symbol's property changed".into()),
            }
            w.ty(property_types[p.0 as usize]);
            w.ty(self.property(p).type_);
        }
        // The changed fields.
        let mut changed = Vec::new();
        let mut known = Vec::new();
        for (t, before) in before.iter().enumerate() {
            let after = Fields::of(&self.types[t]);
            if t >= externs {
                let Some(resolved_early) = &resolved_early else {
                    break;
                };
                let id = TypeId(t as u32);
                let changed = if resolved_early.contains(&id) {
                    after.resolve_result.is_some_and(|result| result != id)
                } else {
                    *before != after
                };
                if changed {
                    return Err(format!("resolution changed type {t} of the program"));
                }
                continue;
            }
            if after.resolve_result.is_none() {
                return Err(format!("type {t} was not resolved"));
            }
            if after.unknown && !before.unknown {
                return Err(format!("type {t} became unknown"));
            }
            if before.unknown && !after.unknown {
                known.push(t as u32);
            }
            let mask = before.changed_parts(&after, TypeId(t as u32));
            if mask != 0 {
                changed.push((t as u32, mask, after));
            }
        }
        w.u(changed.len() as u64);
        let mut last = 0;
        for (t, mask, after) in changed {
            w.u(u64::from(t - last));
            last = t;
            w.type_base(t);
            after.write(&mut w, mask);
        }
        // The changed property types.
        let changed: Vec<PropertyId> = (0..watch.properties)
            .map(PropertyId)
            .filter(|&p| self.property(p).type_ != property_types[p.0 as usize])
            .collect();
        w.set_synthetic_props(watch.synthetic);
        w.u(changed.len() as u64);
        for p in changed {
            w.prop(p);
            w.ty(self.property(p).type_);
        }
        // The new prototypes.
        w.u(made.len() as u64);
        for (k, &owner) in made.iter().enumerate() {
            w.ty(owner);
            w.ty(self.properties[property_total + k].type_);
        }
        // The new types, after the template maps they share with older ones.
        let mut owners: IndexMap<usize, TypeId> = IndexMap::default();
        for (t, d) in self.types[..externs].iter().enumerate() {
            owners
                .entry(Arc::as_ptr(&d.template_type_map) as usize)
                .or_insert(TypeId(t as u32));
        }
        let mut shared: IndexSet<TypeId> = IndexSet::default();
        for d in &self.types[total..] {
            let bindings = match &d.kind {
                JSTypeKind::Templatized(d) => Some(&d.replacer.bindings),
                _ => None,
            };
            for map in std::iter::once(&d.template_type_map).chain(bindings) {
                if let Some(&owner) = owners.get(&(Arc::as_ptr(map) as usize)) {
                    shared.insert(owner);
                }
            }
        }
        w.u(shared.len() as u64);
        for &owner in &shared {
            w.ty(owner);
            w.prime_template_map(&self.data(owner).template_type_map);
        }
        w.u((self.types.len() - total) as u64);
        for (k, d) in self.types[total..].iter().enumerate() {
            w.type_base((externs + k) as u32);
            write_type(&mut w, &mut NoEnv, d).map_err(|e| e.0)?;
        }
        if w.bad_reference() {
            return Err("resolution refers to the program".into());
        }
        self.extern_ids = resolved_early.is_some().then(|| {
            Box::new(ExternIds {
                types: watch.types,
                properties: watch.properties,
                resolved_types: total as u32..self.types.len() as u32,
                resolved_properties: property_total as u32..self.properties.len() as u32,
                synthetic: watch.synthetic,
                inferred_properties: 0..0,
            })
        });
        let names = [
            &self.properties_of_supertypes_in_unions,
            &self.dropped_properties_of_unions,
        ];
        let names = [0, 1].map(|k| names[k].iter().skip(sets[k]).cloned().collect());
        let replaced = self.types[..externs]
            .iter()
            .map(replacer_flags)
            .zip(replaced_before)
            .enumerate()
            .filter(|(_, (after, before))| after != before)
            .map(|(t, (after, _))| (t as u32, after))
            .collect();
        Ok(Captured {
            changes: w.finish(),
            known,
            names,
            replaced,
        })
    }

    /// Whether resolving the watched types changes what `data` (`Captured::encode`) holds.
    /// Called while the resolver closes, before any type resolves.
    pub fn resolution_check<'d>(
        &self,
        data: &'d [u8],
        slot: GlobalSlot<'_>,
    ) -> Result<Checked<'d>, String> {
        let watch = &self.extern_watch;
        if let Some(change) = self.watched_change() {
            return Err(change);
        }
        let (changes, memos) = split(data);
        let mut r = Reader::new(changes);
        r.set_type_shift(watch.types, self.types.len() as u32 - watch.types);
        if r.u() != u64::from(watch.types)
            || r.u() != u64::from(watch.properties - watch.synthetic.1)
            || r.u() != watch.queue as u64
            || r.u() != watch.names as u64
        {
            return Err("other bundled externs".into());
        }
        let count = r.u() as usize;
        let mut deferred = watch.deferred_changes.iter();
        for _ in 0..count {
            let number = r.u() as u32;
            if deferred.next() != Some(&(number, r.ty())) {
                return Err(format!("the program declares the extern stub {number}"));
            }
        }
        if deferred.next().is_some() {
            return Err("an extern stub changes another type".into());
        }
        self.types_resolved_early()?;
        self.additions_are_harmless()?;
        // Names are added to the table or get another type; none is removed or moved.
        let count = r.u();
        let mut index = 0;
        for _ in 0..count {
            index += r.u() as usize;
            let t = r.ty();
            match self.scoped_name_table.get_index(index) {
                Some((_, &found)) if found == t => {}
                Some(((_, name), _)) => return Err(format!("the program declares type {name}")),
                None => return Err("a missing type name".into()),
            }
        }
        let count = r.u();
        if count > 0 && !self.snapshot_closure_namespaces_are_legacy() {
            return Err("a Closure namespace".into());
        }
        for _ in 0..count {
            let key = (self.name_table_global_root, r.js());
            if self.scoped_name_table.contains_key(&key) {
                return Err(format!("the program declares type {}", key.1));
            }
        }
        for _ in 0..r.u() {
            // Every prefix of the type names looked up is here, so each part ends one of them.
            let name = r.js();
            if slot(self, &name) != read_slot(&mut r) {
                return Err(format!("the program declares {name}"));
            }
            if !watch.additions.is_empty() {
                let units = name.as_units();
                let start = units.iter().rposition(|&c| c == u16::from(b'.'));
                let part = name.substring(start.map_or(0, |dot| dot + 1), units.len());
                if watch.additions.iter().any(|(_, added)| *added == part) {
                    return Err(format!("a type name has the added property {part}"));
                }
            }
        }
        let mut properties = Vec::new();
        for _ in 0..r.u() {
            let owner = r.ty();
            let name = r.js();
            let before = r.ty();
            let after = r.ty();
            match owner.get_property_map(self).properties.get(&name) {
                Some(p) if self.property(p).type_ == before => properties.push((p, after)),
                _ => return Err(format!("the program declares the property {name}")),
            }
        }
        Ok(Checked {
            properties,
            changes: r,
            memos: Reader::new(memos),
        })
    }

    /// Resolves the watched types after the program changed some of them, and finds out for
    /// `TypeCheck` whether the others change as in every compile (see `extern_changes`).
    pub fn resolution_compare(&mut self, ast: &Ast, data: &[u8], slot: GlobalSlot<'_>) {
        if !self.extern_changes_before_resolution() {
            self.resolution_watch_stop();
            return;
        }
        let (types, properties) = (self.types.len() as u32, self.properties.len() as u32);
        let mut reports = Reports::default();
        let captured = self
            .types_of_extern_scopes()
            .and_then(|_| self.resolve_and_capture(ast, slot, &mut reports, None));
        self.extern_watch = ExternWatch::default();
        let mut reporter = self.get_error_reporter();
        for (is_error, message, file, line, column) in reports.0 {
            if is_error {
                reporter.error(&message, &file, line, column);
            } else {
                reporter.warning(&message, &file, line, column);
            }
        }
        match captured {
            Ok(captured) if captured.changes == split(data).0 => self
                .extern_changes_after_resolution(
                    types..self.types.len() as u32,
                    properties..self.properties.len() as u32,
                ),
            _ => self.extern_changes_stop(),
        }
    }

    /// Changes the watched types as resolving them does, and takes them from the queue.
    pub fn resolution_apply(&mut self, ast: &Ast, checked: Checked<'_>) {
        let Checked {
            properties,
            changes: mut r,
            memos: mut m,
        } = checked;
        if !self.extern_changes_before_resolution() {
            self.extern_changes_stop();
        }
        let (types, properties_made) = (self.types.len() as u32, self.properties.len() as u32);
        let watch = std::mem::take(&mut self.extern_watch);
        let externs = watch.types;
        for (p, t) in properties {
            self.properties[p.0 as usize].type_ = t;
        }
        for (t, d) in self.types[..externs as usize].iter_mut().enumerate() {
            if d.resolve_result.is_none() {
                d.resolve_result = Some(TypeId(t as u32));
            }
        }
        let mut t = 0;
        for _ in 0..r.u() {
            t += r.u() as u32;
            r.type_base(t);
            read_fields(&mut r, &mut self.types[t as usize]);
        }
        r.set_prop_shift(watch.synthetic);
        for _ in 0..r.u() {
            let p = r.prop();
            self.properties[p.0 as usize].type_ = r.ty();
        }
        for _ in 0..r.u() {
            let owner = r.ty();
            let prototype = r.ty();
            let slot = PropertyId(self.properties.len() as u32);
            let function = self.function_data_mut(owner);
            function.prototype_slot = Some(slot);
            let source = function.source;
            self.properties
                .push(PropertyData::new("prototype", prototype, true, source));
        }
        for _ in 0..r.u() {
            let owner = r.ty();
            r.prime_template_map(&self.types[owner.0 as usize].template_type_map);
        }
        let count = r.u() as u32;
        self.types.reserve(count as usize);
        for k in 0..count {
            r.type_base(externs + k);
            let d = read_type(&mut r, &mut NoEnv, ast);
            self.types.push(d);
        }
        assert!(r.at_end(), "typed externs: trailing resolution data");
        let mut t = 0;
        for _ in 0..m.u() {
            t += m.u() as usize;
            set_known(&mut self.types[t]);
        }
        for set in [
            &mut self.properties_of_supertypes_in_unions,
            &mut self.dropped_properties_of_unions,
        ] {
            for _ in 0..m.u() {
                set.insert(m.js());
            }
        }
        let mut t = 0;
        for _ in 0..m.u() {
            t += m.u() as usize;
            add_replacer_flags(&mut self.types[t], m.u() as u8);
        }
        assert!(m.at_end(), "typed externs: trailing resolution memos");
        self.bump_prototype_mutation_epoch();
        self.bump_property_mutation_epoch();
        self.resolver.resolution_queue.drain(..watch.queue);
        let resolved_types = types..self.types.len() as u32;
        let resolved_properties = properties_made..self.properties.len() as u32;
        self.extern_changes_after_resolution(resolved_types.clone(), resolved_properties.clone());
        self.extern_ids = Some(Box::new(ExternIds {
            types: externs,
            properties: watch.properties,
            resolved_types,
            resolved_properties,
            synthetic: watch.synthetic,
            inferred_properties: 0..0,
        }));
    }

    /// Resolves the watched types and compares what that changes with `data`.
    pub fn resolution_verify(
        &mut self,
        ast: &Ast,
        data: &[u8],
        slot: GlobalSlot<'_>,
    ) -> Result<(), String> {
        let externs = self.extern_watch.types as usize;
        let was_known: Vec<bool> = self.types[..externs]
            .iter()
            .map(|d| !object_data_opt(d).is_some_and(|o| o.unknown))
            .collect();
        let captured = self.capture_changes(ast, slot)?;
        let (changes, memos) = split(data);
        if captured.changes != changes {
            return Err("the changes differ".into());
        }
        let mut m = Reader::new(memos);
        let mut known = was_known;
        let mut t = 0;
        for _ in 0..m.u() {
            t += m.u() as usize;
            known[t] = true;
        }
        for (t, &known) in known.iter().enumerate() {
            if known == object_data_opt(&self.types[t]).is_some_and(|o| o.unknown) {
                return Err(format!("type {t} is unknown in one only"));
            }
        }
        for (set, added) in [
            &self.properties_of_supertypes_in_unions,
            &self.dropped_properties_of_unions,
        ]
        .into_iter()
        .zip(&captured.names)
        {
            let recorded: IndexSet<JsString> = (0..m.u()).map(|_| m.js()).collect();
            if !recorded.iter().all(|name| set.contains(name))
                || !added.iter().all(|name| recorded.contains(name))
            {
                return Err("the names of properties of unions differ".into());
            }
        }
        let mut t = 0;
        let mut replaced: IndexMap<u32, u8> = IndexMap::default();
        for _ in 0..m.u() {
            t += m.u() as u32;
            replaced.insert(t, m.u() as u8);
        }
        if captured
            .replaced
            .iter()
            .any(|(t, flags)| replaced.get(t) != Some(flags))
            || replaced
                .iter()
                .any(|(&t, &flags)| replacer_flags(&self.types[t as usize]) & flags != flags)
        {
            return Err("the used replacers differ".into());
        }
        Ok(())
    }

    /// The types and what resolution leaves of the registry, without memos of pure computations
    /// and the compiler's objects: tests compare the states the two ways leave.
    #[doc(hidden)]
    pub fn resolution_test_state(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (t, d) in self.types.iter().enumerate() {
            let fields = Fields::of(d);
            let mut w = Writer::without_memos();
            write_template_map(&mut w, &d.template_type_map);
            let written = write_type(&mut w, &mut BlindEnv, d);
            out.push(format!(
                "type {t} {fields:?} {:?} {:?}",
                written.err(),
                w.finish()
            ));
        }
        for (p, d) in self.properties.iter().enumerate() {
            out.push(format!(
                "property {p} {:?} {:?} {}",
                d.name, d.type_, d.inferred
            ));
        }
        for ((_, name), t) in &self.scoped_name_table {
            out.push(format!("name {name} {t:?}"));
        }
        for set in [
            &self.properties_of_supertypes_in_unions,
            &self.dropped_properties_of_unions,
        ] {
            let mut names: Vec<String> = set.iter().map(ToString::to_string).collect();
            names.sort();
            out.push(format!("names {names:?}"));
        }
        out
    }
}
