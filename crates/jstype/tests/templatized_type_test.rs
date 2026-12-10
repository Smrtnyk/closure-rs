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
//   test/com/google/javascript/rhino/jstype/TemplatizedTypeTest.java.

use closure_jstype::{
    TypeId,
    enum_type::{EnumType, EnumTypeBuilder},
    function_type::{FunctionType, FunctionTypeBuilder},
    js_type::JSType,
    js_type_native::JSTypeNative,
    js_type_registry::JSTypeRegistry,
    named_type::{NamedType, NamedTypeBuilder, ResolutionKind},
    no_resolved_type,
    object_type::ObjectType,
    prototype_object_type::PrototypeObjectTypeBuilder,
    proxy_object_type::{self, ProxyObjectType},
    static_typed_scope::StaticTypedScope,
    templatized_type::TemplatizedType,
    testing::{
        base_js_type_test_case::{BaseJSTypeTestCase, SharedTestErrorReporter},
        map_based_scope::MapBasedScope,
        type_subject::TypeSubject,
    },
};
use closure_rhino::{js_string::JsString, jsdoc_info::JSDocInfo, node::Ast};
use std::sync::Arc;

// port: TemplatizedTypeTest#createCustomTemplatizedType
fn create_custom_templatized_type(f: &mut BaseJSTypeTestCase, raw_name: &str) -> TypeId {
    let mut closer = f.reg.get_resolver().open_for_definition();
    let t = f.reg.create_template_type(&f.ast, "T");
    let u = f.reg.create_template_type(&f.ast, "U");
    let ctor = f.reg.create_constructor_type(
        &f.ast,
        Some(raw_name.into()),
        None,
        None,
        None,
        Some(vec![t, u]),
        false,
    );
    let raw = ctor.get_instance_type(&f.reg).unwrap();
    closer.close(&mut f.reg, &f.ast);
    raw
}

// port: TemplatizedTypeTest#assertTypeCanAssignToItself
fn assert_type_can_assign_to_itself(f: &mut BaseJSTypeTestCase, type_: TypeId) {
    assert!(type_.is_subtype_of(&mut f.reg, &f.ast, type_));
}

// port: TemplatizedTypeTest#testTemplatizedType
#[test]
fn test_templatized_type() {
    let mut f = BaseJSTypeTestCase::new();
    let arr_of_string = f.create_templatized_type(f.array_type, &[f.string_type]);
    assert_type_can_assign_to_itself(&mut f, arr_of_string);
    assert!(arr_of_string.is_subtype_of(&mut f.reg, &f.ast, f.array_type));
    assert!(
        f.array_type
            .is_subtype_of(&mut f.reg, &f.ast, arr_of_string)
    );
    let arr_of_number = f.create_templatized_type(f.array_type, &[f.number_type]);
    assert_type_can_assign_to_itself(&mut f, arr_of_number);
    assert!(arr_of_number.is_subtype_of(&mut f.reg, &f.ast, f.array_type));
    assert!(
        f.array_type
            .is_subtype_of(&mut f.reg, &f.ast, arr_of_number)
    );
    let other_arr_of_string = f.create_templatized_type(f.array_type, &[f.string_type]);
    assert!(arr_of_string.equals(&mut f.reg, &f.ast, other_arr_of_string));
    assert!(!arr_of_string.equals(&mut f.reg, &f.ast, f.array_type));
    assert!(!arr_of_string.equals(&mut f.reg, &f.ast, f.array_type));
    assert!(!arr_of_string.equals(&mut f.reg, &f.ast, arr_of_number));
    assert!(!arr_of_number.equals(&mut f.reg, &f.ast, arr_of_string));
}

// port: TemplatizedTypeTest#testPrint1
#[test]
fn test_print1() {
    let mut f = BaseJSTypeTestCase::new();
    let arr_of_string = f.create_templatized_type(f.array_type, &[f.string_type]);
    assert_eq!(arr_of_string.to_string(&mut f.reg, &f.ast), "Array<string>");
}
// port: TemplatizedTypeTest#testPrint2
#[test]
fn test_print2() {
    let mut f = BaseJSTypeTestCase::new();
    let t = f.reg.create_template_type(&f.ast, "T");
    let arr_of_template_type = f.create_templatized_type(f.array_type, &[t]);
    assert_eq!(
        arr_of_template_type.to_string(&mut f.reg, &f.ast),
        "Array<T>"
    );
}
// port: TemplatizedTypeTest#testPrint3
#[test]
fn test_print3() {
    let mut f = BaseJSTypeTestCase::new();
    let arr_of_unknown = f.create_templatized_type(f.array_type, &[f.unknown_type]);
    assert_eq!(arr_of_unknown.to_string(&mut f.reg, &f.ast), "Array<?>");
}
// port: TemplatizedTypeTest#testPrintingRawType
#[test]
fn test_printing_raw_type() {
    let mut f = BaseJSTypeTestCase::new();
    let raw_type = create_custom_templatized_type(&mut f, "Foo");
    assert_eq!(raw_type.to_string(&mut f.reg, &f.ast), "Foo");
}
// port: TemplatizedTypeTest#testDifferentRawTypes
#[test]
fn test_different_raw_types() {
    let mut f = BaseJSTypeTestCase::new();
    let arr_of_number = f.create_templatized_type(f.array_type, &[f.number_type]);
    let obj_type = f.create_templatized_type(f.object_type, &[f.unknown_type]);
    assert!(arr_of_number.is_subtype_of(&mut f.reg, &f.ast, obj_type));
    assert!(!obj_type.is_subtype_of(&mut f.reg, &f.ast, arr_of_number));
}

