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
 *   Nick Santos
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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 256ac6a:
//   test/com/google/javascript/rhino/jstype/JSTypeRegistryTest.java.

use closure_jstype::{
    TypeId,
    boolean_literal_set::BooleanLiteralSet,
    function_type::{FunctionType, FunctionTypeBuilder},
    js_type::{JSType, Nullability, UnitTestingJSType, UnitTestingJSTypeData},
    js_type_class::JSTypeClass,
    js_type_native::JSTypeNative,
    js_type_registry::{JSTypeRegistry, PropDefinitionKind},
    js_type_resolver::JSTypeResolver,
    named_type::{NamedType, NamedTypeBuilder, ResolutionKind},
    object_type::ObjectType,
    property::PropertyKey,
    prototype_object_type::PrototypeObjectType,
    record_type_builder::RecordTypeBuilder,
    simple_slot::SimpleSlot,
    static_typed_ref::StaticTypedRef,
    static_typed_scope::StaticTypedScope,
    static_typed_slot::StaticTypedSlot,
    template_type_replacer::TemplateTypeReplacer,
    templatized_type::TemplatizedType,
    testing::{
        abstract_static_scope::AbstractStaticScope,
        base_js_type_test_case::SharedTestErrorReporter, map_based_scope::MapBasedScope,
        type_subject::TypeSubject,
    },
    union_type::UnionType,
};
use closure_rhino::fast_hash::{IndexMap, IndexSet};
use closure_rhino::{
    error_reporter::NullErrorReporter,
    js_string::JsString,
    jsdoc_info::JSDocInfo,
    node::{Ast, NodeId},
    outcome::Outcome,
    testing::test_error_reporter::TestErrorReporter,
    token::Token,
};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

// port: JSTypeRegistryTest#setUp
fn set_up() -> (Ast, JSTypeRegistry) {
    let mut ast = Ast::new();
    let mut registry = JSTypeRegistry::new(&mut ast, Box::new(NullErrorReporter), Vec::new());
    registry.get_resolver().open_for_definition();
    (ast, registry)
}
// port: JSTypeRegistryTest#union
fn union(reg: &mut JSTypeRegistry, ast: &Ast, types: &[JSTypeNative]) -> TypeId {
    reg.create_union_type_from_native(ast, types)
}
// port: JSTypeRegistryTest#getReadableTypeNameHelper
fn get_readable_type_name_helper(
    reg: &mut JSTypeRegistry,
    ast: &mut Ast,
    type_: TypeId,
    deref: bool,
) -> String {
    let n = ast.new_node(Token::ADD);
    n.set_jstype(ast, Some(type_));
    reg.get_readable_js_type_name(ast, n, deref)
}

// port: JSTypeRegistryTest#testGetBuiltInType_boolean
#[test]
fn test_get_built_in_type_boolean() {
    let (ast, mut registry) = set_up();
    let type_ = registry.get_global_type(&ast, "boolean").unwrap();
    let native = registry.get_native_type(JSTypeNative::BOOLEAN_TYPE);
    TypeSubject::assert_type(type_).is_equal_to(&mut registry, &ast, native);
}
// port: JSTypeRegistryTest#testGetBuiltInType_bigint
#[test]
fn test_get_built_in_type_bigint() {
    let (ast, mut registry) = set_up();
    let type_ = registry.get_global_type(&ast, "bigint").unwrap();
    let native = registry.get_native_type(JSTypeNative::BIGINT_TYPE);
    TypeSubject::assert_type(type_).is_equal_to(&mut registry, &ast, native);
}
// port: JSTypeRegistryTest#testGetBuiltInType_iterable
#[test]
fn test_get_built_in_type_iterable() {
    let (ast, mut registry) = set_up();
    let type_ = registry.get_global_type(&ast, "Iterable").unwrap();
    let native = registry.get_native_type(JSTypeNative::ITERABLE_TYPE);
    TypeSubject::assert_type(type_).is_equal_to(&mut registry, &ast, native);
}
// port: JSTypeRegistryTest#testGetBuiltInType_iterator
#[test]
fn test_get_built_in_type_iterator() {
    let (ast, mut registry) = set_up();
    let type_ = registry.get_global_type(&ast, "Iterator").unwrap();
    let native = registry.get_native_type(JSTypeNative::ITERATOR_TYPE);
    TypeSubject::assert_type(type_).is_equal_to(&mut registry, &ast, native);
}
// port: JSTypeRegistryTest#testGetBuiltInType_iteratorLike
#[test]
fn test_get_built_in_type_iterator_like() {
    let (ast, mut registry) = set_up();
    let type_ = registry.get_global_type(&ast, "IteratorLike").unwrap();
    let native = registry.get_native_type(JSTypeNative::ITERATOR_LIKE_TYPE);
    TypeSubject::assert_type(type_).is_equal_to(&mut registry, &ast, native);
}
// port: JSTypeRegistryTest#testGetBuiltInType_generator
#[test]
fn test_get_built_in_type_generator() {
    let (ast, mut registry) = set_up();
    let type_ = registry.get_global_type(&ast, "Generator").unwrap();
    let native = registry.get_native_type(JSTypeNative::GENERATOR_TYPE);
    TypeSubject::assert_type(type_).is_equal_to(&mut registry, &ast, native);
}
// port: JSTypeRegistryTest#testGeneratorExtendsIterator
#[test]
fn test_generator_extends_iterator() {
    let (ast, mut registry) = set_up();
    let generator = registry.get_native_type(JSTypeNative::GENERATOR_TYPE);
    let iterator = registry.get_native_type(JSTypeNative::ITERATOR_TYPE);
    assert!(generator.is_subtype_of(&mut registry, &ast, iterator));
}
// port: JSTypeRegistryTest#testGetBuiltInType_async_iterable
#[test]
fn test_get_built_in_type_async_iterable() {
    let (ast, mut registry) = set_up();
    let type_ = registry.get_global_type(&ast, "AsyncIterable").unwrap();
    let native = registry.get_native_type(JSTypeNative::ASYNC_ITERABLE_TYPE);
    TypeSubject::assert_type(type_).is_equal_to(&mut registry, &ast, native);
}
// port: JSTypeRegistryTest#testGetBuiltInType_async_iterator
#[test]
fn test_get_built_in_type_async_iterator() {
    let (ast, mut registry) = set_up();
    let type_ = registry.get_global_type(&ast, "AsyncIterator").unwrap();
    let native = registry.get_native_type(JSTypeNative::ASYNC_ITERATOR_TYPE);
    TypeSubject::assert_type(type_).is_equal_to(&mut registry, &ast, native);
}
// port: JSTypeRegistryTest#testGetBuiltInType_async_generator
#[test]
fn test_get_built_in_type_async_generator() {
    let (ast, mut registry) = set_up();
    let type_ = registry.get_global_type(&ast, "AsyncGenerator").unwrap();
    let native = registry.get_native_type(JSTypeNative::ASYNC_GENERATOR_TYPE);
    TypeSubject::assert_type(type_).is_equal_to(&mut registry, &ast, native);
}
// port: JSTypeRegistryTest#testGetBuiltInType_gbigint
#[test]
fn test_get_built_in_type_gbigint() {
    let (ast, mut registry) = set_up();
    let type_ = registry.get_global_type(&ast, "gbigint").unwrap();
    let native = registry.get_native_type(JSTypeNative::GBIGINT_TYPE);
    TypeSubject::assert_type(type_).is_equal_to(&mut registry, &ast, native);
}
// port: JSTypeRegistryTest#testGetBuildInType_iTemplateArray
#[test]
fn test_get_build_in_type_i_template_array() {
    let (ast, mut registry) = set_up();
    let type_ = registry.get_global_type(&ast, "ITemplateArray").unwrap();
    let native = registry.get_native_type(JSTypeNative::I_TEMPLATE_ARRAY_TYPE);
    TypeSubject::assert_type(type_).is_equal_to(&mut registry, &ast, native);
}
// port: JSTypeRegistryTest#testGetBuiltInType_ReadonlyMap
#[test]
fn test_get_built_in_type_readonly_map() {
    let (ast, mut registry) = set_up();
    let type_ = registry.get_global_type(&ast, "ReadonlyMap").unwrap();
    let native = registry.get_native_type(JSTypeNative::READONLY_MAP_TYPE);
    TypeSubject::assert_type(type_).is_equal_to(&mut registry, &ast, native);
}

// port: JSTypeRegistryTest#testIteratorExtendsIteratorLike
#[test]
fn test_iterator_extends_iterator_like() {
    let (ast, mut registry) = set_up();
    let iterator = registry.get_native_type(JSTypeNative::ITERATOR_TYPE);
    let iterator_like = registry.get_native_type(JSTypeNative::ITERATOR_LIKE_TYPE);
    assert!(iterator.is_subtype_of(&mut registry, &ast, iterator_like));
}
// port: JSTypeRegistryTest#testGetBuiltInType_gbigint_unification
#[test]
fn test_get_built_in_type_gbigint_unification() {
    let (ast, mut registry) = set_up();
    let interface_type = FunctionTypeBuilder::new()
        .for_interface()
        .with_name("gbigint")
        .build(&mut registry, &ast);
    registry.declare_type(
        &ast,
        None,
        "gbigint",
        interface_type.get_instance_type(&registry).unwrap(),
    );
    let type_ = registry.get_global_type(&ast, "gbigint").unwrap();
    let native = registry.get_native_type(JSTypeNative::GBIGINT_TYPE);
    TypeSubject::assert_type(type_).is_equal_to(&mut registry, &ast, native);
}
// port: JSTypeRegistryTest#testGetBuiltInType_Promise
#[test]
fn test_get_built_in_type_promise() {
    let (ast, mut registry) = set_up();
    let promise_type = registry.get_native_object_type(JSTypeNative::PROMISE_TYPE);
    let type_ = registry.get_global_type(&ast, "Promise");
    TypeSubject::assert_type(type_).is_equal_to(&mut registry, &ast, promise_type);
    let promise_ctor = promise_type.get_constructor(&registry).unwrap();
    let param_list = promise_ctor.get_parameters(&registry);
    assert_eq!(param_list.len(), 1);
    let first_parameter = &param_list[0];
    let param_type = first_parameter
        .get_jstype()
        .to_maybe_function_type(&registry)
        .unwrap();
    assert_eq!(
        param_type.to_string(&mut registry, &ast),
        "function(function((IThenable<TYPE>|TYPE|null|{then: ?})=): ?, function(*=): ?): ?"
    );
}
// port: JSTypeRegistryTest#testGetDeclaredType
#[test]
fn test_get_declared_type() {
    let (mut ast, mut registry) = set_up();
    let type_ = registry.create_anonymous_object_type(&ast, None);
    let name = "Foo";
    registry.declare_type(&ast, None, name, type_);
    let actual = registry.get_type(&ast, None, name);
    TypeSubject::assert_type(actual).is_equal_to(&mut registry, &ast, type_);
    let mut registry2 = JSTypeRegistry::new(&mut ast, Box::new(NullErrorReporter), Vec::new());
    assert!(registry2.get_type(&ast, None, name).is_none());
    let actual = registry.get_type(&ast, None, name);
    TypeSubject::assert_type(actual).is_equal_to(&mut registry, &ast, type_);
}
// port: JSTypeRegistryTest#testReadableTypeName
#[test]
fn test_readable_type_name() {
    let (mut ast, mut registry) = set_up();
    let all = registry.get_native_type(JSTypeNative::ALL_TYPE);
    assert_eq!(
        get_readable_type_name_helper(&mut registry, &mut ast, all, false),
        "*"
    );
    let boolean = registry.get_native_type(JSTypeNative::BOOLEAN_TYPE);
    assert_eq!(
        get_readable_type_name_helper(&mut registry, &mut ast, boolean, false),
        "boolean"
    );
    let boolean_object = registry.get_native_type(JSTypeNative::BOOLEAN_OBJECT_TYPE);
    assert_eq!(
        get_readable_type_name_helper(&mut registry, &mut ast, boolean_object, false),
        "Boolean"
    );
    let boolean_function = registry.get_native_type(JSTypeNative::BOOLEAN_OBJECT_FUNCTION_TYPE);
    assert_eq!(
        get_readable_type_name_helper(&mut registry, &mut ast, boolean_function, false),
        "function"
    );
    let null_void = registry.get_native_type(JSTypeNative::NULL_VOID);
    assert_eq!(
        get_readable_type_name_helper(&mut registry, &mut ast, null_void, false),
        "(null|undefined)"
    );
    assert_eq!(
        get_readable_type_name_helper(&mut registry, &mut ast, null_void, true),
        "(null|undefined)"
    );
    let types = [
        JSTypeNative::NUMBER_TYPE,
        JSTypeNative::STRING_TYPE,
        JSTypeNative::NULL_TYPE,
    ];
    let t = union(&mut registry, &ast, &types);
    assert_eq!(
        get_readable_type_name_helper(&mut registry, &mut ast, t, false),
        "(number|string|null)"
    );
    let t = union(&mut registry, &ast, &types);
    assert_eq!(
        get_readable_type_name_helper(&mut registry, &mut ast, t, true),
        "(Number|String)"
    );
}
fn bang(ast: &mut Ast, name: &str) -> NodeId {
    let string = ast.new_string(name);
    ast.new_node_with_child(Token::BANG, string)
}
// port: JSTypeRegistryTest#testCreateTypeFromCommentNode_createsNamedTypeIfNameIsUndefined
#[test]
fn test_create_type_from_comment_node_creates_named_type_if_name_is_undefined() {
    let (mut ast, mut registry) = set_up();
    let global_scope = Arc::new(MapBasedScope::empty_scope());
    let n = bang(&mut ast, "a.b.c");
    let type_ = registry.create_type_from_comment_node_with_location(
        &ast,
        n,
        "srcfile.js",
        Some(global_scope),
    );
    assert!(type_.is_named_type(&registry));
}
// port: JSTypeRegistryTest#testCreateTypeFromCommentNode_multipleLookupsInSameScope
#[test]
fn test_create_type_from_comment_node_multiple_lookups_in_same_scope() {
    let (mut ast, mut registry) = set_up();
    let global_scope = Arc::new(MapBasedScope::empty_scope());
    let n = bang(&mut ast, "Foo");
    let type_one = registry.create_type_from_comment_node_with_location(
        &ast,
        n,
        "srcfile.js",
        Some(global_scope.clone()),
    );
    let n = bang(&mut ast, "Foo");
    let type_two = registry.create_type_from_comment_node_with_location(
        &ast,
        n,
        "srcfile.js",
        Some(global_scope),
    );
    assert!(type_one.is_named_type(&registry));
    assert!(type_two.is_named_type(&registry));
    TypeSubject::assert_type(type_one).is_equal_to(&mut registry, &ast, type_two);
}

struct TestScope {
    root: NodeId,
    parent: Option<Arc<dyn StaticTypedScope>>,
    // Slot initialization is deferred until after scope construction, as in the Java helper.
    slots: OnceLock<IndexMap<JsString, ScopedSlot>>,
    reserved: IndexSet<JsString>,
}
struct ScopedSlot {
    slot: SimpleSlot,
    scope: Arc<TestScope>,
}
// port: JSTypeRegistryTest#createStaticTypedScope
fn create_static_typed_scope(
    root: NodeId,
    parent: Option<Arc<dyn StaticTypedScope>>,
    slots: IndexMap<JsString, SimpleSlot>,
    reserved: IndexSet<JsString>,
) -> Arc<TestScope> {
    let scope = Arc::new(TestScope {
        root,
        parent,
        slots: OnceLock::new(),
        reserved,
    });
    if !slots.is_empty() {
        let slots = slots
            .into_iter()
            .map(|(name, slot)| {
                (
                    name,
                    ScopedSlot {
                        slot,
                        scope: scope.clone(),
                    },
                )
            })
            .collect();
        scope
            .slots
            .set(slots)
            .unwrap_or_else(|_| panic!("slot map already initialized"));
    }
    scope
}
impl StaticTypedScope for TestScope {
    // port: JSTypeRegistryTest#getRootNode
    fn get_root_node(&self) -> Option<NodeId> {
        Some(self.root)
    }
    // port: JSTypeRegistryTest#getParentScope
    fn get_parent_scope(&self) -> Option<&dyn StaticTypedScope> {
        self.parent.as_deref()
    }
    // port: JSTypeRegistryTest#getSlot
    fn get_slot(&self, _reg: &JSTypeRegistry, name: &JsString) -> Option<&dyn StaticTypedSlot> {
        self.slots
            .get()
            .and_then(|slots| slots.get(name))
            .map(|s| s as &dyn StaticTypedSlot)
    }
    fn get_own_slot(&self, reg: &JSTypeRegistry, name: &JsString) -> Option<&dyn StaticTypedSlot> {
        self.get_slot(reg, name)
    }
    fn get_type_of_this(&self, _reg: &JSTypeRegistry, _ast: &Ast) -> Option<TypeId> {
        None
    }
    // port: JSTypeRegistryTest#getTopmostScopeOfEventualDeclaration
    fn get_topmost_scope_of_eventual_declaration(
        &self,
        reg: &mut JSTypeRegistry,
        ast: &Ast,
        name: &JsString,
    ) -> Option<&dyn StaticTypedScope> {
        if self
            .slots
            .get()
            .is_some_and(|slots| slots.contains_key(name))
            || self.reserved.contains(name)
        {
            Some(self)
        } else {
            self.parent
                .as_ref()
                .and_then(|p| p.get_topmost_scope_of_eventual_declaration(reg, ast, name))
        }
    }
}
impl StaticTypedSlot for ScopedSlot {
    fn get_name(&self, reg: &JSTypeRegistry) -> JsString {
        self.slot.get_name(reg)
    }
    fn get_type(&self, reg: &JSTypeRegistry) -> Option<TypeId> {
        self.slot.get_type(reg)
    }
    fn is_type_inferred(&self, reg: &JSTypeRegistry) -> bool {
        self.slot.is_type_inferred(reg)
    }
    fn get_declaration(&self, _reg: &JSTypeRegistry) -> Option<&dyn StaticTypedRef> {
        None
    }
    fn get_jsdoc_info(&self, _reg: &JSTypeRegistry) -> Option<Arc<JSDocInfo>> {
        None
    }
    // port: JSTypeRegistryTest#getScope
    fn get_scope(&self, _reg: &JSTypeRegistry) -> Option<&dyn StaticTypedScope> {
        Some(self.scope.as_ref())
    }
}

/// The anonymous AbstractStaticScope of createScopeWithTypeOfThis.
struct TypeOfThisScope {
    // Java's getRootNode returns a new IR.block() on each call. Nothing is registered under this
    // scope's root, so one detached BLOCK answers the same lookups.
    root: NodeId,
    parent: Arc<dyn StaticTypedScope>,
    type_of_this: Box<dyn Fn() -> Option<TypeId> + Send + Sync>,
}
// port: JSTypeRegistryTest#createScopeWithTypeOfThis
fn create_scope_with_type_of_this(
    ast: &mut Ast,
    parent_scope: Arc<dyn StaticTypedScope>,
    type_of_this: impl Fn() -> Option<TypeId> + Send + Sync + 'static,
) -> Arc<dyn StaticTypedScope> {
    Arc::new(TypeOfThisScope {
        root: ast.new_node(Token::BLOCK),
        parent: parent_scope,
        type_of_this: Box::new(type_of_this),
    })
}
impl AbstractStaticScope for TypeOfThisScope {
    // port: JSTypeRegistryTest#getRootNode
    fn get_root_node(&self) -> Option<NodeId> {
        Some(self.root)
    }
    // port: JSTypeRegistryTest#getParentScope
    fn get_parent_scope(&self) -> Option<&dyn StaticTypedScope> {
        Some(self.parent.as_ref())
    }
    // port: JSTypeRegistryTest#getSlot
    fn get_slot(&self, _name: &JsString) -> Option<&dyn StaticTypedSlot> {
        None
    }
    // port: JSTypeRegistryTest#getTypeOfThis
    fn get_type_of_this(&self, _reg: &JSTypeRegistry, _ast: &Ast) -> Option<TypeId> {
        (self.type_of_this)()
    }
}

