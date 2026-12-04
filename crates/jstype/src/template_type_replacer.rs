/*
 *
 * ***** BEGIN LICENSE BLOCK *****
 * Version: MPL 1.1/GPL 2.0
 *
 * The contents of this file are subject to the Mozilla Public License Version
 * 1.1 (the "License"); you may not use this file except in compliance with
 * the License. You may obtain a copy of the License at
 * http://www.mozilla.org/MPL/
 *
 * Software distributed under the License is distributed on an "AS IS" basis,
 * WITHOUT WARRANTY OF ANY KIND, either express or implied. See the License
 * for the specific language governing rights and limitations under the
 * License.
 *
 * The Original Code is Rhino code, released
 * May 6, 1999.
 *
 * The Initial Developer of the Original Code is
 * Netscape Communications Corporation.
 * Portions created by the Initial Developer are Copyright (C) 1997-1999
 * the Initial Developer. All Rights Reserved.
 *
 * Contributor(s):
 *   John Lenz
 *   Google Inc.
 *
 * Alternatively, the contents of this file may be used under the terms of
 * the GNU General Public License Version 2 or later (the "GPL"), in which
 * case the provisions of the GPL are applicable instead of those above. If
 * you wish to allow use of your version of this file only under the terms of
 * the GPL and not to allow others to use your version of this file under the
 * MPL, indicate your decision by deleting the provisions above and replacing
 * them with the notice and other provisions required by the GPL. If you do
 * not delete the provisions above, a recipient may use your version of this
 * file under either the MPL or the GPL.
 *
 * ***** END LICENSE BLOCK ***** */
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 89e9466:
//   src/com/google/javascript/rhino/jstype/TemplateTypeReplacer.java.

use crate::TypeId;
use crate::function_param_builder::FunctionParamBuilder;
use crate::function_type::FunctionType;
use crate::js_type::JSType;
use crate::js_type_native::JSTypeNative;
use crate::js_type_registry::JSTypeRegistry;
use crate::object_type::ObjectType;
use crate::proxy_object_type::ProxyObjectType;
use crate::record_type_builder::RecordTypeBuilder;
use crate::template_type_map::TemplateTypeMap;
use crate::templatized_type::TemplatizedType;
use crate::visitor::Visitor;
use closure_rhino::fast_hash::{IndexMap, IndexSet};
use closure_rhino::{check_state, node::Ast};
use std::sync::Arc;

/// Rust-only (performance divergence): stack-inlined cycle-detection set for `seen_types`,
/// replacing `Option<IndexSet<TypeId>>`. Active replacement recursion depth is almost always
/// `<= 8`, so this avoids heap-allocating an `IndexSet` per replacer while preserving the
/// `initialized` bit for exact `snapshot.rs` wire compatibility.
#[derive(Clone, Debug)]
pub(crate) struct SeenTypeCycleSet {
    initialized: bool,
    inline_len: u8,
    inline: [TypeId; 8],
    overflow: Option<IndexSet<TypeId>>,
}

impl SeenTypeCycleSet {
    #[inline]
    pub(crate) const fn new() -> Self {
        Self {
            initialized: false,
            inline_len: 0,
            inline: [TypeId(0); 8],
            overflow: None,
        }
    }

    #[inline]
    pub(crate) fn is_initialized(&self) -> bool {
        self.initialized
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        usize::from(self.inline_len) + self.overflow.as_ref().map_or(0, IndexSet::len)
    }