// port: TemplatizedTypeTest#testSubtypingAndEquivalenceAmongCustomTemplatizedTypes
#[test]
fn test_subtyping_and_equivalence_among_custom_templatized_types() {
    let mut f = BaseJSTypeTestCase::new();
    let raw_type = create_custom_templatized_type(&mut f, "Baz");
    let templatized_string_number =
        f.create_templatized_type(raw_type, &[f.string_type, f.number_type]);
    let second_templatized_string_number =
        f.create_templatized_type(raw_type, &[f.string_type, f.number_type]);
    let templatized_string_all = f.create_templatized_type(raw_type, &[f.string_type, f.all_type]);
    let templatized_string_unknown =
        f.create_templatized_type(raw_type, &[f.string_type, f.unknown_type]);
    let templatized_unknown_unknown =
        f.create_templatized_type(raw_type, &[f.unknown_type, f.unknown_type]);
    TypeSubject::assert_type(templatized_string_number).is_subtype_of(&mut f.reg, &f.ast, raw_type);
    TypeSubject::assert_type(templatized_string_all).is_subtype_of(&mut f.reg, &f.ast, raw_type);
    TypeSubject::assert_type(templatized_string_unknown)
        .is_subtype_of(&mut f.reg, &f.ast, raw_type);
    TypeSubject::assert_type(templatized_unknown_unknown)
        .is_subtype_of(&mut f.reg, &f.ast, raw_type);
    TypeSubject::assert_type(templatized_string_number)
        .is_not_equal_to(&mut f.reg, &f.ast, raw_type);
    TypeSubject::assert_type(templatized_string_all).is_not_equal_to(&mut f.reg, &f.ast, raw_type);
    TypeSubject::assert_type(templatized_string_unknown)
        .is_not_equal_to(&mut f.reg, &f.ast, raw_type);
    TypeSubject::assert_type(templatized_string_number).is_equal_to(
        &mut f.reg,
        &f.ast,
        second_templatized_string_number,
    );
    TypeSubject::assert_type(templatized_unknown_unknown).is_equal_to(&mut f.reg, &f.ast, raw_type);
    TypeSubject::assert_type(raw_type).is_subtype_of(&mut f.reg, &f.ast, templatized_string_number);
    TypeSubject::assert_type(raw_type).is_subtype_of(&mut f.reg, &f.ast, templatized_string_all);
    TypeSubject::assert_type(raw_type).is_subtype_of(
        &mut f.reg,
        &f.ast,
        templatized_string_unknown,
    );
    TypeSubject::assert_type(raw_type).is_subtype_of(
        &mut f.reg,
        &f.ast,
        templatized_unknown_unknown,
    );
    TypeSubject::assert_type(templatized_string_number).is_subtype_of(
        &mut f.reg,
        &f.ast,
        second_templatized_string_number,
    );
    TypeSubject::assert_type(templatized_string_number).is_not_subtype_of(
        &mut f.reg,
        &f.ast,
        templatized_string_all,
    );
    TypeSubject::assert_type(templatized_string_all).is_not_subtype_of(
        &mut f.reg,
        &f.ast,
        templatized_string_number,
    );
    TypeSubject::assert_type(templatized_string_all).is_subtype_of(
        &mut f.reg,
        &f.ast,
        templatized_string_unknown,
    );
    TypeSubject::assert_type(templatized_string_unknown).is_subtype_of(
        &mut f.reg,
        &f.ast,
        templatized_string_all,
    );
}

// port: TemplatizedTypeTest#testEqualityWithRawType_whenSpecializedOnUnknown_includingHashcode
#[test]
fn test_equality_with_raw_type_when_specialized_on_unknown_including_hashcode() {
    let mut f = BaseJSTypeTestCase::new();
    let raw_type = create_custom_templatized_type(&mut f, "Baz");
    let templatized_unknown_string =
        f.create_templatized_type(raw_type, &[f.unknown_type, f.string_type]);
    TypeSubject::assert_type(raw_type).is_not_equal_to(
        &mut f.reg,
        &f.ast,
        templatized_unknown_string,
    );
    let templatized_string_unknown =
        f.create_templatized_type(raw_type, &[f.string_type, f.unknown_type]);
    TypeSubject::assert_type(raw_type).is_not_equal_to(
        &mut f.reg,
        &f.ast,
        templatized_string_unknown,
    );
    let templatized_unknown_unknown =
        f.create_templatized_type(raw_type, &[f.unknown_type, f.unknown_type]);
    TypeSubject::assert_type(raw_type).is_equal_to(&mut f.reg, &f.ast, templatized_unknown_unknown);
    let templatized_checked_unknown_unknown =
        f.create_templatized_type(raw_type, &[f.checked_unknown_type, f.unknown_type]);
    TypeSubject::assert_type(raw_type).is_not_equal_to(
        &mut f.reg,
        &f.ast,
        templatized_checked_unknown_unknown,
    );
    let ramdom_template = f.reg.create_template_type(&f.ast, "X");
    let templatized_template_unknown =
        f.create_templatized_type(raw_type, &[ramdom_template, f.unknown_type]);
    TypeSubject::assert_type(ramdom_template).is_unknown(&mut f.reg, &f.ast);
    TypeSubject::assert_type(raw_type).is_not_equal_to(
        &mut f.reg,
        &f.ast,
        templatized_template_unknown,
    );
    let mut closer = f.reg.get_resolver().open_for_definition();
    let resolved_named_unknown = f.reg.create_named_type(&f.ast, None, "Y", "", -1, -1);
    resolved_named_unknown.set_referenced_type(&mut f.reg, f.unknown_type);
    closer.close(&mut f.reg, &f.ast);
    let templatized_resolved_named_unknown_unknown =
        f.create_templatized_type(raw_type, &[resolved_named_unknown, f.unknown_type]);
    TypeSubject::assert_type(resolved_named_unknown).is_unknown(&mut f.reg, &f.ast);
    TypeSubject::assert_type(raw_type).is_equal_to(
        &mut f.reg,
        &f.ast,
        templatized_resolved_named_unknown_unknown,
    );
    let mut closer = f.reg.get_resolver().open_for_definition();
    let unresolved_named_unknown = f.reg.create_named_type(&f.ast, None, "Y", "", -1, -1);
    unresolved_named_unknown.set_referenced_type(&mut f.reg, f.unknown_type);
    let templatized_unresolved_named_unknown_unknown =
        f.create_templatized_type(raw_type, &[unresolved_named_unknown, f.unknown_type]);
    TypeSubject::assert_type(resolved_named_unknown).is_unknown(&mut f.reg, &f.ast);
    TypeSubject::assert_type(raw_type).is_not_equal_to(
        &mut f.reg,
        &f.ast,
        templatized_unresolved_named_unknown_unknown,
    );
    closer.close(&mut f.reg, &f.ast);
}