// port: JSTypeRegistryTest#testCreateTypeFromCommentNode_usesGlobalTypeIfExists
#[test]
fn test_create_type_from_comment_node_uses_global_type_if_exists() {
    let (mut ast, mut registry) = set_up();
    let global = create_static_typed_scope(
        ast.new_node(Token::ROOT),
        None,
        IndexMap::<_, _>::default(),
        IndexSet::<_>::default(),
    );
    let unknown = registry.get_native_type(JSTypeNative::UNKNOWN_TYPE);
    registry.declare_type(&ast, Some(global.as_ref()), "Foo", unknown);
    let local = create_static_typed_scope(
        ast.new_node(Token::BLOCK),
        Some(global),
        IndexMap::<_, _>::default(),
        IndexSet::<_>::default(),
    );
    let n = bang(&mut ast, "Foo");
    let type_ =
        registry.create_type_from_comment_node_with_location(&ast, n, "srcfile.js", Some(local));
    assert!(!type_.is_named_type(&registry));
}
// port: JSTypeRegistryTest#testCreateTypeFromCommentNode_createsNamedTypeIfLocalShadowsGlobalType
#[test]
fn test_create_type_from_comment_node_creates_named_type_if_local_shadows_global_type() {
    let (mut ast, mut registry) = set_up();
    let unknown = registry.get_native_type(JSTypeNative::UNKNOWN_TYPE);
    let global = create_static_typed_scope(
        ast.new_node(Token::ROOT),
        None,
        IndexMap::<_, _>::default(),
        IndexSet::<_>::default(),
    );
    registry.declare_type(&ast, Some(global.as_ref()), "Foo", unknown);
    let local = create_static_typed_scope(
        ast.new_node(Token::BLOCK),
        Some(global),
        IndexMap::<_, _>::default(),
        IndexSet::<_>::default(),
    );
    let slots = IndexMap::<_, _>::from_iter([(
        "Foo".into(),
        ScopedSlot {
            slot: SimpleSlot::new("Foo", unknown, true),
            scope: local.clone(),
        },
    )]);
    local
        .slots
        .set(slots)
        .unwrap_or_else(|_| panic!("slot map already initialized"));
    let n = bang(&mut ast, "Foo");
    let type_ =
        registry.create_type_from_comment_node_with_location(&ast, n, "srcfile.js", Some(local));
    assert!(type_.is_named_type(&registry));
}
// port: JSTypeRegistryTest#testNativeTypesAreUnique
#[test]
fn test_native_types_are_unique() {
    let (ast, mut registry) = set_up();
    for n1 in JSTypeNative::VALUES {
        for n2 in JSTypeNative::VALUES {
            let t1 = registry.get_native_type(n1);
            let t2 = registry.get_native_type(n2);
            if !t1.equals(&mut registry, &ast, t2) {
                continue;
            }
            assert_eq!(t1, t2);
            assert_eq!(n1, n2);
        }
    }
}
// port: JSTypeRegistryTest#testCreateTypeFromCommentNode_usesTopMostScopeOfName
#[test]
fn test_create_type_from_comment_node_uses_top_most_scope_of_name() {
    let (mut ast, mut registry) = set_up();
    let global = create_static_typed_scope(
        ast.new_node(Token::ROOT),
        None,
        IndexMap::<_, _>::default(),
        IndexSet::<_>::default(),
    );
    let unknown = registry.get_native_type(JSTypeNative::UNKNOWN_TYPE);
    registry.declare_type(&ast, Some(global.as_ref()), "Foo", unknown);
    let local = create_static_typed_scope(
        ast.new_node(Token::BLOCK),
        Some(global),
        IndexMap::<_, _>::default(),
        IndexSet::<_>::from_iter(["Foo".into()]),
    );
    let n = bang(&mut ast, "Foo");
    let type_ =
        registry.create_type_from_comment_node_with_location(&ast, n, "srcfile.js", Some(local));
    assert!(type_.is_named_type(&registry));
}
// port: JSTypeRegistryTest#testGetBuiltInType_Map
#[test]
fn test_get_built_in_type_map() {
    let (ast, mut registry) = set_up();
    let map_type = registry.get_native_object_type(JSTypeNative::MAP_TYPE);
    let global = registry.get_global_type(&ast, "Map");
    TypeSubject::assert_type(global).is_equal_to(&mut registry, &ast, map_type);
    let readonly_map_type = registry.get_native_object_type(JSTypeNative::READONLY_MAP_TYPE);
    assert_eq!(
        map_type
            .get_ctor_implemented_interfaces(&mut registry, &ast)
            .len(),
        1
    );
    let first =
        map_type.get_ctor_implemented_interfaces(&mut registry, &ast)[0].get_raw_type(&registry);
    assert!(first.equals(&mut registry, &ast, readonly_map_type));
    let param_list = map_type
        .get_constructor(&registry)
        .unwrap()
        .get_parameters(&registry);
    assert_eq!(param_list.len(), 1);
    assert!(param_list[0].is_optional());
    assert_eq!(
        param_list[0].get_jstype().to_string(&mut registry, &ast),
        "(Array<Array<(K|V)>>|Iterable<Array<(K|V)>,?,?>|null|undefined)"
    );
}

/// `new JSTypeRegistry(reporter)`: a registry whose resolver stays closed, reporting to a
/// TestErrorReporter the test verifies.
fn closed_registry_with_reporter(ast: &mut Ast) -> (JSTypeRegistry, Arc<Mutex<TestErrorReporter>>) {
    let reporter = Arc::new(Mutex::new(TestErrorReporter::new()));
    let registry = JSTypeRegistry::new(
        ast,
        Box::new(SharedTestErrorReporter(reporter.clone())),
        Vec::new(),
    );
    (registry, reporter)
}

// port: JSTypeRegistryTest#testCreateTypeFromCommentNode_internedBuiltinTypesAndTemplates_closedResolver
#[test]
fn test_create_type_from_comment_node_interned_builtin_types_and_templates_closed_resolver() {
    let mut ast = Ast::new();
    let (mut closed_registry, reporter) = closed_registry_with_reporter(&mut ast);
    let global_scope: Arc<dyn StaticTypedScope> = create_static_typed_scope(
        ast.new_node(Token::ROOT),
        None,
        IndexMap::<_, _>::default(),
        IndexSet::<_>::default(),
    );

    // Builtin generic specializations (non-null via BANG, nullable via bare STRINGLIT/QMARK,
    // optional).
    let arg = ast.new_string("string");
    let array = templatized_comment_node(&mut ast, "Array", &[arg]);
    let n = bang_node(&mut ast, array);
    let non_null_array_str = closed_registry.create_type_from_comment_node_with_location(
        &ast,
        n,
        "a.js",
        Some(global_scope.clone()),
    );
    let arg = ast.new_string("string");
    let n = templatized_comment_node(&mut ast, "Array", &[arg]);
    let nullable_array_str = closed_registry.create_type_from_comment_node_with_location(
        &ast,
        n,
        "b.js",
        Some(global_scope.clone()),
    );
    let arg = ast.new_string("string");
    let array = templatized_comment_node(&mut ast, "Array", &[arg]);
    let n = ast.new_node_with_child(Token::QMARK, array);
    let qmark_array_str = closed_registry.create_type_from_comment_node_with_location(
        &ast,
        n,
        "b.js",
        Some(global_scope.clone()),
    );
    let array = nullable_array_str_node(&mut ast);
    let n = ast.new_node_with_child(Token::EQUALS, array);
    let opt_array_str = closed_registry.create_type_from_comment_node_with_location(
        &ast,
        n,
        "b.js",
        Some(global_scope.clone()),
    );
    let arg = ast.new_node(Token::QMARK);
    let array = templatized_comment_node(&mut ast, "Array", &[arg]);
    let n = bang_node(&mut ast, array);
    let non_null_array_unknown = closed_registry.create_type_from_comment_node_with_location(
        &ast,
        n,
        "c.js",
        Some(global_scope.clone()),
    );
    let arg = ast.new_node(Token::QMARK);
    let n = templatized_comment_node(&mut ast, "Array", &[arg]);
    let array_unknown = closed_registry.create_type_from_comment_node_with_location(
        &ast,
        n,
        "c.js",
        Some(global_scope.clone()),
    );

    let array_type = closed_registry.get_native_object_type(JSTypeNative::ARRAY_TYPE);
    let string_type = closed_registry.get_native_type(JSTypeNative::STRING_TYPE);
    let expected = closed_registry.create_templatized_type(&ast, array_type, &[string_type]);
    TypeSubject::assert_type(non_null_array_str).is_equal_to(&mut closed_registry, &ast, expected);
    assert_eq!(
        non_null_array_str.to_string(&mut closed_registry, &ast),
        "Array<string>"
    );
    assert_eq!(
        non_null_array_str.to_annotation_string(&mut closed_registry, &ast, Nullability::EXPLICIT),
        "!Array<string>"
    );
    let expected = closed_registry.create_nullable_type(&ast, non_null_array_str);
    TypeSubject::assert_type(nullable_array_str).is_equal_to(&mut closed_registry, &ast, expected);
    TypeSubject::assert_type(qmark_array_str).is_equal_to(
        &mut closed_registry,
        &ast,
        nullable_array_str,
    );
    let expected = closed_registry.create_optional_type(&ast, nullable_array_str);
    TypeSubject::assert_type(opt_array_str).is_equal_to(&mut closed_registry, &ast, expected);
    let array_type = closed_registry.get_native_object_type(JSTypeNative::ARRAY_TYPE);
    let unknown_type = closed_registry.get_native_type(JSTypeNative::UNKNOWN_TYPE);
    let expected = closed_registry.create_templatized_type(&ast, array_type, &[unknown_type]);
    TypeSubject::assert_type(non_null_array_unknown).is_equal_to(
        &mut closed_registry,
        &ast,
        expected,
    );
    TypeSubject::assert_type(non_null_array_unknown).is_not_equal_to(
        &mut closed_registry,
        &ast,
        non_null_array_str,
    );
    assert_eq!(
        non_null_array_unknown.to_string(&mut closed_registry, &ast),
        "Array<?>"
    );
    assert_eq!(
        array_unknown.to_string(&mut closed_registry, &ast),
        "(Array<?>|null)"
    );

    // Repeated evaluation yields structurally equal types with identical template arguments.
    let arg = ast.new_string("string");
    let array = templatized_comment_node(&mut ast, "Array", &[arg]);
    let n = bang_node(&mut ast, array);
    let non_null_array_str2 =
        closed_registry.create_type_from_comment_node_with_location(&ast, n, "d.js", None);
    TypeSubject::assert_type(non_null_array_str2).is_equal_to(
        &mut closed_registry,
        &ast,
        non_null_array_str,
    );
    assert!(non_null_array_str2.is_resolved(&closed_registry));
    // containsExactlyElementsIn(...).inOrder(): element-wise JSType#equals, in order.
    let actual_values = non_null_array_str2
        .get_template_type_map(&closed_registry)
        .get_template_values()
        .to_vec();
    let expected_values = non_null_array_str
        .get_template_type_map(&closed_registry)
        .get_template_values()
        .to_vec();
    assert_eq!(actual_values.len(), expected_values.len());
    for (actual, expected) in actual_values.into_iter().zip(expected_values) {
        assert!(actual.equals(&mut closed_registry, &ast, expected));
    }

    // ReadonlyArray, Promise, IThenable, IIterableResult, ReadonlyMap, Map, and unions.
    let arg = ast.new_string("number");
    let readonly_array = templatized_comment_node(&mut ast, "ReadonlyArray", &[arg]);
    let n = bang_node(&mut ast, readonly_array);
    let readonly_arr_num = closed_registry.create_type_from_comment_node_with_location(
        &ast,
        n,
        "a.js",
        Some(global_scope.clone()),
    );
    assert_eq!(
        readonly_arr_num.to_string(&mut closed_registry, &ast),
        "ReadonlyArray<number>"
    );

    let arg = ast.new_string("string");
    let promise = templatized_comment_node(&mut ast, "Promise", &[arg]);
    let n = bang_node(&mut ast, promise);
    let promise_str = closed_registry.create_type_from_comment_node_with_location(
        &ast,
        n,
        "a.js",
        Some(global_scope.clone()),
    );
    assert_eq!(
        promise_str.to_string(&mut closed_registry, &ast),
        "Promise<string>"
    );

    let arg = ast.new_string("boolean");
    let ithenable = templatized_comment_node(&mut ast, "IThenable", &[arg]);
    let n = bang_node(&mut ast, ithenable);
    let ithenable_bool = closed_registry.create_type_from_comment_node_with_location(
        &ast,
        n,
        "a.js",
        Some(global_scope.clone()),
    );
    assert_eq!(
        ithenable_bool.to_string(&mut closed_registry, &ast),
        "IThenable<boolean>"
    );

    let arg = ast.new_string("number");
    let iter_result = templatized_comment_node(&mut ast, "IIterableResult", &[arg]);
    let n = bang_node(&mut ast, iter_result);
    let iter_result_num = closed_registry.create_type_from_comment_node_with_location(
        &ast,
        n,
        "a.js",
        Some(global_scope.clone()),
    );
    assert_eq!(
        iter_result_num.to_string(&mut closed_registry, &ast),
        "IIterableResult<number>"
    );

    let key = ast.new_string("string");
    let value = ast.new_string("number");
    let readonly_map = templatized_comment_node(&mut ast, "ReadonlyMap", &[key, value]);
    let n = bang_node(&mut ast, readonly_map);
    let readonly_map_str_num = closed_registry.create_type_from_comment_node_with_location(
        &ast,
        n,
        "a.js",
        Some(global_scope.clone()),
    );
    assert_eq!(
        readonly_map_str_num.to_string(&mut closed_registry, &ast),
        "ReadonlyMap<string,number>"
    );

    let key = ast.new_string("string");
    let arg = ast.new_string("string");
    let array = templatized_comment_node(&mut ast, "Array", &[arg]);
    let value = bang_node(&mut ast, array);
    let map = templatized_comment_node(&mut ast, "Map", &[key, value]);
    let n = bang_node(&mut ast, map);
    let nested_map = closed_registry.create_type_from_comment_node_with_location(
        &ast,
        n,
        "a.js",
        Some(global_scope.clone()),
    );
    assert_eq!(
        nested_map.to_string(&mut closed_registry, &ast),
        "Map<string,Array<string>>"
    );

    let union_node = ast.new_node(Token::PIPE);
    for name in [
        "string",
        "number",
        "boolean",
        "bigint",
        "null",
        "undefined",
        "symbol",
    ] {
        let child = ast.new_string(name);
        union_node.add_child_to_back(&mut ast, child);
    }
    let big_union = closed_registry.create_type_from_comment_node_with_location(
        &ast,
        union_node,
        "a.js",
        Some(global_scope.clone()),
    );
    assert_eq!(
        big_union.to_string(&mut closed_registry, &ast),
        "(bigint|boolean|null|number|string|symbol|undefined)"
    );

    let n = ast.new_node(Token::STAR);
    let actual = closed_registry.create_type_from_comment_node_with_location(
        &ast,
        n,
        "a.js",
        Some(global_scope.clone()),
    );
    let expected = closed_registry.get_native_type(JSTypeNative::ALL_TYPE);
    TypeSubject::assert_type(actual).is_equal_to(&mut closed_registry, &ast, expected);
    let n = ast.new_node(Token::QMARK);
    let actual = closed_registry.create_type_from_comment_node_with_location(
        &ast,
        n,
        "a.js",
        Some(global_scope.clone()),
    );
    let expected = closed_registry.get_native_type(JSTypeNative::UNKNOWN_TYPE);
    TypeSubject::assert_type(actual).is_equal_to(&mut closed_registry, &ast, expected);
    let n = ast.new_node(Token::EMPTY);
    let actual = closed_registry.create_type_from_comment_node_with_location(
        &ast,
        n,
        "a.js",
        Some(global_scope.clone()),
    );
    let expected = closed_registry.get_native_type(JSTypeNative::UNKNOWN_TYPE);
    TypeSubject::assert_type(actual).is_equal_to(&mut closed_registry, &ast, expected);
    let n = ast.new_string("null");
    let actual = closed_registry.create_type_from_comment_node_with_location(
        &ast,
        n,
        "a.js",
        Some(global_scope.clone()),
    );
    let expected = closed_registry.get_native_type(JSTypeNative::NULL_TYPE);
    TypeSubject::assert_type(actual).is_equal_to(&mut closed_registry, &ast, expected);
    // !null removes null from the type, yielding bottom (None).
    let null = ast.new_string("null");
    let n = bang_node(&mut ast, null);
    let actual = closed_registry.create_type_from_comment_node_with_location(
        &ast,
        n,
        "a.js",
        Some(global_scope.clone()),
    );
    let expected = closed_registry.get_native_type(JSTypeNative::NO_TYPE);
    TypeSubject::assert_type(actual).is_equal_to(&mut closed_registry, &ast, expected);
    let string = ast.new_string("string");
    let bang_string = bang_node(&mut ast, string);
    let n = ast.new_node_with_child(Token::QMARK, bang_string);
    let actual = closed_registry.create_type_from_comment_node_with_location(
        &ast,
        n,
        "a.js",
        Some(global_scope.clone()),
    );
    let string_type = closed_registry.get_native_type(JSTypeNative::STRING_TYPE);
    let expected = closed_registry.create_nullable_type(&ast, string_type);
    TypeSubject::assert_type(actual).is_equal_to(&mut closed_registry, &ast, expected);
    let string = ast.new_string("string");
    let qmark_string = ast.new_node_with_child(Token::QMARK, string);
    let n = bang_node(&mut ast, qmark_string);
    let actual = closed_registry.create_type_from_comment_node_with_location(
        &ast,
        n,
        "a.js",
        Some(global_scope),
    );
    let expected = closed_registry.get_native_type(JSTypeNative::STRING_TYPE);
    TypeSubject::assert_type(actual).is_equal_to(&mut closed_registry, &ast, expected);

    reporter
        .lock()
        .unwrap()
        .verify_has_encountered_all_warnings_and_errors();
}

// port: JSTypeRegistryTest#testCreateTypeFromCommentNode_templateScopeShadowing_doesNotLeakCachedBuiltins
#[test]
fn test_create_type_from_comment_node_template_scope_shadowing_does_not_leak_cached_builtins() {
    let mut ast = Ast::new();
    let (mut closed_registry, reporter) = closed_registry_with_reporter(&mut ast);
    let global_scope: Arc<dyn StaticTypedScope> = create_static_typed_scope(
        ast.new_node(Token::ROOT),
        None,
        IndexMap::<_, _>::default(),
        IndexSet::<_>::default(),
    );

    // Warm builtin Array evaluation first.
    let arg = ast.new_string("string");
    let array = templatized_comment_node(&mut ast, "Array", &[arg]);
    let n = bang_node(&mut ast, array);
    let builtin_array_str = closed_registry.create_type_from_comment_node_with_location(
        &ast,
        n,
        "a.js",
        Some(global_scope.clone()),
    );
    assert!(builtin_array_str.is_templatized_type(&closed_registry));

    // Shadow "Array" via @template in SyntheticTemplateScope.
    let template_array = closed_registry.create_template_type(&ast, "Array");
    let template_scope =
        closed_registry.create_scope_with_templates(global_scope.clone(), vec![template_array]);

    let n = ast.new_string("Array");
    let shadowed_bare = closed_registry.create_type_from_comment_node_with_location(
        &ast,
        n,
        "a.js",
        Some(template_scope.clone()),
    );
    let arg = ast.new_string("string");
    let array = templatized_comment_node(&mut ast, "Array", &[arg]);
    let n = bang_node(&mut ast, array);
    let shadowed_with_args = closed_registry.create_type_from_comment_node_with_location(
        &ast,
        n,
        "a.js",
        Some(template_scope),
    );
    TypeSubject::assert_type(shadowed_bare).is_equal_to(&mut closed_registry, &ast, template_array);
    TypeSubject::assert_type(shadowed_with_args).is_equal_to(
        &mut closed_registry,
        &ast,
        template_array,
    );

    // Shadow "Promise" via typeOfThis template key map.
    let template_promise = closed_registry.create_template_type(&ast, "Promise");
    let owner_this;
    {
        let mut closer = closed_registry.get_resolver().open_for_definition();
        owner_this = FunctionTypeBuilder::new()
            .for_constructor()
            .with_name("PromiseOwner")
            .with_template_keys(&mut closed_registry, &ast, vec![template_promise])
            .build(&mut closed_registry, &ast)
            .get_instance_type(&closed_registry)
            .unwrap();
        closer.close(&mut closed_registry, &ast);
    }
    let this_scope =
        create_scope_with_type_of_this(&mut ast, global_scope.clone(), move || Some(owner_this));
    let arg = ast.new_string("string");
    let promise = templatized_comment_node(&mut ast, "Promise", &[arg]);
    let n = bang_node(&mut ast, promise);
    let shadowed_this_promise = closed_registry.create_type_from_comment_node_with_location(
        &ast,
        n,
        "a.js",
        Some(this_scope),
    );
    TypeSubject::assert_type(shadowed_this_promise).is_equal_to(
        &mut closed_registry,
        &ast,
        template_promise,
    );

    // Shadowing must not leak back to clean global scope.
    let arg = ast.new_string("string");
    let array = templatized_comment_node(&mut ast, "Array", &[arg]);
    let n = bang_node(&mut ast, array);
    let clean_again = closed_registry.create_type_from_comment_node_with_location(
        &ast,
        n,
        "a.js",
        Some(global_scope),
    );
    TypeSubject::assert_type(clean_again).is_equal_to(
        &mut closed_registry,
        &ast,
        builtin_array_str,
    );

    reporter
        .lock()
        .unwrap()
        .verify_has_encountered_all_warnings_and_errors();
}

