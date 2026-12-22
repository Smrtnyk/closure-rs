/*
 * Copyright 2009 The Closure Compiler Authors.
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
//   src/com/google/javascript/jscomp/InferJSDocInfo.java.

//! Sets the JSDocInfo on all JSTypes, including their properties, using the JSDoc on the node
//! defining that type or property.
//!
//! This pass propagates JSDocs across the type graph, but not across the symbol graph (see the
//! class comment of Java's `com.google.javascript.jscomp.InferJSDocInfo` for the three cases:
//! nominal types, object type properties and anonymous structural types).
use crate::{
    abstract_compiler::AbstractCompiler,
    compiler_pass::CompilerPass,
    node_util::NodeUtil,
    source_file::{bundled_script::BundledScript, declarations},
};
use closure_jstype::{
    JSTypeRegistry, TypeId,
    enum_type::EnumType,
    js_type,
    js_type_class::JSTypeClass,
    prelude::{FunctionType, JSType, ObjectType},
    property::{Property, PropertyId, PropertyKey},
    union_type,
};
use closure_rhino::{
    js_string::JsString,
    jsdoc_info::JSDocInfo,
    node::{Ast, NodeId, SnapshotUse},
    token::Token,
};
use std::sync::{Arc, LazyLock};

/// Rust-only (performance divergence): `CLOSURE_RS_SKIP_EXTERN_TYPECHECK=off|verify` controls
/// the unchanged bundled browser externs fast path in `TypeCheck` and `InferJSDocInfo`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SkipExternTypeCheckMode {
    Off,
    On,
    Verify,
}

static SKIP_EXTERN_TYPECHECK_MODE: LazyLock<SkipExternTypeCheckMode> =
    LazyLock::new(
        || match std::env::var("CLOSURE_RS_SKIP_EXTERN_TYPECHECK").as_deref() {
            Ok("off") => SkipExternTypeCheckMode::Off,
            Ok("verify") => SkipExternTypeCheckMode::Verify,
            _ => SkipExternTypeCheckMode::On,
        },
    );

pub(crate) fn skip_extern_typecheck_mode() -> SkipExternTypeCheckMode {
    *SKIP_EXTERN_TYPECHECK_MODE
}

/// Recorded registry JSDoc attachment used by `CLOSURE_RS_SKIP_EXTERN_TYPECHECK=verify`.
#[derive(Debug)]
enum JsDocAttachment {
    Type(TypeId, Arc<JSDocInfo>),
    PropertySlot(PropertyId, Arc<JSDocInfo>),
}

impl PartialEq for JsDocAttachment {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Type(ta, da), Self::Type(tb, db)) => ta == tb && Arc::ptr_eq(da, db),
            (Self::PropertySlot(pa, da), Self::PropertySlot(pb, db)) => {
                pa == pb && Arc::ptr_eq(da, db)
            }
            _ => false,
        }
    }
}

impl Eq for JsDocAttachment {}

/// Returns false for a type whose `dereference()` can never be a constructor, interface, enum, or
/// non-native function in `attach_jsdoc_info_to_nominal_type_or_shape`.
fn may_attach_jsdoc_to_nominal_or_shape(reg: &mut JSTypeRegistry, ast: &Ast, ty: TypeId) -> bool {
    if ty.get_type_class(reg) == JSTypeClass::UNION {
        // Only a union that comes down to one of its alternates has an object type.
        let alternates = union_type::get_alternates_inline(ty, reg, ast);
        alternates
            .iter()
            .any(|&alternate| class_may_attach_jsdoc(reg, alternate))
    } else {
        class_may_attach_jsdoc(reg, ty)
    }
}

#[inline]
fn class_may_attach_jsdoc(reg: &JSTypeRegistry, ty: TypeId) -> bool {
    !matches!(
        ty.get_type_class(reg),
        JSTypeClass::NUMBER
            | JSTypeClass::STRING
            | JSTypeClass::BOOLEAN
            | JSTypeClass::BIGINT
            | JSTypeClass::SYMBOL
            | JSTypeClass::NULL
            | JSTypeClass::VOID
            | JSTypeClass::UNKNOWN
            | JSTypeClass::ALL
            | JSTypeClass::INSTANCE_OBJECT
            | JSTypeClass::PROTOTYPE_OBJECT
            | JSTypeClass::RECORD
    )
}

#[derive(Default)]
pub struct InferJSDocInfo {
    /// Rust-only (performance divergence): the type of the last property's receiver and what it
    /// dereferences to. The externs declare the properties of a type one after the other.
    last_receiver: Option<(TypeId, Option<TypeId>)>,
}

impl InferJSDocInfo {
    // port: InferJSDocInfo#InferJSDocInfo
    pub fn new(_compiler: &AbstractCompiler) -> Self {
        Self::default()
    }

    // port: InferJSDocInfo#inferJSDocForName
    fn infer_jsdoc_for_name(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        parent: Option<NodeId>,
        log: Option<&mut Vec<JsDocAttachment>>,
    ) {
        let Some(parent) = parent else {
            return;
        };

        // Only allow JSDoc on variable declarations, named functions, named classes, and assigns.
        let doc_node: NodeId;
        // if the right-hand side is a qualified name, its type
        let inferred_type: Option<TypeId>;
        let aliased_type: Option<TypeId> = match parent.get_token(compiler) {
            Token::VAR | Token::LET | Token::CONST => {
                // Case: `/** ... */ (var|let|const) x = function() { ... }`.
                // Case: `(var|let|const) /** ... */ x = function() { ... }`.
                doc_node = if n.get_jsdoc_info_ref(compiler).is_some() {
                    n
                } else if parent.get_jsdoc_info_ref(compiler).is_some() {
                    parent
                } else {
                    return;
                };
                inferred_type = n.get_jstype(compiler);
                if inferred_type.is_none() {
                    return;
                }
                // Example: for `const y = x.y;`, the type of `x.y`.
                let value = n.get_first_child(compiler);
                match value {
                    Some(value) if value.is_qualified_name(compiler) => value.get_jstype(compiler),
                    _ => None,
                }
            }
            Token::FUNCTION | Token::CLASS
                if NodeUtil::is_function_declaration(compiler, parent)
                    || NodeUtil::is_class_declaration(compiler, parent) =>
            {
                // Case: `/** ... */ function f() { ... }`.
                // Case: `/** ... */ class Foo() { ... }`.
                if parent.get_jsdoc_info_ref(compiler).is_none() {
                    return;
                }
                doc_node = parent;
                inferred_type = parent.get_jstype(compiler);
                if inferred_type.is_none() {
                    return;
                }
                None // the value is definitely a class or function, not a qualified name.
            }
            Token::ASSIGN if n.is_first_child_of(compiler, Some(parent)) => {
                if parent.get_jsdoc_info_ref(compiler).is_none() {
                    return;
                }
                doc_node = parent;
                inferred_type = n.get_jstype(compiler);
                if inferred_type.is_none() {
                    return;
                }
                // Example: y = x.y;
                let value = n.get_next(compiler).unwrap();
                if value.is_qualified_name(compiler) {
                    value.get_jstype(compiler)
                } else {
                    None
                }
            }
            _ => return,
        };

        let (reg, ast) = compiler.get_type_registry_and_ast();
        if let Some(ty) = inferred_type
            && !may_attach_jsdoc_to_nominal_or_shape(reg, ast, ty)
        {
            return;
        }
        let obj_type = Self::dereferenced(reg, ast, inferred_type);
        if Self::should_attach_jsdoc_to_nominal_type_or_shape(reg, ast, obj_type, aliased_type) {
            let type_doc = doc_node.get_jsdoc_info(ast).unwrap();
            let name = n.get_string(ast);
            Self::attach_jsdoc_info_to_nominal_type_or_shape(
                reg,
                obj_type.unwrap(),
                type_doc,
                Some(&name),
                log,
            );
        }
    }

    // port: InferJSDocInfo#inferJSDocForObjectKeyOrClassField
    fn infer_jsdoc_for_object_key_or_class_field(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        parent: NodeId,
        log: Option<&mut Vec<JsDocAttachment>>,
    ) {
        if n.get_jsdoc_info_ref(compiler).is_none() {
            return;
        }

        let owning_type: Option<TypeId> = if parent.is_class_members(compiler) {
            let ctor_jstype = parent.get_parent(compiler).unwrap().get_jstype(compiler);
            let is_static_member = n.is_static_member(compiler);
            let is_member_field_def = n.is_member_field_def(compiler);
            let (reg, ast) = compiler.get_type_registry_and_ast();
            let Some(ctor_type) = js_type::to_maybe_function_type(reg, ctor_jstype) else {
                return;
            };

            if is_static_member {
                Some(ctor_type)
            } else if is_member_field_def {
                ctor_type.get_instance_type(reg)
            } else {
                Some(ctor_type.get_prototype(reg, ast))
            }
        } else {
            let parent_type = parent.get_jstype(compiler);
            let (reg, ast) = compiler.get_type_registry_and_ast();
            Self::dereferenced(reg, ast, parent_type)
        };
        let Some(owning_type) = owning_type else {
            return;
        };

        let prop_name: PropertyKey =
            if n.is_computed_field_def(compiler) || n.is_computed_prop(compiler) {
                let key_type = n.get_first_child(compiler).unwrap().get_jstype(compiler);
                let reg = compiler.get_type_registry();
                let Some(key_type) = key_type else {
                    return;
                };
                if !key_type.is_known_symbol_value_type(reg) {
                    return;
                }
                PropertyKey::Symbol(key_type.to_maybe_known_symbol_type(reg).unwrap())
            } else {
                PropertyKey::String(n.get_string(compiler))
            };
        let (reg, ast) = compiler.get_type_registry_and_ast();
        if let Some(slot) = owning_type.get_own_slot(reg, ast, prop_name)
            && slot.get_jsdoc_info(reg).is_none()
        {
            let type_doc = n.get_jsdoc_info(ast).unwrap();
            if let Some(log) = log {
                log.push(JsDocAttachment::PropertySlot(slot, Arc::clone(&type_doc)));
            }
            slot.set_jsdoc_info(reg, Some(type_doc));
        }

        // NOTE(lharker): it seems surprising that this doesn't also call
        // attachJSDocInfoToNominalTypeOrShape. I don't know for sure this is a bug, but leaving a
        // comment to document that this is probably not intentional.
    }

    // port: InferJSDocInfo#inferJSDocForProperty
    fn infer_jsdoc_for_property(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        parent: NodeId,
        log: Option<&mut Vec<JsDocAttachment>>,
    ) {
        // Infer JSDocInfo on properties.
        // There are two ways to write doc comments on a property.
        let doc_node: NodeId;
        let aliased_type: Option<TypeId>; // if the rhs is a qualified name, its type
        if parent.is_assign(compiler) && n.is_first_child_of(compiler, Some(parent)) {
            // Case: `/** @deprecated */ obj.prop = ...;`
            if !parent
                .get_jsdoc_info_ref(compiler)
                .is_some_and(|d| d.contains_declaration())
            {
                return;
            }
            doc_node = parent;
            let rhs = n.get_next(compiler).unwrap();
            // Example: for `/** @deprecated */ obj.prop = obj.newProp;`, the type of `obj.newProp`.
            aliased_type = if rhs.is_qualified_name(compiler) {
                rhs.get_jstype(compiler)
            } else {
                None
            };
        } else if parent.is_expr_result(compiler) {
            // Case: `/** @deprecated */ obj.prop;`
            if !n
                .get_jsdoc_info_ref(compiler)
                .is_some_and(|d| d.contains_declaration())
            {
                return;
            }
            doc_node = n;
            aliased_type = None; // there's no value being assigned here
        } else {
            return;
        }
        self.infer_from_property_doc(compiler, n, doc_node, aliased_type, log);
    }

    /// Rust-only: the rest of `inferJSDocForProperty`, for the property `n` whose declaring JSDoc is
    /// that of `doc_node`.
    fn infer_from_property_doc(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        doc_node: NodeId,
        aliased_type: Option<TypeId>,
        log: Option<&mut Vec<JsDocAttachment>>,
    ) {
        let Some(lhs_jstype) = n.get_first_child(compiler).unwrap().get_jstype(compiler) else {
            return;
        };
        let (reg, ast) = compiler.get_type_registry_and_ast();
        let lhs_type = match self.last_receiver {
            Some((receiver, dereferenced)) if receiver == lhs_jstype => dereferenced,
            _ => {
                let dereferenced = Self::dereferenced(reg, ast, Some(lhs_jstype));
                self.last_receiver = Some((lhs_jstype, dereferenced));
                dereferenced
            }
        };
        let Some(lhs_type) = lhs_type else {
            return;
        };

        // Put the JSDoc in the property slot, if there is one.
        // Rust-only (performance divergence): borrow the property name directly from the AST node
        // to avoid cloning `JsString` on every extern/JS property JSDoc check.
        let mut type_doc: Option<Arc<JSDocInfo>> = None;
        let mut log = log;
        let prop_name_ref = n.get_string_ref(ast);
        let own_slot =
            closure_jstype::object_type::get_own_slot_by_name_ref(lhs_type, reg, prop_name_ref);
        if let Some(slot) = own_slot
            && slot.get_jsdoc_info(reg).is_none()
        {
            let doc = doc_node.get_jsdoc_info(ast).unwrap();
            if let Some(log) = log.as_deref_mut() {
                log.push(JsDocAttachment::PropertySlot(slot, Arc::clone(&doc)));
            }
            slot.set_jsdoc_info(reg, Some(Arc::clone(&doc)));
            type_doc = Some(doc);
        }

        // Rust-only (performance divergence): when `own_slot` was already found and `lhs_type` is
        // not `Templatized` (and `prop_name != "prototype"` for functions, whose `"prototype"`
        // slot is separate from `PropertyMap`), `get_property_type` returns `slot.get_type(reg)`
        // directly (since `has_own_property` is already true, `FunctionType::get_property_type`
        // skips lazy `call`/`bind`/`apply` synthesis).
        let prop_jstype = if let Some(slot) = own_slot
            && lhs_type.get_type_class(reg) != JSTypeClass::TEMPLATIZED
            && (lhs_type.get_type_class(reg) != JSTypeClass::FUNCTION
                || prop_name_ref != "prototype")
        {
            slot.get_type(reg)
        } else {
            lhs_type.get_property_type(reg, ast, prop_name_ref.clone())
        };
        if !may_attach_jsdoc_to_nominal_or_shape(reg, ast, prop_jstype) {
            return;
        }
        let prop_type = Self::dereferenced(reg, ast, Some(prop_jstype));
        if Self::should_attach_jsdoc_to_nominal_type_or_shape(reg, ast, prop_type, aliased_type) {
            let obj_type = prop_type.unwrap();
            let doc = type_doc.unwrap_or_else(|| doc_node.get_jsdoc_info(ast).unwrap());
            // Rust-only (performance divergence): `attach_jsdoc_info_to_nominal_type_or_shape`
            // only uses `q_name` for constructors, interfaces, and enums; skip allocating
            // `n.get_qualified_name(ast)` for ordinary function types (the common extern method
            // case).
            let q_name = if obj_type.is_constructor(reg)
                || obj_type.is_interface(reg)
                || obj_type.is_enum_type(reg)
            {
                n.get_qualified_name(ast)
            } else {
                None
            };
            Self::attach_jsdoc_info_to_nominal_type_or_shape(
                reg,
                obj_type,
                doc,
                q_name.as_ref(),
                log,
            );
        }
    }

    // port: InferJSDocInfo#dereferenced
    /// Nullsafe wrapper for `JSType#dereference()`.
    fn dereferenced(reg: &mut JSTypeRegistry, ast: &Ast, type_: Option<TypeId>) -> Option<TypeId> {
        type_.and_then(|type_| type_.dereference(reg, ast))
    }

    // port: InferJSDocInfo#shouldAttachJSDocToNominalTypeOrShape
    /// `type_` is the type to which we're considering attaching JSDoc, or null; `aliased_type`, if
    /// not null, is the JSType of the qualified name on the right-hand side of this assignment.
    fn should_attach_jsdoc_to_nominal_type_or_shape(
        reg: &mut JSTypeRegistry,
        ast: &Ast,
        type_: Option<TypeId>,
        aliased_type: Option<TypeId>,
    ) -> bool {
        // If we have no type, or the type already has a JSDocInfo, then no need to attach
        // `typeDoc`. Also check if we're just aliasing something else's type rather than defining
        // a new type. For example, consider this declaration:
        //   /** @const */
        //   var cbAlias = cb;
        // This is a declaration of the name `cbAlias` but doesn't declare a new type. So `type`
        // should equal `aliasedType`, and we shouldn't attach the `/** @const */`
        // JSDoc to the type of `cb`.
        match type_ {
            Some(type_) => {
                JSType::get_jsdoc_info(type_, reg).is_none()
                    && !type_.equals(reg, ast, aliased_type)
            }
            None => false,
        }
    }

    // port: InferJSDocInfo#attachJSDocInfoToNominalTypeOrShape
    /// Handle cases #1 and #3 in the class doc.
    fn attach_jsdoc_info_to_nominal_type_or_shape(
        reg: &mut JSTypeRegistry,
        obj_type: TypeId,
        doc_info: Arc<JSDocInfo>,
        q_name: Option<&JsString>,
        mut log: Option<&mut Vec<JsDocAttachment>>,
    ) {
        if obj_type.is_constructor(reg) || obj_type.is_interface(reg) {
            if !Self::is_reference_name_of(reg, obj_type, q_name) {
                return;
            }

            if let Some(log) = log.as_deref_mut() {
                log.push(JsDocAttachment::Type(obj_type, Arc::clone(&doc_info)));
            }
            obj_type.set_jsdoc_info(reg, Some(Arc::clone(&doc_info)));
            let instance_type = js_type::to_maybe_function_type(reg, Some(obj_type))
                .unwrap()
                .get_instance_type(reg)
                .unwrap();
            if let Some(log) = log {
                log.push(JsDocAttachment::Type(instance_type, Arc::clone(&doc_info)));
            }
            instance_type.set_jsdoc_info(reg, Some(doc_info));
        } else if obj_type.is_enum_type(reg) {
            // Given: `/** @enum {number} */ MyEnum = { FOO: 0 };`
            // Then: typeOf(MyEnum).referenceName() == "enum{MyEnum}"
            // Then: typeOf(MyEnum.FOO).referenceName() == "MyEnum"
            let element_type = obj_type
                .to_maybe_enum_type(reg)
                .unwrap()
                .get_elements_type(reg);
            if !Self::is_reference_name_of(reg, element_type, q_name) {
                return;
            }

            if let Some(log) = log.as_deref_mut() {
                log.push(JsDocAttachment::Type(obj_type, Arc::clone(&doc_info)));
            }
            obj_type.set_jsdoc_info(reg, Some(Arc::clone(&doc_info)));
            if let Some(log) = log {
                log.push(JsDocAttachment::Type(element_type, Arc::clone(&doc_info)));
            }
            element_type.set_jsdoc_info(reg, Some(doc_info));
        } else if !obj_type.is_native_object_type(reg) && obj_type.is_function_type(reg) {
            // Anonymous function types identified by their parameter and return types. Remember
            // there can be many unique but equal instances.
            if let Some(log) = log {
                log.push(JsDocAttachment::Type(obj_type, Arc::clone(&doc_info)));
            }
            obj_type.set_jsdoc_info(reg, Some(doc_info));
        }
    }

    // port: InferJSDocInfo#isReferenceNameOf
    fn is_reference_name_of(reg: &JSTypeRegistry, type_: TypeId, name: Option<&JsString>) -> bool {
        type_.has_reference_name(reg) && type_.get_reference_name(reg).as_ref() == name
    }
}