// port: TemplatizedTypeTest#testGetPropertyTypeOnTemplatizedType
#[test]
fn test_get_property_type_on_templatized_type() {
    let mut f = BaseJSTypeTestCase::new();
    let mut closer = f.reg.get_resolver().open_for_definition();
    let template_t = f.reg.create_template_type(&f.ast, "T");
    let ctor = f.reg.create_constructor_type(
        &f.ast,
        Some("Foo".into()),
        None,
        None,
        None,
        Some(vec![template_t]),
        false,
    );
    let raw_type = ctor.get_instance_type(&f.reg).unwrap();
    raw_type.define_declared_property(&mut f.reg, &f.ast, "property", template_t, None);
    let templatized_number = f.create_templatized_type(raw_type, &[f.number_type]);
    let property = templatized_number.get_property_type(&mut f.reg, &f.ast, "property");
    TypeSubject::assert_type(property).is_equal_to(&mut f.reg, &f.ast, f.number_type);
    closer.close(&mut f.reg, &f.ast);
}
// port: TemplatizedTypeTest#testFindPropertyTypeOnTemplatizedType
#[test]
fn test_find_property_type_on_templatized_type() {
    let mut f = BaseJSTypeTestCase::new();
    let mut closer = f.reg.get_resolver().open_for_definition();
    let template_t = f.reg.create_template_type(&f.ast, "T");
    let ctor = f.reg.create_constructor_type(
        &f.ast,
        Some("Foo".into()),
        None,
        None,
        None,
        Some(vec![template_t]),
        false,
    );
    let raw_type = ctor.get_instance_type(&f.reg).unwrap();
    raw_type.define_declared_property(&mut f.reg, &f.ast, "property", template_t, None);
    let templatized_number = f.create_templatized_type(raw_type, &[f.number_type]);
    let property = templatized_number.find_property_type(&mut f.reg, &f.ast, "property");
    TypeSubject::assert_type(property).is_equal_to(&mut f.reg, &f.ast, f.number_type);
    closer.close(&mut f.reg, &f.ast);
}

// port: TemplatizedTypeTest#testGreatestSubtypeWithSubclass
#[test]
fn test_greatest_subtype_with_subclass() {
    let mut f = BaseJSTypeTestCase::new();
    let mut closer = f.reg.get_resolver().open_for_definition();
    let template_t = f.reg.create_template_type(&f.ast, "T");
    let base_ctor = f.reg.create_constructor_type(
        &f.ast,
        Some("Base".into()),
        None,
        None,
        None,
        Some(vec![template_t]),
        false,
    );
    let base_raw = base_ctor.get_instance_type(&f.reg).unwrap();
    let sub_ctor = f.reg.create_constructor_type(
        &f.ast,
        Some("Sub".into()),
        None,
        None,
        None,
        Some(vec![template_t]),
        false,
    );
    sub_ctor.set_prototype_based_on(&mut f.reg, &f.ast, base_raw);
    let sub_raw = sub_ctor.get_instance_type(&f.reg).unwrap();
    let base_number = f.create_templatized_type(base_raw, &[f.number_type]);
    let sub_number = f.create_templatized_type(sub_raw, &[f.number_type]);
    let greatest = base_number.get_greatest_subtype(&mut f.reg, &f.ast, sub_number);
    TypeSubject::assert_type(greatest).is_equal_to(&mut f.reg, &f.ast, sub_number);
    let greatest = sub_number.get_greatest_subtype(&mut f.reg, &f.ast, base_number);
    TypeSubject::assert_type(greatest).is_equal_to(&mut f.reg, &f.ast, sub_number);
    closer.close(&mut f.reg, &f.ast);
}
// port: TemplatizedTypeTest#testGreatestSubtypeWithIncompatibleGenerics
#[test]
fn test_greatest_subtype_with_incompatible_generics() {
    let mut f = BaseJSTypeTestCase::new();
    let mut closer = f.reg.get_resolver().open_for_definition();
    let template_t = f.reg.create_template_type(&f.ast, "T");
    let base_ctor = f.reg.create_constructor_type(
        &f.ast,
        Some("Base".into()),
        None,
        None,
        None,
        Some(vec![template_t]),
        false,
    );
    let base_raw = base_ctor.get_instance_type(&f.reg).unwrap();
    let sub_ctor = f.reg.create_constructor_type(
        &f.ast,
        Some("Sub".into()),
        None,
        None,
        None,
        Some(vec![template_t]),
        false,
    );
    sub_ctor.set_prototype_based_on(&mut f.reg, &f.ast, base_raw);
    let sub_raw = sub_ctor.get_instance_type(&f.reg).unwrap();
    let base_number = f.create_templatized_type(base_raw, &[f.number_type]);
    let sub_string = f.create_templatized_type(sub_raw, &[f.string_type]);
    let greatest = base_number.get_greatest_subtype(&mut f.reg, &f.ast, sub_string);
    TypeSubject::assert_type(greatest).is_equal_to(&mut f.reg, &f.ast, f.no_object_type);
    let greatest = sub_string.get_greatest_subtype(&mut f.reg, &f.ast, base_number);
    TypeSubject::assert_type(greatest).is_equal_to(&mut f.reg, &f.ast, f.no_object_type);
    closer.close(&mut f.reg, &f.ast);
}