// port: JSTypeRegistryTest#testCreateTypeFromCommentNode_localScopeAndNonNullableShadowing
#[test]
fn test_create_type_from_comment_node_local_scope_and_non_nullable_shadowing() {
    let mut ast = Ast::new();
    let (mut closed_registry, reporter) = closed_registry_with_reporter(&mut ast);
    let global_scope = create_static_typed_scope(
        ast.new_node(Token::ROOT),
        None,
        IndexMap::<_, _>::default(),
        IndexSet::<_>::default(),
    );

    let arg = ast.new_string("string");
    let n = templatized_comment_node(&mut ast, "Promise", &[arg]);
    let global_promise = closed_registry.create_type_from_comment_node_with_location(
        &ast,
        n,
        "a.js",
        Some(global_scope.clone()),
    );
    assert_eq!(
        global_promise.to_string(&mut closed_registry, &ast),
        "(Promise<string>|null)"
    );

    // Local slot shadowing built-in Array must produce NamedType, not builtin Array.
    let local_scope = create_static_typed_scope(
        ast.new_node(Token::BLOCK),
        Some(global_scope.clone()),
        IndexMap::<_, _>::default(),
        IndexSet::<_>::default(),
    );
    let unknown = closed_registry.get_native_type(JSTypeNative::UNKNOWN_TYPE);
    let slots = IndexMap::<_, _>::from_iter([(
        "Array".into(),
        ScopedSlot {
            slot: SimpleSlot::new("Array", unknown, true),
            scope: local_scope.clone(),
        },
    )]);
    local_scope
        .slots
        .set(slots)
        .unwrap_or_else(|_| panic!("slot map already initialized"));
    reporter.lock().unwrap().expect_all_warnings(&[concat!(
        "Bad type annotation. Unknown type Array\n",
        "It's possible that 'Array' refers to a value, not a type."
    )]);
    let arg = ast.new_string("string");
    let array = templatized_comment_node(&mut ast, "Array", &[arg]);
    let n = bang_node(&mut ast, array);
    let shadowed_local = closed_registry.create_type_from_comment_node_with_location(
        &ast,
        n,
        "local.js",
        Some(local_scope),
    );
    assert!(shadowed_local.is_named_type(&closed_registry));

    // Registering a non-nullable name must change subsequent un-banged evaluations.
    closed_registry.identify_non_nullable_name(&ast, None, "Promise");
    let arg = ast.new_string("string");
    let n = templatized_comment_node(&mut ast, "Promise", &[arg]);
    let non_nullable_promise = closed_registry.create_type_from_comment_node_with_location(
        &ast,
        n,
        "b.js",
        Some(global_scope),
    );
    assert_eq!(
        non_nullable_promise.to_string(&mut closed_registry, &ast),
        "Promise<string>"
    );

    reporter
        .lock()
        .unwrap()
        .verify_has_encountered_all_warnings_and_errors();
}

// port: JSTypeRegistryTest#testCreateTypeFromCommentNode_repeatedTooManyTemplateParametersEmitsAllWarnings
#[test]
fn test_create_type_from_comment_node_repeated_too_many_template_parameters_emits_all_warnings() {
    let mut ast = Ast::new();
    let warning_reporter = Arc::new(Mutex::new(TestErrorReporter::new()));
    let expected = "Too many template parameters\nFound 2, required at most 1";
    warning_reporter
        .lock()
        .unwrap()
        .expect_all_warnings(&[expected, expected]);
    let mut warn_registry = JSTypeRegistry::new(
        &mut ast,
        Box::new(SharedTestErrorReporter(warning_reporter.clone())),
        Vec::new(),
    );

    let first_extra = ast.new_string("number");
    first_extra.set_lineno_charno(&mut ast, 10, 20);
    let first_array = ast.new_string("Array");
    let string = ast.new_string("string");
    let block = ast.new_node_with_children2(Token::BLOCK, string, first_extra);
    first_array.add_child_to_front(&mut ast, block);

    let second_extra = ast.new_string("number");
    second_extra.set_lineno_charno(&mut ast, 25, 4);
    let second_array = ast.new_string("Array");
    let string = ast.new_string("string");
    let block = ast.new_node_with_children2(Token::BLOCK, string, second_extra);
    second_array.add_child_to_front(&mut ast, block);

    let n = bang_node(&mut ast, first_array);
    let t1 = warn_registry.create_type_from_comment_node_with_location(&ast, n, "warn.js", None);
    let n = bang_node(&mut ast, second_array);
    let t2 = warn_registry.create_type_from_comment_node_with_location(&ast, n, "warn.js", None);

    TypeSubject::assert_type(t1).is_equal_to(&mut warn_registry, &ast, t2);
    assert_eq!(t1.to_string(&mut warn_registry, &ast), "Array<string>");
    warning_reporter
        .lock()
        .unwrap()
        .verify_has_encountered_all_warnings_and_errors();
}

// port: JSTypeRegistryTest#testCreateTypeFromCommentNode_recordTypePreservesDistinctPropertyNodes
#[test]
fn test_create_type_from_comment_node_record_type_preserves_distinct_property_nodes() {
    let mut ast = Ast::new();
    let (mut closed_registry, reporter) = closed_registry_with_reporter(&mut ast);

    let prop_node1 = ast.new_string("a");
    prop_node1.set_lineno_charno(&mut ast, 10, 3);
    let string = ast.new_string("string");
    let colon = ast.new_node_with_children2(Token::COLON, prop_node1, string);
    let lb = ast.new_node_with_child(Token::LB, colon);
    let rec_node1 = ast.new_node_with_child(Token::LC, lb);

    let prop_node2 = ast.new_string("a");
    prop_node2.set_lineno_charno(&mut ast, 20, 3);
    let string = ast.new_string("string");
    let colon = ast.new_node_with_children2(Token::COLON, prop_node2, string);
    let lb = ast.new_node_with_child(Token::LB, colon);
    let rec_node2 = ast.new_node_with_child(Token::LC, lb);

    let r1 = closed_registry
        .create_type_from_comment_node_with_location(&ast, rec_node1, "rec.js", None);
    let r2 = closed_registry
        .create_type_from_comment_node_with_location(&ast, rec_node2, "rec.js", None);

    TypeSubject::assert_type(r1).is_equal_to(&mut closed_registry, &ast, r2);
    // isSameInstanceAs: Node identity is NodeId equality.
    assert_eq!(
        r1.to_maybe_record_type(&closed_registry)
            .unwrap()
            .get_property_node(&mut closed_registry, &ast, "a"),
        Some(prop_node1)
    );
    assert_eq!(
        r2.to_maybe_record_type(&closed_registry)
            .unwrap()
            .get_property_node(&mut closed_registry, &ast, "a"),
        Some(prop_node2)
    );
    assert_ne!(
        r2.to_maybe_record_type(&closed_registry)
            .unwrap()
            .get_property_node(&mut closed_registry, &ast, "a"),
        Some(prop_node1)
    );
    reporter
        .lock()
        .unwrap()
        .verify_has_encountered_all_warnings_and_errors();
}

// port: JSTypeRegistryTest#testCreateTypeFromCommentNode_unionPreservesInsertionOrder
#[test]
fn test_create_type_from_comment_node_union_preserves_insertion_order() {
    let mut ast = Ast::new();
    let (mut closed_registry, reporter) = closed_registry_with_reporter(&mut ast);

    let void_type = closed_registry.get_native_type(JSTypeNative::VOID_TYPE);
    let null_type = closed_registry.get_native_type(JSTypeNative::NULL_TYPE);
    let string_type = closed_registry.get_native_type(JSTypeNative::STRING_TYPE);
    let number_type = closed_registry.get_native_type(JSTypeNative::NUMBER_TYPE);
    let boolean_type = closed_registry.get_native_type(JSTypeNative::BOOLEAN_TYPE);
    let big_int_type = closed_registry.get_native_type(JSTypeNative::BIGINT_TYPE);

    // 2-way, 3-way, and 4-way permutations preserve exact alternate insertion order.
    assert_ordered_union_pair(
        &mut closed_registry,
        &mut ast,
        |ast| {
            let void = ast.new_node(Token::VOID);
            let string = ast.new_string("string");
            pipe_node(ast, &[void, string])
        },
        |ast| {
            let string = ast.new_string("string");
            let void = ast.new_node(Token::VOID);
            pipe_node(ast, &[string, void])
        },
        &[void_type, string_type],
        &[string_type, void_type],
    );
    assert_ordered_union_pair(
        &mut closed_registry,
        &mut ast,
        |ast| {
            let null = ast.new_string("null");
            let void = ast.new_node(Token::VOID);
            pipe_node(ast, &[null, void])
        },
        |ast| {
            let void = ast.new_node(Token::VOID);
            let null = ast.new_string("null");
            pipe_node(ast, &[void, null])
        },
        &[null_type, void_type],
        &[void_type, null_type],
    );
    let null = ast.new_string("null");
    let void = ast.new_node(Token::VOID);
    let n = pipe_node(&mut ast, &[null, void]);
    assert_eq!(
        eval_comment(&mut closed_registry, &ast, n),
        closed_registry.get_native_type(JSTypeNative::NULL_VOID)
    );

    assert_ordered_union_pair(
        &mut closed_registry,
        &mut ast,
        |ast| pipe_strings(ast, &["string", "number", "boolean"]),
        |ast| pipe_strings(ast, &["boolean", "number", "string"]),
        &[string_type, number_type, boolean_type],
        &[boolean_type, number_type, string_type],
    );
    assert_ordered_union_pair(
        &mut closed_registry,
        &mut ast,
        |ast| pipe_strings(ast, &["string", "number", "boolean", "bigint"]),
        |ast| pipe_strings(ast, &["bigint", "boolean", "number", "string"]),
        &[string_type, number_type, boolean_type, big_int_type],
        &[big_int_type, boolean_type, number_type, string_type],
    );

    // Non-adjacent duplicate templatized types match UnionType.Builder Case 7a exact order.
    let array_of_string = bang_generic(&mut ast, "Array", &["string"]);
    let array_of_number = bang_generic(&mut ast, "Array", &["number"]);
    let string = ast.new_string("string");
    let array_of_string_again = bang_generic(&mut ast, "Array", &["string"]);
    let case7a_node = pipe_node(
        &mut ast,
        &[
            array_of_string,
            array_of_number,
            string,
            array_of_string_again,
        ],
    );
    let array_type = closed_registry.get_native_object_type(JSTypeNative::ARRAY_TYPE);
    let unknown_type = closed_registry.get_native_type(JSTypeNative::UNKNOWN_TYPE);
    let array_unknown = closed_registry.create_templatized_type(&ast, array_type, &[unknown_type]);
    let case7a_type = eval_comment(&mut closed_registry, &ast, case7a_node);
    let alternates = alternates_of(&mut closed_registry, &ast, case7a_type);
    assert_contains_exactly_in_order(
        &mut closed_registry,
        &ast,
        &alternates,
        &[string_type, array_unknown],
    );
    assert_eq!(
        eval_comment(&mut closed_registry, &ast, case7a_node),
        case7a_type
    );

    reporter
        .lock()
        .unwrap()
        .verify_has_encountered_all_warnings_and_errors();
}

// port: JSTypeRegistryTest#assertOrderedUnionPair
fn assert_ordered_union_pair(
    registry: &mut JSTypeRegistry,
    ast: &mut Ast,
    forward_node: impl Fn(&mut Ast) -> NodeId,
    reverse_node: impl Fn(&mut Ast) -> NodeId,
    expected_forward_alts: &[TypeId],
    expected_reverse_alts: &[TypeId],
) {
    let n = forward_node(ast);
    let forward = eval_comment(registry, ast, n);
    let n = reverse_node(ast);
    let reverse = eval_comment(registry, ast, n);
    let alternates = alternates_of(registry, ast, forward);
    assert_contains_exactly_in_order(registry, ast, &alternates, expected_forward_alts);
    let alternates = alternates_of(registry, ast, reverse);
    assert_contains_exactly_in_order(registry, ast, &alternates, expected_reverse_alts);
    assert_ne!(reverse, forward);
    let n = forward_node(ast);
    assert_eq!(eval_comment(registry, ast, n), forward);
    let n = reverse_node(ast);
    assert_eq!(eval_comment(registry, ast, n), reverse);
}

// port: JSTypeRegistryTest#testCreateTypeFromCommentNode_openEpochDefersResolutionUntilClose
#[test]
fn test_create_type_from_comment_node_open_epoch_defers_resolution_until_close() {
    let mut ast = Ast::new();
    let (mut closed_registry, reporter) = closed_registry_with_reporter(&mut ast);

    // 1. Pre-open CLOSED epoch evaluates built-in generics and unions in resolved state.
    let n = bang_generic(&mut ast, "Array", &["string"]);
    let pre_open_array_str = eval_comment(&mut closed_registry, &ast, n);
    let n = pipe_strings(&mut ast, &["string", "number"]);
    let pre_open_union = eval_comment(&mut closed_registry, &ast, n);
    let n = bang_generic(&mut ast, "Map", &["string", "number"]);
    let pre_open_map = eval_comment(&mut closed_registry, &ast, n);
    assert!(pre_open_array_str.is_resolved(&closed_registry));
    assert!(pre_open_union.is_resolved(&closed_registry));
    assert!(pre_open_map.is_resolved(&closed_registry));
    let n = bang_generic(&mut ast, "Array", &["string"]);
    assert_eq!(
        eval_comment(&mut closed_registry, &ast, n),
        pre_open_array_str
    );
    let n = pipe_strings(&mut ast, &["string", "number"]);
    assert_eq!(eval_comment(&mut closed_registry, &ast, n), pre_open_union);
    let n = bang_generic(&mut ast, "Map", &["string", "number"]);
    assert_eq!(eval_comment(&mut closed_registry, &ast, n), pre_open_map);

    // 2. Inside openForDefinition(), newly constructed types remain unresolved until Closer.close()
    // and are distinct instances from pre-open CLOSED types.
    let open_array_str;
    let open_union;
    let open_map;
    {
        let mut closer = closed_registry.get_resolver().open_for_definition();
        let n = bang_generic(&mut ast, "Array", &["string"]);
        open_array_str = eval_comment(&mut closed_registry, &ast, n);
        let n = pipe_strings(&mut ast, &["string", "number"]);
        open_union = eval_comment(&mut closed_registry, &ast, n);
        let n = bang_generic(&mut ast, "Map", &["string", "number"]);
        open_map = eval_comment(&mut closed_registry, &ast, n);

        assert!(!open_array_str.is_resolved(&closed_registry));
        assert!(!open_union.is_resolved(&closed_registry));
        assert!(!open_map.is_resolved(&closed_registry));
        assert_ne!(open_array_str, pre_open_array_str);
        assert_ne!(open_union, pre_open_union);
        assert_ne!(open_map, pre_open_map);

        let n = bang_generic(&mut ast, "Array", &["string"]);
        assert_eq!(eval_comment(&mut closed_registry, &ast, n), open_array_str);
        let n = pipe_strings(&mut ast, &["string", "number"]);
        assert_eq!(eval_comment(&mut closed_registry, &ast, n), open_union);
        let n = bang_generic(&mut ast, "Map", &["string", "number"]);
        assert_eq!(eval_comment(&mut closed_registry, &ast, n), open_map);
        closer.close(&mut closed_registry, &ast);
    }

    // 3. Completing Closer.close() resolves the OPEN types, and subsequent CLOSED evaluations
    // construct resolved instances distinct from the OPEN-epoch instances.
    assert!(open_array_str.is_resolved(&closed_registry));
    assert!(open_union.is_resolved(&closed_registry));
    assert!(open_map.is_resolved(&closed_registry));
    let n = bang_generic(&mut ast, "Array", &["string"]);
    let post_close_array_str = eval_comment(&mut closed_registry, &ast, n);
    let n = pipe_strings(&mut ast, &["string", "number"]);
    let post_close_union = eval_comment(&mut closed_registry, &ast, n);
    let n = bang_generic(&mut ast, "Map", &["string", "number"]);
    let post_close_map = eval_comment(&mut closed_registry, &ast, n);

    assert!(post_close_array_str.is_resolved(&closed_registry));
    assert_ne!(post_close_array_str, open_array_str);
    assert_ne!(post_close_array_str, pre_open_array_str);
    assert_ne!(post_close_union, open_union);
    assert_ne!(post_close_union, pre_open_union);
    assert_ne!(post_close_map, open_map);
    assert_ne!(post_close_map, pre_open_map);

    let n = bang_generic(&mut ast, "Array", &["string"]);
    assert_eq!(
        eval_comment(&mut closed_registry, &ast, n),
        post_close_array_str
    );
    let n = pipe_strings(&mut ast, &["string", "number"]);
    assert_eq!(
        eval_comment(&mut closed_registry, &ast, n),
        post_close_union
    );
    let n = bang_generic(&mut ast, "Map", &["string", "number"]);
    assert_eq!(eval_comment(&mut closed_registry, &ast, n), post_close_map);

    reporter
        .lock()
        .unwrap()
        .verify_has_encountered_all_warnings_and_errors();
}

// port: JSTypeRegistryTest#testCreateTypeFromCommentNode_scopeShadowingOverridesBuiltinsWithoutLeaking
#[test]
fn test_create_type_from_comment_node_scope_shadowing_overrides_builtins_without_leaking() {
    let mut ast = Ast::new();
    let (mut closed_registry, reporter) = closed_registry_with_reporter(&mut ast);
    let global_scope: Arc<dyn StaticTypedScope> = create_static_typed_scope(
        ast.new_node(Token::ROOT),
        None,
        IndexMap::<_, _>::default(),
        IndexSet::<_>::default(),
    );

    // Define a distinct nominal type to shadow built-in Array in a local type scope.
    let local_nominal_array;
    {
        let mut closer = closed_registry.get_resolver().open_for_definition();
        let template_e = closed_registry.create_template_type(&ast, "E");
        local_nominal_array = FunctionTypeBuilder::new()
            .for_constructor()
            .with_name("LocalArrayClass")
            .with_template_keys(&mut closed_registry, &ast, vec![template_e])
            .build(&mut closed_registry, &ast)
            .get_instance_type(&closed_registry)
            .unwrap();
        closer.close(&mut closed_registry, &ast);
    }

    let n = bang_generic(&mut ast, "Array", &["string"]);
    let global_array_str =
        eval_comment_in_scope(&mut closed_registry, &ast, n, Some(global_scope.clone()));
    let n = bang_generic(&mut ast, "Array", &["string"]);
    assert_eq!(
        eval_comment_in_scope(&mut closed_registry, &ast, n, Some(global_scope.clone())),
        global_array_str
    );

    // Local nominal type declaration shadowing Array resolves to the local nominal type.
    let local_type_scope = create_static_typed_scope(
        ast.new_node(Token::BLOCK),
        Some(global_scope.clone()),
        IndexMap::<_, _>::default(),
        IndexSet::<_>::from_iter(["Array".into()]),
    );
    closed_registry.declare_type_for_exact_scope(
        &ast,
        Some(local_type_scope.as_ref()),
        "Array",
        local_nominal_array,
    );
    let n = bang_generic(&mut ast, "Array", &["string"]);
    let from_local_type_scope =
        eval_comment_in_scope(&mut closed_registry, &ast, n, Some(local_type_scope));
    assert_eq!(
        from_local_type_scope.to_string(&mut closed_registry, &ast),
        "LocalArrayClass<string>"
    );
    assert_eq!(
        TemplatizedType::get_referenced_type(
            from_local_type_scope
                .to_maybe_templatized_type(&closed_registry)
                .unwrap(),
            &closed_registry
        ),
        local_nominal_array
    );
    assert_ne!(from_local_type_scope, global_array_str);

    // Clean globalScope continues resolving to built-in types without contamination.
    let n = bang_generic(&mut ast, "Array", &["string"]);
    assert_eq!(
        eval_comment_in_scope(&mut closed_registry, &ast, n, Some(global_scope)),
        global_array_str
    );

    reporter
        .lock()
        .unwrap()
        .verify_has_encountered_all_warnings_and_errors();
}