impl InferJSDocInfo {
    /// Java's `process(Node externs, Node root)` with its null checks (TypeCheck#check passes
    /// null for one of the two roots).
    // port: InferJSDocInfo#process
    pub fn process_nullable(
        &mut self,
        compiler: &mut AbstractCompiler,
        externs: Option<NodeId>,
        root: Option<NodeId>,
    ) {
        self.last_receiver = None;
        if let Some(externs) = externs {
            let parent = externs.get_parent(compiler);
            match skip_extern_typecheck_mode() {
                SkipExternTypeCheckMode::Off => {
                    self.traverse(compiler, externs, parent, None);
                }
                SkipExternTypeCheckMode::On => {
                    self.traverse_externs_fast(compiler, externs, parent, None);
                }
                SkipExternTypeCheckMode::Verify => {
                    let mut fast_log = Vec::new();
                    self.traverse_externs_fast(compiler, externs, parent, Some(&mut fast_log));
                    // Undo every attachment recorded by the fast walk before running the full walk.
                    {
                        let reg = compiler.get_type_registry();
                        for attachment in fast_log.iter().rev() {
                            match *attachment {
                                JsDocAttachment::Type(ty, _) => ty.set_jsdoc_info(reg, None),
                                JsDocAttachment::PropertySlot(slot, _) => {
                                    slot.set_jsdoc_info(reg, None);
                                }
                            }
                        }
                    }
                    let mut full_log = Vec::new();
                    self.traverse(compiler, externs, parent, Some(&mut full_log));
                    assert_eq!(
                        fast_log,
                        full_log,
                        "CLOSURE_RS_SKIP_EXTERN_TYPECHECK=verify: InferJSDocInfo registry JSDoc attachment mismatch (fast={}, full={})",
                        fast_log.len(),
                        full_log.len()
                    );
                }
            }
        }
        if let Some(root) = root {
            let parent = root.get_parent(compiler);
            self.traverse(compiler, root, parent, None);
        }
    }