// port: TemplatizedTypeTest#testResolveRebuildsDistinctSlotAndPreservesOriginalTemplateArgs
#[test]
fn test_resolve_rebuilds_distinct_slot_and_preserves_original_template_args() {
    let f = BaseJSTypeTestCase::new();
    let mut error_reporter = SharedTestErrorReporter(f.error_reporter.clone());
    let mut ast = Ast::new();
    let mut reg = JSTypeRegistry::new(
        &mut ast,
        Box::new(error_reporter.clone()),
        vec![JsString::from("MissingKey")],
    );
    let str_type = reg.get_native_type(JSTypeNative::STRING_TYPE);
    let num_type = reg.get_native_type(JSTypeNative::NUMBER_TYPE);
    let raw_obj;
    {
        let mut closer = reg.get_resolver().open_for_definition();
        let t = reg.create_template_type(&ast, "T");
        let u = reg.create_template_type(&ast, "U");
        raw_obj = reg
            .create_constructor_type(
                &ast,
                Some("Dict".into()),
                None,
                None,
                None,
                Some(vec![t, u]),
                false,
            )
            .get_instance_type(&reg)
            .unwrap();
        closer.close(&mut reg, &ast);
    }
    let empty_scope: Arc<dyn StaticTypedScope> = Arc::new(MapBasedScope::empty_scope());

    let missing;
    let alias;
    let rebuild_orig;
    let unchanged_orig;
    {
        let mut closer = reg.get_resolver().open_for_definition();
        missing =
            reg.create_named_type(&ast, Some(empty_scope.clone()), "MissingKey", "a.js", 1, 0);
        alias = reg.create_named_type(&ast, Some(empty_scope.clone()), "NumAlias", "a.js", 2, 0);
        rebuild_orig = reg.create_templatized_type(&ast, raw_obj, &[missing, alias]);
        unchanged_orig = reg.create_templatized_type(&ast, raw_obj, &[str_type, num_type]);
        reg.declare_type(&ast, None, "NumAlias", num_type);
        closer.close(&mut reg, &ast);
    }

    TypeSubject::assert_type(unchanged_orig.resolve_with_reporter(
        &mut reg,
        &ast,
        &mut error_reporter,
    ))
    .is_same_instance_as(unchanged_orig);

    let rebuilt = rebuild_orig.resolve_with_reporter(&mut reg, &ast, &mut error_reporter);
    TypeSubject::assert_type(rebuilt).is_not_same_instance_as(rebuild_orig);
    let orig_args = rebuild_orig.get_template_types(&reg).unwrap();
    assert_eq!(orig_args.len(), 2);
    TypeSubject::assert_type(orig_args[0]).is_same_instance_as(missing);
    TypeSubject::assert_type(orig_args[1]).is_same_instance_as(alias);

    let rebuilt_args = rebuilt
        .to_maybe_templatized_type(&reg)
        .unwrap()
        .get_template_types(&reg)
        .unwrap();
    assert_eq!(rebuilt_args.len(), 2);
    TypeSubject::assert_type(rebuilt_args[0]).is_not_same_instance_as(missing);
    assert!(rebuilt_args[0].is_no_resolved_type(&reg));
    assert_eq!(
        rebuilt_args[0].to_string(&mut reg, &ast),
        "NoResolvedType<MissingKey>"
    );
    TypeSubject::assert_type(rebuilt_args[1]).is_equal_to(&mut reg, &ast, num_type);
}

