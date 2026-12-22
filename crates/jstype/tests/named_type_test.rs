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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 9e36fe5:
//   test/com/google/javascript/rhino/jstype/NamedTypeTest.java.

use closure_jstype::{
    TypeId,
    boolean_literal_set::BooleanLiteralSet,
    function_type::{FunctionType, FunctionTypeBuilder},
    js_type::JSType,
    js_type_class::JSTypeClass,
    js_type_native::JSTypeNative,
    js_type_registry::JSTypeRegistry,
    named_type::{NamedType, NamedTypeBuilder, ResolutionKind},
    no_resolved_type::NoResolvedType,
    object_type::ObjectType,
    rhino::js_type_expression::JSTypeExpressionExt,
    static_typed_scope::StaticTypedScope,
    templatized_type::TemplatizedType,
    testing::{
        base_js_type_test_case::{BaseJSTypeTestCase, SharedTestErrorReporter},
        map_based_scope::MapBasedScope,
        type_subject::TypeSubject,
    },
};
use closure_rhino::{
    error_reporter::NullErrorReporter, ir::IR, js_string::JsString,
    js_type_expression::JSTypeExpression, node::Ast, token::Token,
};
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
};

// port: NamedTypeTest#setUp
fn set_up() -> (BaseJSTypeTestCase, TypeId, TypeId) {
    let mut f = BaseJSTypeTestCase::new();
    let mut closer = f.reg.get_resolver().open_for_definition();
    let foo_ctor_type = FunctionTypeBuilder::new()
        .for_constructor()
        .with_name("Foo")
        .build(&mut f.reg, &f.ast);
    let foo_type = foo_ctor_type.get_instance_type(&f.reg).unwrap();
    closer.close(&mut f.reg, &f.ast);
    (f, foo_ctor_type, foo_type)
}
// port: NamedTypeTest#namedTypeBuilder
fn named_type_builder(f: &BaseJSTypeTestCase, name: &str) -> NamedTypeBuilder {
    NamedTypeBuilder::new(&f.reg, name)
        .set_resolution_kind(ResolutionKind::TYPE_NAME)
        .set_scope(Some(Arc::new(MapBasedScope::empty_scope())))
        .set_error_reporting_location("source", 1, 0)
}
// port: NamedTypeTest#createNominalType
fn create_nominal_type(f: &mut BaseJSTypeTestCase, name: &str) -> TypeId {
    let mut closer = f.reg.get_resolver().open_for_definition();
    let ctor_type = FunctionTypeBuilder::new()
        .for_constructor()
        .with_name(name)
        .build(&mut f.reg, &f.ast);
    let type_ = ctor_type.get_instance_type(&f.reg).unwrap();
    closer.close(&mut f.reg, &f.ast);
    type_
}
// port: NamedTypeTest#forceResolutionWith
fn force_resolution_with(
    f: &mut BaseJSTypeTestCase,
    type_: TypeId,
    proxy: NamedTypeBuilder,
) -> TypeId {
    proxy
        .set_referenced_type(type_)
        .set_resolution_kind(ResolutionKind::NONE)
        .build(&mut f.reg, &f.ast)
}
fn assert_equality_groups(f: &mut BaseJSTypeTestCase, groups: &[Vec<TypeId>]) {
    for (i, group) in groups.iter().enumerate() {
        for &a in group {
            TypeSubject::assert_type(a).is_not_equal_to(&mut f.reg, &f.ast, None);
            for (j, other) in groups.iter().enumerate() {
                for &b in other {
                    assert_eq!(a.equals(&mut f.reg, &f.ast, b), i == j);
                    assert_eq!(b.equals(&mut f.reg, &f.ast, a), i == j);
                    if i == j {
                        assert_eq!(a.hash_code(&f.reg), b.hash_code(&f.reg));
                    }
                }
            }
        }
    }
}