// port: JSTypeRegistryTest#testCreateTypeFromCommentNode_excessTemplateArgumentsEmitWarningsAndTruncateType
#[test]
fn test_create_type_from_comment_node_excess_template_arguments_emit_warnings_and_truncate_type() {
    let mut ast = Ast::new();
    let reporter = Arc::new(Mutex::new(TestErrorReporter::new()));
    reporter.lock().unwrap().expect_all_warnings(&[
        "Too many template parameters\nFound 2, required at most 1",
        "Too many template parameters\nFound 2, required at most 1",
        "Too many template parameters\nFound 3, required at most 2",
    ]);
    let mut closed_registry = JSTypeRegistry::new(
        &mut ast,
        Box::new(SharedTestErrorReporter(reporter.clone())),
        Vec::new(),
    );

    let n = bang_generic(&mut ast, "Array", &["string"]);
    let canonical_array_str = eval_comment(&mut closed_registry, &ast, n);
    let n = bang_generic(&mut ast, "Map", &["string", "number"]);
    let canonical_map_str_num = eval_comment(&mut closed_registry, &ast, n);

    let extra_arg1 = ast.new_string("number");
    extra_arg1.set_lineno_charno(&mut ast, 10, 15);
    let extra_arg2 = ast.new_string("boolean");
    extra_arg2.set_lineno_charno(&mut ast, 20, 15);
    let extra_map_arg = ast.new_string("boolean");
    extra_map_arg.set_lineno_charno(&mut ast, 30, 22);

    let string = ast.new_string("string");
    let array = templatized_comment_node(&mut ast, "Array", &[string, extra_arg1]);
    let n = bang_node(&mut ast, array);
    let extra_array1 = eval_comment(&mut closed_registry, &ast, n);
    let string = ast.new_string("string");
    let array = templatized_comment_node(&mut ast, "Array", &[string, extra_arg2]);
    let n = bang_node(&mut ast, array);
    let extra_array2 = eval_comment(&mut closed_registry, &ast, n);
    let string = ast.new_string("string");
    let number = ast.new_string("number");
    let map = templatized_comment_node(&mut ast, "Map", &[string, number, extra_map_arg]);
    let n = bang_node(&mut ast, map);
    let extra_map = eval_comment(&mut closed_registry, &ast, n);

    assert_eq!(extra_array1, canonical_array_str);
    assert_eq!(extra_array2, canonical_array_str);
    assert_eq!(extra_map, canonical_map_str_num);
    reporter
        .lock()
        .unwrap()
        .verify_has_encountered_all_warnings_and_errors();
}

// port: JSTypeRegistryTest#testCreateTypeFromCommentNode_optionalNullableApisAndDuplicateUnionsPreserveOrder
#[test]
fn test_create_type_from_comment_node_optional_nullable_apis_and_duplicate_unions_preserve_order() {
    let mut ast = Ast::new();
    let (mut closed_registry, reporter) = closed_registry_with_reporter(&mut ast);

    let string_type = closed_registry.get_native_type(JSTypeNative::STRING_TYPE);
    let number_type = closed_registry.get_native_type(JSTypeNative::NUMBER_TYPE);
    let void_type = closed_registry.get_native_type(JSTypeNative::VOID_TYPE);
    let null_type = closed_registry.get_native_type(JSTypeNative::NULL_TYPE);
    let array_type = closed_registry.get_native_object_type(JSTypeNative::ARRAY_TYPE);
    let array_of_string = closed_registry.create_templatized_type(&ast, array_type, &[string_type]);

    // Direct createOptionalType, createNullableType, and createOptionalNullableType match
    // equivalent JSDoc comment evaluations and alternate ordering.
    let opt_str1 = closed_registry.create_optional_type(&ast, string_type);
    let opt_str2 = closed_registry.create_optional_type(&ast, string_type);
    let string = ast.new_string("string");
    let n = ast.new_node_with_child(Token::EQUALS, string);
    let opt_str_comment = eval_comment(&mut closed_registry, &ast, n);
    assert_eq!(opt_str2, opt_str1);
    assert_eq!(opt_str_comment, opt_str1);
    let alternates = alternates_of(&mut closed_registry, &ast, opt_str_comment);
    assert_contains_exactly_in_order(
        &mut closed_registry,
        &ast,
        &alternates,
        &[string_type, void_type],
    );

    let nullable_arr1 = closed_registry.create_nullable_type(&ast, array_of_string);
    let nullable_arr2 = closed_registry.create_nullable_type(&ast, array_of_string);
    let n = nullable_array_str_node(&mut ast);
    let nullable_arr_comment = eval_comment(&mut closed_registry, &ast, n);
    assert_eq!(nullable_arr2, nullable_arr1);
    assert_eq!(nullable_arr_comment, nullable_arr1);

    let opt_null_str1 = closed_registry.create_optional_nullable_type(&ast, string_type);
    let opt_null_str2 = closed_registry.create_optional_nullable_type(&ast, string_type);
    let string = ast.new_string("string");
    let void = ast.new_node(Token::VOID);
    let null = ast.new_string("null");
    let n = pipe_node(&mut ast, &[string, void, null]);
    let opt_null_str_comment = eval_comment(&mut closed_registry, &ast, n);
    assert_eq!(opt_null_str2, opt_null_str1);
    assert_eq!(opt_null_str_comment, opt_null_str1);
    let alternates = alternates_of(&mut closed_registry, &ast, opt_null_str_comment);
    assert_contains_exactly_in_order(
        &mut closed_registry,
        &ast,
        &alternates,
        &[string_type, void_type, null_type],
    );

    let opt_null_arr1 = closed_registry.create_optional_nullable_type(&ast, array_of_string);
    let opt_null_arr2 = closed_registry.create_optional_nullable_type(&ast, array_of_string);
    assert_eq!(opt_null_arr2, opt_null_arr1);

    // 3-way unions with duplicate alternates collapse to exact 2-way insertion order (or the
    // single alternate when all 3 are identical).
    let n = pipe_strings(&mut ast, &["string", "number"]);
    let str_or_num = eval_comment(&mut closed_registry, &ast, n);
    assert_eq!(
        closed_registry.create_union_type(&ast, &[string_type, number_type]),
        str_or_num
    );
    let alternates = alternates_of(&mut closed_registry, &ast, str_or_num);
    assert_contains_exactly_in_order(
        &mut closed_registry,
        &ast,
        &alternates,
        &[string_type, number_type],
    );

    let duplicate_union_nodes = [
        pipe_strings(&mut ast, &["string", "string", "number"]),
        pipe_strings(&mut ast, &["string", "number", "number"]),
        pipe_strings(&mut ast, &["string", "number", "string"]),
    ];
    for duplicate_union_node in duplicate_union_nodes {
        let collapsed = eval_comment(&mut closed_registry, &ast, duplicate_union_node);
        assert_eq!(collapsed, str_or_num);
        let alternates = alternates_of(&mut closed_registry, &ast, collapsed);
        assert_contains_exactly_in_order(
            &mut closed_registry,
            &ast,
            &alternates,
            &[string_type, number_type],
        );
    }

    let n = pipe_strings(&mut ast, &["string", "string", "string"]);
    assert_eq!(eval_comment(&mut closed_registry, &ast, n), string_type);
    assert_eq!(
        closed_registry.create_union_type(&ast, &[string_type, number_type, number_type]),
        str_or_num
    );
    assert_eq!(
        closed_registry.create_union_type(&ast, &[string_type, number_type, string_type]),
        str_or_num
    );

    reporter
        .lock()
        .unwrap()
        .verify_has_encountered_all_warnings_and_errors();
}

// port: JSTypeRegistryTest#testCreateTypeFromCommentNode_multiParameterGenericsPreserveArgumentOrder
#[test]
fn test_create_type_from_comment_node_multi_parameter_generics_preserve_argument_order() {
    let mut ast = Ast::new();
    let (mut closed_registry, reporter) = closed_registry_with_reporter(&mut ast);

    let map_base = closed_registry.get_native_object_type(JSTypeNative::MAP_TYPE);
    let readonly_map_base = closed_registry.get_native_object_type(JSTypeNative::READONLY_MAP_TYPE);
    let array_base = closed_registry.get_native_object_type(JSTypeNative::ARRAY_TYPE);
    let string_type = closed_registry.get_native_type(JSTypeNative::STRING_TYPE);
    let number_type = closed_registry.get_native_type(JSTypeNative::NUMBER_TYPE);
    let unknown_type = closed_registry.get_native_type(JSTypeNative::UNKNOWN_TYPE);

    let n = bang_generic(&mut ast, "Map", &["string", "number"]);
    let map_str_num_from_comment1 = eval_comment(&mut closed_registry, &ast, n);
    let n = bang_generic(&mut ast, "Map", &["string", "number"]);
    let map_str_num_from_comment2 = eval_comment(&mut closed_registry, &ast, n);
    let map_str_num_from_api =
        closed_registry.create_templatized_type(&ast, map_base, &[string_type, number_type]);
    let n = bang_generic(&mut ast, "Map", &["number", "string"]);
    let map_num_str_from_comment = eval_comment(&mut closed_registry, &ast, n);

    assert_eq!(map_str_num_from_comment2, map_str_num_from_comment1);
    assert_eq!(map_str_num_from_api, map_str_num_from_comment1);
    TypeSubject::assert_type(map_num_str_from_comment).is_not_equal_to(
        &mut closed_registry,
        &ast,
        map_str_num_from_comment1,
    );
    assert_ne!(map_num_str_from_comment, map_str_num_from_comment1);

    // Nested 2-parameter ReadonlyMap<string, !Array<number>> and wildcard Map<?, ?>.
    let array_of_number = closed_registry.create_templatized_type(&ast, array_base, &[number_type]);
    let string = ast.new_string("string");
    let array = bang_generic(&mut ast, "Array", &["number"]);
    let readonly_map = templatized_comment_node(&mut ast, "ReadonlyMap", &[string, array]);
    let n = bang_node(&mut ast, readonly_map);
    let readonly_map_nested_comment = eval_comment(&mut closed_registry, &ast, n);
    let readonly_map_nested_api = closed_registry.create_templatized_type(
        &ast,
        readonly_map_base,
        &[string_type, array_of_number],
    );
    assert_eq!(readonly_map_nested_api, readonly_map_nested_comment);

    let key = ast.new_node(Token::QMARK);
    let value = ast.new_node(Token::QMARK);
    let map = templatized_comment_node(&mut ast, "Map", &[key, value]);
    let n = bang_node(&mut ast, map);
    let map_wildcard_comment1 = eval_comment(&mut closed_registry, &ast, n);
    let key = ast.new_node(Token::QMARK);
    let value = ast.new_node(Token::QMARK);
    let map = templatized_comment_node(&mut ast, "Map", &[key, value]);
    let n = bang_node(&mut ast, map);
    let map_wildcard_comment2 = eval_comment(&mut closed_registry, &ast, n);
    let map_wildcard_api =
        closed_registry.create_templatized_type(&ast, map_base, &[unknown_type, unknown_type]);
    assert_eq!(map_wildcard_comment2, map_wildcard_comment1);
    assert_eq!(map_wildcard_api, map_wildcard_comment1);

    reporter
        .lock()
        .unwrap()
        .verify_has_encountered_all_warnings_and_errors();
}

// port: JSTypeRegistryTest#testCreateTypeFromCommentNode_scalarNativeUnionsMatchCanonicalAlternates
#[test]
fn test_create_type_from_comment_node_scalar_native_unions_match_canonical_alternates() {
    let mut ast = Ast::new();
    let (mut closed_registry, reporter) = closed_registry_with_reporter(&mut ast);

    let number_type = closed_registry.get_native_type(JSTypeNative::NUMBER_TYPE);
    let string_type = closed_registry.get_native_type(JSTypeNative::STRING_TYPE);
    let boolean_type = closed_registry.get_native_type(JSTypeNative::BOOLEAN_TYPE);
    let symbol_type = closed_registry.get_native_type(JSTypeNative::SYMBOL_TYPE);
    let big_int_type = closed_registry.get_native_type(JSTypeNative::BIGINT_TYPE);
    let null_type = closed_registry.get_native_type(JSTypeNative::NULL_TYPE);
    let void_type = closed_registry.get_native_type(JSTypeNative::VOID_TYPE);

    let null = ast.new_string("null");
    let void = ast.new_node(Token::VOID);
    let canonical = pipe_node(&mut ast, &[null, void]);
    let void = ast.new_node(Token::VOID);
    let null = ast.new_string("null");
    let reordered = pipe_node(&mut ast, &[void, null]);
    assert_scalar_native_union(
        &mut closed_registry,
        &ast,
        JSTypeNative::NULL_VOID,
        canonical,
        reordered,
        &[null_type, void_type],
    );
    let canonical = pipe_strings(&mut ast, &["number", "string"]);
    let reordered = pipe_strings(&mut ast, &["string", "number"]);
    assert_scalar_native_union(
        &mut closed_registry,
        &ast,
        JSTypeNative::NUMBER_STRING,
        canonical,
        reordered,
        &[number_type, string_type],
    );
    let canonical = pipe_strings(&mut ast, &["number", "string", "boolean"]);
    let reordered = pipe_strings(&mut ast, &["string", "number", "boolean"]);
    assert_scalar_native_union(
        &mut closed_registry,
        &ast,
        JSTypeNative::NUMBER_STRING_BOOLEAN,
        canonical,
        reordered,
        &[number_type, string_type, boolean_type],
    );
    let canonical = pipe_strings(&mut ast, &["number", "string", "boolean", "symbol"]);
    let reordered = pipe_strings(&mut ast, &["string", "number", "boolean", "symbol"]);
    assert_scalar_native_union(
        &mut closed_registry,
        &ast,
        JSTypeNative::VALUE_TYPES,
        canonical,
        reordered,
        &[number_type, string_type, boolean_type, symbol_type],
    );
    let canonical = pipe_strings(&mut ast, &["number", "symbol"]);
    let reordered = pipe_strings(&mut ast, &["symbol", "number"]);
    assert_scalar_native_union(
        &mut closed_registry,
        &ast,
        JSTypeNative::NUMBER_SYMBOL,
        canonical,
        reordered,
        &[number_type, symbol_type],
    );
    let canonical = pipe_strings(&mut ast, &["string", "symbol"]);
    let reordered = pipe_strings(&mut ast, &["symbol", "string"]);
    assert_scalar_native_union(
        &mut closed_registry,
        &ast,
        JSTypeNative::STRING_SYMBOL,
        canonical,
        reordered,
        &[string_type, symbol_type],
    );
    let canonical = pipe_strings(&mut ast, &["bigint", "number"]);
    let reordered = pipe_strings(&mut ast, &["number", "bigint"]);
    assert_scalar_native_union(
        &mut closed_registry,
        &ast,
        JSTypeNative::BIGINT_NUMBER,
        canonical,
        reordered,
        &[big_int_type, number_type],
    );
    let canonical = pipe_strings(&mut ast, &["bigint", "number", "string"]);
    let reordered = pipe_strings(&mut ast, &["string", "number", "bigint"]);
    assert_scalar_native_union(
        &mut closed_registry,
        &ast,
        JSTypeNative::BIGINT_NUMBER_STRING,
        canonical,
        reordered,
        &[big_int_type, number_type, string_type],
    );
    let canonical = pipe_strings(&mut ast, &["number", "string", "symbol"]);
    let reordered = pipe_strings(&mut ast, &["string", "number", "symbol"]);
    assert_scalar_native_union(
        &mut closed_registry,
        &ast,
        JSTypeNative::NUMBER_STRING_SYMBOL,
        canonical,
        reordered,
        &[number_type, string_type, symbol_type],
    );

    // In OPEN epochs, native-ordered unions construct unresolved OPEN-epoch UnionTypes queued on
    // JSTypeResolver rather than returning pre-resolved native singletons.
    let open_number_string;
    {
        let mut closer = closed_registry.get_resolver().open_for_definition();
        let n = pipe_strings(&mut ast, &["number", "string"]);
        open_number_string = eval_comment(&mut closed_registry, &ast, n);
        assert!(!open_number_string.is_resolved(&closed_registry));
        assert_ne!(
            open_number_string,
            closed_registry.get_native_type(JSTypeNative::NUMBER_STRING)
        );
        assert_eq!(
            closed_registry.create_union_type(&ast, &[number_type, string_type]),
            open_number_string
        );
        closer.close(&mut closed_registry, &ast);
    }
    assert!(open_number_string.is_resolved(&closed_registry));
    let n = pipe_strings(&mut ast, &["number", "string"]);
    assert_eq!(
        eval_comment(&mut closed_registry, &ast, n),
        closed_registry.get_native_type(JSTypeNative::NUMBER_STRING)
    );

    reporter
        .lock()
        .unwrap()
        .verify_has_encountered_all_warnings_and_errors();
}

// port: JSTypeRegistryTest#assertScalarNativeUnion
fn assert_scalar_native_union(
    registry: &mut JSTypeRegistry,
    ast: &Ast,
    native_id: JSTypeNative,
    canonical_comment: NodeId,
    reordered_comment: NodeId,
    canonical_alternates: &[TypeId],
) {
    let expected_native = registry.get_native_type(native_id);
    let expected_alternates = alternates_of(registry, ast, expected_native);
    let from_canonical_comment = eval_comment(registry, ast, canonical_comment);
    let from_canonical_api = registry.create_union_type(ast, canonical_alternates);
    let from_reordered_comment = eval_comment(registry, ast, reordered_comment);
    assert_eq!(from_canonical_comment, expected_native);
    let alternates = alternates_of(registry, ast, from_canonical_comment);
    assert_contains_exactly_in_order(registry, ast, &alternates, &expected_alternates);
    assert_eq!(from_canonical_api, expected_native);
    let alternates = alternates_of(registry, ast, from_canonical_api);
    assert_contains_exactly_in_order(registry, ast, &alternates, &expected_alternates);
    TypeSubject::assert_type(from_reordered_comment).is_equal_to(registry, ast, expected_native);
    assert_ne!(from_reordered_comment, expected_native);
}