// port: TemplatizedTypeTest#testResolveFollowsChainedTypedefToNoResolvedWithTemplateArgs
#[test]
fn test_resolve_follows_chained_typedef_to_no_resolved_with_template_args() {
    let f = BaseJSTypeTestCase::new();
    let mut error_reporter = SharedTestErrorReporter(f.error_reporter.clone());
    let mut ast = Ast::new();
    let mut reg = JSTypeRegistry::new(
        &mut ast,
        Box::new(error_reporter.clone()),
        vec![
            JsString::from("MissingKey"),
            JsString::from("MissingPromise"),
        ],
    );
    let str_type = reg.get_native_type(JSTypeNative::STRING_TYPE);
    let arr_type = reg.get_native_object_type(JSTypeNative::ARRAY_TYPE);
    let raw_obj;
    {
        let mut closer = reg.get_resolver().open_for_definition();
        let t = reg.create_template_type(&ast, "T");
        let u = reg.create_template_type(&ast, "U");
        raw_obj = reg
            .create_constructor_type(
                &ast,
                Some("Dict".into()),
                None,
                None,
                None,
                Some(vec![t, u]),
                false,
            )
            .get_instance_type(&reg)
            .unwrap();
        closer.close(&mut reg, &ast);
    }
    let empty_scope: Arc<dyn StaticTypedScope> = Arc::new(MapBasedScope::empty_scope());

    let orig_dict;
    let arr_elem;
    {
        let mut closer = reg.get_resolver().open_for_definition();
        let elem_alias =
            reg.create_named_type(&ast, Some(empty_scope.clone()), "ElemType", "a.js", 1, 0);
        arr_elem = reg.create_templatized_type(&ast, arr_type, &[elem_alias]);
        let missing_promise = NamedTypeBuilder::new(&reg, "MissingPromise")
            .set_scope(Some(empty_scope.clone()))
            .set_resolution_kind(ResolutionKind::TYPE_NAME)
            .set_error_reporting_location("a.js", 2, 0)
            .set_template_types(vec![arr_elem])
            .build(&mut reg, &ast);
        reg.declare_type(&ast, None, "ChildrenReference", missing_promise);

        let missing_key =
            reg.create_named_type(&ast, Some(empty_scope.clone()), "MissingKey", "a.js", 3, 0);
        let ref_alias = reg.create_named_type(
            &ast,
            Some(empty_scope.clone()),
            "ChildrenReference",
            "a.js",
            4,
            0,
        );
        orig_dict = reg.create_templatized_type(&ast, raw_obj, &[missing_key, ref_alias]);
        reg.declare_type(&ast, None, "ElemType", str_type);
        closer.close(&mut reg, &ast);
    }

    let expected_arr_str = arr_elem.resolve_with_reporter(&mut reg, &ast, &mut error_reporter);
    let rebuilt = orig_dict.resolve_with_reporter(&mut reg, &ast, &mut error_reporter);
    TypeSubject::assert_type(rebuilt).is_not_same_instance_as(orig_dict);
    let rebuilt_args = rebuilt
        .to_maybe_templatized_type(&reg)
        .unwrap()
        .get_template_types(&reg)
        .unwrap();
    assert_eq!(rebuilt_args.len(), 2);
    assert_eq!(
        rebuilt_args[0].to_string(&mut reg, &ast),
        "NoResolvedType<MissingKey>"
    );
    assert_eq!(
        rebuilt_args[1].to_string(&mut reg, &ast),
        "NoResolvedType<MissingPromise>"
    );
    // (NoResolvedType) rebuiltArgs.get(1): the accessors below panic on any other class.
    let no_resolved = rebuilt_args[1];
    assert_eq!(
        no_resolved_type::get_reference_name(no_resolved, &reg),
        Some(JsString::from("MissingPromise"))
    );
    let no_resolved_args = no_resolved_type::get_template_types(no_resolved, &reg).unwrap();
    assert_eq!(no_resolved_args.len(), 1);
    assert!(no_resolved_args[0].equals(&mut reg, &ast, expected_arr_str));
    let expected_arr_str_args = expected_arr_str
        .to_maybe_templatized_type(&reg)
        .unwrap()
        .get_template_types(&reg)
        .unwrap();
    assert_eq!(expected_arr_str_args.len(), 1);
    assert!(expected_arr_str_args[0].equals(&mut reg, &ast, str_type));
}

// port: TemplatizedTypeTest#testResolvePreservesCyclicMidResolutionNamedTypeArg
#[test]
fn test_resolve_preserves_cyclic_mid_resolution_named_type_arg() {
    let f = BaseJSTypeTestCase::new();
    let mut error_reporter = SharedTestErrorReporter(f.error_reporter.clone());
    let mut ast = Ast::new();
    let mut reg = JSTypeRegistry::new(
        &mut ast,
        Box::new(error_reporter.clone()),
        vec![JsString::from("MissingKey")],
    );
    let arr_type = reg.get_native_object_type(JSTypeNative::ARRAY_TYPE);
    let obj_type = reg.get_native_object_type(JSTypeNative::OBJECT_TYPE);
    let promise_raw;
    {
        let mut closer = reg.get_resolver().open_for_definition();
        let t = reg.create_template_type(&ast, "T");
        let u = reg.create_template_type(&ast, "U");
        promise_raw = reg
            .create_constructor_type(
                &ast,
                Some("MyPromise".into()),
                None,
                None,
                None,
                Some(vec![t, u]),
                false,
            )
            .get_instance_type(&reg)
            .unwrap();
        closer.close(&mut reg, &ast);
    }
    let empty_scope: Arc<dyn StaticTypedScope> = Arc::new(MapBasedScope::empty_scope());

    let children_ref_alias;
    let children_orig;
    {
        let mut closer = reg.get_resolver().open_for_definition();
        reg.declare_type(&ast, None, "MyPromise", promise_raw);

        children_ref_alias = reg
            .create_named_type(
                &ast,
                Some(empty_scope.clone()),
                "Node.ChildrenReference",
                "a.js",
                31,
                0,
            )
            .to_maybe_named_type(&reg)
            .unwrap();

        let children_param_named = reg.create_named_type(
            &ast,
            Some(empty_scope.clone()),
            "Node.Children",
            "a.js",
            10,
            0,
        );
        let node_rec = reg.create_record_type(
            &ast,
            vec![(JsString::from("children"), children_param_named)],
        );
        reg.declare_type(&ast, None, "Node", node_rec);

        let node_ref_named =
            reg.create_named_type(&ast, Some(empty_scope.clone()), "Node", "a.js", 20, 0);
        let arr_node = reg.create_templatized_type(&ast, arr_type, &[node_ref_named]);
        let promise_named = NamedTypeBuilder::new(&reg, "MyPromise")
            .set_scope(Some(empty_scope.clone()))
            .set_resolution_kind(ResolutionKind::TYPE_NAME)
            .set_error_reporting_location("a.js", 21, 0)
            .set_template_types(vec![arr_node])
            .build(&mut reg, &ast);
        reg.declare_type(&ast, None, "Node.ChildrenReference", promise_named);

        let missing_key =
            reg.create_named_type(&ast, Some(empty_scope.clone()), "MissingKey", "a.js", 30, 0);
        children_orig =
            reg.create_templatized_type(&ast, obj_type, &[missing_key, children_ref_alias]);
        reg.declare_type(&ast, None, "Node.Children", children_orig);
        closer.close(&mut reg, &ast);
    }

    let rebuilt_children = children_orig.resolve_with_reporter(&mut reg, &ast, &mut error_reporter);
    TypeSubject::assert_type(rebuilt_children).is_not_same_instance_as(children_orig);

    let rebuilt_args = rebuilt_children
        .to_maybe_templatized_type(&reg)
        .unwrap()
        .get_template_types(&reg)
        .unwrap();
    assert_eq!(rebuilt_args.len(), 2);
    assert_eq!(
        rebuilt_args[0].to_string(&mut reg, &ast),
        "NoResolvedType<MissingKey>"
    );
    TypeSubject::assert_type(rebuilt_args[1]).is_same_instance_as(children_ref_alias);

    let mut referenced = NamedType::get_referenced_type(children_ref_alias, &reg);
    while referenced.is_named_type(&reg) {
        referenced = NamedType::get_referenced_type(referenced, &reg);
    }
    let unwrapped = referenced.to_maybe_templatized_type(&reg);
    TypeSubject::assert_type(unwrapped).is_not_null();
    let unwrapped = unwrapped.unwrap();
    TypeSubject::assert_type(TemplatizedType::get_referenced_type(unwrapped, &reg)).is_equal_to(
        &mut reg,
        &ast,
        promise_raw,
    );
    let unwrapped_args = unwrapped.get_template_types(&reg).unwrap();
    assert_eq!(unwrapped_args.len(), 2);
    let unwrapped_arg0 = unwrapped_args[0].to_maybe_templatized_type(&reg).unwrap();
    TypeSubject::assert_type(TemplatizedType::get_referenced_type(unwrapped_arg0, &reg))
        .is_equal_to(&mut reg, &ast, arr_type);
}