// port: NamedTypeTest#testResolutionPropagatesNamedTypePropertiesToResolvedType
#[test]
fn test_resolution_propagates_named_type_properties_to_resolved_type() {
    let (mut f, foo_ctor_type, foo_type) = set_up();
    let scope = Arc::new(MapBasedScope::new(vec![("Foo".into(), foo_ctor_type)]));
    let mut closer = f.reg.get_resolver().open_for_definition();
    let named_foo_type = named_type_builder(&f, "Foo")
        .set_scope(Some(scope))
        .build(&mut f.reg, &f.ast);
    named_foo_type.define_declared_property(&mut f.reg, &f.ast, "myProperty", f.number_type, None);
    let type_ = foo_type.get_property_type(&mut f.reg, &f.ast, "myProperty");
    f.assert_type_not_equals(f.number_type, type_);
    closer.close(&mut f.reg, &f.ast);
    let type_ = foo_type.get_property_type(&mut f.reg, &f.ast, "myProperty");
    f.assert_type_equals(f.number_type, type_);
}
// port: NamedTypeTest#testStateOfForwardDeclaredType_Unresolved
#[test]
fn test_state_of_forward_declared_type_unresolved() {
    let (mut f, _, _) = set_up();
    f.reset_registry_with_forward_declared_name("forwardDeclared");
    let mut closer = f.reg.get_resolver().open_for_definition();
    let type_ = named_type_builder(&f, "forwardDeclared").build(&mut f.reg, &f.ast);
    assert!(!type_.is_resolved(&f.reg));
    assert!(!type_.is_empty_type(&f.reg));
    f.assert_type_not_equals(f.unknown_type, type_);
    f.assert_type_equals(
        f.unknown_type,
        NamedType::get_referenced_type(type_, &f.reg),
    );
    closer.close(&mut f.reg, &f.ast);
}
// port: NamedTypeTest#testStateOfForwardDeclaredType_UnsuccesfullyResolved
#[test]
fn test_state_of_forward_declared_type_unsuccesfully_resolved() {
    let (mut f, _, _) = set_up();
    f.reset_registry_with_forward_declared_name("forwardDeclared");
    let type_ = named_type_builder(&f, "forwardDeclared").build(&mut f.reg, &f.ast);
    assert!(type_.is_unsuccessfully_resolved(&f.reg));
    assert!(!type_.is_unknown_type(&mut f.reg, &f.ast));
}
// port: NamedTypeTest#testStateOfForwardDeclaredType_SuccessfullyResolved
#[test]
fn test_state_of_forward_declared_type_successfully_resolved() {
    let (mut f, foo_ctor_type, foo_type) = set_up();
    let named_foo_type = named_type_builder(&f, "Foo")
        .set_scope(Some(Arc::new(MapBasedScope::new(vec![(
            "Foo".into(),
            foo_ctor_type,
        )]))))
        .build(&mut f.reg, &f.ast);
    named_foo_type.resolve_with_reporter(&mut f.reg, &f.ast, &mut NullErrorReporter);
    assert!(named_foo_type.is_successfully_resolved(&f.reg));
    f.assert_type_equals(named_foo_type, foo_type);
}
// port: NamedTypeTest#testEquality
#[test]
fn test_equality() {
    let (mut f, _, foo_type) = set_up();
    let bar_type = create_nominal_type(&mut f, "Bar");
    let anon_type = FunctionTypeBuilder::new().build(&mut f.reg, &f.ast);
    let mut closer = f.reg.get_resolver().open_for_definition();
    let foo_builder = named_type_builder(&f, "Foo");
    let no_foo = NoResolvedType::new(&mut f.reg, &f.ast, "Foo", None);
    let foo_unresolved = force_resolution_with(&mut f, no_foo, foo_builder.clone());
    let foo_foo = force_resolution_with(&mut f, foo_type, foo_builder.clone());
    let foo_anon = force_resolution_with(&mut f, anon_type, foo_builder.clone());
    let foo_bar = force_resolution_with(&mut f, bar_type, foo_builder);
    let bar_builder = named_type_builder(&f, "Bar");
    let no_bar = NoResolvedType::new(&mut f.reg, &f.ast, "Bar", None);
    let bar_unresolved = force_resolution_with(&mut f, no_bar, bar_builder.clone());
    let bar_foo = force_resolution_with(&mut f, foo_type, bar_builder.clone());
    let bar_anon = force_resolution_with(&mut f, anon_type, bar_builder.clone());
    let bar_bar = force_resolution_with(&mut f, bar_type, bar_builder);
    closer.close(&mut f.reg, &f.ast);
    assert_equality_groups(
        &mut f,
        &[
            vec![foo_type, foo_foo, bar_foo],
            vec![bar_type, foo_bar, bar_bar],
            vec![anon_type, foo_anon, bar_anon],
            vec![foo_unresolved],
            vec![bar_unresolved],
        ],
    );
}
// port: NamedTypeTest#testEqualityOfTypesWithSameReferenceName_postResolution
#[test]
fn test_equality_of_types_with_same_reference_name_post_resolution() {
    let (mut f, _, foo_type) = set_up();
    let bar_type_a = create_nominal_type(&mut f, "Bar");
    let bar_type_b = create_nominal_type(&mut f, "Bar");
    let anon_type = FunctionTypeBuilder::new().build(&mut f.reg, &f.ast);
    let mut closer = f.reg.get_resolver().open_for_definition();
    let foo_builder = NamedTypeBuilder::new(&f.reg, "Foo");
    let no_foo = NoResolvedType::new(&mut f.reg, &f.ast, "Foo", None);
    let foo_unresolved = force_resolution_with(&mut f, no_foo, foo_builder.clone());
    let foo_foo = force_resolution_with(&mut f, foo_type, foo_builder.clone());
    let foo_anon = force_resolution_with(&mut f, anon_type, foo_builder.clone());
    let foo_bar_a = force_resolution_with(&mut f, bar_type_a, foo_builder.clone());
    let foo_bar_b = force_resolution_with(&mut f, bar_type_b, foo_builder.clone());
    let number = f.number_type;
    let string = f.string_type;
    let foo_number = force_resolution_with(&mut f, number, foo_builder.clone());
    let foo_string = force_resolution_with(&mut f, string, foo_builder);
    let bar_builder = NamedTypeBuilder::new(&f.reg, "Bar");
    let no_bar = NoResolvedType::new(&mut f.reg, &f.ast, "Bar", None);
    let bar_unresolved = force_resolution_with(&mut f, no_bar, bar_builder.clone());
    let bar_foo = force_resolution_with(&mut f, foo_type, bar_builder.clone());
    let bar_anon = force_resolution_with(&mut f, anon_type, bar_builder.clone());
    let bar_bar_a = force_resolution_with(&mut f, bar_type_a, bar_builder.clone());
    let bar_bar_b = force_resolution_with(&mut f, bar_type_b, bar_builder.clone());
    let bar_number = force_resolution_with(&mut f, number, bar_builder.clone());
    let bar_string = force_resolution_with(&mut f, string, bar_builder);
    closer.close(&mut f.reg, &f.ast);
    assert_equality_groups(
        &mut f,
        &[
            vec![foo_type, foo_foo, bar_foo],
            vec![bar_type_a, foo_bar_a, bar_bar_a],
            vec![bar_type_b, foo_bar_b, bar_bar_b],
            vec![anon_type, foo_anon, bar_anon],
            vec![number, foo_number, bar_number],
            vec![string, foo_string, bar_string],
            vec![foo_unresolved],
            vec![bar_unresolved],
        ],
    );
}
// port: NamedTypeTest#testForwardDeclaredNamedType
#[test]
fn test_forward_declared_named_type() {
    let (mut f, _, _) = set_up();
    f.error_reporter
        .lock()
        .unwrap()
        .expect_all_warnings(&["Bad type annotation. Unknown type Unresolvable"]);
    let a = named_type_builder(&f, "Unresolvable").build(&mut f.reg, &f.ast);
    let value = a.get_least_supertype(&mut f.reg, &f.ast, f.unknown_type);
    f.assert_type_equals(f.unknown_type, value);
    let value = a.get_least_supertype(&mut f.reg, &f.ast, f.checked_unknown_type);
    f.assert_type_equals(f.checked_unknown_type, value);
    let value = f.unknown_type.get_least_supertype(&mut f.reg, &f.ast, a);
    f.assert_type_equals(f.unknown_type, value);
    let value = f
        .checked_unknown_type
        .get_least_supertype(&mut f.reg, &f.ast, a);
    f.assert_type_equals(f.checked_unknown_type, value);
}
// port: NamedTypeTest#testActiveXObjectResolve
#[test]
fn test_active_x_object_resolve() {
    let (mut f, _, _) = set_up();
    let mut closer = f.reg.get_resolver().open_for_definition();
    let scope = Arc::new(MapBasedScope::new(vec![(
        "ActiveXObject".into(),
        f.no_object_type,
    )]));
    let active_xobject = named_type_builder(&f, "ActiveXObject")
        .set_scope(Some(scope))
        .build(&mut f.reg, &f.ast);
    assert_eq!(
        active_xobject.to_string(&mut f.reg, &f.ast),
        "ActiveXObject"
    );
    closer.close(&mut f.reg, &f.ast);
    assert_eq!(active_xobject.to_string(&mut f.reg, &f.ast), "NoObject");
    f.assert_type_equals(
        f.no_object_type,
        NamedType::get_referenced_type(active_xobject, &f.reg),
    );
}
// port: NamedTypeTest#testResolveToGoogModule
#[test]
fn test_resolve_to_goog_module() {
    let (mut f, foo_ctor_type, foo_type) = set_up();
    f.reg
        .register_non_legacy_closure_namespace("mod.Foo", None, foo_ctor_type);
    let mod_dot_foo = named_type_builder(&f, "mod.Foo").build(&mut f.reg, &f.ast);
    mod_dot_foo.resolve_with_reporter(&mut f.reg, &f.ast, &mut NullErrorReporter);
    f.assert_type_equals(
        foo_type,
        NamedType::get_referenced_type(mod_dot_foo, &f.reg),
    );
}
// port: NamedTypeTest#testResolveToPropertyOnGoogModule
#[test]
fn test_resolve_to_property_on_goog_module() {
    let (mut f, foo_ctor_type, foo_type) = set_up();
    let exports = f
        .reg
        .create_record_type(&f.ast, vec![("Foo".into(), foo_ctor_type)]);
    f.reg
        .register_non_legacy_closure_namespace("mod.Bar", None, exports);
    let mod_bar_foo = named_type_builder(&f, "mod.Bar.Foo").build(&mut f.reg, &f.ast);
    mod_bar_foo.resolve_with_reporter(&mut f.reg, &f.ast, &mut NullErrorReporter);
    f.assert_type_equals(
        foo_type,
        NamedType::get_referenced_type(mod_bar_foo, &f.reg),
    );
}
// port: NamedTypeTest#testResolveToGoogModule_failsIfLegacyNamespaceIsLongerPrefix
#[test]
fn test_resolve_to_goog_module_fails_if_legacy_namespace_is_longer_prefix() {
    let (mut f, foo_ctor_type, _) = set_up();
    f.error_reporter
        .lock()
        .unwrap()
        .expect_all_warnings(&["Bad type annotation. Unknown type mod.Bar.Foo"]);
    let mut closer = f.reg.get_resolver().open_for_definition();
    let exports = f
        .reg
        .create_record_type(&f.ast, vec![("Foo".into(), foo_ctor_type)]);
    f.reg
        .register_non_legacy_closure_namespace("mod.Bar", None, exports);
    let mod_dot_foo = named_type_builder(&f, "mod.Bar.Foo").build(&mut f.reg, &f.ast);
    f.reg.register_legacy_closure_namespace("mod.Bar.Foo");
    closer.close(&mut f.reg, &f.ast);
    TypeSubject::assert_type(NamedType::get_referenced_type(mod_dot_foo, &f.reg))
        .is_unknown(&mut f.reg, &f.ast);
}
// port: NamedTypeTest#testResolveToGoogModule_usesLongestModulePrefix
#[test]
fn test_resolve_to_goog_module_uses_longest_module_prefix() {
    let (mut f, foo_ctor_type, _) = set_up();
    let bar_type = create_nominal_type(&mut f, "Bar");
    let exports = f
        .reg
        .create_record_type(&f.ast, vec![("Bar".into(), foo_ctor_type)]);
    f.reg
        .register_non_legacy_closure_namespace("mod.Foo", None, exports);
    f.reg.register_non_legacy_closure_namespace(
        "mod.Foo.Bar",
        None,
        bar_type.get_constructor(&f.reg).unwrap(),
    );
    let mod_dot_foo = named_type_builder(&f, "mod.Foo.Bar")
        .set_scope(Some(Arc::new(MapBasedScope::empty_scope())))
        .build(&mut f.reg, &f.ast);
    mod_dot_foo.resolve_with_reporter(&mut f.reg, &f.ast, &mut NullErrorReporter);
    f.assert_type_equals(
        bar_type,
        NamedType::get_referenced_type(mod_dot_foo, &f.reg),
    );
}
// port: NamedTypeTest#testReferenceGoogModuleByType_resolvesToModuleRatherThanRegistryType
#[test]
fn test_reference_goog_module_by_type_resolves_to_module_rather_than_registry_type() {
    let (mut f, foo_ctor_type, foo_type) = set_up();
    f.reg
        .register_non_legacy_closure_namespace("mod.Foo", None, foo_ctor_type);
    let scope = Arc::new(MapBasedScope::empty_scope());
    let mod_dot_foo = named_type_builder(&f, "mod.Foo")
        .set_scope(Some(scope.clone()))
        .build(&mut f.reg, &f.ast);
    let other = create_nominal_type(&mut f, "other.mod.Foo");
    f.reg
        .declare_type(&f.ast, Some(scope.as_ref()), "mod.Foo", other);
    f.assert_type_equals(
        foo_type,
        NamedType::get_referenced_type(mod_dot_foo, &f.reg),
    );
}
// port: NamedTypeTest#testGetBangType_onUnresolvedType
#[test]
fn test_get_bang_type_on_unresolved_type() {
    let (mut f, _, foo_type) = set_up();
    let mut closer = f.reg.get_resolver().open_for_definition();
    let bar_type = named_type_builder(&f, "Bar").build(&mut f.reg, &f.ast);
    let bar_non_null = bar_type.get_bang_type(&mut f.reg, &f.ast);
    assert!(!bar_non_null.is_resolved(&f.reg));
    let nullable = f.reg.create_union_type(&f.ast, &[foo_type, f.null_type]);
    f.reg.declare_type(&f.ast, None, "Bar", nullable);
    closer.close(&mut f.reg, &f.ast);
    TypeSubject::assert_type(bar_non_null).to_string_is_equal_to(&mut f.reg, &f.ast, "Foo");
}
// port: NamedTypeTest#testGetBangType_onResolvedType
#[test]
fn test_get_bang_type_on_resolved_type() {
    let (mut f, _, foo_type) = set_up();
    let mut closer = f.reg.get_resolver().open_for_definition();
    let bar_type = named_type_builder(&f, "Bar").build(&mut f.reg, &f.ast);
    let nullable = f.reg.create_union_type(&f.ast, &[foo_type, f.null_type]);
    f.reg.declare_type(&f.ast, None, "Bar", nullable);
    closer.close(&mut f.reg, &f.ast);
    let bar_non_null = bar_type.get_bang_type(&mut f.reg, &f.ast);
    TypeSubject::assert_type(bar_non_null).to_string_is_equal_to(&mut f.reg, &f.ast, "Foo");
}
// port: NamedTypeTest#testBuilderForTypeof_emitsUnrecognizedTypeError
#[test]
fn test_builder_for_typeof_emits_unrecognized_type_error() {
    let (mut f, _, _) = set_up();
    let builder = NamedTypeBuilder::new(&f.reg, "typeof Foo")
        .set_scope(Some(Arc::new(MapBasedScope::empty_scope())))
        .set_resolution_kind(ResolutionKind::TYPEOF);
    let type_ = builder.build(&mut f.reg, &f.ast);
    TypeSubject::assert_type(type_).is_unknown(&mut f.reg, &f.ast);
    f.error_reporter.lock().unwrap().expect_all_warnings(&[
        "Missing type for `typeof` value. The value must be declared and const.",
    ]);
}
// port: NamedTypeTest#testBuilderForTypeof_yieldsNoResolvedTypeWithForwardDeclaredName
#[test]
fn test_builder_for_typeof_yields_no_resolved_type_with_forward_declared_name() {
    let (mut f, _, _) = set_up();
    f.reset_registry_with_forward_declared_name("Foo");
    let builder = NamedTypeBuilder::new(&f.reg, "typeof Foo")
        .set_scope(Some(Arc::new(MapBasedScope::empty_scope())))
        .set_resolution_kind(ResolutionKind::TYPEOF);
    let type_ = builder.build(&mut f.reg, &f.ast);
    TypeSubject::assert_type(type_).is_no_resolved_type(&f.reg, "typeof Foo");
}
// port: NamedTypeTest#testBuilderForTypeof_requiresReferenceToStartWithTypeof
#[test]
fn test_builder_for_typeof_requires_reference_to_start_with_typeof() {
    let (mut f, _, _) = set_up();
    let builder = NamedTypeBuilder::new(&f.reg, "Foo")
        .set_scope(Some(Arc::new(MapBasedScope::empty_scope())))
        .set_resolution_kind(ResolutionKind::TYPEOF);
    assert!(catch_unwind(AssertUnwindSafe(|| builder.build(&mut f.reg, &f.ast))).is_err());
}