// port: JSTypeRegistryTest#testCreateTypeFromCommentNode_bangRestrictionStripsNullAndUndefinedFromUnions
#[test]
fn test_create_type_from_comment_node_bang_restriction_strips_null_and_undefined_from_unions() {
    let mut ast = Ast::new();
    let (mut closed_registry, reporter) = closed_registry_with_reporter(&mut ast);

    let string_type = closed_registry.get_native_type(JSTypeNative::STRING_TYPE);
    let number_type = closed_registry.get_native_type(JSTypeNative::NUMBER_TYPE);

    let n = pipe_strings(&mut ast, &["string", "number"]);
    let str_or_num = eval_comment(&mut closed_registry, &ast, n);
    let pipe = pipe_strings(&mut ast, &["string", "number", "null"]);
    let n = bang_node(&mut ast, pipe);
    let bang_str_num_null = eval_comment(&mut closed_registry, &ast, n);
    let string = ast.new_string("string");
    let number = ast.new_string("number");
    let void = ast.new_node(Token::VOID);
    let pipe = pipe_node(&mut ast, &[string, number, void]);
    let n = bang_node(&mut ast, pipe);
    let bang_str_num_void = eval_comment(&mut closed_registry, &ast, n);
    let null = ast.new_string("null");
    let string = ast.new_string("string");
    let void = ast.new_node(Token::VOID);
    let number = ast.new_string("number");
    let pipe = pipe_node(&mut ast, &[null, string, void, number]);
    let n = bang_node(&mut ast, pipe);
    let bang_null_str_void_num = eval_comment(&mut closed_registry, &ast, n);

    assert_eq!(bang_str_num_null, str_or_num);
    assert_eq!(bang_str_num_void, str_or_num);
    assert_eq!(bang_null_str_void_num, str_or_num);
    let alternates = alternates_of(&mut closed_registry, &ast, bang_null_str_void_num);
    assert_contains_exactly_in_order(
        &mut closed_registry,
        &ast,
        &alternates,
        &[string_type, number_type],
    );

    // Restricting (number|string|null) equals NUMBER_STRING, and !(null|undefined) is NO_TYPE.
    let pipe = pipe_strings(&mut ast, &["number", "string", "null"]);
    let n = bang_node(&mut ast, pipe);
    assert_eq!(
        eval_comment(&mut closed_registry, &ast, n),
        closed_registry.get_native_type(JSTypeNative::NUMBER_STRING)
    );
    let null = ast.new_string("null");
    let void = ast.new_node(Token::VOID);
    let pipe = pipe_node(&mut ast, &[null, void]);
    let n = bang_node(&mut ast, pipe);
    assert_eq!(
        eval_comment(&mut closed_registry, &ast, n),
        closed_registry.get_native_type(JSTypeNative::NO_TYPE)
    );

    // Nested generics over !-restricted unions match the unrestricted non-null union generic.
    let pipe = pipe_strings(&mut ast, &["string", "number"]);
    let array = templatized_comment_node(&mut ast, "Array", &[pipe]);
    let n = bang_node(&mut ast, array);
    let array_of_str_or_num = eval_comment(&mut closed_registry, &ast, n);
    let pipe = pipe_strings(&mut ast, &["string", "number", "null"]);
    let bang_pipe = bang_node(&mut ast, pipe);
    let array = templatized_comment_node(&mut ast, "Array", &[bang_pipe]);
    let n = bang_node(&mut ast, array);
    let array_of_bang_str_num_null = eval_comment(&mut closed_registry, &ast, n);
    assert_eq!(array_of_bang_str_num_null, array_of_str_or_num);

    reporter
        .lock()
        .unwrap()
        .verify_has_encountered_all_warnings_and_errors();
}

/// The anonymous ProxyObjectType of
/// testCreateTypeFromCommentNode_closingPhaseResolvesNewTypesEagerly, whose resolveInternal runs
/// `on_resolve` and then resolves like a plain proxy. ProxyObjectType cannot be subclassed in the
/// port; the unit-testing type with a resolve callback is queued on the resolver the same way
/// while it is open, and resolves to itself.
fn closing_probe(
    reg: &mut JSTypeRegistry,
    ast: &Ast,
    on_resolve: impl Fn(&mut JSTypeRegistry, &Ast) + Send + Sync + 'static,
) -> TypeId {
    let data = UnitTestingJSTypeData {
        type_class: Some(JSTypeClass::PROXY_OBJECT),
        resolve: Some(Arc::new(move |t, reg, ast| {
            // port: JSTypeRegistryTest#resolveInternal
            on_resolve(reg, ast);
            t
        })),
        ..UnitTestingJSTypeData::default()
    };
    let t = UnitTestingJSType::with_data(reg, data);
    JSTypeResolver::resolve_if_closed(reg, ast, t, JSTypeClass::PROXY_OBJECT);
    t
}

/// `JSTypeResolver#isOpenOrClosed`, which the port keeps crate-private (the Java test is in the
/// same package). Observed through the public API: only OPEN makes `assertLegalToResolveTypes`
/// throw, and only CLOSED lets `openForDefinition` succeed (it is closed again at once).
fn resolver_is_open_or_closed(reg: &mut JSTypeRegistry, ast: &Ast) -> bool {
    if catch_unwind(AssertUnwindSafe(|| {
        reg.get_resolver().assert_legal_to_resolve_types()
    }))
    .is_err()
    {
        return true;
    }
    match catch_unwind(AssertUnwindSafe(|| {
        reg.get_resolver().open_for_definition()
    })) {
        Ok(mut closer) => {
            closer.close(reg, ast);
            true
        }
        Err(_) => false,
    }
}

// port: JSTypeRegistryTest#testCreateTypeFromCommentNode_closingPhaseResolvesNewTypesEagerly
#[test]
fn test_create_type_from_comment_node_closing_phase_resolves_new_types_eagerly() {
    let mut ast = Ast::new();
    let (mut closed_registry, reporter) = closed_registry_with_reporter(&mut ast);
    let global_scope: Arc<dyn StaticTypedScope> = create_static_typed_scope(
        ast.new_node(Token::ROOT),
        None,
        IndexMap::<_, _>::default(),
        IndexSet::<_>::default(),
    );

    let closing_evaluations: Arc<Mutex<Vec<TypeId>>> = Arc::default();
    let observed_closing_state = Arc::new(AtomicBool::new(false));

    let open_array_str;
    let open_union;
    let forward_alias_to_array;
    {
        let mut closer = closed_registry.get_resolver().open_for_definition();
        let n = bang_generic(&mut ast, "Array", &["string"]);
        open_array_str = eval_comment(&mut closed_registry, &ast, n);
        let n = pipe_strings(&mut ast, &["string", "number"]);
        open_union = eval_comment(&mut closed_registry, &ast, n);

        let queued_after_probe: Arc<Mutex<Option<TypeId>>> = Arc::default();
        // The resolve callback reads the AST only, so the nodes it evaluates are built here, still
        // one fresh node per evaluation.
        let closing_nodes = [
            bang_generic(&mut ast, "Array", &["string"]),
            bang_generic(&mut ast, "Array", &["string"]),
            pipe_strings(&mut ast, &["string", "number"]),
            pipe_strings(&mut ast, &["string", "number"]),
        ];
        let unused_probe = closing_probe(&mut closed_registry, &ast, {
            let closing_evaluations = closing_evaluations.clone();
            let observed_closing_state = observed_closing_state.clone();
            let queued_after_probe = queued_after_probe.clone();
            move |reg, ast| {
                for n in closing_nodes {
                    let evaluated = eval_comment(reg, ast, n);
                    closing_evaluations.lock().unwrap().push(evaluated);
                }
                // Verify we are mid-drain inside CLOSING: later queue entries are still unresolved,
                // whereas types synthesized during CLOSING resolve eagerly.
                assert!(!resolver_is_open_or_closed(reg, ast));
                let queued = queued_after_probe.lock().unwrap().unwrap();
                assert!(!queued.is_resolved(reg));
                let first = closing_evaluations.lock().unwrap()[0];
                assert!(first.is_resolved(reg));
                observed_closing_state.store(true, Ordering::SeqCst);
            }
        });
        assert!(!unused_probe.is_resolved(&closed_registry));

        let n = bang_generic(&mut ast, "AliasToArray", &["string"]);
        forward_alias_to_array =
            eval_comment_in_scope(&mut closed_registry, &ast, n, Some(global_scope.clone()));
        *queued_after_probe.lock().unwrap() = Some(forward_alias_to_array);
        let array_type = closed_registry.get_native_object_type(JSTypeNative::ARRAY_TYPE);
        closed_registry.declare_type(
            &ast,
            Some(global_scope.as_ref()),
            "AliasToArray",
            array_type,
        );
        closer.close(&mut closed_registry, &ast);
    }

    assert!(observed_closing_state.load(Ordering::SeqCst));
    let closing_evaluations = closing_evaluations.lock().unwrap().clone();
    assert_eq!(closing_evaluations.len(), 4);
    for &evaluated_during_closing in &closing_evaluations {
        assert!(evaluated_during_closing.is_resolved(&closed_registry));
    }
    assert_ne!(closing_evaluations[0], open_array_str);
    assert_ne!(closing_evaluations[0], closing_evaluations[1]);
    assert_ne!(closing_evaluations[2], open_union);
    assert_ne!(closing_evaluations[2], closing_evaluations[3]);
    assert!(forward_alias_to_array.is_resolved(&closed_registry));

    let n = bang_generic(&mut ast, "Array", &["string"]);
    let post_close_array_str = eval_comment(&mut closed_registry, &ast, n);
    let n = pipe_strings(&mut ast, &["string", "number"]);
    let post_close_union = eval_comment(&mut closed_registry, &ast, n);
    assert_ne!(post_close_array_str, closing_evaluations[0]);
    assert_ne!(post_close_array_str, closing_evaluations[1]);
    assert_ne!(
        post_close_array_str,
        NamedType::get_referenced_type(
            forward_alias_to_array
                .to_maybe_named_type(&closed_registry)
                .unwrap(),
            &closed_registry
        )
    );
    assert_ne!(post_close_union, closing_evaluations[2]);
    assert_ne!(post_close_union, closing_evaluations[3]);
    let n = bang_generic(&mut ast, "Array", &["string"]);
    assert_eq!(
        eval_comment(&mut closed_registry, &ast, n),
        post_close_array_str
    );

    reporter
        .lock()
        .unwrap()
        .verify_has_encountered_all_warnings_and_errors();
}

// port: JSTypeRegistryTest#testCreateTypeFromCommentNode_mutatingTypeOfThisUpdatesTemplateResolution
#[test]
fn test_create_type_from_comment_node_mutating_type_of_this_updates_template_resolution() {
    let mut ast = Ast::new();
    let (mut closed_registry, reporter) = closed_registry_with_reporter(&mut ast);
    let global_scope: Arc<dyn StaticTypedScope> = create_static_typed_scope(
        ast.new_node(Token::ROOT),
        None,
        IndexMap::<_, _>::default(),
        IndexSet::<_>::default(),
    );

    let this_template_array = closed_registry.create_template_type(&ast, "Array");
    let array_this_owner;
    {
        let mut closer = closed_registry.get_resolver().open_for_definition();
        array_this_owner = FunctionTypeBuilder::new()
            .for_constructor()
            .with_name("DynamicThisOwner")
            .with_template_keys(&mut closed_registry, &ast, vec![this_template_array])
            .build(&mut closed_registry, &ast)
            .get_instance_type(&closed_registry)
            .unwrap();
        closer.close(&mut closed_registry, &ast);
    }

    let current_this_type: Arc<Mutex<Option<TypeId>>> = Arc::default();
    let mutable_this_scope = create_scope_with_type_of_this(&mut ast, global_scope.clone(), {
        let current_this_type = current_this_type.clone();
        move || *current_this_type.lock().unwrap()
    });

    let n = bang_generic(&mut ast, "Array", &["string"]);
    let before_mutation = eval_comment_in_scope(
        &mut closed_registry,
        &ast,
        n,
        Some(mutable_this_scope.clone()),
    );
    let n = bang_generic(&mut ast, "Array", &["string"]);
    let canonical_array_str =
        eval_comment_in_scope(&mut closed_registry, &ast, n, Some(global_scope));
    assert_eq!(before_mutation, canonical_array_str);

    // Mutating getTypeOfThis() on the same StaticTypedScope instance switches resolution to the
    // owner's @template Array parameter.
    *current_this_type.lock().unwrap() = Some(array_this_owner);
    let n = bang_generic(&mut ast, "Array", &["string"]);
    let during_mutation = eval_comment_in_scope(
        &mut closed_registry,
        &ast,
        n,
        Some(mutable_this_scope.clone()),
    );
    assert_eq!(during_mutation, this_template_array);

    // Restoring getTypeOfThis() to null resumes resolving to the built-in Array<string> type.
    *current_this_type.lock().unwrap() = None;
    let n = bang_generic(&mut ast, "Array", &["string"]);
    let after_restore =
        eval_comment_in_scope(&mut closed_registry, &ast, n, Some(mutable_this_scope));
    assert_eq!(after_restore, canonical_array_str);

    reporter
        .lock()
        .unwrap()
        .verify_has_encountered_all_warnings_and_errors();
}

// port: JSTypeRegistryTest#testBuiltinTypeInterner_deepOpenEpochDagAndGenericSubclassInterning
#[test]
fn test_builtin_type_interner_deep_open_epoch_dag_and_generic_subclass_interning() {
    let mut ast = Ast::new();
    let (mut closed_registry, reporter) = closed_registry_with_reporter(&mut ast);
    let array_base = closed_registry.get_native_object_type(JSTypeNative::ARRAY_TYPE);
    let readonly_array_base =
        closed_registry.get_native_object_type(JSTypeNative::READONLY_ARRAY_TYPE);
    let string_type = closed_registry.get_native_type(JSTypeNative::STRING_TYPE);
    let number_type = closed_registry.get_native_type(JSTypeNative::NUMBER_TYPE);

    let super_param = closed_registry.create_template_type(&ast, "S");
    let sub_param = closed_registry.create_template_type(&ast, "T");
    let outer_param = closed_registry.create_template_type(&ast, "W");
    let capturing_param = closed_registry.create_template_type(&ast, "U");
    let sub_instance;
    let capturing_sub_instance;
    {
        let mut closer = closed_registry.get_resolver().open_for_definition();
        let super_ctor = FunctionTypeBuilder::new()
            .for_constructor()
            .with_name("GenericSuper")
            .with_template_keys(&mut closed_registry, &ast, vec![super_param])
            .build(&mut closed_registry, &ast);
        let super_base = super_ctor.get_instance_type(&closed_registry).unwrap();

        let sub_ctor = FunctionTypeBuilder::new()
            .for_constructor()
            .with_name("GenericSub")
            .with_template_keys(&mut closed_registry, &ast, vec![sub_param])
            .build(&mut closed_registry, &ast);
        let super_with_sub_param =
            closed_registry.create_templatized_type(&ast, super_base, &[sub_param]);
        sub_ctor.set_prototype_based_on(&mut closed_registry, &ast, super_with_sub_param);
        sub_instance = sub_ctor.get_instance_type(&closed_registry).unwrap();
        sub_instance.merge_supertype_template_types(
            &mut closed_registry,
            &ast,
            super_with_sub_param,
        );

        let capturing_ctor = FunctionTypeBuilder::new()
            .for_constructor()
            .with_name("CapturingSub")
            .with_template_keys(&mut closed_registry, &ast, vec![capturing_param])
            .build(&mut closed_registry, &ast);
        let super_with_outer_param =
            closed_registry.create_templatized_type(&ast, super_base, &[outer_param]);
        capturing_ctor.set_prototype_based_on(&mut closed_registry, &ast, super_with_outer_param);
        capturing_sub_instance = capturing_ctor.get_instance_type(&closed_registry).unwrap();
        capturing_sub_instance.merge_supertype_template_types(
            &mut closed_registry,
            &ast,
            super_with_outer_param,
        );
        closer.close(&mut closed_registry, &ast);
    }

    // A depth-16 shared (!Array<U>|!ReadonlyArray<U>|string) DAG (65,536 virtual paths) in an OPEN
    // epoch interns into O(depth) shared instances without unmemoized hasAnyTemplateTypes() walks.
    {
        let mut closer = closed_registry.get_resolver().open_for_definition();
        let mut current = string_type;
        for _depth in 0..16 {
            let arr = closed_registry.create_templatized_type(&ast, array_base, &[current]);
            let ro_arr =
                closed_registry.create_templatized_type(&ast, readonly_array_base, &[current]);
            let union1 = closed_registry.create_union_type(&ast, &[arr, ro_arr, string_type]);
            let arr = closed_registry.create_templatized_type(&ast, array_base, &[current]);
            let ro_arr =
                closed_registry.create_templatized_type(&ast, readonly_array_base, &[current]);
            let union2 = closed_registry.create_union_type(&ast, &[arr, ro_arr, string_type]);
            assert!(!union1.is_resolved(&closed_registry));
            assert_eq!(union2, union1);
            current = union1;
        }
        closer.close(&mut closed_registry, &ast);
    }

    // GenericSub<string> fills superclass binding [S -> string], so it is template-free and
    // eligible as an interned union alternate.
    let sub_str = closed_registry.create_templatized_type(&ast, sub_instance, &[string_type]);
    assert!(!sub_str.has_any_template_types(&mut closed_registry, &ast));
    let nullable_sub_str = closed_registry.create_nullable_type(&ast, sub_str);
    assert_eq!(
        nullable_sub_str,
        closed_registry.create_nullable_type(&ast, sub_str)
    );

    // CapturingSub<string> retains unbound outer template parameter W in [S -> W], so it is not
    // added to internedTypes.
    let capturing_str =
        closed_registry.create_templatized_type(&ast, capturing_sub_instance, &[string_type]);
    assert!(capturing_str.has_any_template_types(&mut closed_registry, &ast));
    let capturing_str_or_number =
        closed_registry.create_union_type(&ast, &[capturing_str, number_type]);
    assert_ne!(
        capturing_str_or_number,
        closed_registry.create_union_type(&ast, &[capturing_str, number_type])
    );

    reporter
        .lock()
        .unwrap()
        .verify_has_encountered_all_warnings_and_errors();
}

// port: JSTypeRegistryTest#evalComment
fn eval_comment(registry: &mut JSTypeRegistry, ast: &Ast, comment_node: NodeId) -> TypeId {
    registry.create_type_from_comment_node_with_location(ast, comment_node, "test.js", None)
}

// port: JSTypeRegistryTest#evalComment
fn eval_comment_in_scope(
    registry: &mut JSTypeRegistry,
    ast: &Ast,
    comment_node: NodeId,
    scope: Option<Arc<dyn StaticTypedScope>>,
) -> TypeId {
    registry.create_type_from_comment_node_with_location(ast, comment_node, "test.js", scope)
}

// port: JSTypeRegistryTest#pipeStrings
fn pipe_strings(ast: &mut Ast, names: &[&str]) -> NodeId {
    let pipe = ast.new_node(Token::PIPE);
    for &name in names {
        let child = ast.new_string(name);
        pipe.add_child_to_back(ast, child);
    }
    pipe
}

// port: JSTypeRegistryTest#bangGeneric
fn bang_generic(ast: &mut Ast, name: &str, scalar_args: &[&str]) -> NodeId {
    let args: Vec<NodeId> = scalar_args.iter().map(|&arg| ast.new_string(arg)).collect();
    let node = templatized_comment_node(ast, name, &args);
    bang_node(ast, node)
}

// port: JSTypeRegistryTest#pipeNode
fn pipe_node(ast: &mut Ast, children: &[NodeId]) -> NodeId {
    let pipe = ast.new_node(Token::PIPE);
    for &child in children {
        pipe.add_child_to_back(ast, child);
    }
    pipe
}

/// `type.toMaybeUnionType().getAlternates()`.
fn alternates_of(
    registry: &mut JSTypeRegistry,
    ast: &Ast,
    type_: TypeId,
) -> Arc<closure_jstype::union_type::UnionAlternates> {
    type_
        .to_maybe_union_type(registry)
        .unwrap()
        .get_alternates(registry, ast)
}

/// Truth's `containsExactly(...).inOrder()` on a `List<JSType>`: element-wise JSType#equals, in
/// order.
fn assert_contains_exactly_in_order(
    registry: &mut JSTypeRegistry,
    ast: &Ast,
    actual: &[TypeId],
    expected: &[TypeId],
) {
    let matches = actual.len() == expected.len()
        && actual
            .iter()
            .zip(expected)
            .all(|(&a, &e)| a.equals(registry, ast, e));
    if !matches {
        let actual: Vec<String> = actual.iter().map(|t| t.to_string(registry, ast)).collect();
        let expected: Vec<String> = expected
            .iter()
            .map(|t| t.to_string(registry, ast))
            .collect();
        panic!("expected exactly {expected:?} in order, got {actual:?}");
    }
}

// port: JSTypeRegistryTest#nullableArrayStrNode
fn nullable_array_str_node(ast: &mut Ast) -> NodeId {
    let arg = ast.new_string("string");
    templatized_comment_node(ast, "Array", &[arg])
}

// port: JSTypeRegistryTest#bangNode
fn bang_node(ast: &mut Ast, child: NodeId) -> NodeId {
    ast.new_node_with_child(Token::BANG, child)
}