// port: TemplatizedTypeTest#testGetPropertyTypePartialReplacementPreservesUnmappedTemplateKey
#[test]
fn test_get_property_type_partial_replacement_preserves_unmapped_template_key() {
    let mut f = BaseJSTypeTestCase::new();
    let tpl_s = f.reg.create_template_type(&f.ast, "S");
    let tpl_t = f.reg.create_template_type(&f.ast, "T");
    let tpl_u = f.reg.create_template_type(&f.ast, "U");
    let empty_scope: Arc<dyn StaticTypedScope> = Arc::new(MapBasedScope::empty_scope());

    let sub_inst;
    {
        let mut closer = f.reg.get_resolver().open_for_definition();
        let fwd_super = f.reg.create_named_type(
            &f.ast,
            Some(empty_scope.clone()),
            "SuperSignal",
            "signal.js",
            1,
            0,
        );
        let fwd_super_object = fwd_super.to_maybe_object_type(&f.reg).unwrap();
        let sub_ctor = FunctionTypeBuilder::new()
            .for_constructor()
            .with_name("SubSignal")
            .with_template_keys(&mut f.reg, &f.ast, vec![tpl_t, tpl_u])
            .with_prototype_based_on(fwd_super_object)
            .build(&mut f.reg, &f.ast);
        sub_inst = sub_ctor.get_instance_type(&f.reg).unwrap();
        assert!(sub_inst.define_declared_property(&mut f.reg, &f.ast, "mapped", tpl_t, None));
        assert!(sub_inst.define_declared_property(&mut f.reg, &f.ast, "unfilled", tpl_u, None));

        let super_ctor = FunctionTypeBuilder::new()
            .for_constructor()
            .with_name("SuperSignal")
            .with_template_keys(&mut f.reg, &f.ast, vec![tpl_s])
            .build(&mut f.reg, &f.ast);
        let super_inst = super_ctor.get_instance_type(&f.reg).unwrap();
        assert!(super_inst.define_declared_property(&mut f.reg, &f.ast, "value", tpl_s, None));
        f.reg.declare_type(&f.ast, None, "SuperSignal", super_inst);
        closer.close(&mut f.reg, &f.ast);
    }

    let tmpl = f.create_templatized_type(sub_inst, &[f.number_type]);

    let mapped = tmpl.get_property_type(&mut f.reg, &f.ast, "mapped");
    assert_eq!(mapped.to_string(&mut f.reg, &f.ast), "number");

    let inherited_unmapped = tmpl.get_property_type(&mut f.reg, &f.ast, "value");
    assert!(inherited_unmapped.is_template_type(&f.reg));
    assert_eq!(inherited_unmapped.to_string(&mut f.reg, &f.ast), "S");
    TypeSubject::assert_type(inherited_unmapped).is_same_instance_as(tpl_s);

    let unfilled = tmpl.get_property_type(&mut f.reg, &f.ast, "unfilled");
    assert!(unfilled.is_unknown_type(&mut f.reg, &f.ast));
    assert!(!unfilled.is_template_type(&f.reg));

    let direct_obj = f.reg.create_anonymous_object_type(&f.ast, None);
    direct_obj.define_declared_property(&mut f.reg, &f.ast, "unmapped_direct", tpl_s, None);
    let direct_tmpl = f.create_templatized_type(direct_obj, &[]);
    let direct_prop = direct_tmpl.get_property_type(&mut f.reg, &f.ast, "unmapped_direct");
    assert!(direct_prop.is_template_type(&f.reg));
}