// port: NamedTypeTest#testNamedTypeTemplatizedResolutionAndResolutionKindNoneUnwrap
#[test]
fn test_named_type_templatized_resolution_and_resolution_kind_none_unwrap() {
    let (mut f, foo_ctor_type, foo_type) = set_up();
    let tpl_k = f.reg.create_template_type(&f.ast, "K");
    let box_inst;
    {
        let mut closer = f.reg.get_resolver().open_for_definition();
        let box_ctor = f.reg.create_constructor_type(
            &f.ast,
            Some("GenericBox".into()),
            None,
            None,
            None,
            Some(vec![tpl_k]),
            false,
        );
        box_inst = box_ctor.get_instance_type(&f.reg).unwrap();
        closer.close(&mut f.reg, &f.ast);
    }
    let already_templatized = f
        .reg
        .create_templatized_type(&f.ast, box_inst, &[f.number_type]);

    let raw_applied;
    let already_applied;
    {
        let mut closer = f.reg.get_resolver().open_for_definition();
        raw_applied = named_type_builder(&f, "RawBoxAlias")
            .set_template_types(vec![f.string_type, f.number_type])
            .build(&mut f.reg, &f.ast);
        already_applied = named_type_builder(&f, "NumBoxAlias")
            .set_template_types(vec![f.string_type])
            .build(&mut f.reg, &f.ast);
        f.reg.declare_type(&f.ast, None, "RawBoxAlias", box_inst);
        f.reg
            .declare_type(&f.ast, None, "NumBoxAlias", already_templatized);
        closer.close(&mut f.reg, &f.ast);
    }

    assert_eq!(
        raw_applied.to_string(&mut f.reg, &f.ast),
        "GenericBox<string>"
    );
    assert_eq!(
        already_applied.to_string(&mut f.reg, &f.ast),
        "GenericBox<number>"
    );

    let record = f
        .reg
        .create_record_type(&f.ast, vec![("ExportedFoo".into(), foo_ctor_type)]);
    {
        let mut closer = f.reg.get_resolver().open_for_definition();
        let wrapper = NamedTypeBuilder::new(&f.reg, "typeof RawNs")
            .set_resolution_kind(ResolutionKind::NONE)
            .set_referenced_type(record)
            .build(&mut f.reg, &f.ast);
        assert!(!wrapper.is_resolved(&f.reg));
        let def_node = IR::empty(&mut f.ast);
        f.reg
            .register_non_legacy_closure_namespace("test.ns", def_node, wrapper);
        let resolved_prop = f
            .reg
            .resolve_via_closure_namespace(&f.ast, "test.ns.ExportedFoo");
        TypeSubject::assert_type(resolved_prop).is_not_null();
        TypeSubject::assert_type(resolved_prop).is_equal_to(&mut f.reg, &f.ast, foo_type);
        closer.close(&mut f.reg, &f.ast);
    }
}