    #[inline]
    pub(crate) fn iter(&self) -> impl Iterator<Item = TypeId> + '_ {
        self.inline[..usize::from(self.inline_len)]
            .iter()
            .copied()
            .chain(self.overflow.iter().flat_map(|s| s.iter().copied()))
    }

    pub(crate) fn from_snapshot(
        initialized: bool,
        items: impl IntoIterator<Item = TypeId>,
    ) -> Self {
        let mut set = Self::new();
        set.initialized = initialized;
        for t in items {
            set.insert(t);
        }
        set
    }

    #[inline]
    fn init(&mut self) {
        self.initialized = true;
    }

    #[inline]
    fn contains(&self, t: TypeId) -> bool {
        self.inline[..usize::from(self.inline_len)].contains(&t)
            || self.overflow.as_ref().is_some_and(|s| s.contains(&t))
    }

    #[inline]
    fn insert(&mut self, t: TypeId) -> bool {
        self.initialized = true;
        if self.contains(t) {
            return false;
        }
        let len = usize::from(self.inline_len);
        if len < self.inline.len() {
            self.inline[len] = t;
            self.inline_len += 1;
        } else {
            self.overflow
                .get_or_insert_with(IndexSet::default)
                .insert(t);
        }
        true
    }

    #[inline]
    fn remove(&mut self, t: TypeId) {
        // Check overflow first because recursion pops in LIFO order.
        if let Some(overflow) = &mut self.overflow
            && overflow.swap_remove(&t)
        {
            return;
        }
        let len = usize::from(self.inline_len);
        for i in (0..len).rev() {
            if self.inline[i] == t {
                let last = len - 1;
                self.inline[i] = self.inline[last];
                self.inline_len -= 1;
                return;
            }
        }
    }
}

/// Rust-only (performance divergence): RAII guard replacing `std::panic::catch_unwind` in
/// `TemplateTypeReplacer::guard_against_cycles` so `seen_types.remove` runs on normal exit
/// and unwind with zero catch-unwind overhead.
struct CycleGuard<'a> {
    replacer: &'a mut TemplateTypeReplacer,
    type_: TypeId,
}

impl Drop for CycleGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.replacer.seen_types.remove(self.type_);
    }
}

#[derive(Clone, Debug)]
pub struct TemplateTypeReplacer {
    pub(crate) bindings: Arc<TemplateTypeMap>,
    pub(crate) visit_properties: bool,
    pub(crate) use_unknown_for_missing_keys: bool,
    pub(crate) use_unknown_for_missing_values: bool,
    pub(crate) has_made_replacement: bool,
    pub(crate) key_type: Option<TypeId>,
    pub(crate) own_sub_map_boundary: i32,
    // Java identity sets/maps are lookup-only; insertion order cannot affect replacement output.
    pub(crate) seen_types: SeenTypeCycleSet,
    pub(crate) visited_object_types: Option<IndexMap<TypeId, TypeId>>,
}