// port: JSTypeRegistryTest#templatizedCommentNode
fn templatized_comment_node(ast: &mut Ast, name: &str, template_args: &[NodeId]) -> NodeId {
    let node = ast.new_string(name);
    let block = ast.new_node(Token::BLOCK);
    for &arg in template_args {
        block.add_child_to_back(ast, arg);
    }
    node.add_child_to_front(ast, block);
    node
}

// port: JSTypeRegistryTest#testResolveOwnPropertiesUpdatesCollapsedUnionAndRebuiltTemplatized
#[test]
fn test_resolve_own_properties_updates_collapsed_union_and_rebuilt_templatized() {
    let reporter = Arc::new(Mutex::new(TestErrorReporter::new()));
    let mut ast = Ast::new();
    let mut reg = JSTypeRegistry::new(
        &mut ast,
        Box::new(SharedTestErrorReporter(reporter.clone())),
        Vec::new(),
    );
    let empty_scope: Arc<dyn StaticTypedScope> = Arc::new(MapBasedScope::empty_scope());
    let num_js = reg.get_native_type(JSTypeNative::NUMBER_TYPE);
    let str_js = reg.get_native_type(JSTypeNative::STRING_TYPE);
    let fn_native = reg.get_native_type(JSTypeNative::FUNCTION_TYPE);
    let arr_obj = reg.get_native_object_type(JSTypeNative::ARRAY_TYPE);

    let inst_owner;
    let obj_owner;
    let fn_owner;
    let rec_owner;
    let orig_union;
    let orig_tmpl;
    {
        let mut closer = reg.get_resolver().open_for_definition();
        let named_cb_a =
            reg.create_named_type(&ast, Some(empty_scope.clone()), "CbA", "a.js", 1, 0);
        let named_cb_b =
            reg.create_named_type(&ast, Some(empty_scope.clone()), "CbB", "a.js", 2, 0);
        orig_union = reg.create_union_type(&ast, &[named_cb_a, named_cb_b]);

        let named_elem =
            reg.create_named_type(&ast, Some(empty_scope.clone()), "ElemAlias", "a.js", 3, 0);
        orig_tmpl = reg.create_templatized_type(&ast, arr_obj, &[named_elem]);

        let ctor = FunctionTypeBuilder::new()
            .with_name("Handler")
            .for_constructor()
            .build(&mut reg, &ast);
        fn_owner = ctor;
        inst_owner = ctor.get_instance_type(&reg).unwrap();
        assert!(inst_owner.define_declared_property(&mut reg, &ast, "cb", orig_union, None));
        assert!(inst_owner.define_declared_property(&mut reg, &ast, "items", orig_tmpl, None));

        assert!(fn_owner.define_declared_property(&mut reg, &ast, "cb", orig_union, None));
        assert!(fn_owner.define_declared_property(&mut reg, &ast, "items", orig_tmpl, None));

        obj_owner = reg.create_anonymous_object_type(&ast, None);
        assert!(obj_owner.define_declared_property(&mut reg, &ast, "cb", orig_union, None));
        assert!(obj_owner.define_declared_property(&mut reg, &ast, "items", orig_tmpl, None));

        rec_owner = RecordTypeBuilder::new()
            .add_property("cb", orig_union, None)
            .add_property("items", orig_tmpl, None)
            .build(&mut reg, &ast)
            .to_maybe_object_type(&reg)
            .unwrap();

        let fn_a = FunctionTypeBuilder::new()
            .with_return_type(num_js)
            .build(&mut reg, &ast);
        let fn_b = FunctionTypeBuilder::new()
            .with_return_type(str_js)
            .build(&mut reg, &ast);
        reg.declare_type(&ast, None, "CbA", fn_a);
        reg.declare_type(&ast, None, "CbB", fn_b);
        reg.declare_type(&ast, None, "ElemAlias", str_js);
        closer.close(&mut reg, &ast);
    }

    let rebuilt_tmpl = orig_tmpl.resolve_with_reporter(
        &mut reg,
        &ast,
        &mut SharedTestErrorReporter(reporter.clone()),
    );
    TypeSubject::assert_type(rebuilt_tmpl).is_not_same_instance_as(orig_tmpl);
    let resolved_union = orig_union.resolve_with_reporter(
        &mut reg,
        &ast,
        &mut SharedTestErrorReporter(reporter.clone()),
    );
    TypeSubject::assert_type(resolved_union).is_equal_to(&mut reg, &ast, fn_native);

    for owner in [inst_owner, fn_owner, obj_owner, rec_owner] {
        let cb_type = owner.find_property_type(&mut reg, &ast, "cb");
        TypeSubject::assert_type(cb_type).is_equal_to(&mut reg, &ast, fn_native);
        assert!(cb_type.unwrap().is_function_type(&reg));
        let items_type = owner.find_property_type(&mut reg, &ast, "items");
        TypeSubject::assert_type(items_type).is_equal_to(&mut reg, &ast, rebuilt_tmpl);
        TypeSubject::assert_type(items_type).is_same_instance_as(rebuilt_tmpl);
    }
    reporter
        .lock()
        .unwrap()
        .verify_has_encountered_all_warnings_and_errors();
}

// port: JSTypeRegistryTest#testCyclicRecordDiamondHasAnyTemplateTypesAndReplacerLinearTime
#[test]
fn test_cyclic_record_diamond_has_any_template_types_and_replacer_linear_time() {
    let reporter = Arc::new(Mutex::new(TestErrorReporter::new()));
    let mut ast = Ast::new();
    let mut reg = JSTypeRegistry::new(
        &mut ast,
        Box::new(SharedTestErrorReporter(reporter.clone())),
        Vec::new(),
    );
    let empty_scope: Arc<dyn StaticTypedScope> = Arc::new(MapBasedScope::empty_scope());
    let tpl_t = reg.create_template_type(&ast, "T");

    let root;
    {
        let mut closer = reg.get_resolver().open_for_definition();
        let fwd_root = reg.create_named_type(
            &ast,
            Some(empty_scope.clone()),
            "CyclicProtoRoot",
            "proto.js",
            1,
            0,
        );
        let mut cur = fwd_root;
        for _ in 0..32 {
            cur = reg.create_record_type(
                &ast,
                vec![(JsString::from("a"), cur), (JsString::from("b"), cur)],
            );
        }
        root = cur;
        reg.declare_type(&ast, None, "CyclicProtoRoot", root);
        assert!(!root.has_any_template_types(&mut reg, &ast));
        closer.close(&mut reg, &ast);
    }

    assert!(!root.has_any_template_types(&mut reg, &ast));
    let string_type = reg.get_native_type(JSTypeNative::STRING_TYPE);
    let mut replacer = TemplateTypeReplacer::for_inference(
        &mut reg,
        &ast,
        &IndexMap::<_, _>::from_iter([(tpl_t, Some(string_type))]),
    );
    let replaced = root.visit(&mut reg, &ast, &mut replacer);
    TypeSubject::assert_type(replaced).is_same_instance_as(root);
    assert!(!replacer.has_made_replacement());
    reporter
        .lock()
        .unwrap()
        .verify_has_encountered_all_warnings_and_errors();
}

// port: JSTypeRegistryTest#testResolveOwnPropertiesUnwrapsForwardTemplatizedNamedType
#[test]
fn test_resolve_own_properties_unwraps_forward_templatized_named_type() {
    let reporter = Arc::new(Mutex::new(TestErrorReporter::new()));
    let mut ast = Ast::new();
    let mut reg = JSTypeRegistry::new(
        &mut ast,
        Box::new(SharedTestErrorReporter(reporter.clone())),
        Vec::new(),
    );
    let empty_scope: Arc<dyn StaticTypedScope> = Arc::new(MapBasedScope::empty_scope());
    let resolver_t = reg.create_template_type(&ast, "TYPE");
    let promise_t = reg.create_template_type(&ast, "TYPE");
    let promise_ctx = reg.create_template_type(&ast, "RESOLVER_CONTEXT");

    let resolver_inst;
    let promise_inst;
    {
        let mut closer = reg.get_resolver().open_for_definition();
        let resolver_ctor = FunctionTypeBuilder::new()
            .for_interface()
            .with_name("Resolver")
            .with_template_keys(&mut reg, &ast, vec![resolver_t])
            .build(&mut reg, &ast);
        resolver_inst = resolver_ctor.get_instance_type(&reg).unwrap();
        let resolver_proto = resolver_ctor.get_prototype(&mut reg, &ast);

        let fwd_promise_named = NamedTypeBuilder::new(&reg, "MyPromise")
            .set_scope(Some(empty_scope.clone()))
            .set_resolution_kind(ResolutionKind::TYPE_NAME)
            .set_error_reporting_location("resolver.js", 1, 0)
            .set_template_types(vec![resolver_t])
            .build(&mut reg, &ast);
        assert!(resolver_proto.define_declared_property(
            &mut reg,
            &ast,
            "promise",
            fwd_promise_named,
            None,
        ));

        let promise_ctor = reg.create_constructor_type(
            &ast,
            Some("MyPromise".into()),
            None,
            None,
            None,
            Some(vec![promise_t, promise_ctx]),
            false,
        );
        promise_inst = promise_ctor.get_instance_type(&reg).unwrap();
        reg.declare_type(&ast, None, "MyPromise", promise_inst);
        closer.close(&mut reg, &ast);
    }

    let string_type = reg.get_native_type(JSTypeNative::STRING_TYPE);
    let resolver_str = reg.create_templatized_type(&ast, resolver_inst, &[string_type]);
    let prop_str = resolver_str.find_property_type(&mut reg, &ast, "promise");
    TypeSubject::assert_type(prop_str).is_not_null();
    let prop_str = prop_str.unwrap();
    assert_eq!(prop_str.to_string(&mut reg, &ast), "MyPromise<string,?>");
    assert!(!prop_str.has_any_template_types(&mut reg, &ast));

    let unknown_type = reg.get_native_type(JSTypeNative::UNKNOWN_TYPE);
    let resolver_unk = reg.create_templatized_type(&ast, resolver_inst, &[unknown_type]);
    let prop_unk = resolver_unk.find_property_type(&mut reg, &ast, "promise");
    TypeSubject::assert_type(prop_unk).is_not_null();
    let prop_unk = prop_unk.unwrap();
    assert_eq!(prop_unk.to_string(&mut reg, &ast), "MyPromise<?,?>");

    let expected_promise_unk =
        reg.create_templatized_type(&ast, promise_inst, &[unknown_type, unknown_type]);
    TypeSubject::assert_type(prop_unk).is_equal_to(&mut reg, &ast, expected_promise_unk);

    let mut alias_reg = JSTypeRegistry::new(
        &mut ast,
        Box::new(SharedTestErrorReporter(reporter.clone())),
        vec![JsString::from("MissingOuter")],
    );
    let holder_inst;
    {
        let mut closer = alias_reg.get_resolver().open_for_definition();
        let holder_ctor = FunctionTypeBuilder::new()
            .for_constructor()
            .with_name("Holder")
            .build(&mut alias_reg, &ast);
        holder_inst = holder_ctor.get_instance_type(&alias_reg).unwrap();
        let alias_string_type = alias_reg.get_native_type(JSTypeNative::STRING_TYPE);
        let missing_outer_named = NamedTypeBuilder::new(&alias_reg, "MissingOuter")
            .set_scope(Some(empty_scope.clone()))
            .set_resolution_kind(ResolutionKind::TYPE_NAME)
            .set_error_reporting_location("a.js", 1, 0)
            .set_template_types(vec![alias_string_type])
            .build(&mut alias_reg, &ast);
        alias_reg.declare_type(&ast, None, "OuterAlias", missing_outer_named);
        let alias_ref = alias_reg.create_named_type(
            &ast,
            Some(empty_scope.clone()),
            "OuterAlias",
            "a.js",
            2,
            0,
        );
        assert!(holder_inst.define_declared_property(
            &mut alias_reg,
            &ast,
            "field",
            alias_ref,
            None
        ));
        closer.close(&mut alias_reg, &ast);
    }
    let field = holder_inst.find_property_type(&mut alias_reg, &ast, "field");
    TypeSubject::assert_type(field).is_not_null();
    let field = field.unwrap();
    assert!(field.is_no_resolved_type(&alias_reg));
    assert_eq!(
        field.to_string(&mut alias_reg, &ast),
        "NoResolvedType<MissingOuter>"
    );
    assert_eq!(
        field.get_possible_to_boolean_outcomes(&alias_reg),
        BooleanLiteralSet::BOTH
    );
    reporter
        .lock()
        .unwrap()
        .verify_has_encountered_all_warnings_and_errors();
}

// port: JSTypeRegistryTest#testBuiltinMapTemplateMapResolvedAndUnionCollapsesSubtypes
#[test]
fn test_builtin_map_template_map_resolved_and_union_collapses_subtypes() {
    let reporter = Arc::new(Mutex::new(TestErrorReporter::new()));
    let mut ast = Ast::new();
    let mut reg = JSTypeRegistry::new(
        &mut ast,
        Box::new(SharedTestErrorReporter(reporter.clone())),
        Vec::new(),
    );
    let map_type = reg.get_native_type(JSTypeNative::MAP_TYPE);
    let ro_map_type = reg.get_native_type(JSTypeNative::READONLY_MAP_TYPE);
    assert!(!map_type.has_any_template_types(&mut reg, &ast));
    assert!(!ro_map_type.has_any_template_types(&mut reg, &ast));

    let sub_map;
    {
        let mut closer = reg.get_resolver().open_for_definition();
        let map_obj = reg.get_native_object_type(JSTypeNative::MAP_TYPE);
        let string_type = reg.get_native_type(JSTypeNative::STRING_TYPE);
        let map_of_str = reg.create_templatized_type(&ast, map_obj, &[string_type]);
        let sub_ctor = FunctionTypeBuilder::new()
            .for_interface()
            .with_name("ResolvedValueMap")
            .build(&mut reg, &ast);
        sub_ctor.set_implicit_match(&mut reg, true);
        sub_ctor.set_extended_interfaces(&mut reg, &ast, vec![map_of_str]);
        sub_map = sub_ctor.get_instance_type(&reg).unwrap();
        closer.close(&mut reg, &ast);
    }

    assert!(sub_map.is_subtype_without_structural_typing(&mut reg, &ast, map_type));
    let union = reg.create_union_type(&ast, &[map_type, sub_map]);
    TypeSubject::assert_type(union).is_equal_to(&mut reg, &ast, map_type);

    {
        let mut closer = reg.get_resolver().open_for_definition();
        let map_fn = reg
            .get_native_type(JSTypeNative::MAP_FUNCTION_TYPE)
            .to_maybe_function_type(&reg)
            .unwrap();
        let own_implemented_interfaces = map_fn.get_own_implemented_interfaces(&reg);
        map_fn.set_implemented_interfaces(&mut reg, &ast, own_implemented_interfaces);
        closer.close(&mut reg, &ast);
    }
    assert!(!map_type.has_any_template_types_internal(&mut reg, &ast));
    let union = reg.create_union_type(&ast, &[map_type, sub_map]);
    TypeSubject::assert_type(union).is_equal_to(&mut reg, &ast, map_type);
    reporter
        .lock()
        .unwrap()
        .verify_has_encountered_all_warnings_and_errors();
}

// port: JSTypeRegistryTest#testRecordTypePropertyRegistrationUsesSentinelAndGreatestSubtypeExcludesRecords
#[test]
fn test_record_type_property_registration_uses_sentinel_and_greatest_subtype_excludes_records() {
    let reporter = Arc::new(Mutex::new(TestErrorReporter::new()));
    let mut ast = Ast::new();
    let mut reg = JSTypeRegistry::new(
        &mut ast,
        Box::new(SharedTestErrorReporter(reporter.clone())),
        Vec::new(),
    );
    let str_js = reg.get_native_type(JSTypeNative::STRING_TYPE);
    let num_js = reg.get_native_type(JSTypeNative::NUMBER_TYPE);
    let bool_js = reg.get_native_type(JSTypeNative::BOOLEAN_TYPE);
    let obj_js = reg.get_native_type(JSTypeNative::OBJECT_TYPE);
    let no_obj_js = reg.get_native_type(JSTypeNative::NO_OBJECT_TYPE);

    let rec_id_only;
    let rec_a;
    let nominal_base;
    let nominal_with_id;
    let nominal_without_id;
    {
        let mut closer = reg.get_resolver().open_for_definition();
        let base_ctor = FunctionTypeBuilder::new()
            .for_constructor()
            .with_name("NominalBase")
            .build(&mut reg, &ast);
        nominal_base = base_ctor.get_instance_type(&reg).unwrap();

        let with_id_ctor = FunctionTypeBuilder::new()
            .for_constructor()
            .with_name("NominalWithId")
            .with_prototype_based_on(nominal_base)
            .build(&mut reg, &ast);
        nominal_with_id = with_id_ctor.get_instance_type(&reg).unwrap();
        assert!(nominal_with_id.define_declared_property(&mut reg, &ast, "id", str_js, None));

        let without_id_ctor = FunctionTypeBuilder::new()
            .for_constructor()
            .with_name("NominalWithoutId")
            .build(&mut reg, &ast);
        nominal_without_id = without_id_ctor.get_instance_type(&reg).unwrap();

        rec_id_only = RecordTypeBuilder::new()
            .add_property("id", str_js, None)
            .build(&mut reg, &ast);
        rec_a = RecordTypeBuilder::new()
            .add_property("onlyOnRecA", num_js, None)
            .build(&mut reg, &ast);
        let _unused_rec_b = RecordTypeBuilder::new()
            .add_property("id", str_js, None)
            .add_property("extra", bool_js, None)
            .build(&mut reg, &ast);
        closer.close(&mut reg, &ast);
    }

    assert_eq!(
        reg.can_property_be_defined(&ast, obj_js, "onlyOnRecA"),
        PropDefinitionKind::LOOSE
    );
    assert_eq!(
        reg.can_property_be_defined(&ast, nominal_without_id, "onlyOnRecA"),
        PropDefinitionKind::UNKNOWN
    );
    assert_eq!(
        reg.can_property_be_defined(&ast, nominal_with_id, "id"),
        PropDefinitionKind::KNOWN
    );

    let mut refs_with_id = Vec::new();
    for r in reg.get_each_reference_type_with_property("id") {
        refs_with_id.push(r);
    }
    assert_eq!(refs_with_id.len(), 1);
    assert_eq!(
        refs_with_id[0].get_reference_name(&reg),
        Some(JsString::from("NominalWithId"))
    );

    let greatest = rec_id_only.get_greatest_subtype(&mut reg, &ast, nominal_base);
    TypeSubject::assert_type(greatest).is_equal_to(&mut reg, &ast, nominal_with_id);
    let greatest = rec_a.get_greatest_subtype(&mut reg, &ast, nominal_base);
    TypeSubject::assert_type(greatest).is_equal_to(&mut reg, &ast, no_obj_js);
    reporter
        .lock()
        .unwrap()
        .verify_has_encountered_all_warnings_and_errors();
}