// port: NamedTypeTest#testNamedTypeResolvesClosureNamespaceTypedefExportBeforeSlotType
#[test]
fn test_named_type_resolves_closure_namespace_typedef_export_before_slot_type() {
    let (mut f, _, _) = set_up();
    let def_node = IR::empty(&mut f.ast);
    let typedef_record = f
        .reg
        .create_record_type(&f.ast, vec![("requestId".into(), f.string_type)]);
    def_node.set_typedef_type_prop(&mut f.ast, Some(typedef_record));
    f.reg
        .register_non_legacy_closure_namespace("af.data.MutateRequest", def_node, f.void_type);

    let named_bang;
    let bang_js;
    {
        let mut closer = f.reg.get_resolver().open_for_definition();
        named_bang = named_type_builder(&f, "af.data.MutateRequest")
            .set_scope(Some(Arc::new(MapBasedScope::empty_scope())))
            .build(&mut f.reg, &f.ast);
        bang_js = named_bang.get_bang_type(&mut f.reg, &f.ast);
        closer.close(&mut f.reg, &f.ast);
    }

    TypeSubject::assert_type(NamedType::get_referenced_type(named_bang, &f.reg)).is_equal_to(
        &mut f.reg,
        &f.ast,
        typedef_record,
    );
    assert!(!bang_js.is_no_type(&f.reg));
}