    /// Rust-only (performance divergence): `process` for the externs but the bundled `scripts`,
    /// whose JSDoc `extern_checks` has put on the types.
    pub(crate) fn process_other_externs(
        &mut self,
        compiler: &mut AbstractCompiler,
        externs: NodeId,
        scripts: &[NodeId],
    ) {
        self.last_receiver = None;
        let mut recorded = scripts.iter().copied().peekable();
        let mut script = externs.get_first_child(compiler);
        while let Some(s) = script {
            script = s.get_next(compiler);
            if recorded.next_if_eq(&s).is_none() {
                self.traverse(compiler, s, Some(externs), None);
            }
        }
    }

    /// Rust-only: `process` for one script, as Java does it.
    pub(crate) fn process_as_java(&mut self, compiler: &mut AbstractCompiler, script: NodeId) {
        self.last_receiver = None;
        let parent = script.get_parent(compiler);
        self.traverse(compiler, script, parent, None);
    }

    /// Rust-only (performance divergence): fast walk over `externs` using verified `BundledScript`
    /// statement summaries to skip non-JSDoc subtrees (parameter lists, empty stubs, inner
    /// `GETPROP` chains, and literals).
    fn traverse_externs_fast(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        parent: Option<NodeId>,
        mut log: Option<&mut Vec<JsDocAttachment>>,
    ) {
        if n.is_root(compiler) {
            let mut child = n.get_first_child(compiler);
            while let Some(c) = child {
                let next = c.get_next(compiler);
                self.traverse_externs_fast(compiler, c, Some(n), log.as_deref_mut());
                child = next;
            }
            return;
        }
        if n.is_script(compiler)
            && let Some((bundled, suffix)) = compiler
                .ast
                .parsed_script_record::<BundledScript>(n, SnapshotUse::SyntaxNamesAndJsDoc)
        {
            let mut stmt = n.get_first_child(compiler);
            for &record in bundled.declarations {
                let Some(s) = stmt else {
                    break;
                };
                let next = s.get_next(compiler);
                // The record was made from this very statement: its syntax and names are watched.
                debug_assert!(
                    declarations::kind(record) == declarations::OTHER
                        || declarations::Declaration::read(compiler, s, record).is_some()
                );
                let first = s.get_first_child(compiler);
                match declarations::kind(record) {
                    declarations::PROPERTY => {
                        let gp = first.unwrap();
                        if gp
                            .get_jsdoc_info_ref(compiler)
                            .is_some_and(|d| d.contains_declaration())
                        {
                            let log = log.as_deref_mut();
                            self.infer_from_property_doc(compiler, gp, gp, None, log);
                        }
                    }
                    declarations::FUNCTION => {
                        if s.get_jsdoc_info_ref(compiler).is_some() {
                            self.infer_jsdoc_for_name(
                                compiler,
                                first.unwrap(),
                                Some(s),
                                log.as_deref_mut(),
                            );
                        }
                    }
                    declarations::ASSIGNMENT => {
                        let assign = first.unwrap();
                        if assign.get_jsdoc_info_ref(compiler).is_some() {
                            let lhs = assign.get_first_child(compiler).unwrap();
                            let log = log.as_deref_mut();
                            if lhs.is_name(compiler) {
                                self.infer_jsdoc_for_name(compiler, lhs, Some(assign), log);
                            } else {
                                self.infer_jsdoc_for_property(compiler, lhs, assign, log);
                            }
                        }
                    }
                    declarations::VARIABLE => {
                        let name = first.unwrap();
                        if name.get_jsdoc_info_ref(compiler).is_some()
                            || s.get_jsdoc_info_ref(compiler).is_some()
                        {
                            self.infer_jsdoc_for_name(compiler, name, Some(s), log.as_deref_mut());
                        }
                    }
                    _ => {
                        self.traverse(compiler, s, Some(n), log.as_deref_mut());
                    }
                }
                stmt = next;
            }
            let mut rest = suffix;
            while let Some(s) = rest {
                rest = s.get_next(compiler);
                let log = log.as_deref_mut();
                match Self::appended_property(compiler, s) {
                    Some((property, of)) => {
                        self.infer_jsdoc_for_property(compiler, property, of, log);
                    }
                    None => self.traverse(compiler, s, Some(n), log),
                }
            }
            return;
        }
        self.traverse(compiler, n, parent, log);
    }