impl TemplateTypeReplacer {
    // port: TemplateTypeReplacer#forInference
    pub fn for_inference(
        reg: &mut JSTypeRegistry,
        ast: &Ast,
        bindings: &IndexMap<TypeId, Option<TypeId>>,
    ) -> Self {
        let keys = bindings.keys().copied().collect::<Vec<_>>();
        let values = bindings
            .values()
            .map(|value| value.unwrap_or_else(|| reg.get_native_type(JSTypeNative::UNKNOWN_TYPE)))
            .collect::<Vec<_>>();
        let empty = reg.get_empty_template_type_map();
        let map = empty.copy_with_extension(reg, ast, &keys, &values);
        Self::new(map, true, true, true)
    }
    // port: TemplateTypeReplacer#forTotalReplacement
    pub fn for_total_replacement(bindings: Arc<TemplateTypeMap>) -> Self {
        Self::new(bindings, false, false, true)
    }
    // port: TemplateTypeReplacer#forPartialReplacement
    pub fn for_partial_replacement(bindings: Arc<TemplateTypeMap>) -> Self {
        Self::new(bindings, false, false, false)
    }
    // port: TemplateTypeReplacer#TemplateTypeReplacer
    fn new(
        bindings: Arc<TemplateTypeMap>,
        visit_properties: bool,
        use_unknown_for_missing_keys: bool,
        use_unknown_for_missing_values: bool,
    ) -> Self {
        Self {
            bindings,
            visit_properties,
            use_unknown_for_missing_keys,
            use_unknown_for_missing_values,
            has_made_replacement: false,
            key_type: None,
            own_sub_map_boundary: -1,
            seen_types: SeenTypeCycleSet::new(),
            visited_object_types: None,
        }
    }
    // port: TemplateTypeReplacer#hasMadeReplacement
    pub fn has_made_replacement(&self) -> bool {
        self.has_made_replacement
    }
    // port: TemplateTypeReplacer#initSeenTypes
    fn init_seen_types(&mut self) {
        self.seen_types.init();
    }
    // port: TemplateTypeReplacer#caseFunctionTypeUnguarded
    fn case_function_type_unguarded(
        &mut self,
        reg: &mut JSTypeRegistry,
        ast: &Ast,
        type_: TypeId,
    ) -> TypeId {
        if self.is_native_function_type(reg, type_) {
            return type_;
        }
        if !type_.is_ordinary_function(reg) && !type_.is_constructor(reg) {
            return type_;
        }
        let mut changed = false;
        let before_this = type_.get_type_of_this(reg).expect("");
        let visited_this = before_this.visit(reg, ast, self);
        let after_this = self.coerse_to_this_type(reg, Some(visited_this));
        if before_this != after_this {
            changed = true;
        }
        let before_return = type_.get_return_type(reg);
        let after_return = before_return.visit(reg, ast, self);
        if before_return != after_return {
            changed = true;
        }
        let parameters = type_.get_parameters(reg);
        // Rust-only (performance divergence): copy-on-change `FunctionParamBuilder` so functions
        // whose parameter types contain no replaced templates avoid allocating a new param list.
        let mut param_builder: Option<FunctionParamBuilder> = None;
        for (i, parameter) in parameters.iter().enumerate() {
            let before_param_type = parameter.get_jstype();
            let after_param_type = before_param_type.visit(reg, ast, self);
            if before_param_type != after_param_type {
                changed = true;
                let builder = param_builder.get_or_insert_with(|| {
                    let mut b = FunctionParamBuilder::with_capacity(parameters.len());
                    for &prev in &parameters[..i] {
                        b.new_parameter_from(prev);
                    }
                    b
                });
                if parameter.is_optional() {
                    builder.add_optional_params(reg, ast, &[after_param_type]);
                } else if parameter.is_variadic() {
                    builder.add_var_args(after_param_type);
                } else {
                    builder.add_required_params(&[after_param_type]);
                }
            } else if let Some(builder) = &mut param_builder {
                builder.new_parameter_from(*parameter);
            }
        }
        if changed {
            let parameters = match param_builder {
                Some(builder) => builder.build(),
                None => parameters,
            };
            return type_
                .to_builder(reg)
                .with_parameters(parameters)
                .with_return_type(after_return)
                .with_type_of_this(after_this)
                .with_is_abstract(false)
                .build(reg, ast);
        }
        type_
    }
    // port: TemplateTypeReplacer#coerseToThisType
    fn coerse_to_this_type(&self, reg: &JSTypeRegistry, type_: Option<TypeId>) -> TypeId {
        type_.unwrap_or_else(|| reg.get_native_type(JSTypeNative::UNKNOWN_TYPE))
    }
    // port: TemplateTypeReplacer#caseObjectTypeUnguarded
    fn case_object_type_unguarded(
        &mut self,
        reg: &mut JSTypeRegistry,
        ast: &Ast,
        obj_type: TypeId,
    ) -> TypeId {
        if obj_type.is_nominal_type(reg)
            || matches!(
                &reg.data(obj_type).kind,
                crate::js_type::JSTypeKind::ProxyObject(_)
                    | crate::js_type::JSTypeKind::Named(_)
                    | crate::js_type::JSTypeKind::Template(_)
                    | crate::js_type::JSTypeKind::Templatized(_)
            )
            || !obj_type.is_record_type(reg)
        {
            return obj_type;
        }
        if let Some(cached) = self.get_visited_object_type_or_null(obj_type) {
            return cached;
        }
        // Rust-only (performance divergence): walk own property names into a plain `Vec` (exact
        // TreeMap order without `IndexSet` hashing) and defer `RecordTypeBuilder` allocation until
        // a property type actually changes.
        let mut own_props = Vec::new();
        crate::object_type::for_each_own_property_name(obj_type, reg, |name| {
            own_props.push(name.clone());
        });
        let mut builder: Option<RecordTypeBuilder> = None;
        let mut unchanged_types: Vec<TypeId> = Vec::new();
        for (i, prop) in own_props.iter().enumerate() {
            let before_type = obj_type.get_property_type(reg, ast, prop);
            let after_type = before_type.visit(reg, ast, self);
            if before_type != after_type {
                let b = builder.get_or_insert_with(|| {
                    let mut b = RecordTypeBuilder::new();
                    for (prev_prop, &prev_type) in own_props[..i].iter().zip(&unchanged_types) {
                        let prev_node = obj_type.get_property_node(reg, ast, prev_prop);
                        b.add_property(prev_prop.clone(), prev_type, prev_node);
                    }
                    b
                });
                let property_node = obj_type.get_property_node(reg, ast, prop);
                b.add_property(prop.clone(), after_type, property_node);
            } else if let Some(b) = &mut builder {
                let property_node = obj_type.get_property_node(reg, ast, prop);
                b.add_property(prop.clone(), after_type, property_node);
            } else {
                unchanged_types.push(before_type);
            }
        }
        let result = match builder {
            Some(builder) => builder.build(reg, ast),
            None => obj_type,
        };
        self.visited_object_types
            .as_mut()
            .unwrap()
            .insert(obj_type, result);
        result
    }
    // port: TemplateTypeReplacer#caseTemplatizedTypeUnguarded
    fn case_templatized_type_unguarded(
        &mut self,
        reg: &mut JSTypeRegistry,
        ast: &Ast,
        mut type_: TypeId,
    ) -> TypeId {
        let mut changed = false;
        let before_base_type = type_.get_referenced_type(reg);
        let after_base_type = before_base_type
            .visit(reg, ast, self)
            .to_maybe_object_type(reg)
            .expect("ClassCastException");
        if before_base_type != after_base_type {
            changed = true;
        }
        // Rust-only (performance divergence): copy up to 4 template arguments onto the stack to
        // avoid two `Vec<TypeId>` allocations on `Array<T>`, `Map<K, V>`, `Promise<T>`, etc.
        let mut inline_args = [TypeId(0); 4];
        let mut inline_len = None;
        let mut heap_args = Vec::new();
        if let crate::js_type::JSTypeKind::Templatized(data) = &reg.data(type_).kind {
            if data.template_types.len() <= inline_args.len() {
                let len = data.template_types.len();
                inline_args[..len].copy_from_slice(&data.template_types);
                inline_len = Some(len);
            } else {
                heap_args = data.template_types.clone();
            }
        } else {
            heap_args = type_.get_template_types(reg).unwrap();
        }
        let args: &mut [TypeId] = match inline_len {
            Some(len) => &mut inline_args[..len],
            None => &mut heap_args,
        };
        for slot in args.iter_mut() {
            let before_template_type = *slot;
            let after_template_type = before_template_type.visit(reg, ast, self);
            if before_template_type != after_template_type {
                changed = true;
                *slot = after_template_type;
            }
        }
        if changed {
            type_ = reg.create_templatized_type(ast, after_base_type, args);
        }
        type_
    }
    // port: TemplateTypeReplacer#caseUnionTypeUnguarded
    fn case_union_type_unguarded(
        &mut self,
        reg: &mut JSTypeRegistry,
        ast: &Ast,
        type_: TypeId,
    ) -> TypeId {
        // Rust-only (performance divergence): use inline alternates snapshot + copy-on-change
        // buffer to avoid `Arc::clone` and unconditional `Vec` allocation on every union visit.
        match crate::union_type::get_alternates_inline(type_, reg, ast) {
            crate::union_type::UnionAlternates::Inline(mut buf, len) => {
                let len = usize::from(len);
                let mut changed = false;
                for slot in &mut buf[..len] {
                    let alternative = *slot;
                    let replacement = alternative.visit(reg, ast, self);
                    if replacement != alternative {
                        changed = true;
                        *slot = replacement;
                    }
                }
                if changed {
                    reg.create_union_type(ast, &buf[..len])
                } else {
                    type_
                }
            }
            crate::union_type::UnionAlternates::Heap(alts) => {
                let mut changed_results: Option<Vec<TypeId>> = None;
                for (i, &alternative) in alts.iter().enumerate() {
                    let replacement = alternative.visit(reg, ast, self);
                    if let Some(results) = &mut changed_results {
                        results.push(replacement);
                    } else if replacement != alternative {
                        let mut results = Vec::with_capacity(alts.len());
                        results.extend_from_slice(&alts[..i]);
                        results.push(replacement);
                        changed_results = Some(results);
                    }
                }
                if let Some(results) = changed_results {
                    reg.create_union_type(ast, &results)
                } else {
                    type_
                }
            }
        }
    }
    // port: TemplateTypeReplacer#getNativeType
    fn get_native_type(&self, reg: &JSTypeRegistry, native_type: JSTypeNative) -> TypeId {
        reg.get_native_type(native_type)
    }
    // port: TemplateTypeReplacer#isNativeFunctionType
    fn is_native_function_type(&self, reg: &JSTypeRegistry, type_: TypeId) -> bool {
        type_.is_native_object_type(reg)
    }
    // port: TemplateTypeReplacer#caseProxyObjectTypeUnguarded
    fn case_proxy_object_type_unguarded(
        &mut self,
        reg: &mut JSTypeRegistry,
        ast: &Ast,
        type_: TypeId,
    ) -> TypeId {
        let before_type = type_.get_referenced_type_internal(reg);
        let replacement = before_type.visit(reg, ast, self);
        if replacement != before_type {
            replacement
        } else {
            type_
        }
    }
    // port: TemplateTypeReplacer#setKeyType
    pub(crate) fn set_key_type(&mut self, key_type: TypeId, own_sub_map_boundary: i32) {
        self.key_type = Some(key_type);
        self.own_sub_map_boundary = own_sub_map_boundary;
    }
    // port: TemplateTypeReplacer#guardAgainstCycles
    fn guard_against_cycles(
        &mut self,
        reg: &mut JSTypeRegistry,
        ast: &Ast,
        type_: TypeId,
        mapper: fn(&mut Self, &mut JSTypeRegistry, &Ast, TypeId) -> TypeId,
    ) -> TypeId {
        self.init_seen_types();
        if !self.seen_types.insert(type_) {
            return type_;
        }
        let guard = CycleGuard {
            replacer: self,
            type_,
        };
        mapper(guard.replacer, reg, ast, type_)
    }
    // port: TemplateTypeReplacer#getVisitedObjectTypeOrNull
    fn get_visited_object_type_or_null(&mut self, type_: TypeId) -> Option<TypeId> {
        match &mut self.visited_object_types {
            Some(visited) => visited.get(&type_).copied(),
            None => {
                self.visited_object_types = Some(IndexMap::<_, _>::default());
                None
            }
        }
    }
}