// port: NamedTypeTest#testNamedResolveResultBooleanOutcomesAndNullScope
#[test]
fn test_named_resolve_result_boolean_outcomes_and_null_scope() {
    let (f, _, _) = set_up();
    let mut error_reporter = SharedTestErrorReporter(f.error_reporter.clone());
    let mut ast = Ast::new();
    let mut reg = JSTypeRegistry::new(
        &mut ast,
        Box::new(error_reporter.clone()),
        vec![JsString::from("tsickle.Node")],
    );
    let scope: Arc<dyn StaticTypedScope> = Arc::new(MapBasedScope::empty_scope());

    let fwd;
    let str_td;
    let no_scope_nt;
    let none_kind_nt;
    let prop_owner;
    {
        let mut closer = reg.get_resolver().open_for_definition();
        let string_type = reg.get_native_type(JSTypeNative::STRING_TYPE);
        let nullable_str = reg.create_nullable_type(&ast, string_type);
        reg.declare_type(&ast, None, "NullableStr", nullable_str);

        fwd = reg
            .create_named_type(&ast, Some(scope.clone()), "tsickle.Node", "ts.js", 1, 0)
            .to_maybe_named_type(&reg)
            .unwrap();
        str_td = reg
            .create_named_type(&ast, Some(scope.clone()), "NullableStr", "ts.js", 2, 0)
            .to_maybe_named_type(&reg)
            .unwrap();
        no_scope_nt = NamedTypeBuilder::new(&reg, "NoScopeRef")
            .set_resolution_kind(ResolutionKind::TYPE_NAME)
            .build(&mut reg, &ast);
        let object_type = reg.get_native_type(JSTypeNative::OBJECT_TYPE);
        none_kind_nt = NamedTypeBuilder::new(&reg, "typeof ns")
            .set_resolution_kind(ResolutionKind::NONE)
            .set_referenced_type(object_type)
            .build(&mut reg, &ast);

        let owner_ctor = FunctionTypeBuilder::new()
            .for_constructor()
            .with_name("Owner")
            .build(&mut reg, &ast);
        prop_owner = owner_ctor.get_instance_type(&reg).unwrap();
        assert!(prop_owner.define_declared_property(&mut reg, &ast, "a", fwd, None));
        assert!(prop_owner.define_declared_property(&mut reg, &ast, "b", fwd, None));
        assert!(prop_owner.define_declared_property(&mut reg, &ast, "noScope", no_scope_nt, None));
        closer.close(&mut reg, &ast);
    }

    let res_fwd1 = fwd.resolve_with_reporter(&mut reg, &ast, &mut error_reporter);
    let res_fwd2 = fwd.resolve_with_reporter(&mut reg, &ast, &mut error_reporter);
    TypeSubject::assert_type(res_fwd1).is_same_instance_as(res_fwd2);
    assert!(res_fwd1.is_no_resolved_type(&reg));
    assert_eq!(
        res_fwd1.get_possible_to_boolean_outcomes(&reg),
        BooleanLiteralSet::BOTH
    );
    TypeSubject::assert_type(prop_owner.find_property_type(&mut reg, &ast, "a"))
        .is_same_instance_as(res_fwd1);
    TypeSubject::assert_type(prop_owner.find_property_type(&mut reg, &ast, "b"))
        .is_same_instance_as(res_fwd1);

    let res_td = str_td.resolve_with_reporter(&mut reg, &ast, &mut error_reporter);
    assert_eq!(
        res_td.get_possible_to_boolean_outcomes(&reg),
        BooleanLiteralSet::BOTH
    );

    TypeSubject::assert_type(no_scope_nt.resolve_with_reporter(
        &mut reg,
        &ast,
        &mut error_reporter,
    ))
    .is_same_instance_as(no_scope_nt);
    TypeSubject::assert_type(prop_owner.find_property_type(&mut reg, &ast, "noScope"))
        .is_same_instance_as(no_scope_nt);
    assert_eq!(
        no_scope_nt.get_possible_to_boolean_outcomes(&reg),
        BooleanLiteralSet::TRUE
    );
    TypeSubject::assert_type(none_kind_nt.resolve_with_reporter(
        &mut reg,
        &ast,
        &mut error_reporter,
    ))
    .is_same_instance_as(none_kind_nt);
}

