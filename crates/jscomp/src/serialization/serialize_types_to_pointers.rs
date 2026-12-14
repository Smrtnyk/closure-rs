/*
 * Copyright 2020 The Closure Compiler Authors.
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
/*
 * Copyright (C) 2008 Google Inc.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 * http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit ab8910a:
//   src/com/google/javascript/jscomp/serialization/SerializeTypesToPointers.java.
// Ported from Gson 2.9.1 (https://github.com/google/gson): com/google/gson/Gson.java.

//! Port of serialization/SerializeTypesToPointers.java.
use super::js_type_reconserializer::JSTypeReconserializer;
use super::serialization_options::SerializationOptions;
use super::string_pool::StringPoolBuilder;
use super::type_pointers::{OFFSET_TO_AXIOMATIC_COLOR, TypePointers};
use super::types_proto::{TypePool, TypeProtoKindCase};
use crate::abstract_compiler::AbstractCompiler;
use crate::diagnostic::log_file::StreamedJsonProducer;
use crate::invalidating_types;
use crate::node_util::NodeUtil;
use crate::type_mismatch::TypeMismatch;
use closure_jstype::prelude::*;
use closure_rhino::check_state;
use closure_rhino::fast_hash::{IndexMap, IndexSet, LookupSet};
use closure_rhino::js_string::JsString;
use closure_rhino::jscomp_colors::color::Color;
use closure_rhino::jscomp_colors::color_id::ColorId;
use closure_rhino::node::{Ast, NodeId};
use closure_rhino::token::Token;
use closure_sourcemap::gson::stream::json_writer::JsonWriter;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

/// port: SerializeTypesToPointers
///
/// Grab an integer TypePool pointer for each JSType on the AST and log information about the
/// pointers.
pub struct SerializeTypesToPointers {
    jstype_reconserializer: JSTypeReconserializer,
    properties_referenced_in_ast: Rc<RefCell<LookupSet<JsString>>>,
    type_pointers_by_jstype: IndexMap<TypeId, i32>,
    type_pool: Option<TypePool>,
}

impl SerializeTypesToPointers {
    // port: SerializeTypesToPointers#<init>
    fn new(
        jstype_reconserializer: JSTypeReconserializer,
        properties_referenced_in_ast: Rc<RefCell<LookupSet<JsString>>>,
    ) -> Self {
        Self {
            jstype_reconserializer,
            properties_referenced_in_ast,
            type_pointers_by_jstype: IndexMap::<_, _>::default(),
            type_pool: None,
        }
    }

    // port: SerializeTypesToPointers#create
    pub fn create(
        compiler: &mut AbstractCompiler,
        string_pool_builder: &Rc<RefCell<StringPoolBuilder>>,
        serialization_options: SerializationOptions,
    ) -> Self {
        let mismatches: Vec<TypeMismatch> = compiler.get_type_mismatches().to_vec();
        let (registry, ast) = compiler.get_type_registry_and_ast();
        let invalidating_types = invalidating_types::Builder::new(registry)
            .add_all_type_mismatches(registry, ast, &mismatches)
            .build(registry, ast);

        // The AST walk records which properties matter; `generate_type_pool` interns only those
        // that appear on serialized object types.
        let properties_referenced_in_ast = Rc::new(RefCell::new(LookupSet::default()));
        let js_type_reconserializer = JSTypeReconserializer::with_ast_properties(
            registry,
            invalidating_types,
            Rc::clone(&properties_referenced_in_ast),
            Rc::clone(string_pool_builder),
            serialization_options,
        );
        Self::new(js_type_reconserializer, properties_referenced_in_ast)
    }

    /// Rust-only (performance divergence): direct single-shard in-memory `JSType -> Color`
    /// lowering for `ConvertTypesToColors` when debug logging is disabled, skipping `TypePool`,
    /// `StringPoolBuilder`, and `type_pointers_by_jstype` `IndexMap`.
    pub(super) fn gather_and_lower_direct(
        compiler: &mut AbstractCompiler,
        root: NodeId,
        serialization_options: SerializationOptions,
        color_pool_builder: &mut super::color_pool::Builder,
    ) -> (Arc<super::color_pool::ColorPool>, Vec<Option<Color>>) {
        let mismatches: Vec<TypeMismatch> = compiler.get_type_mismatches().to_vec();
        let (registry, ast) = compiler.get_type_registry_and_ast();
        let invalidating_types = invalidating_types::Builder::new(registry)
            .add_all_type_mismatches(registry, ast, &mismatches)
            .build(registry, ast);
        let mut reconserializer =
            JSTypeReconserializer::for_direct(registry, invalidating_types, serialization_options);

        let mut properties = LookupSet::with_capacity(8192);
        let mut seen_pointers: Vec<i32> = Vec::with_capacity(16_384);
        let mut search = DirectTypeSearchCallback {
            jstype_reconserializer: &mut reconserializer,
            seen_pointers: &mut seen_pointers,
            properties: Some(&mut properties),
            last_prop: None,
        };
        search.traverse(compiler, root);

        let (registry, ast) = compiler.get_type_registry_and_ast();
        for mismatch in &mismatches {
            reconserializer.serialize_type(registry, ast, mismatch.found());
            reconserializer.serialize_type(registry, ast, mismatch.required());
        }

        let (color_pool, direct_colors) =
            reconserializer.into_color_pool_direct(registry, ast, &properties, color_pool_builder);
        let mut colors_by_type_id = vec![None; seen_pointers.len()];
        for (idx, &pointer) in seen_pointers.iter().enumerate() {
            if pointer >= 0 {
                colors_by_type_id[idx] = direct_colors[pointer as usize].clone();
            }
        }
        (color_pool, colors_by_type_id)
    }

    /// Rust-only (verification): runs `gather_and_lower_direct` and also returns the reference
    /// protobuf `(TypePool, Vec<ColorId>, Vec<JsString>, Vec<i32>)` gathered from the same single
    /// pass for `CLOSURE_RS_DIRECT_COLOR_POOL=verify`.
    #[allow(clippy::type_complexity)]
    pub(super) fn gather_and_lower_direct_with_verify(
        compiler: &mut AbstractCompiler,
        root: NodeId,
        serialization_options: SerializationOptions,
        color_pool_builder: &mut super::color_pool::Builder,
    ) -> (
        Arc<super::color_pool::ColorPool>,
        Vec<Option<Color>>,
        (TypePool, Vec<ColorId>, Vec<JsString>, Vec<i32>),
    ) {
        let mismatches: Vec<TypeMismatch> = compiler.get_type_mismatches().to_vec();
        let (registry, ast) = compiler.get_type_registry_and_ast();
        let invalidating_types = invalidating_types::Builder::new(registry)
            .add_all_type_mismatches(registry, ast, &mismatches)
            .build(registry, ast);
        let mut reconserializer =
            JSTypeReconserializer::for_direct(registry, invalidating_types, serialization_options);

        let mut properties = LookupSet::with_capacity(8192);
        let mut seen_pointers: Vec<i32> = Vec::with_capacity(16_384);
        let mut search = DirectTypeSearchCallback {
            jstype_reconserializer: &mut reconserializer,
            seen_pointers: &mut seen_pointers,
            properties: Some(&mut properties),
            last_prop: None,
        };
        search.traverse(compiler, root);

        let (registry, ast) = compiler.get_type_registry_and_ast();
        for mismatch in &mismatches {
            reconserializer.serialize_type(registry, ast, mismatch.found());
            reconserializer.serialize_type(registry, ast, mismatch.required());
        }

        let (color_pool, direct_colors, (type_pool, color_ids, strings)) = reconserializer
            .into_color_pool_direct_with_reference(registry, ast, &properties, color_pool_builder);
        let mut colors_by_type_id = vec![None; seen_pointers.len()];
        for (idx, &pointer) in seen_pointers.iter().enumerate() {
            if pointer >= 0 {
                colors_by_type_id[idx] = direct_colors[pointer as usize].clone();
            }
        }
        (
            color_pool,
            colors_by_type_id,
            (type_pool, color_ids, strings, seen_pointers),
        )
    }

    // port: SerializeTypesToPointers#gatherTypesOnAst
    pub fn gather_types_on_ast(&mut self, compiler: &mut AbstractCompiler, root: NodeId) {
        check_state!(self.type_pool.is_none(), "Cannot call process() twice");
        // Property filtering begins in generate_type_pool, after every type has been
        // discovered. Collect both inputs in postorder while preserving the first visit to
        // each type. Closure-unaware shadows contribute types only.
        // Rust-only (performance divergence): direct post-order walk with a dense `seen_types`
        // table indexed by `TypeId.0`, avoiding `NodeTraversal` and per-node hash lookups.
        let mut properties = LookupSet::default();
        let mut seen_types = Vec::new();
        let mut search = TypeSearchCallback {
            jstype_reconserializer: &mut self.jstype_reconserializer,
            type_pointers_by_jstype: &mut self.type_pointers_by_jstype,
            seen_types: &mut seen_types,
            properties: Some(&mut properties),
        };
        search.traverse(compiler, root);
        *self.properties_referenced_in_ast.borrow_mut() = properties;

        // these types are only used when debug logging is enabled, but we always serialize them as
        // not to have a different TypePool with and without debug logging.
        let mismatches: Vec<TypeMismatch> = compiler.get_type_mismatches().to_vec();
        let (registry, ast) = compiler.get_type_registry_and_ast();
        for mismatch in &mismatches {
            self.jstype_reconserializer
                .serialize_type(registry, ast, mismatch.found());
            self.jstype_reconserializer
                .serialize_type(registry, ast, mismatch.required());
        }

        let type_pool = self
            .jstype_reconserializer
            .generate_type_pool(registry, ast);
        self.type_pool = Some(type_pool);

        self.log_serialization_debug_info(compiler);
    }

    // port: SerializeTypesToPointers#getTypePointersByJstype
    pub fn get_type_pointers_by_jstype(&self) -> &IndexMap<TypeId, i32> {
        &self.type_pointers_by_jstype
    }

    /// Transfer the completed shard to the color conversion pass.
    pub(super) fn into_optimization_shard(self) -> (TypePool, Vec<ColorId>, IndexMap<TypeId, i32>) {
        (
            self.type_pool.expect("types already gathered"),
            self.jstype_reconserializer.into_shard_color_ids(),
            self.type_pointers_by_jstype,
        )
    }

    // port: SerializeTypesToPointers#getTypePool
    pub fn get_type_pool(&self) -> Option<&TypePool> {
        self.type_pool.as_ref()
    }

    // port: SerializeTypesToPointers#logSerializationDebugInfo
    fn log_serialization_debug_info(&mut self, compiler: &mut AbstractCompiler) {
        // Log information about how the JSTypes correspond to the colors. This may be useful later
        // on in optimizations.
        {
            let mut log = compiler.create_or_reopen_log(
                "com.google.javascript.jscomp.serialization.SerializeTypesToPointers",
                "object_uuids.log",
                &[],
            );
            if log.is_logging() {
                let all_serialized_types = self
                    .jstype_reconserializer
                    .get_color_id_to_jstype_map_for_debugging();
                // Stream json writing here rather than building up the entire json representation
                // at once because the latter used to cause OOMs.
                let (registry, ast) = compiler.get_type_registry_and_ast();
                let mut type_strings: IndexMap<String, Vec<String>> = IndexMap::<_, _>::default();
                for (color_id, jstypes) in &all_serialized_types {
                    type_strings.insert(
                        color_id.clone(),
                        jstypes.iter().map(|t| t.to_string(registry, ast)).collect(),
                    );
                }
                log.log_json(&StreamObjectUuidsJson::new(type_strings));
            }
            log.close();
        }

        // Log type mismatches, which contribute to the definition of an "invalidating" type
        {
            let mut log = compiler.create_or_reopen_log(
                "com.google.javascript.jscomp.serialization.SerializeTypesToPointers",
                "mismatches.log",
                &[],
            );
            if log.is_logging() {
                let mismatches: Vec<TypeMismatch> = compiler.get_type_mismatches().to_vec();
                let (registry, ast) = compiler.get_type_registry_and_ast();
                let json = gson_to_json(&Self::log_type_mismatches(
                    &mismatches,
                    &mut self.jstype_reconserializer,
                    registry,
                    ast,
                    self.type_pool.as_ref().unwrap(),
                ));
                log.log(&mut || json.clone());
            }
            log.close();
        }
    }

    /// Serializes a type not necessarily attached to an AST node.
    ///
    /// Not part of the main API for this callback. For use when serializing additional types for
    /// debug logging.
    // port: SerializeTypesToPointers#logTypeMismatches
    fn log_type_mismatches(
        type_mismatches: &[TypeMismatch],
        serializer: &mut JSTypeReconserializer,
        registry: &mut JSTypeRegistry,
        ast: &Ast,
        type_pool: &TypePool,
    ) -> Vec<TypeMismatchJson> {
        let mut sorted: Vec<TypeMismatchJson> = type_mismatches
            .iter()
            .map(|mismatch| {
                TypeMismatchJson::create(mismatch, serializer, registry, ast, type_pool)
            })
            .collect();
        // ImmutableSortedSet orders by compare_to and keeps the first of comparator-equal elements.
        sorted.sort_by(|a, b| a.compare_to(b));
        sorted.dedup_by(|a, b| b.compare_to(a) == std::cmp::Ordering::Equal);
        sorted
    }
}

/// `new Gson().toJson(ImmutableSortedSet<TypeMismatchJson>)`: an array of objects with the
/// declared fields in order.
// port: com.google.gson.Gson#toJson(Object)
fn gson_to_json(mismatches: &[TypeMismatchJson]) -> String {
    let mut writer = JsonWriter::new(Vec::new());
    writer.set_html_safe(true);
    writer.set_serialize_nulls(false);
    // Gson#toJson(Object,Type,JsonWriter) writes leniently.
    writer.set_lenient(true);
    writer.begin_array();
    for mismatch in mismatches {
        writer.begin_object();
        writer.name("location");
        writer.value(Some(JsString::from(mismatch.location.as_str())));
        writer.name("foundColorId");
        writer.value(Some(JsString::from(mismatch.found_color_id.as_str())));
        writer.name("requiredColorId");
        writer.value(Some(JsString::from(mismatch.required_color_id.as_str())));
        writer.end_object();
    }
    writer.end_array();
    writer.into_string().to_string_lossy()
}

// port: SerializeTypesToPointers.PropertySearchCallback#visit
fn collect_property(properties: &mut LookupSet<JsString>, ast: &Ast, n: NodeId) {
    match n.get_token(ast) {
        // "name" from (someObject.name)
        // "name" from (someObject?.name)
        Token::GETPROP | Token::OPTCHAIN_GETPROP => {
            let s = n.get_string_ref(ast);
            if !properties.contains(s) {
                properties.insert(s.clone());
            }
        }
        // "name" from obj = {name: 0}
        // "name" from class C { name() {} }
        // "name" from class C { name = 0; }
        // "name" from class C { get name() {} }
        // "name" from class C { set name(n) {} }
        Token::STRING_KEY
        | Token::MEMBER_FUNCTION_DEF
        | Token::MEMBER_FIELD_DEF
        | Token::GETTER_DEF
        | Token::SETTER_DEF
            if !n.is_quoted_string_key(ast) =>
        {
            let s = n.get_string_ref(ast);
            if !properties.contains(s) {
                properties.insert(s.clone());
            }
        }
        _ => {}
    }
}

/// Rust-only (performance divergence): direct AST type gatherer that records `TypeId -> pointer`
/// in a dense `Vec<i32>` without building `type_pointers_by_jstype: IndexMap<TypeId, i32>`.
struct DirectTypeSearchCallback<'a> {
    jstype_reconserializer: &'a mut JSTypeReconserializer,
    seen_pointers: &'a mut Vec<i32>,
    properties: Option<&'a mut LookupSet<JsString>>,
    last_prop: Option<JsString>,
}

impl DirectTypeSearchCallback<'_> {
    fn traverse(&mut self, compiler: &mut AbstractCompiler, n: NodeId) {
        let token = n.get_token(compiler);
        if token == Token::SCRIPT && NodeUtil::is_from_type_summary(compiler, n) {
            return;
        }
        let mut child = n.get_first_child(compiler);
        while let Some(c) = child {
            let next = c.get_next(compiler);
            self.traverse(compiler, c);
            child = next;
        }
        self.visit_node(compiler, n, token);
    }

    #[inline]
    fn visit_node(&mut self, compiler: &mut AbstractCompiler, n: NodeId, token: Token) {
        if let Some(properties) = self.properties.as_deref_mut() {
            match token {
                Token::GETPROP | Token::OPTCHAIN_GETPROP => {
                    let s = n.get_string_ref(compiler);
                    if self.last_prop.as_ref() != Some(s) && !properties.contains(s) {
                        let owned = s.clone();
                        properties.insert(owned.clone());
                        self.last_prop = Some(owned);
                    }
                }
                Token::STRING_KEY
                | Token::MEMBER_FUNCTION_DEF
                | Token::MEMBER_FIELD_DEF
                | Token::GETTER_DEF
                | Token::SETTER_DEF
                    if !n.is_quoted_string_key(compiler) =>
                {
                    let s = n.get_string_ref(compiler);
                    if self.last_prop.as_ref() != Some(s) && !properties.contains(s) {
                        let owned = s.clone();
                        properties.insert(owned.clone());
                        self.last_prop = Some(owned);
                    }
                }
                _ => {}
            }
        }
        if token == Token::ROOT {
            return;
        }
        if let Some(r#type) = n.get_jstype(compiler) {
            let idx = r#type.0 as usize;
            if self.seen_pointers.get(idx).copied().unwrap_or(-1) < 0 {
                if idx >= self.seen_pointers.len() {
                    self.seen_pointers.resize(idx + 1, -1);
                }
                let (registry, ast) = compiler.get_type_registry_and_ast();
                let pointer = self
                    .jstype_reconserializer
                    .serialize_type(registry, ast, r#type);
                self.seen_pointers[idx] = pointer;
            }
        }
        if token == Token::NAME
            && let Some(shadow) = n.get_closure_unaware_shadow(compiler)
        {
            let function = shadow
                .get_first_first_child(compiler)
                .unwrap()
                .get_first_child(compiler)
                .unwrap();
            let mut shadow_search = DirectTypeSearchCallback {
                jstype_reconserializer: &mut *self.jstype_reconserializer,
                seen_pointers: &mut *self.seen_pointers,
                properties: None,
                last_prop: None,
            };
            shadow_search.traverse(compiler, function);
        }
    }
}

/// port: SerializeTypesToPointers.TypeSearchCallback
struct TypeSearchCallback<'a> {
    jstype_reconserializer: &'a mut JSTypeReconserializer,
    type_pointers_by_jstype: &'a mut IndexMap<TypeId, i32>,
    seen_types: &'a mut Vec<bool>,
    properties: Option<&'a mut LookupSet<JsString>>,
}

impl TypeSearchCallback<'_> {
    fn traverse(&mut self, compiler: &mut AbstractCompiler, n: NodeId) {
        if n.is_script(compiler) && NodeUtil::is_from_type_summary(compiler, n) {
            return;
        }
        let mut child = n.get_first_child(compiler);
        while let Some(c) = child {
            let next = c.get_next(compiler);
            self.traverse(compiler, c);
            child = next;
        }
        self.visit_node(compiler, n);
    }

    // port: SerializeTypesToPointers.TypeSearchCallback#visit
    fn visit_node(&mut self, compiler: &mut AbstractCompiler, n: NodeId) {
        if let Some(properties) = self.properties.as_deref_mut() {
            collect_property(properties, compiler, n);
        }
        if n.is_root(compiler) {
            // the ROOT node is given the 'global this' type for use during typechecking, but this
            // is not needed for optimizations. (The 'global this' type will still be serialized if
            // referenced in actual code though.)
            return;
        }
        if let Some(r#type) = n.get_jstype(compiler) {
            let idx = r#type.0 as usize;
            if !self.seen_types.get(idx).copied().unwrap_or(false) {
                if idx >= self.seen_types.len() {
                    self.seen_types.resize(idx + 1, false);
                }
                self.seen_types[idx] = true;
                let (registry, ast) = compiler.get_type_registry_and_ast();
                let pointer = self
                    .jstype_reconserializer
                    .serialize_type(registry, ast, r#type);
                self.type_pointers_by_jstype.insert(r#type, pointer);
            }
        }
        let shadow = n.get_closure_unaware_shadow(compiler);
        if let Some(shadow) = shadow {
            // Shadow roots are structured as
            // ROOT -> SCRIPT -> EXPR_RESULT -> FUNCTION
            let function = shadow
                .get_first_first_child(compiler)
                .unwrap()
                .get_first_child(compiler)
                .unwrap();
            let mut shadow_search = TypeSearchCallback {
                jstype_reconserializer: &mut *self.jstype_reconserializer,
                type_pointers_by_jstype: &mut *self.type_pointers_by_jstype,
                seen_types: &mut *self.seen_types,
                properties: None,
            };
            shadow_search.traverse(compiler, function);
        }
    }
}

/// port: SerializeTypesToPointers.StreamObjectUuidsJson
///
/// Writes a JSON object whose keys are color ids and values are arrays of JSType strings.
///
/// Example: `{0: ['*', '?', 'None'], 10f34lksdf: ['SomeProtoCtor']}`
///
/// Java holds the JSTypes and renders them while writing; Rust renders them first, because
/// `JSType#toString` needs the registry.
struct StreamObjectUuidsJson {
    all_serialized_types: IndexMap<String, Vec<String>>,
}

impl StreamObjectUuidsJson {
    // port: SerializeTypesToPointers.StreamObjectUuidsJson#<init>
    fn new(all_serialized_types: IndexMap<String, Vec<String>>) -> Self {
        Self {
            all_serialized_types,
        }
    }
}

impl StreamedJsonProducer for StreamObjectUuidsJson {
    // port: SerializeTypesToPointers.StreamObjectUuidsJson#writeJson
    fn write_json(&self, json_writer: &mut JsonWriter) -> std::io::Result<()> {
        json_writer.begin_object();
        for (key, value) in &self.all_serialized_types {
            json_writer.name(key.as_str()); // color id
            json_writer.begin_array();
            // sort JSTypes by string representation
            let mut jstypes: Vec<JsString> = Vec::new();
            for jstype in value {
                jstypes.push(JsString::from(jstype.as_str()));
            }
            jstypes.sort();
            for type_name in jstypes {
                // all corresponding JSTypes
                json_writer.value(Some(type_name));
            }
            json_writer.end_array();
        }
        json_writer.end_object();
        Ok(())
    }
}

/// port: SerializeTypesToPointers.TypeMismatchJson
struct TypeMismatchJson {
    location: String,
    found_color_id: String,
    required_color_id: String,
}

impl TypeMismatchJson {
    // port: SerializeTypesToPointers.TypeMismatchJson#<init>
    fn new(x: &TypeMismatch, ast: &Ast, found: ColorId, required: ColorId) -> Self {
        Self {
            location: x.location().get_location(ast),
            found_color_id: found.to_string(),
            required_color_id: required.to_string(),
        }
    }

    // port: SerializeTypesToPointers.TypeMismatchJson#create
    fn create(
        x: &TypeMismatch,
        serializer: &mut JSTypeReconserializer,
        registry: &mut JSTypeRegistry,
        ast: &Ast,
        type_pool: &TypePool,
    ) -> Self {
        let found_pointer = serializer.serialize_type(registry, ast, x.found());
        let required_pointer = serializer.serialize_type(registry, ast, x.required());

        Self::new(
            x,
            ast,
            Self::type_pointer_to_id(found_pointer, type_pool),
            Self::type_pointer_to_id(required_pointer, type_pool),
        )
    }

    /// Returns the unique ID of this pointer if in the type pool.
    ///
    /// The given type may not be in the type pool because the type pool was generated based on
    /// all types reachable from the AST, while a TypeMismatch may contain a type in dead code no
    /// longer reachable from the AST.
    // port: SerializeTypesToPointers.TypeMismatchJson#typePointerToId
    fn type_pointer_to_id(pool_offset: i32, type_pool: &TypePool) -> ColorId {
        if TypePointers::is_axiomatic(pool_offset) {
            return OFFSET_TO_AXIOMATIC_COLOR[pool_offset as usize].get_id();
        }

        let type_proto =
            &type_pool.get_type_list()[TypePointers::trim_offset(pool_offset) as usize];
        match type_proto.get_kind_case() {
            TypeProtoKindCase::UNION => {
                let mut ids: IndexSet<ColorId> = IndexSet::<_>::default();
                for &pointer in type_proto.get_union().get_union_member_list() {
                    ids.insert(Self::type_pointer_to_id(pointer, type_pool));
                }
                return ColorId::union(&ids);
            }
            TypeProtoKindCase::OBJECT => {
                return ColorId::from_byte_string(type_proto.get_object().get_uuid());
            }
            TypeProtoKindCase::KIND_NOT_SET => {}
        }
        panic!("AssertionError: Unrecognized TypeProto {type_proto:?}");
    }

    // port: SerializeTypesToPointers.TypeMismatchJson#compareTo
    fn compare_to(&self, x: &TypeMismatchJson) -> std::cmp::Ordering {
        // ComparisonChain over Strings: String#compareTo compares UTF-16 code units.
        let utf16 = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        utf16(&self.found_color_id)
            .cmp(&utf16(&x.found_color_id))
            .then_with(|| utf16(&self.required_color_id).cmp(&utf16(&x.required_color_id)))
            .then_with(|| utf16(&self.location).cmp(&utf16(&x.location)))
    }
}