// port: JSTypeRegistryTest#testCrtpSelfReferentialTemplateTypeMapDoesNotStackOverflow
#[test]
fn test_crtp_self_referential_template_type_map_does_not_stack_overflow() {
    let reporter = Arc::new(Mutex::new(TestErrorReporter::new()));
    let mut ast = Ast::new();
    let mut reg = JSTypeRegistry::new(
        &mut ast,
        Box::new(SharedTestErrorReporter(reporter.clone())),
        Vec::new(),
    );
    let empty_scope: Arc<dyn StaticTypedScope> = Arc::new(MapBasedScope::empty_scope());

    let key_e_base = reg.create_template_type(&ast, "E_base");
    let key_s_base = reg.create_template_type(&ast, "S_base");
    let key_e_sub = reg.create_template_type(&ast, "E_sub");
    let key_t_comp = reg.create_template_type(&ast, "T_comp");
    let key_c_cut = reg.create_template_type(&ast, "C_cut");

    let imm_inst;
    let cut_inst;
    {
        let mut closer = reg.get_resolver().open_for_definition();
        let abs_ctor = FunctionTypeBuilder::new()
            .for_constructor()
            .with_name("AbstractImmutableJsSet")
            .with_template_keys(&mut reg, &ast, vec![key_e_base, key_s_base])
            .build(&mut reg, &ast);
        let abs_inst = abs_ctor.get_instance_type(&reg).unwrap();
        reg.declare_type(&ast, None, "AbstractImmutableJsSet", abs_inst);

        let comp_ctor = FunctionTypeBuilder::new()
            .for_interface()
            .with_name("Comparable")
            .with_template_keys(&mut reg, &ast, vec![key_t_comp])
            .build(&mut reg, &ast);
        let comp_inst = comp_ctor.get_instance_type(&reg).unwrap();
        reg.declare_type(&ast, None, "Comparable", comp_inst);

        let fwd_imm = NamedTypeBuilder::new(&reg, "ImmutableJsSet")
            .set_scope(Some(empty_scope.clone()))
            .set_resolution_kind(ResolutionKind::TYPE_NAME)
            .set_error_reporting_location("crtp.js", 1, 0)
            .set_template_types(vec![key_e_sub])
            .build(&mut reg, &ast);
        let abs_base = reg.create_templatized_type(&ast, abs_inst, &[key_e_sub, fwd_imm]);
        let imm_ctor = FunctionTypeBuilder::new()
            .for_constructor()
            .with_name("ImmutableJsSet")
            .with_template_keys(&mut reg, &ast, vec![key_e_sub])
            .with_prototype_based_on(abs_base)
            .build(&mut reg, &ast);
        imm_inst = imm_ctor.get_instance_type(&reg).unwrap();
        imm_inst.merge_supertype_template_types(&mut reg, &ast, abs_base);
        reg.declare_type(&ast, None, "ImmutableJsSet", imm_inst);

        let fwd_cut = NamedTypeBuilder::new(&reg, "Cut")
            .set_scope(Some(empty_scope.clone()))
            .set_resolution_kind(ResolutionKind::TYPE_NAME)
            .set_error_reporting_location("crtp.js", 2, 0)
            .set_template_types(vec![key_c_cut])
            .build(&mut reg, &ast);
        let comp_cut = reg.create_templatized_type(&ast, comp_inst, &[fwd_cut]);
        let cut_ctor = FunctionTypeBuilder::new()
            .for_constructor()
            .with_name("Cut")
            .with_template_keys(&mut reg, &ast, vec![key_c_cut])
            .build(&mut reg, &ast);
        cut_ctor.set_implemented_interfaces(&mut reg, &ast, vec![comp_cut]);
        cut_inst = cut_ctor.get_instance_type(&reg).unwrap();
        reg.declare_type(&ast, None, "Cut", cut_inst);
        closer.close(&mut reg, &ast);
    }

    let str_js = reg.get_native_type(JSTypeNative::STRING_TYPE);
    let num_js = reg.get_native_type(JSTypeNative::NUMBER_TYPE);

    let imm_str = reg.create_templatized_type(&ast, imm_inst, &[str_js]);
    let imm_str_map = imm_str.get_template_type_map(&reg);
    let resolved = imm_str_map.get_resolved_template_type(&mut reg, &ast, key_e_base);
    TypeSubject::assert_type(resolved).is_equal_to(&mut reg, &ast, str_js);
    let resolved = imm_str_map.get_resolved_template_type(&mut reg, &ast, key_e_sub);
    TypeSubject::assert_type(resolved).is_equal_to(&mut reg, &ast, str_js);
    let resolved = imm_str_map.get_resolved_template_type(&mut reg, &ast, key_s_base);
    assert!(resolved.is_named_type(&reg));

    let cut_num = reg.create_templatized_type(&ast, cut_inst, &[num_js]);
    let cut_num_map = cut_num.get_template_type_map(&reg);
    let resolved = cut_num_map.get_resolved_template_type(&mut reg, &ast, key_c_cut);
    TypeSubject::assert_type(resolved).is_equal_to(&mut reg, &ast, num_js);
    let resolved = cut_num_map.get_resolved_template_type(&mut reg, &ast, key_t_comp);
    assert!(resolved.is_named_type(&reg));
    reporter
        .lock()
        .unwrap()
        .verify_has_encountered_all_warnings_and_errors();
}

// port: JSTypeRegistryTest#testDefineInferredStaticPropertyOnFunctionJoinsAndPreservesDeclared
#[test]
fn test_define_inferred_static_property_on_function_joins_and_preserves_declared() {
    let reporter = Arc::new(Mutex::new(TestErrorReporter::new()));
    let mut ast = Ast::new();
    let mut reg = JSTypeRegistry::new(
        &mut ast,
        Box::new(SharedTestErrorReporter(reporter.clone())),
        Vec::new(),
    );
    let null_type = reg.get_native_type(JSTypeNative::NULL_TYPE);
    let arr_type = reg.get_native_type(JSTypeNative::ARRAY_TYPE);
    let num_type = reg.get_native_type(JSTypeNative::NUMBER_TYPE);
    let str_type = reg.get_native_type(JSTypeNative::STRING_TYPE);

    let ctor;
    {
        let mut closer = reg.get_resolver().open_for_definition();
        ctor = FunctionTypeBuilder::new()
            .with_name("Gesture")
            .for_constructor()
            .build(&mut reg, &ast);
        closer.close(&mut reg, &ast);
    }

    // Repeated inferred static property assignments join via getLeastSupertype.
    ctor.define_inferred_property(&mut reg, &ast, "onMouseMoveWrapper_", null_type, None);
    ctor.define_inferred_property(&mut reg, &ast, "onMouseMoveWrapper_", arr_type, None);

    let joined = ctor.find_property_type(&mut reg, &ast, "onMouseMoveWrapper_");
    assert!(joined.is_some());
    assert_eq!(joined.unwrap().to_string(&mut reg, &ast), "(Array|null)");
    assert!(ctor.is_property_type_inferred(&mut reg, &ast, "onMouseMoveWrapper_"));

    // Declared static property must not be overwritten by a subsequent inferred assignment.
    assert!(ctor.define_declared_property(&mut reg, &ast, "declStatic", num_type, None));
    ctor.define_inferred_property(&mut reg, &ast, "declStatic", str_type, None);
    let decl = ctor.find_property_type(&mut reg, &ast, "declStatic");
    TypeSubject::assert_type(decl).is_same_instance_as(num_type);
    assert!(ctor.is_property_type_declared(&mut reg, &ast, "declStatic"));
    reporter
        .lock()
        .unwrap()
        .verify_has_encountered_all_warnings_and_errors();
}

// port: JSTypeRegistryTest#testTemplateTypeReplacerConstructorThisRestrictsNullableObject
#[test]
fn test_template_type_replacer_constructor_this_restricts_nullable_object() {
    let reporter = Arc::new(Mutex::new(TestErrorReporter::new()));
    let mut ast = Ast::new();
    let mut reg = JSTypeRegistry::new(
        &mut ast,
        Box::new(SharedTestErrorReporter(reporter.clone())),
        Vec::new(),
    );
    let unknown_type = reg.get_native_type(JSTypeNative::UNKNOWN_TYPE);
    let null_type = reg.get_native_type(JSTypeNative::NULL_TYPE);

    let item_inst;
    let other_inst;
    let ctor_tpl;
    let tpl_t;
    {
        let mut closer = reg.get_resolver().open_for_definition();
        let item_ctor = FunctionTypeBuilder::new()
            .with_name("ToolboxItem")
            .for_constructor()
            .build(&mut reg, &ast);
        item_inst = item_ctor.get_instance_type(&reg).unwrap();

        let other_ctor = FunctionTypeBuilder::new()
            .with_name("OtherItem")
            .for_constructor()
            .build(&mut reg, &ast);
        other_inst = other_ctor.get_instance_type(&reg).unwrap();

        tpl_t = reg.create_template_type(&ast, "T");
        let params = reg.create_parameters_with_var_args(&[unknown_type]);
        ctor_tpl = FunctionTypeBuilder::new()
            .for_constructor()
            .with_type_of_this(tpl_t)
            .with_parameters(params)
            .with_return_type(unknown_type)
            .build(&mut reg, &ast);
        closer.close(&mut reg, &ast);
    }

    // Binding T -> (ToolboxItem|null) strips null on constructor typeOfThis.
    let nullable_item = reg.create_nullable_type(&ast, item_inst);
    let mut bindings1 = IndexMap::default();
    bindings1.insert(tpl_t, Some(nullable_item));
    let mut replacer1 = TemplateTypeReplacer::for_inference(&mut reg, &ast, &bindings1);
    let rebuilt = ctor_tpl.visit(&mut reg, &ast, &mut replacer1);
    assert!(replacer1.has_made_replacement());
    let rebuilt_fn = rebuilt.to_maybe_function_type(&reg);
    assert!(rebuilt_fn.is_some());
    let rebuilt_fn = rebuilt_fn.unwrap();
    TypeSubject::assert_type(rebuilt_fn.get_type_of_this(&reg)).is_same_instance_as(item_inst);
    TypeSubject::assert_type(rebuilt_fn.get_instance_type(&reg)).is_same_instance_as(item_inst);
    assert_eq!(
        rebuilt_fn.to_string(&mut reg, &ast),
        "function(new:ToolboxItem, ...?): ?"
    );

    // Binding T -> (ToolboxItem|OtherItem|null) restricts to a union (non-ObjectType), leaving
    // typeOfThis untouched.
    let union_nullable = reg.create_union_type(&ast, &[item_inst, other_inst, null_type]);
    let mut bindings2 = IndexMap::default();
    bindings2.insert(tpl_t, Some(union_nullable));
    let mut replacer2 = TemplateTypeReplacer::for_inference(&mut reg, &ast, &bindings2);
    let rebuilt_union = ctor_tpl.visit(&mut reg, &ast, &mut replacer2);
    assert!(replacer2.has_made_replacement());
    let rebuilt_union_fn = rebuilt_union.to_maybe_function_type(&reg);
    assert!(rebuilt_union_fn.is_some());
    let rebuilt_union_fn = rebuilt_union_fn.unwrap();
    TypeSubject::assert_type(rebuilt_union_fn.get_type_of_this(&reg)).is_equal_to(
        &mut reg,
        &ast,
        union_nullable,
    );

    // Binding T -> null preserves null as typeOfThis.
    let mut bindings3 = IndexMap::default();
    bindings3.insert(tpl_t, Some(null_type));
    let mut replacer3 = TemplateTypeReplacer::for_inference(&mut reg, &ast, &bindings3);
    let rebuilt_null = ctor_tpl.visit(&mut reg, &ast, &mut replacer3);
    assert!(replacer3.has_made_replacement());
    let rebuilt_null_fn = rebuilt_null.to_maybe_function_type(&reg);
    assert!(rebuilt_null_fn.is_some());
    let rebuilt_null_fn = rebuilt_null_fn.unwrap();
    TypeSubject::assert_type(rebuilt_null_fn.get_type_of_this(&reg)).is_same_instance_as(null_type);
    reporter
        .lock()
        .unwrap()
        .verify_has_encountered_all_warnings_and_errors();
}

// port: JSTypeRegistryTest#testGetCtorImplementedInterfacesEmptyOnFunctionTypeConstructor
#[test]
fn test_get_ctor_implemented_interfaces_empty_on_function_type_constructor() {
    let reporter = Arc::new(Mutex::new(TestErrorReporter::new()));
    let mut ast = Ast::new();
    let mut reg = JSTypeRegistry::new(
        &mut ast,
        Box::new(SharedTestErrorReporter(reporter.clone())),
        Vec::new(),
    );

    let base_iface_ctor;
    let sub_iface_ctor;
    let impl_ctor;
    {
        let mut closer = reg.get_resolver().open_for_definition();
        base_iface_ctor = FunctionTypeBuilder::new()
            .for_interface()
            .with_name("IBase")
            .build(&mut reg, &ast);
        sub_iface_ctor = FunctionTypeBuilder::new()
            .for_interface()
            .with_name("ISub")
            .build(&mut reg, &ast);
        impl_ctor = FunctionTypeBuilder::new()
            .for_constructor()
            .with_name("BootstrapImpl")
            .build(&mut reg, &ast);
        closer.close(&mut reg, &ast);
    }
    let base_iface_inst = base_iface_ctor.get_instance_type(&reg).unwrap();
    let sub_iface_inst = sub_iface_ctor.get_instance_type(&reg).unwrap();
    let sub_iface_proto = sub_iface_ctor.get_prototype(&mut reg, &ast);
    sub_iface_ctor.set_extended_interfaces(&mut reg, &ast, vec![base_iface_inst]);

    let impl_inst = impl_ctor.get_instance_type(&reg).unwrap();
    let impl_proto = impl_ctor.get_prototype(&mut reg, &ast);
    impl_ctor.set_implemented_interfaces(&mut reg, &ast, vec![base_iface_inst]);

    // Constructor/interface FunctionTypes themselves do not expose instance @implements/@extends
    // interfaces, and typeof Ctor / typeof ISub are not subtypes of IBase.
    assert!(
        impl_ctor
            .get_ctor_implemented_interfaces(&mut reg, &ast)
            .is_empty()
    );
    assert!(
        sub_iface_ctor
            .get_ctor_extended_interfaces(&mut reg, &ast)
            .is_empty()
    );
    TypeSubject::assert_type(impl_ctor).is_not_subtype_of(&mut reg, &ast, base_iface_inst);
    TypeSubject::assert_type(sub_iface_ctor).is_not_subtype_of(&mut reg, &ast, base_iface_inst);

    // Instance and prototype objects retain constructor interfaces and instances remain subtypes.
    let impl_inst_ifaces = impl_inst.get_ctor_implemented_interfaces(&mut reg, &ast);
    assert_eq!(impl_inst_ifaces.len(), 1);
    assert!(impl_inst_ifaces[0].equals(&mut reg, &ast, base_iface_inst));
    let impl_proto_ifaces = impl_proto.get_ctor_implemented_interfaces(&mut reg, &ast);
    assert_eq!(impl_proto_ifaces.len(), 1);
    assert!(impl_proto_ifaces[0].equals(&mut reg, &ast, base_iface_inst));
    let sub_inst_ifaces = sub_iface_inst.get_ctor_extended_interfaces(&mut reg, &ast);
    assert_eq!(sub_inst_ifaces.len(), 1);
    assert!(sub_inst_ifaces[0].equals(&mut reg, &ast, base_iface_inst));
    let sub_proto_ifaces = sub_iface_proto.get_ctor_extended_interfaces(&mut reg, &ast);
    assert_eq!(sub_proto_ifaces.len(), 1);
    assert!(sub_proto_ifaces[0].equals(&mut reg, &ast, base_iface_inst));
    TypeSubject::assert_type(impl_inst).is_subtype_of(&mut reg, &ast, base_iface_inst);
    TypeSubject::assert_type(sub_iface_inst).is_subtype_of(&mut reg, &ast, base_iface_inst);
    reporter
        .lock()
        .unwrap()
        .verify_has_encountered_all_warnings_and_errors();
}

// port: JSTypeRegistryTest#testGetTypeWithLocationNoneScopeLeavesClosureNamespaceUnresolved
#[test]
fn test_get_type_with_location_none_scope_leaves_closure_namespace_unresolved() {
    let reporter = Arc::new(Mutex::new(TestErrorReporter::new()));
    let mut error_reporter = SharedTestErrorReporter(reporter.clone());
    let mut ast = Ast::new();
    let mut reg = JSTypeRegistry::new(&mut ast, Box::new(error_reporter.clone()), Vec::new());

    let msg_ctor;
    let global_bar_ctor;
    {
        let mut closer = reg.get_resolver().open_for_definition();
        msg_ctor = FunctionTypeBuilder::new()
            .for_constructor()
            .with_name("Message")
            .build(&mut reg, &ast);
        global_bar_ctor = FunctionTypeBuilder::new()
            .for_constructor()
            .with_name("GlobalBar")
            .build(&mut reg, &ast);
        closer.close(&mut reg, &ast);
    }
    let msg_inst = msg_ctor.get_instance_type(&reg).unwrap();

    // Register a non-legacy goog.module('jspb') exporting Message.
    let exports_obj = reg.create_anonymous_object_type(&ast, None);
    assert!(exports_obj.define_declared_property(&mut reg, &ast, "Message", msg_ctor, None));
    reg.register_non_legacy_closure_namespace("jspb", None, exports_obj);

    // Also declare a global type as a positive control when scope is null.
    let global_bar_inst = global_bar_ctor.get_instance_type(&reg).unwrap();
    assert!(reg.declare_type(&ast, None, "GlobalBar", global_bar_inst));

    // 1. Null scope: jspb.Message is not in the global name table, so getType returns a NamedType
    // with null resolutionScope that stays unresolved.
    let none_scope_type =
        reg.get_type_with_location(&ast, None, "jspb.Message", "conformance.js", 1, 0);
    let resolved_none = none_scope_type.resolve_with_reporter(&mut reg, &ast, &mut error_reporter);
    TypeSubject::assert_type(resolved_none).is_same_instance_as(none_scope_type);
    assert!(resolved_none.is_named_type(&reg));
    assert!(resolved_none.is_unknown_type(&mut reg, &ast));

    // 2. Non-null scope resolves jspb.Message via the Closure namespace to Message instance type.
    let empty_scope: Arc<dyn StaticTypedScope> = Arc::new(MapBasedScope::empty_scope());
    let some_scope_type =
        reg.get_type_with_location(&ast, Some(empty_scope), "jspb.Message", "use.js", 1, 0);
    TypeSubject::assert_type(some_scope_type.resolve_with_reporter(
        &mut reg,
        &ast,
        &mut error_reporter,
    ))
    .is_same_instance_as(msg_inst);

    // 3. Globally declared types still resolve directly with a null scope.
    let global_bar_type =
        reg.get_type_with_location(&ast, None, "GlobalBar", "conformance.js", 2, 0);
    TypeSubject::assert_type(global_bar_type).is_same_instance_as(global_bar_inst);
    reporter
        .lock()
        .unwrap()
        .verify_has_encountered_all_warnings_and_errors();
}

// port: JSTypeRegistryTest#testRestrictByNotNullOrUndefinedUnwrapsSingletonUnion
#[test]
fn test_restrict_by_not_null_or_undefined_unwraps_singleton_union() {
    let reporter = Arc::new(Mutex::new(TestErrorReporter::new()));
    let mut ast = Ast::new();
    let mut reg = JSTypeRegistry::new(
        &mut ast,
        Box::new(SharedTestErrorReporter(reporter.clone())),
        Vec::new(),
    );
    let empty_scope: Arc<dyn StaticTypedScope> = Arc::new(MapBasedScope::empty_scope());
    let fn_type = reg.get_native_type(JSTypeNative::FUNCTION_TYPE);
    let no_type = reg.get_native_type(JSTypeNative::NO_TYPE);
    let num_type = reg.get_native_type(JSTypeNative::NUMBER_TYPE);
    let str_type = reg.get_native_type(JSTypeNative::STRING_TYPE);

    // Produce degenerate singleton UnionType([Function]) and UnionType([None]) instances by
    // resolving forward-referenced alternates that collapse to a single member in place.
    let singleton_fn_union;
    let singleton_no_type_union;
    {
        let mut closer = reg.get_resolver().open_for_definition();
        let named_fn_a =
            reg.create_named_type(&ast, Some(empty_scope.clone()), "FnA", "a.js", 1, 0);
        let named_fn_b =
            reg.create_named_type(&ast, Some(empty_scope.clone()), "FnB", "a.js", 2, 0);
        singleton_fn_union = reg.create_union_type(&ast, &[named_fn_a, named_fn_b]);

        let named_no_a =
            reg.create_named_type(&ast, Some(empty_scope.clone()), "NoA", "a.js", 3, 0);
        let named_no_b = reg.create_named_type(&ast, Some(empty_scope), "NoB", "a.js", 4, 0);
        singleton_no_type_union = reg.create_union_type(&ast, &[named_no_a, named_no_b]);

        let params_num = reg.create_parameters(&[num_type]);
        let fn_a = FunctionTypeBuilder::new()
            .with_parameters(params_num)
            .build(&mut reg, &ast);
        let params_str = reg.create_parameters(&[str_type]);
        let fn_b = FunctionTypeBuilder::new()
            .with_parameters(params_str)
            .build(&mut reg, &ast);
        reg.declare_type(&ast, None, "FnA", fn_a);
        reg.declare_type(&ast, None, "FnB", fn_b);

        reg.declare_type(&ast, None, "NoA", no_type);
        reg.declare_type(&ast, None, "NoB", no_type);
        closer.close(&mut reg, &ast);
    }

    assert!(singleton_fn_union.is_union_type(&reg));
    let fn_alts = singleton_fn_union
        .to_maybe_union_type(&reg)
        .unwrap()
        .get_alternates(&mut reg, &ast);
    assert_eq!(fn_alts.len(), 1);
    assert!(fn_alts[0].equals(&mut reg, &ast, fn_type));
    for restricted in [
        singleton_fn_union.restrict_by_not_null_or_undefined(&mut reg, &ast),
        singleton_fn_union.restrict_by_not_undefined(&mut reg, &ast),
        singleton_fn_union.restrict_by_not_null(&mut reg, &ast),
    ] {
        assert!(!restricted.is_union_type(&reg));
        TypeSubject::assert_type(restricted).is_same_instance_as(fn_type);
    }

    assert!(singleton_no_type_union.is_union_type(&reg));
    let no_alts = singleton_no_type_union
        .to_maybe_union_type(&reg)
        .unwrap()
        .get_alternates(&mut reg, &ast);
    assert_eq!(no_alts.len(), 1);
    assert!(no_alts[0].equals(&mut reg, &ast, no_type));
    for restricted in [
        singleton_no_type_union.restrict_by_not_null_or_undefined(&mut reg, &ast),
        singleton_no_type_union.restrict_by_not_undefined(&mut reg, &ast),
        singleton_no_type_union.restrict_by_not_null(&mut reg, &ast),
    ] {
        assert!(!restricted.is_union_type(&reg));
        TypeSubject::assert_type(restricted).is_same_instance_as(no_type);
    }
    reporter
        .lock()
        .unwrap()
        .verify_has_encountered_all_warnings_and_errors();
}