// port: NamedTypeTest#testEvaluateAndResolveBangCastOfForwardDeclaredTypePreservesNoResolvedType
#[test]
fn test_evaluate_and_resolve_bang_cast_of_forward_declared_type_preserves_no_resolved_type() {
    let (mut f, _, _) = set_up();
    f.reset_registry_with_forward_declared_name("SVGElement");
    let mut error_reporter = SharedTestErrorReporter(f.error_reporter.clone());
    let empty_scope: Arc<dyn StaticTypedScope> = Arc::new(MapBasedScope::empty_scope());

    let str_node = IR::string(&mut f.ast, "SVGElement");
    let bang_node = f.ast.new_node_with_child(Token::BANG, str_node);
    let expr = JSTypeExpression::new(bang_node, "svg.js");

    let evaluated = expr.evaluate(&mut f.reg, &mut f.ast, Some(empty_scope.clone()));
    let resolved = evaluated.resolve_with_reporter(&mut f.reg, &f.ast, &mut error_reporter);
    assert!(!resolved.is_unknown_type(&mut f.reg, &f.ast));
    assert!(resolved.is_no_resolved_type(&f.reg));
    assert_eq!(
        resolved.get_display_name(&f.reg).as_deref(),
        Some("SVGElement")
    );
    assert_eq!(resolved.get_type_class(&f.reg), JSTypeClass::NO_RESOLVED);

    // Direct resolve on an already-resolved forward-declared NamedType also preserves the
    // NoResolvedType instance rather than collapsing to UnknownType.
    let named = named_type_builder(&f, "SVGElement")
        .set_scope(Some(empty_scope))
        .build(&mut f.reg, &f.ast);
    let resolved_direct = named.resolve_with_reporter(&mut f.reg, &f.ast, &mut error_reporter);
    assert!(!resolved_direct.is_unknown_type(&mut f.reg, &f.ast));
    assert!(resolved_direct.is_no_resolved_type(&f.reg));
    assert_eq!(
        resolved_direct.get_display_name(&f.reg).as_deref(),
        Some("SVGElement")
    );
    assert_eq!(
        resolved_direct.get_type_class(&f.reg),
        JSTypeClass::NO_RESOLVED
    );
}

// port: NamedTypeTest#testForwardReferencedTypedefAliasToNoResolvedTypePropagatesIsNoResolved
#[test]
fn test_forward_referenced_typedef_alias_to_no_resolved_type_propagates_is_no_resolved() {
    let (f, _, _) = set_up();
    let mut error_reporter = SharedTestErrorReporter(f.error_reporter.clone());
    let mut ast = Ast::new();
    let mut reg = JSTypeRegistry::new(
        &mut ast,
        Box::new(error_reporter.clone()),
        vec![
            JsString::from("app.view.ViewManager.TimingData"),
            JsString::from("app.view.NavigationServices.TimingData"),
        ],
    );
    let empty_scope: Arc<dyn StaticTypedScope> = Arc::new(MapBasedScope::empty_scope());

    let param_bang;
    let rhs_bang;
    let fn_type;
    {
        let mut closer = reg.get_resolver().open_for_definition();
        let param_raw = NamedTypeBuilder::new(&reg, "app.view.ViewManager.TimingData")
            .set_resolution_kind(ResolutionKind::TYPE_NAME)
            .set_scope(Some(empty_scope.clone()))
            .set_error_reporting_location("source", 1, 0)
            .build(&mut reg, &ast);
        param_bang = param_raw.get_bang_type(&mut reg, &ast);

        let rhs_raw = NamedTypeBuilder::new(&reg, "app.view.NavigationServices.TimingData")
            .set_resolution_kind(ResolutionKind::TYPE_NAME)
            .set_scope(Some(empty_scope))
            .set_error_reporting_location("source", 1, 0)
            .build(&mut reg, &ast);
        rhs_bang = rhs_raw.get_bang_type(&mut reg, &ast);
        reg.declare_type(&ast, None, "app.view.ViewManager.TimingData", rhs_bang);

        let params = reg.create_parameters(&[param_bang]);
        fn_type = FunctionTypeBuilder::new()
            .with_parameters(params)
            .build(&mut reg, &ast);
        closer.close(&mut reg, &ast);
    }

    // Parameter slot remains the original NamedType, now marked isNoResolvedType() == true with
    // its own display name.
    let kept_param = fn_type.get_parameters(&reg)[0].get_jstype();
    TypeSubject::assert_type(kept_param).is_same_instance_as(param_bang);
    assert!(param_bang.is_no_resolved_type(&reg));
    assert_eq!(
        param_bang.get_display_name(&reg).as_deref(),
        Some("app.view.ViewManager.TimingData")
    );
    assert!(rhs_bang.is_no_resolved_type(&reg));
    assert_eq!(
        rhs_bang.get_display_name(&reg).as_deref(),
        Some("app.view.NavigationServices.TimingData")
    );

    // Resolving paramBang or reading its referenced type yields the underlying target
    // NoResolvedType.
    let resolved_target = param_bang.resolve_with_reporter(&mut reg, &ast, &mut error_reporter);
    assert!(resolved_target.is_no_resolved_type(&reg));
    assert_eq!(
        resolved_target.get_display_name(&reg).as_deref(),
        Some("app.view.NavigationServices.TimingData")
    );

    let referenced =
        NamedType::get_referenced_type(param_bang.to_maybe_named_type(&reg).unwrap(), &reg);
    assert!(referenced.is_no_resolved_type(&reg));
    assert_eq!(
        referenced.get_display_name(&reg).as_deref(),
        Some("app.view.NavigationServices.TimingData")
    );
}