// port: TemplatizedTypeTest#testHasAnyTemplateTypesAndFindPropertyType
#[test]
fn test_has_any_template_types_and_find_property_type() {
    let mut f = BaseJSTypeTestCase::new();
    let arr_num = f.create_templatized_type(f.array_type, &[f.number_type]);
    assert!(!arr_num.has_any_template_types(&mut f.reg, &f.ast));

    let tpl_unbounded = f.reg.create_template_type(&f.ast, "TUnbounded");
    let arr_tpl = f.create_templatized_type(f.array_type, &[tpl_unbounded]);
    assert!(arr_tpl.has_any_template_types(&mut f.reg, &f.ast));

    let tpl_k1 = f.reg.create_template_type(&f.ast, "K1");
    let tpl_k2 = f.reg.create_template_type(&f.ast, "K2");
    let no_next_obj;
    let has_next_obj;
    {
        let mut closer = f.reg.get_resolver().open_for_definition();
        let no_next_ctor = f.reg.create_constructor_type(
            &f.ast,
            Some("NoNext".into()),
            None,
            None,
            None,
            Some(vec![tpl_k1]),
            false,
        );
        let has_next_ctor = f.reg.create_constructor_type(
            &f.ast,
            Some("HasNext".into()),
            None,
            None,
            None,
            Some(vec![tpl_k2]),
            false,
        );
        no_next_obj = no_next_ctor.get_instance_type(&f.reg).unwrap();
        has_next_obj = has_next_ctor.get_instance_type(&f.reg).unwrap();
        let next_fn = FunctionTypeBuilder::new()
            .with_return_type(f.number_type)
            .build(&mut f.reg, &f.ast);
        assert!(has_next_obj.define_declared_property(&mut f.reg, &f.ast, "next", next_fn, None));
        closer.close(&mut f.reg, &f.ast);
    }

    let no_next_num = f.create_templatized_type(no_next_obj, &[f.number_type]);
    let has_next_num = f.create_templatized_type(has_next_obj, &[f.number_type]);
    TypeSubject::assert_type(no_next_num.find_property_type(&mut f.reg, &f.ast, "next")).is_null();
    let next_prop = has_next_num.find_property_type(&mut f.reg, &f.ast, "next");
    TypeSubject::assert_type(next_prop).is_not_null();
    let next_prop = next_prop.unwrap();
    assert!(!next_prop.is_unknown_type(&mut f.reg, &f.ast));
    assert!(next_prop.is_function_type(&f.reg));

    assert!(has_next_obj.define_declared_property(
        &mut f.reg,
        &f.ast,
        "lateProp",
        f.string_type,
        None,
    ));
    let late_prop = has_next_num.find_property_type(&mut f.reg, &f.ast, "lateProp");
    TypeSubject::assert_type(late_prop).is_equal_to(&mut f.reg, &f.ast, f.string_type);
}

// port: TemplatizedTypeTest#testTemplatizedPrototypeIsNotNominalAndEquality
#[test]
fn test_templatized_prototype_is_not_nominal_and_equality() {
    let mut f = BaseJSTypeTestCase::new();
    let key_t = f.reg.create_template_type(&f.ast, "T");
    let foo_ctor;
    let foo_inst;
    let foo_proto;
    let standalone_proto;
    {
        let mut closer = f.reg.get_resolver().open_for_definition();
        foo_ctor = f.reg.create_constructor_type(
            &f.ast,
            Some("Foo".into()),
            None,
            None,
            None,
            Some(vec![key_t]),
            false,
        );
        foo_inst = foo_ctor.get_instance_type(&f.reg).unwrap();
        let foo_inst_tmap = foo_inst.get_template_type_map(&f.reg);
        foo_proto = PrototypeObjectTypeBuilder::new()
            .set_name("Foo.prototype")
            .set_template_type_map(foo_inst_tmap)
            .set_template_param_count(1)
            .build(&mut f.reg, &f.ast);
        foo_ctor.set_prototype(&mut f.reg, &f.ast, Some(foo_proto), None);

        let tmap = f.reg.get_empty_template_type_map().copy_with_extension(
            &mut f.reg,
            &f.ast,
            &[key_t],
            &[],
        );
        standalone_proto = PrototypeObjectTypeBuilder::new()
            .set_name("Foo.prototype")
            .set_template_type_map(tmap)
            .set_template_param_count(1)
            .build(&mut f.reg, &f.ast);
        closer.close(&mut f.reg, &f.ast);
    }

    let foo_num = f
        .reg
        .create_templatized_type(&f.ast, foo_inst, &[f.number_type]);
    assert!(foo_num.is_nominal_type(&f.reg));

    let foo_proto_num = f
        .reg
        .create_templatized_type(&f.ast, foo_proto, &[f.number_type]);
    let foo_proto_str = f
        .reg
        .create_templatized_type(&f.ast, foo_proto, &[f.string_type]);
    assert!(!foo_proto_num.is_nominal_type(&f.reg));
    TypeSubject::assert_type(foo_proto_num).is_equal_to(&mut f.reg, &f.ast, foo_proto_num);
    TypeSubject::assert_type(foo_proto_num).is_not_equal_to(&mut f.reg, &f.ast, foo_proto_str);

    // A named PrototypeObjectType without an owner constructor must also remain non-nominal when
    // templatized.
    assert!(!standalone_proto.is_nominal_type(&f.reg));
    let tp_num1 = closure_jstype::templatized_type::create(
        &mut f.reg,
        &f.ast,
        standalone_proto,
        &[f.number_type],
    );
    let tp_num2 = closure_jstype::templatized_type::create(
        &mut f.reg,
        &f.ast,
        standalone_proto,
        &[f.number_type],
    );
    let tp_str = closure_jstype::templatized_type::create(
        &mut f.reg,
        &f.ast,
        standalone_proto,
        &[f.string_type],
    );
    TypeSubject::assert_type(tp_num1).is_not_same_instance_as(tp_num2);
    assert!(!tp_num1.is_nominal_type(&f.reg));
    TypeSubject::assert_type(tp_num1).is_equal_to(&mut f.reg, &f.ast, tp_num1);
    TypeSubject::assert_type(tp_num1).is_not_equal_to(&mut f.reg, &f.ast, tp_str);
    // Distinct non-nominal TemplatizedType wrappers on a PrototypeObjectType compare unequal
    // because EqualityChecker unwraps the left wrapper to standaloneProto ([T -> ?] != [T ->
    // number]).
    TypeSubject::assert_type(tp_num1).is_not_equal_to(&mut f.reg, &f.ast, tp_num2);
}