// port: JSTypeRegistryTest#testRecordTypePropertyDefinitionsRegisterOnSentinel
#[test]
fn test_record_type_property_definitions_register_on_sentinel() {
    let reporter = Arc::new(Mutex::new(TestErrorReporter::new()));
    let mut ast = Ast::new();
    let mut reg = JSTypeRegistry::new(
        &mut ast,
        Box::new(SharedTestErrorReporter(reporter.clone())),
        Vec::new(),
    );
    let num_type = reg.get_native_type(JSTypeNative::NUMBER_TYPE);
    let str_type = reg.get_native_type(JSTypeNative::STRING_TYPE);
    let obj_type = reg.get_native_type(JSTypeNative::OBJECT_TYPE);

    let mut rec_builder = RecordTypeBuilder::new();
    rec_builder.add_property("declaredProp", num_type, None);
    let rec_a = rec_builder.build(&mut reg, &ast).to_maybe_object_type(&reg);
    assert!(rec_a.is_some());
    let rec_a = rec_a.unwrap();

    assert_eq!(
        reg.can_property_be_defined(&ast, obj_type, "inferredProp"),
        PropDefinitionKind::UNKNOWN
    );
    assert_eq!(
        reg.can_property_be_defined(&ast, obj_type, "declaredExtra"),
        PropDefinitionKind::UNKNOWN
    );

    // 1. Inferred property write on frozen RecordType does not mutate own properties, but registers
    // on the sentinel type so canPropertyBeDefined(Object, ...) returns LOOSE.
    rec_a.define_inferred_property(&mut reg, &ast, "inferredProp", num_type, None);
    assert!(!rec_a.has_own_property(&mut reg, &ast, "inferredProp"));
    assert_eq!(
        reg.can_property_be_defined(&ast, obj_type, "inferredProp"),
        PropDefinitionKind::LOOSE
    );

    // 2. Declared property write on frozen RecordType returns false without mutating own
    // properties, while still registering on the sentinel type.
    assert!(!rec_a.define_declared_property(&mut reg, &ast, "declaredExtra", str_type, None));
    assert!(!rec_a.has_own_property(&mut reg, &ast, "declaredExtra"));
    assert_eq!(
        reg.can_property_be_defined(&ast, obj_type, "declaredExtra"),
        PropDefinitionKind::LOOSE
    );

    // 3. Inferred write to an already-declared property on a RecordType does not mutate or widen
    // its declared property type, and unrelated unregistered names remain UNKNOWN.
    rec_a.define_inferred_property(&mut reg, &ast, "declaredProp", str_type, None);
    TypeSubject::assert_type(rec_a.get_property_type(&mut reg, &ast, "declaredProp"))
        .is_same_instance_as(num_type);
    assert_eq!(
        reg.can_property_be_defined(&ast, obj_type, "neverRegistered"),
        PropDefinitionKind::UNKNOWN
    );
    reporter
        .lock()
        .unwrap()
        .verify_has_encountered_all_warnings_and_errors();
}

// port: JSTypeRegistryTest#testMatchConstraintInfersRecordPropertyOnAnonymousFunctionType
#[test]
fn test_match_constraint_infers_record_property_on_anonymous_function_type() {
    let reporter = Arc::new(Mutex::new(TestErrorReporter::new()));
    let mut ast = Ast::new();
    let mut reg = JSTypeRegistry::new(
        &mut ast,
        Box::new(SharedTestErrorReporter(reporter.clone())),
        Vec::new(),
    );
    let str_type = reg.get_native_type(JSTypeNative::STRING_TYPE);
    let mut rec_builder = RecordTypeBuilder::new();
    rec_builder.add_property("type", str_type, None);
    let rec = rec_builder.build(&mut reg, &ast);

    // 1. Anonymous function inside a union matched against itself gains inferred record property.
    let anon_fn = FunctionTypeBuilder::new().build(&mut reg, &ast);
    let union = reg.create_union_type(&ast, &[anon_fn, rec]);
    union.match_constraint(&mut reg, &ast, union);

    assert!(anon_fn.has_own_property(&mut reg, &ast, "type"));
    assert_eq!(
        anon_fn
            .get_property_type(&mut reg, &ast, "type")
            .to_string(&mut reg, &ast),
        "(string|undefined)"
    );

    // 2. Direct matchConstraint on an anonymous FunctionType also defines the inferred property.
    let anon_fn2 = FunctionTypeBuilder::new().build(&mut reg, &ast);
    anon_fn2.match_constraint(&mut reg, &ast, rec);
    assert!(anon_fn2.has_own_property(&mut reg, &ast, "type"));
    assert_eq!(
        anon_fn2
            .get_property_type(&mut reg, &ast, "type")
            .to_string(&mut reg, &ast),
        "(string|undefined)"
    );

    // 3. Negative control: named FunctionType has a reference name and must not be mutated.
    let named_fn = FunctionTypeBuilder::new()
        .with_name("NamedHandler")
        .build(&mut reg, &ast);
    named_fn.match_constraint(&mut reg, &ast, rec);
    assert!(!named_fn.has_own_property(&mut reg, &ast, "type"));
    reporter
        .lock()
        .unwrap()
        .verify_has_encountered_all_warnings_and_errors();
}

// port: JSTypeRegistryTest#testRecordExtendingFunctionDoesNotInheritPrototypeSlot
#[test]
fn test_record_extending_function_does_not_inherit_prototype_slot() {
    let reporter = Arc::new(Mutex::new(TestErrorReporter::new()));
    let mut ast = Ast::new();
    let mut reg = JSTypeRegistry::new(
        &mut ast,
        Box::new(SharedTestErrorReporter(reporter.clone())),
        Vec::new(),
    );
    let fn_ctor = reg.get_native_function_type(JSTypeNative::FUNCTION_FUNCTION_TYPE);
    let _unused_fn_proto = fn_ctor.get_prototype(&mut reg, &ast);
    let fn_inst = reg.get_native_object_type(JSTypeNative::FUNCTION_TYPE);

    let iface_inst;
    let child_obj;
    {
        let mut closer = reg.get_resolver().open_for_definition();
        let iface_ctor = FunctionTypeBuilder::new()
            .for_interface()
            .with_name("PatchedFn")
            .build(&mut reg, &ast);
        iface_ctor.set_implicit_match(&mut reg, true);
        iface_ctor.set_extended_interfaces(&mut reg, &ast, vec![fn_inst]);
        iface_inst = iface_ctor.get_instance_type(&reg).unwrap();

        child_obj = reg.create_anonymous_object_type(&ast, None);
        PrototypeObjectType::set_implicit_prototype(child_obj, &mut reg, Some(fn_ctor));
        closer.close(&mut reg, &ast);
    }

    let proto_key = PropertyKey::String(JsString::from("prototype"));
    let unk = reg.get_native_type(JSTypeNative::UNKNOWN_TYPE);

    // Direct FunctionType keeps "prototype" visibility via getSlot (outside PropertyMap).
    assert!(
        fn_ctor
            .get_slot(&mut reg, &ast, proto_key.clone())
            .is_some()
    );
    assert!(
        fn_ctor
            .find_closest_definition(&mut reg, &ast, proto_key.clone())
            .is_none()
    );
    assert!(fn_ctor.has_property(&mut reg, &ast, proto_key.clone()));
    assert!(fn_ctor.has_property(&mut reg, &ast, "prototype"));
    assert!(
        fn_ctor
            .find_property_type(&mut reg, &ast, "prototype")
            .is_some()
    );

    // Neither secondary extended interfaces nor primary prototype ancestors inherit prototypeSlot.
    for obj in [iface_inst, child_obj] {
        assert!(obj.get_slot(&mut reg, &ast, proto_key.clone()).is_none());
        assert!(
            obj.find_closest_definition(&mut reg, &ast, proto_key.clone())
                .is_none()
        );
        assert!(
            obj.get_closest_defining_type(&mut reg, &ast, "prototype")
                .is_none()
        );
        assert!(!obj.has_property(&mut reg, &ast, proto_key.clone()));
        assert!(
            obj.find_property_type(&mut reg, &ast, proto_key.clone())
                .is_none()
        );
        TypeSubject::assert_type(obj.get_property_type(&mut reg, &ast, proto_key.clone()))
            .is_same_instance_as(unk);
        assert!(!obj.has_property(&mut reg, &ast, "prototype"));
        assert!(
            obj.find_property_type(&mut reg, &ast, "prototype")
                .is_none()
        );
    }
    reporter
        .lock()
        .unwrap()
        .verify_has_encountered_all_warnings_and_errors();
}

// port: JSTypeRegistryTest#testLeastSupertypeEqualUnionsPreservesLeftUnion
#[test]
fn test_least_supertype_equal_unions_preserves_left_union() {
    let reporter = Arc::new(Mutex::new(TestErrorReporter::new()));
    let mut ast = Ast::new();
    let mut reg = JSTypeRegistry::new(
        &mut ast,
        Box::new(SharedTestErrorReporter(reporter.clone())),
        Vec::new(),
    );
    let void_type = reg.get_native_type(JSTypeNative::VOID_TYPE);
    let unk_type = reg.get_native_type(JSTypeNative::UNKNOWN_TYPE);
    let bool_type = reg.get_native_type(JSTypeNative::BOOLEAN_TYPE);

    let named;
    let u_named;
    let u_unk;
    {
        let mut closer = reg.get_resolver().open_for_definition();
        named = reg.create_named_type(&ast, None, "ns.Node", "t.js", 1, 0);
        u_named = reg.create_union_type(&ast, &[void_type, named]);
        u_unk = reg.create_union_type(&ast, &[unk_type, void_type]);
        closer.close(&mut reg, &ast);
    }

    assert!(named.is_resolved(&reg));
    assert!(named.is_unknown_type(&mut reg, &ast));
    assert!(!named.is_no_resolved_type(&reg));
    assert_eq!(
        named.get_possible_to_boolean_outcomes(&reg),
        BooleanLiteralSet::TRUE
    );
    TypeSubject::assert_type(u_named).is_equal_to(&mut reg, &ast, u_unk);

    // createUnionType collapses [uNamed, uUnk] to a union containing UnknownType.
    let built_union = reg.create_union_type(&ast, &[u_named, u_unk]);
    let built_alts = built_union
        .to_maybe_union_type(&reg)
        .unwrap()
        .get_alternates(&mut reg, &ast);
    assert!(
        built_alts
            .iter()
            .any(|&t| t.equals(&mut reg, &ast, unk_type))
    );

    // getLeastSupertype on equal unions preserves the left operand (thisType).
    let joined_lr = u_named.get_least_supertype(&mut reg, &ast, u_unk);
    TypeSubject::assert_type(joined_lr).is_same_instance_as(u_named);

    // Restricting joinedLr by Outcome.FALSE drops NamedType (ToBoolean == TRUE), leaving
    // undefined, so joining with boolean produces (boolean|undefined).
    let falsy_left = joined_lr.get_restricted_type_given_outcome(&mut reg, &ast, Outcome::FALSE);
    TypeSubject::assert_type(falsy_left).is_same_instance_as(void_type);
    let and_type = falsy_left.get_least_supertype(&mut reg, &ast, bool_type);
    let and_alts = and_type
        .to_maybe_union_type(&reg)
        .unwrap()
        .get_alternates(&mut reg, &ast);
    assert_eq!(and_alts.len(), 2);
    assert!(
        (and_alts[0].equals(&mut reg, &ast, void_type)
            && and_alts[1].equals(&mut reg, &ast, bool_type))
            || (and_alts[0].equals(&mut reg, &ast, bool_type)
                && and_alts[1].equals(&mut reg, &ast, void_type))
    );

    // Reversed order preserves uUnk (thisType).
    TypeSubject::assert_type(u_unk.get_least_supertype(&mut reg, &ast, u_named))
        .is_same_instance_as(u_unk);

    // Non-union equal unknown pair (unresolved NamedType vs UnknownType) behaves identically.
    TypeSubject::assert_type(reg.create_union_type(&ast, &[named, unk_type]))
        .is_same_instance_as(unk_type);
    TypeSubject::assert_type(named.get_least_supertype(&mut reg, &ast, unk_type))
        .is_same_instance_as(named);
    TypeSubject::assert_type(unk_type.get_least_supertype(&mut reg, &ast, named))
        .is_same_instance_as(unk_type);
    reporter
        .lock()
        .unwrap()
        .verify_has_encountered_all_warnings_and_errors();
}

// port: JSTypeRegistryTest#testTypeofQualifiedNamePropertyOnUnionOwnerUsesRegistry
#[test]
fn test_typeof_qualified_name_property_on_union_owner_uses_registry() {
    use closure_jstype::function_type::Parameter;
    use closure_rhino::ir::IR;

    let reporter = Arc::new(Mutex::new(TestErrorReporter::new()));
    let mut ast = Ast::new();
    let mut reg = JSTypeRegistry::new(
        &mut ast,
        Box::new(SharedTestErrorReporter(reporter.clone())),
        Vec::new(),
    );
    let str_type = reg.get_native_type(JSTypeNative::STRING_TYPE);
    let void_type = reg.get_native_type(JSTypeNative::VOID_TYPE);
    let null_type = reg.get_native_type(JSTypeNative::NULL_TYPE);

    let method_fn;
    let union_undef;
    let union_null;
    {
        let mut closer = reg.get_resolver().open_for_definition();
        let ctor = FunctionTypeBuilder::new()
            .for_constructor()
            .with_name("CryptoLike")
            .build(&mut reg, &ast);
        let proto = ctor.get_prototype(&mut reg, &ast);
        let inst = ctor.get_instance_type(&reg).unwrap();
        method_fn = FunctionTypeBuilder::new()
            .with_parameters(vec![Parameter::create(str_type, false, false)])
            .with_return_type(str_type)
            .build(&mut reg, &ast);
        assert!(proto.define_declared_property(&mut reg, &ast, "getRandomValues", method_fn, None));
        union_undef = reg.create_union_type(&ast, &[inst, void_type]);
        union_null = reg.create_union_type(&ast, &[inst, null_type]);
        closer.close(&mut reg, &ast);
    }

    struct ScopedSlot {
        slot: SimpleSlot,
        owner: Arc<UnionOwnerScope>,
    }
    impl StaticTypedSlot for ScopedSlot {
        fn get_name(&self, reg: &JSTypeRegistry) -> JsString {
            self.slot.get_name(reg)
        }
        fn get_type(&self, reg: &JSTypeRegistry) -> Option<TypeId> {
            self.slot.get_type(reg)
        }
        fn is_type_inferred(&self, reg: &JSTypeRegistry) -> bool {
            self.slot.is_type_inferred(reg)
        }
        fn get_declaration(&self, _reg: &JSTypeRegistry) -> Option<&dyn StaticTypedRef> {
            None
        }
        fn get_jsdoc_info(&self, _reg: &JSTypeRegistry) -> Option<Arc<JSDocInfo>> {
            None
        }
        fn get_scope(&self, _reg: &JSTypeRegistry) -> Option<&dyn StaticTypedScope> {
            Some(self.owner.as_ref())
        }
    }
    struct UnionOwnerScope {
        slots: OnceLock<IndexMap<JsString, ScopedSlot>>,
    }
    impl StaticTypedScope for UnionOwnerScope {
        fn get_root_node(&self) -> Option<NodeId> {
            None
        }
        fn get_parent_scope(&self) -> Option<&dyn StaticTypedScope> {
            None
        }
        fn get_slot(&self, _reg: &JSTypeRegistry, name: &JsString) -> Option<&dyn StaticTypedSlot> {
            self.slots
                .get()
                .and_then(|m| m.get(name))
                .map(|s| s as &dyn StaticTypedSlot)
        }
        fn get_own_slot(
            &self,
            reg: &JSTypeRegistry,
            name: &JsString,
        ) -> Option<&dyn StaticTypedSlot> {
            self.get_slot(reg, name)
        }
        fn get_type_of_this(&self, _reg: &JSTypeRegistry, _ast: &Ast) -> Option<TypeId> {
            None
        }
        fn get_topmost_scope_of_eventual_declaration(
            &self,
            _reg: &mut JSTypeRegistry,
            _ast: &Ast,
            name: &JsString,
        ) -> Option<&dyn StaticTypedScope> {
            if self.slots.get().is_some_and(|m| m.contains_key(name)) {
                Some(self)
            } else {
                None
            }
        }
    }

    let scope = Arc::new(UnionOwnerScope {
        slots: OnceLock::new(),
    });
    let mut map = IndexMap::default();
    map.insert(
        JsString::from("cryptoUndef"),
        ScopedSlot {
            slot: SimpleSlot::new("cryptoUndef", union_undef, false),
            owner: scope.clone(),
        },
    );
    map.insert(
        JsString::from("cryptoNull"),
        ScopedSlot {
            slot: SimpleSlot::new("cryptoNull", union_null, false),
            owner: scope.clone(),
        },
    );
    let _ = scope.slots.set(map);
    let scope_dyn: Arc<dyn StaticTypedScope> = scope.clone();

    {
        let mut closer = reg.get_resolver().open_for_definition();
        let s_undef = IR::string(&mut ast, "cryptoUndef.getRandomValues");
        let n_undef = ast.new_node_with_child(Token::TYPEOF, s_undef);
        let t_undef = reg.create_type_from_comment_node_with_location(
            &ast,
            n_undef,
            "t.js",
            Some(scope_dyn.clone()),
        );
        assert!(!t_undef.is_named_type(&reg));
        TypeSubject::assert_type(t_undef).is_same_instance_as(method_fn);

        let s_null = IR::string(&mut ast, "cryptoNull.getRandomValues");
        let n_null = ast.new_node_with_child(Token::TYPEOF, s_null);
        let t_null = reg.create_type_from_comment_node_with_location(
            &ast,
            n_null,
            "t.js",
            Some(scope_dyn.clone()),
        );
        assert!(!t_null.is_named_type(&reg));
        TypeSubject::assert_type(t_null).is_same_instance_as(method_fn);

        let s_missing = IR::string(&mut ast, "cryptoUndef.missingProp");
        let n_missing = ast.new_node_with_child(Token::TYPEOF, s_missing);
        let t_missing = reg.create_type_from_comment_node_with_location(
            &ast,
            n_missing,
            "t.js",
            Some(scope_dyn),
        );
        assert!(t_missing.is_named_type(&reg));
        closer.close(&mut reg, &ast);
    }
    let mut rep = reporter.lock().unwrap();
    rep.expect_all_warnings(&[
        "Missing type for `typeof` value. The value must be declared and const.",
    ]);
    rep.verify_has_encountered_all_warnings_and_errors();
}