// port: NamedTypeTest#testForwardReferencedTemplatizedNamedTypeResolvesCompositeTemplateValues
#[test]
fn test_forward_referenced_templatized_named_type_resolves_composite_template_values() {
    let (mut f, _, _) = set_up();
    let mut error_reporter = SharedTestErrorReporter(f.error_reporter.clone());
    let empty_scope: Arc<dyn StaticTypedScope> = Arc::new(MapBasedScope::empty_scope());

    let tpl_o;
    let tpl_t;
    let event_inst;
    let my_event_inst;
    let direct_ref;
    let fwd_arg_ref;
    {
        let mut closer = f.reg.get_resolver().open_for_definition();
        // class Event<E> {}
        let tpl_e = f.reg.create_template_type(&f.ast, "E");
        let event_ctor = FunctionTypeBuilder::new()
            .for_constructor()
            .with_name("Event")
            .with_template_keys(&mut f.reg, &f.ast, vec![tpl_e])
            .build(&mut f.reg, &f.ast);
        event_inst = event_ctor.get_instance_type(&f.reg).unwrap();

        // class Observable<O> {}
        tpl_o = f.reg.create_template_type(&f.ast, "O");
        let obs_ctor = FunctionTypeBuilder::new()
            .for_constructor()
            .with_name("Observable")
            .with_template_keys(&mut f.reg, &f.ast, vec![tpl_o])
            .build(&mut f.reg, &f.ast);
        let obs_inst = obs_ctor.get_instance_type(&f.reg).unwrap();

        // class MyEvent {}
        my_event_inst = FunctionTypeBuilder::new()
            .for_constructor()
            .with_name("MyEvent")
            .build(&mut f.reg, &f.ast)
            .get_instance_type(&f.reg)
            .unwrap();

        // Forward reference 1: EventObservable<MyEvent> (concrete type argument).
        direct_ref = named_type_builder(&f, "EventObservable")
            .set_scope(Some(empty_scope.clone()))
            .set_template_types(vec![my_event_inst])
            .build(&mut f.reg, &f.ast);

        // Forward reference 2: EventObservable<FwdMyEvent> (forward-referenced type argument).
        let fwd_arg = named_type_builder(&f, "FwdMyEvent")
            .set_scope(Some(empty_scope.clone()))
            .build(&mut f.reg, &f.ast);
        fwd_arg_ref = named_type_builder(&f, "EventObservable")
            .set_scope(Some(empty_scope))
            .set_template_types(vec![fwd_arg])
            .build(&mut f.reg, &f.ast);

        // Define class EventObservable<T> extends Observable<Event<T>> {} after both forward
        // references were created.
        tpl_t = f.reg.create_template_type(&f.ast, "T");
        let event_of_t = f.reg.create_templatized_type(&f.ast, event_inst, &[tpl_t]);
        let obs_of_event_t = f
            .reg
            .create_templatized_type(&f.ast, obs_inst, &[event_of_t]);
        let event_obs_map = obs_of_event_t
            .get_template_type_map(&f.reg)
            .copy_with_extension(&mut f.reg, &f.ast, &[tpl_t], &[]);
        let event_obs_ctor = FunctionTypeBuilder::new()
            .for_constructor()
            .with_name("EventObservable")
            .set_template_type_map(event_obs_map)
            .set_template_param_count(1)
            .build(&mut f.reg, &f.ast);
        let event_obs_inst = event_obs_ctor.get_instance_type(&f.reg).unwrap();

        assert!(
            f.reg
                .declare_type(&f.ast, None, "EventObservable", event_obs_inst)
        );
        assert!(
            f.reg
                .declare_type(&f.ast, None, "FwdMyEvent", my_event_inst)
        );
        closer.close(&mut f.reg, &f.ast);
    }

    for r in [direct_ref, fwd_arg_ref] {
        let resolved = r.resolve_with_reporter(&mut f.reg, &f.ast, &mut error_reporter);
        assert!(resolved.is_templatized_type(&f.reg));
        let map = resolved.get_template_type_map(&f.reg);
        let resolved_t = map.get_resolved_template_type(&mut f.reg, &f.ast, tpl_t);
        TypeSubject::assert_type(resolved_t).is_equal_to(&mut f.reg, &f.ast, my_event_inst);

        let resolved_o = map.get_resolved_template_type(&mut f.reg, &f.ast, tpl_o);
        assert!(!resolved_o.has_any_template_types(&mut f.reg, &f.ast));
        assert!(resolved_o.is_templatized_type(&f.reg));
        let o_tmpl = resolved_o.to_maybe_templatized_type(&f.reg).unwrap();
        let o_ref = TemplatizedType::get_referenced_type(o_tmpl, &f.reg);
        TypeSubject::assert_type(o_ref).is_equal_to(&mut f.reg, &f.ast, event_inst);
        let o_args = o_tmpl.get_template_types(&f.reg).unwrap();
        assert_eq!(o_args.len(), 1);
        assert!(o_args[0].equals(&mut f.reg, &f.ast, my_event_inst));
    }
}