// port: TemplatizedTypeTest#testPropertyAndJsDocForwardingForTemplatizedProxyReferents
#[test]
fn test_property_and_js_doc_forwarding_for_templatized_proxy_referents() {
    let mut f = BaseJSTypeTestCase::new();

    // 1. Unbound TemplateType referent (T with UnknownType bound): defining a property is a no-op.
    let unbound_tpl = f.reg.create_template_type(&f.ast, "T");
    let tmpl_of_unbound = f.reg.create_templatized_type(&f.ast, unbound_tpl, &[]);
    assert!(tmpl_of_unbound.define_declared_property(
        &mut f.reg,
        &f.ast,
        "prop",
        f.string_type,
        None,
    ));
    assert!(!tmpl_of_unbound.has_own_property(&mut f.reg, &f.ast, "prop"));

    // 2. Concrete-object-bounded TemplateType (U extends BaseObj): exposes existing properties and
    // JSDoc from BaseObj and forwards new property definitions to BaseObj without clobbering.
    let base_obj = f.reg.create_anonymous_object_type(&f.ast, None);
    base_obj.define_declared_property(&mut f.reg, &f.ast, "existing", f.number_type, None);
    let mut doc_builder = JSDocInfo::builder();
    doc_builder.record_deprecated();
    base_obj.set_jsdoc_info(&mut f.reg, doc_builder.build());

    let bounded_tpl = f.reg.create_template_type_with_bound(&f.ast, "U", base_obj);
    let tmpl_of_bounded = f.reg.create_templatized_type(&f.ast, bounded_tpl, &[]);
    assert!(tmpl_of_bounded.has_own_property(&mut f.reg, &f.ast, "existing"));
    let bounded_doc = tmpl_of_bounded.get_jsdoc_info(&f.reg);
    assert!(bounded_doc.is_some());
    assert!(bounded_doc.unwrap().is_deprecated());
    assert!(tmpl_of_bounded.define_declared_property(
        &mut f.reg,
        &f.ast,
        "added",
        f.string_type,
        None,
    ));
    assert!(base_obj.has_own_property(&mut f.reg, &f.ast, "existing"));
    assert!(base_obj.has_own_property(&mut f.reg, &f.ast, "added"));
    assert!(base_obj.get_jsdoc_info(&f.reg).unwrap().is_deprecated());

    // 3. Non-object (Union) bounded TemplateType (V extends (string|number)): property definition
    // is a silent no-op (referencedObjType == null).
    let union_bound = f
        .reg
        .create_union_type(&f.ast, &[f.string_type, f.number_type]);
    let union_tpl = f
        .reg
        .create_template_type_with_bound(&f.ast, "V", union_bound);
    let tmpl_of_union = f.reg.create_templatized_type(&f.ast, union_tpl, &[]);
    assert!(tmpl_of_union.define_declared_property(
        &mut f.reg,
        &f.ast,
        "ignored",
        f.number_type,
        None,
    ));
    assert!(!tmpl_of_union.has_own_property(&mut f.reg, &f.ast, "ignored"));

    // 4. Nested TemplatizedType -> TemplatizedType -> concrete ObjectType forwards mutations.
    let inner_tmpl = f.reg.create_templatized_type(&f.ast, base_obj, &[]);
    let outer_tmpl = f.reg.create_templatized_type(&f.ast, inner_tmpl, &[]);
    assert!(outer_tmpl.define_declared_property(
        &mut f.reg,
        &f.ast,
        "nestedProp",
        f.number_type,
        None,
    ));
    assert!(base_obj.has_own_property(&mut f.reg, &f.ast, "nestedProp"));

    // 5. ProxyObjectType referent forwards mutations to its underlying ObjectType.
    let proxy = proxy_object_type::create(&mut f.reg, &f.ast, base_obj, None);
    let tmpl_of_proxy = f.reg.create_templatized_type(&f.ast, proxy, &[]);
    assert!(tmpl_of_proxy.define_declared_property(
        &mut f.reg,
        &f.ast,
        "proxyProp",
        f.string_type,
        None,
    ));
    assert!(base_obj.has_own_property(&mut f.reg, &f.ast, "proxyProp"));

    // 6. EnumElementType referent: property definition is a no-op and JSDoc forwards to the enum
    // element type.
    let enum_type = EnumTypeBuilder::new()
        .set_name("MyEnum")
        .set_element_type(f.number_type)
        .build(&mut f.reg, &f.ast);
    let elem_type = enum_type.get_elements_type(&f.reg);
    let tmpl_of_enum_elem = f.reg.create_templatized_type(&f.ast, elem_type, &[]);
    assert!(tmpl_of_enum_elem.define_declared_property(
        &mut f.reg,
        &f.ast,
        "ignoredElemProp",
        f.number_type,
        None,
    ));
    assert!(!elem_type.has_own_property(&mut f.reg, &f.ast, "ignoredElemProp"));
    let mut elem_doc_builder = JSDocInfo::builder();
    elem_doc_builder.record_deprecated();
    tmpl_of_enum_elem.set_jsdoc_info(&mut f.reg, elem_doc_builder.build());
    let elem_doc = elem_type.get_jsdoc_info(&f.reg);
    assert!(elem_doc.is_some());
    assert!(elem_doc.unwrap().is_deprecated());
}