    /// Rust-only (performance divergence): the property and its parent in a statement of the forms
    /// that `DeclaredGlobalExternsOnWindow` appends, `window.x;` and `window.X = X;`. Nothing else
    /// in such a statement takes JSDoc.
    fn appended_property(ast: &Ast, statement: NodeId) -> Option<(NodeId, NodeId)> {
        if let Some(property) = declarations::bare_property(ast, statement) {
            return Some((property, statement));
        }
        if !statement.is_expr_result(ast) || !statement.has_one_child(ast) {
            return None;
        }
        let assign = statement.get_first_child(ast)?;
        if !assign.is_assign(ast) || !assign.has_two_children(ast) {
            return None;
        }
        let leaf_name = |n: NodeId| n.is_name(ast) && !n.has_children(ast);
        let property = assign.get_first_child(ast)?;
        (property.is_get_prop(ast)
            && leaf_name(property.get_first_child(ast)?)
            && leaf_name(assign.get_second_child(ast)?))
        .then_some((property, assign))
    }

    /// Rust-only (performance divergence): direct post-order walk without `NodeTraversal` (this
    /// pass never inspects scopes or inputs), skipping empty blocks and bare parameter names.
    // port: InferJSDocInfo#visit
    fn traverse(
        &mut self,
        compiler: &mut AbstractCompiler,
        n: NodeId,
        parent: Option<NodeId>,
        mut log: Option<&mut Vec<JsDocAttachment>>,
    ) {
        let token = n.get_token(compiler);
        match token {
            Token::PARAM_LIST => {
                let mut child = n.get_first_child(compiler);
                while let Some(c) = child {
                    let next = c.get_next(compiler);
                    // Bare parameter NAMEs have no children and `infer_jsdoc_for_name` ignores
                    // PARAM_LIST parents.
                    if c.has_children(compiler) || !c.is_name(compiler) {
                        self.traverse(compiler, c, Some(n), log.as_deref_mut());
                    }
                    child = next;
                }
                return;
            }
            Token::BLOCK if !n.has_children(compiler) => return,
            Token::NUMBER
            | Token::STRINGLIT
            | Token::TRUE
            | Token::FALSE
            | Token::NULL
            | Token::THIS
            | Token::EMPTY => return,
            _ => {}
        }

        let mut child = n.get_first_child(compiler);
        while let Some(c) = child {
            let next = c.get_next(compiler);
            self.traverse(compiler, c, Some(n), log.as_deref_mut());
            child = next;
        }

        match token {
            Token::NAME => {
                // Infer JSDocInfo on types of all type declarations on variables.
                self.infer_jsdoc_for_name(compiler, n, parent, log);
            }
            Token::STRING_KEY
            | Token::GETTER_DEF
            | Token::SETTER_DEF
            | Token::MEMBER_FUNCTION_DEF
            | Token::MEMBER_FIELD_DEF
            | Token::COMPUTED_PROP
            | Token::COMPUTED_FIELD_DEF => {
                self.infer_jsdoc_for_object_key_or_class_field(compiler, n, parent.unwrap(), log);
            }
            Token::GETPROP => {
                self.infer_jsdoc_for_property(compiler, n, parent.unwrap(), log);
            }
            _ => {}
        }
    }
}

impl CompilerPass for InferJSDocInfo {
    // port: InferJSDocInfo#process
    fn process(&mut self, compiler: &mut AbstractCompiler, externs: NodeId, root: NodeId) {
        self.process_nullable(compiler, Some(externs), Some(root));
    }
}