// port: NamedTypeTest#testDistinctScopeSameReferenceNameNoFalseCycle
#[test]
fn test_distinct_scope_same_reference_name_no_false_cycle() {
    use closure_jstype::{
        enum_type::{EnumType, EnumTypeBuilder},
        simple_slot::SimpleSlot,
        static_typed_slot::StaticTypedSlot,
    };
    use closure_rhino::fast_hash::IndexMap;
    use closure_rhino::node::NodeId;

    struct ModuleScope {
        root: NodeId,
        parent: Option<Arc<dyn StaticTypedScope>>,
        own_slots: IndexMap<JsString, SimpleSlot>,
    }
    impl StaticTypedScope for ModuleScope {
        fn get_root_node(&self) -> Option<NodeId> {
            Some(self.root)
        }
        fn get_parent_scope(&self) -> Option<&dyn StaticTypedScope> {
            self.parent.as_deref()
        }
        fn get_slot(&self, reg: &JSTypeRegistry, name: &JsString) -> Option<&dyn StaticTypedSlot> {
            if let Some(slot) = self.own_slots.get(name) {
                return Some(slot);
            }
            self.parent.as_deref().and_then(|p| p.get_slot(reg, name))
        }
        fn get_own_slot(
            &self,
            _reg: &JSTypeRegistry,
            name: &JsString,
        ) -> Option<&dyn StaticTypedSlot> {
            self.own_slots.get(name).map(|s| s as &dyn StaticTypedSlot)
        }
        fn get_type_of_this(&self, _reg: &JSTypeRegistry, _ast: &Ast) -> Option<TypeId> {
            None
        }
        fn get_topmost_scope_of_eventual_declaration(
            &self,
            reg: &mut JSTypeRegistry,
            ast: &Ast,
            name: &JsString,
        ) -> Option<&dyn StaticTypedScope> {
            if self.own_slots.contains_key(name) {
                return Some(self);
            }
            self.parent
                .as_deref()
                .and_then(|p| p.get_topmost_scope_of_eventual_declaration(reg, ast, name))
        }
    }

    fn create_module_scope(
        root: NodeId,
        parent: Option<Arc<dyn StaticTypedScope>>,
        own_names: &[&str],
    ) -> Arc<dyn StaticTypedScope> {
        let mut own_slots = IndexMap::default();
        for &name in own_names {
            own_slots.insert(JsString::from(name), SimpleSlot::new(name, None, false));
        }
        Arc::new(ModuleScope {
            root,
            parent,
            own_slots,
        })
    }

    let (f, _, _) = set_up();
    let mut error_reporter = SharedTestErrorReporter(f.error_reporter.clone());
    let mut ast = Ast::new();
    let mut reg = JSTypeRegistry::new(&mut ast, Box::new(error_reporter.clone()), Vec::new());

    let global_root = IR::empty(&mut ast);
    let ctx_root = IR::empty(&mut ast);
    let dir_root = IR::empty(&mut ast);
    let global_mod = create_module_scope(global_root, None, &[]);
    let local_names = ["tsickle_markdown_1", "tsickle_enum_1"];
    let ctx_mod = create_module_scope(ctx_root, Some(global_mod.clone()), &local_names);
    let dir_mod = create_module_scope(dir_root, Some(global_mod), &local_names);

    let alias_name = "tsickle_markdown_1.MarkdownRendererOptions";
    let common_opts;
    let dir_param;
    let ctx_typedef;
    let dir_enum_ref;
    let ctx_enum_elem;
    {
        let mut closer = reg.get_resolver().open_for_definition();
        common_opts = FunctionTypeBuilder::new()
            .for_interface()
            .with_name("MarkdownRendererOptions")
            .build(&mut reg, &ast)
            .get_instance_type(&reg)
            .unwrap();

        let dir_param_raw = NamedTypeBuilder::new(&reg, alias_name)
            .set_scope(Some(dir_mod.clone()))
            .set_resolution_kind(ResolutionKind::TYPE_NAME)
            .set_error_reporting_location("directives.js", 1, 0)
            .build(&mut reg, &ast);
        dir_param = dir_param_raw.get_bang_type(&mut reg, &ast);

        let ctx_typedef_raw = NamedTypeBuilder::new(&reg, alias_name)
            .set_scope(Some(ctx_mod.clone()))
            .set_resolution_kind(ResolutionKind::TYPE_NAME)
            .set_error_reporting_location("context.js", 1, 0)
            .build(&mut reg, &ast);
        ctx_typedef = ctx_typedef_raw.get_bang_type(&mut reg, &ast);

        assert!(reg.declare_type(&ast, Some(ctx_mod.as_ref()), alias_name, common_opts));
        assert!(reg.declare_type(&ast, Some(dir_mod.as_ref()), alias_name, ctx_typedef));

        let enum_alias = "tsickle_enum_1.Mode";
        let num_type = reg.get_native_type(JSTypeNative::NUMBER_TYPE);
        dir_enum_ref = NamedTypeBuilder::new(&reg, enum_alias)
            .set_scope(Some(dir_mod.clone()))
            .set_resolution_kind(ResolutionKind::TYPE_NAME)
            .set_error_reporting_location("directives.js", 2, 0)
            .build(&mut reg, &ast);
        let ctx_enum_prim = NamedTypeBuilder::new(&reg, enum_alias)
            .set_scope(Some(ctx_mod.clone()))
            .set_resolution_kind(ResolutionKind::TYPE_NAME)
            .set_error_reporting_location("context.js", 2, 0)
            .build(&mut reg, &ast);
        ctx_enum_elem = EnumTypeBuilder::new()
            .set_name("CtxMode")
            .set_element_type(ctx_enum_prim)
            .build(&mut reg, &ast)
            .get_elements_type(&reg);
        assert!(reg.declare_type(&ast, Some(ctx_mod.as_ref()), enum_alias, num_type));
        assert!(reg.declare_type(&ast, Some(dir_mod.as_ref()), enum_alias, ctx_enum_elem));
        closer.close(&mut reg, &ast);
    }

    f.error_reporter
        .lock()
        .unwrap()
        .verify_has_encountered_all_warnings_and_errors();
    TypeSubject::assert_type(ctx_typedef.resolve_with_reporter(
        &mut reg,
        &ast,
        &mut error_reporter,
    ))
    .is_same_instance_as(common_opts);
    TypeSubject::assert_type(dir_param.resolve_with_reporter(&mut reg, &ast, &mut error_reporter))
        .is_same_instance_as(common_opts);
    assert!(!dir_param.is_unknown_type(&mut reg, &ast));
    TypeSubject::assert_type(dir_enum_ref.resolve_with_reporter(
        &mut reg,
        &ast,
        &mut error_reporter,
    ))
    .is_same_instance_as(ctx_enum_elem);
    assert!(!dir_enum_ref.is_unknown_type(&mut reg, &ast));

    let self_nt;
    let self_enum_nt;
    let empty_scope: Arc<dyn StaticTypedScope> = Arc::new(MapBasedScope::empty_scope());
    {
        let mut closer = reg.get_resolver().open_for_definition();
        self_nt = NamedTypeBuilder::new(&reg, "SelfAlias")
            .set_scope(Some(empty_scope.clone()))
            .set_resolution_kind(ResolutionKind::TYPE_NAME)
            .set_error_reporting_location("cycle.js", 1, 0)
            .build(&mut reg, &ast);
        reg.declare_type(&ast, None, "SelfAlias", self_nt);

        self_enum_nt = NamedTypeBuilder::new(&reg, "SelfEnum")
            .set_scope(Some(empty_scope))
            .set_resolution_kind(ResolutionKind::TYPE_NAME)
            .set_error_reporting_location("cycle.js", 2, 0)
            .build(&mut reg, &ast);
        let self_enum = EnumTypeBuilder::new()
            .set_name("SelfEnum")
            .set_element_type(self_enum_nt)
            .build(&mut reg, &ast);
        let self_enum_elem = self_enum.get_elements_type(&reg);
        reg.declare_type(&ast, None, "SelfEnum", self_enum_elem);
        closer.close(&mut reg, &ast);
    }

    let mut rep = f.error_reporter.lock().unwrap();
    rep.expect_all_warnings(&[
        "Cycle detected in inheritance chain of type SelfAlias",
        "Cycle detected in inheritance chain of type SelfEnum",
    ]);
    rep.verify_has_encountered_all_warnings_and_errors();
    assert!(self_nt.is_unknown_type(&mut reg, &ast));
    assert!(self_enum_nt.is_unknown_type(&mut reg, &ast));
}