impl Visitor<TypeId> for TemplateTypeReplacer {
    // port: TemplateTypeReplacer#caseNoType
    fn case_no_type(&mut self, _reg: &mut JSTypeRegistry, _ast: &Ast, type_: TypeId) -> TypeId {
        type_
    }
    // port: TemplateTypeReplacer#caseEnumElementType
    fn case_enum_element_type(
        &mut self,
        _reg: &mut JSTypeRegistry,
        _ast: &Ast,
        type_: TypeId,
    ) -> TypeId {
        type_
    }
    // port: TemplateTypeReplacer#caseAllType
    fn case_all_type(&mut self, reg: &mut JSTypeRegistry, _ast: &Ast) -> TypeId {
        self.get_native_type(reg, JSTypeNative::ALL_TYPE)
    }
    // port: TemplateTypeReplacer#caseBooleanType
    fn case_boolean_type(&mut self, reg: &mut JSTypeRegistry, _ast: &Ast) -> TypeId {
        self.get_native_type(reg, JSTypeNative::BOOLEAN_TYPE)
    }
    // port: TemplateTypeReplacer#caseNoObjectType
    fn case_no_object_type(&mut self, reg: &mut JSTypeRegistry, _ast: &Ast) -> TypeId {
        self.get_native_type(reg, JSTypeNative::NO_OBJECT_TYPE)
    }
    // port: TemplateTypeReplacer#caseFunctionType
    fn case_function_type(&mut self, reg: &mut JSTypeRegistry, ast: &Ast, type_: TypeId) -> TypeId {
        self.guard_against_cycles(reg, ast, type_, Self::case_function_type_unguarded)
    }
    // port: TemplateTypeReplacer#caseObjectType
    fn case_object_type(&mut self, reg: &mut JSTypeRegistry, ast: &Ast, type_: TypeId) -> TypeId {
        if !self.visit_properties {
            return type_;
        }
        self.guard_against_cycles(reg, ast, type_, Self::case_object_type_unguarded)
    }
    // port: TemplateTypeReplacer#caseTemplatizedType
    fn case_templatized_type(
        &mut self,
        reg: &mut JSTypeRegistry,
        ast: &Ast,
        type_: TypeId,
    ) -> TypeId {
        self.guard_against_cycles(reg, ast, type_, Self::case_templatized_type_unguarded)
    }
    // port: TemplateTypeReplacer#caseUnknownType
    fn case_unknown_type(&mut self, reg: &mut JSTypeRegistry, _ast: &Ast) -> TypeId {
        self.get_native_type(reg, JSTypeNative::UNKNOWN_TYPE)
    }
    // port: TemplateTypeReplacer#caseNullType
    fn case_null_type(&mut self, reg: &mut JSTypeRegistry, _ast: &Ast) -> TypeId {
        self.get_native_type(reg, JSTypeNative::NULL_TYPE)
    }
    // port: TemplateTypeReplacer#caseNumberType
    fn case_number_type(&mut self, reg: &mut JSTypeRegistry, _ast: &Ast) -> TypeId {
        self.get_native_type(reg, JSTypeNative::NUMBER_TYPE)
    }
    // port: TemplateTypeReplacer#caseBigIntType
    fn case_big_int_type(&mut self, reg: &mut JSTypeRegistry, _ast: &Ast) -> TypeId {
        self.get_native_type(reg, JSTypeNative::BIGINT_TYPE)
    }
    // port: TemplateTypeReplacer#caseStringType
    fn case_string_type(&mut self, reg: &mut JSTypeRegistry, _ast: &Ast) -> TypeId {
        self.get_native_type(reg, JSTypeNative::STRING_TYPE)
    }
    // port: TemplateTypeReplacer#caseSymbolType
    fn case_symbol_type(&mut self, _reg: &mut JSTypeRegistry, _ast: &Ast, type_: TypeId) -> TypeId {
        type_
    }
    // port: TemplateTypeReplacer#caseVoidType
    fn case_void_type(&mut self, reg: &mut JSTypeRegistry, _ast: &Ast) -> TypeId {
        self.get_native_type(reg, JSTypeNative::VOID_TYPE)
    }
    // port: TemplateTypeReplacer#caseUnionType
    fn case_union_type(&mut self, reg: &mut JSTypeRegistry, ast: &Ast, type_: TypeId) -> TypeId {
        self.guard_against_cycles(reg, ast, type_, Self::case_union_type_unguarded)
    }
    // port: TemplateTypeReplacer#caseTemplateType
    fn case_template_type(&mut self, reg: &mut JSTypeRegistry, ast: &Ast, type_: TypeId) -> TypeId {
        self.has_made_replacement = true;
        if Some(type_) != self.key_type
            && !self
                .bindings
                .has_template_key_from(type_, self.own_sub_map_boundary)
        {
            return if self.use_unknown_for_missing_keys {
                self.get_native_type(reg, JSTypeNative::UNKNOWN_TYPE)
            } else {
                type_
            };
        }
        self.init_seen_types();
        if self.seen_types.contains(type_) {
            return type_;
        }
        if !self.bindings.has_template_type(type_) {
            return if self.use_unknown_for_missing_values {
                self.get_native_type(reg, JSTypeNative::UNKNOWN_TYPE)
            } else {
                type_
            };
        }
        let replacement = self
            .bindings
            .get_unresolved_original_template_type(reg, type_);
        if Some(replacement) == self.key_type || self.seen_types.contains(replacement) {
            return type_;
        }
        self.seen_types.insert(type_);
        let visited_replacement = {
            let guard = CycleGuard {
                replacer: self,
                type_,
            };
            replacement.visit(reg, ast, guard.replacer)
        };
        check_state!(
            Some(visited_replacement) != self.key_type,
            "Trying to replace key %s with the same value",
            self.key_type
                .map(|key| key.to_string(reg, ast))
                .unwrap_or_else(|| "null".into())
        );
        visited_replacement
    }
    // port: TemplateTypeReplacer#caseNamedType
    fn case_named_type(&mut self, _reg: &mut JSTypeRegistry, _ast: &Ast, type_: TypeId) -> TypeId {
        type_
    }
    // port: TemplateTypeReplacer#caseProxyObjectType
    fn case_proxy_object_type(
        &mut self,
        reg: &mut JSTypeRegistry,
        ast: &Ast,
        type_: TypeId,
    ) -> TypeId {
        self.guard_against_cycles(reg, ast, type_, Self::case_proxy_object_type_unguarded)
    }
}
