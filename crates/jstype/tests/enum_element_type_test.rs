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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 89e9466:
//   test/com/google/javascript/rhino/jstype/EnumElementTypeTest.java.

use closure_jstype::{
    JSTypeNative, JSTypeRegistry, TypeId,
    enum_type::EnumTypeBuilder,
    function_type::FunctionTypeBuilder,
    prelude::*,
    static_typed_scope::StaticTypedScope,
    testing::{
        base_js_type_test_case::{BaseJSTypeTestCase, SharedTestErrorReporter},
        map_based_scope::MapBasedScope,
        type_subject::TypeSubject,
    },
};
use closure_rhino::{js_string::JsString, node::Ast};
use std::sync::Arc;
struct Fixture {
    base: BaseJSTypeTestCase,
}
impl Fixture {
    fn set_up() -> Self {
        Self {
            base: BaseJSTypeTestCase::new(),
        }
    }
    // port: EnumElementTypeTest#createEnumType
    fn create_enum_type(&mut self, name: &str, element_type: TypeId) -> TypeId {
        let f = self;
        let _expr1 = EnumTypeBuilder::new();
        let _expr2 = _expr1.set_name(name);
        let _expr3 = _expr2.set_element_type(element_type);

        _expr3.build(&mut f.base.reg, &f.base.ast)
    }
}
// port: EnumElementTypeTest#testSubtypeRelation
#[test]
fn test_subtype_relation() {
    let mut f = Fixture::set_up();
    let _expr1 = f.create_enum_type("typeA", f.base.number_type);
    let _expr2 = _expr1.get_elements_type(&f.base.reg);
    let type_a = _expr2;
    let _expr3 = f.create_enum_type("typeB", f.base.number_type);
    let _expr4 = _expr3.get_elements_type(&f.base.reg);
    let type_b = _expr4;
    let _expr5 = type_a.is_subtype(&mut f.base.reg, &f.base.ast, type_b);
    assert!(!_expr5);
    let _expr6 = type_b.is_subtype(&mut f.base.reg, &f.base.ast, type_a);
    assert!(!_expr6);
    let _expr7 = f
        .base
        .number_type
        .is_subtype_of(&mut f.base.reg, &f.base.ast, type_b);
    assert!(!_expr7);
    let _expr8 = f
        .base
        .number_type
        .is_subtype_of(&mut f.base.reg, &f.base.ast, type_a);
    assert!(!_expr8);
    let _expr9 = type_a.is_subtype(&mut f.base.reg, &f.base.ast, f.base.number_type);
    assert!(_expr9);
    let _expr10 = type_b.is_subtype(&mut f.base.reg, &f.base.ast, f.base.number_type);
    assert!(_expr10);
}

// port: EnumElementTypeTest#testGetGreatestSubtype
#[test]
fn test_get_greatest_subtype() {
    let mut f = Fixture::set_up();
    let _expr1 = f
        .base
        .create_union_type(&[f.base.number_type, f.base.string_type]);
    let _expr2 = f.create_enum_type("typeA", _expr1);
    let _expr3 = _expr2.get_elements_type(&f.base.reg);
    let type_a = _expr3;
    let _expr4 = type_a.get_greatest_subtype(&mut f.base.reg, &f.base.ast, f.base.string_type);
    let strings_of_a = _expr4;
    let _expr5 = strings_of_a.is_empty_type(&f.base.reg);
    assert!(!_expr5);
    let _expr6 = strings_of_a.to_string(&mut f.base.reg, &f.base.ast);
    assert_eq!(_expr6, "typeA<string>");
    let _expr7 = strings_of_a.is_subtype_of(&mut f.base.reg, &f.base.ast, type_a);
    assert!(_expr7);
    let _expr8 = f
        .base
        .number_type
        .get_greatest_subtype(&mut f.base.reg, &f.base.ast, type_a);
    let numbers_of_a = _expr8;
    let _expr9 = numbers_of_a.is_empty_type(&f.base.reg);
    assert!(!_expr9);
    let _expr10 = numbers_of_a.to_string(&mut f.base.reg, &f.base.ast);
    assert_eq!(_expr10, "typeA<number>");
    let _expr11 = numbers_of_a.is_subtype_of(&mut f.base.reg, &f.base.ast, type_a);
    assert!(_expr11);
}

// port: EnumElementTypeTest#testGetGreatestSubtype_twoEnumElementTypes
#[test]
fn test_get_greatest_subtype_two_enum_element_types() {
    let mut f = Fixture::set_up();
    let _expr1 = f.create_enum_type("typeA", f.base.number_type);
    let _expr2 = _expr1.get_elements_type(&f.base.reg);
    let type_a = _expr2;
    let _expr3 = f.create_enum_type("typeB", f.base.number_type);
    let _expr4 = _expr3.get_elements_type(&f.base.reg);
    let type_b = _expr4;
    let _expr5 = closure_jstype::enum_element_type::get_greatest_subtype(
        type_a,
        &mut f.base.reg,
        &f.base.ast,
        type_b,
    );
    let greatest_subtype = _expr5;
    TypeSubject::assert_type(greatest_subtype).is_subtype_of(&mut f.base.reg, &f.base.ast, type_a);
    TypeSubject::assert_type(greatest_subtype).is_subtype_of(&mut f.base.reg, &f.base.ast, type_b);
    TypeSubject::assert_type(greatest_subtype).is_not_equal_to(
        &mut f.base.reg,
        &f.base.ast,
        type_a,
    );
    TypeSubject::assert_type(greatest_subtype).is_not_equal_to(
        &mut f.base.reg,
        &f.base.ast,
        type_b,
    );
    TypeSubject::assert_type(type_a).is_not_subtype_of(
        &mut f.base.reg,
        &f.base.ast,
        greatest_subtype.unwrap(),
    );
    TypeSubject::assert_type(type_b).is_not_subtype_of(
        &mut f.base.reg,
        &f.base.ast,
        greatest_subtype.unwrap(),
    );
}

// port: EnumElementTypeTest#testGetGreatestSubtype_twoEnumElementTypes_postResolution
#[test]
fn test_get_greatest_subtype_two_enum_element_types_post_resolution() {
    let mut f = Fixture::set_up();
    let _expr1 = f.create_enum_type("typeA", f.base.number_type);
    let _expr2 = _expr1.get_elements_type(&f.base.reg);
    let type_a = _expr2;
    let _expr3 = f.create_enum_type("typeB", f.base.number_type);
    let _expr4 = _expr3.get_elements_type(&f.base.reg);
    let type_b = _expr4;
    let _expr5 = closure_jstype::enum_element_type::get_greatest_subtype(
        type_a,
        &mut f.base.reg,
        &f.base.ast,
        type_b,
    );
    let greatest_subtype = _expr5;
    TypeSubject::assert_type(greatest_subtype).is_subtype_of(&mut f.base.reg, &f.base.ast, type_a);
    TypeSubject::assert_type(greatest_subtype).is_subtype_of(&mut f.base.reg, &f.base.ast, type_b);
    TypeSubject::assert_type(greatest_subtype).is_not_equal_to(
        &mut f.base.reg,
        &f.base.ast,
        type_a,
    );
    TypeSubject::assert_type(greatest_subtype).is_not_equal_to(
        &mut f.base.reg,
        &f.base.ast,
        type_b,
    );
    TypeSubject::assert_type(type_a).is_not_subtype_of(
        &mut f.base.reg,
        &f.base.ast,
        greatest_subtype.unwrap(),
    );
    TypeSubject::assert_type(type_b).is_not_subtype_of(
        &mut f.base.reg,
        &f.base.ast,
        greatest_subtype.unwrap(),
    );
}

// port: EnumElementTypeTest#testEqualityOfEnumTypes_withSameReferenceName
#[test]
fn test_equality_of_enum_types_with_same_reference_name() {
    let mut f = Fixture::set_up();
    let _expr1 = f.create_enum_type("Foo", f.base.number_type);
    let first_foo = _expr1;
    let _expr2 = f.create_enum_type("Foo", f.base.number_type);
    let second_foo = _expr2;
    TypeSubject::assert_type(first_foo).is_not_equal_to(&mut f.base.reg, &f.base.ast, second_foo);
    let _expr3 = first_foo.get_elements_type(&f.base.reg);
    let _expr4 = second_foo.get_elements_type(&f.base.reg);
    TypeSubject::assert_type(_expr3).is_not_equal_to(&mut f.base.reg, &f.base.ast, _expr4);
}

// port: EnumElementTypeTest#testEnumElementGetGreatestSubtypePreservesObjectSubtype
#[test]
fn test_enum_element_get_greatest_subtype_preserves_object_subtype() {
    let mut f = Fixture::set_up();
    let base_inst;
    let sub_inst;
    let enum_elem;
    {
        let mut closer = f.base.reg.get_resolver().open_for_definition();
        base_inst = FunctionTypeBuilder::new()
            .for_constructor()
            .with_name("BaseElem")
            .build(&mut f.base.reg, &f.base.ast)
            .get_instance_type(&f.base.reg)
            .unwrap();
        sub_inst = FunctionTypeBuilder::new()
            .for_constructor()
            .with_name("SubElem")
            .with_prototype_based_on(base_inst)
            .build(&mut f.base.reg, &f.base.ast)
            .get_instance_type(&f.base.reg)
            .unwrap();
        let union_prim = f
            .base
            .reg
            .create_union_type(&f.base.ast, &[base_inst, f.base.string_type]);
        enum_elem = f
            .create_enum_type("TouchEnum", union_prim)
            .get_elements_type(&f.base.reg);
        closer.close(&mut f.base.reg, &f.base.ast);
    }

    let meet_lr = enum_elem.get_greatest_subtype(&mut f.base.reg, &f.base.ast, sub_inst);
    let meet_rl = sub_inst.get_greatest_subtype(&mut f.base.reg, &f.base.ast, enum_elem);
    let meet_lr_primitive = meet_lr
        .to_maybe_enum_element_type(&f.base.reg)
        .unwrap()
        .get_primitive_type(&f.base.reg);
    TypeSubject::assert_type(meet_lr_primitive).is_equal_to(&mut f.base.reg, &f.base.ast, sub_inst);
    let meet_rl_primitive = meet_rl
        .to_maybe_enum_element_type(&f.base.reg)
        .unwrap()
        .get_primitive_type(&f.base.reg);
    TypeSubject::assert_type(meet_rl_primitive).is_equal_to(&mut f.base.reg, &f.base.ast, sub_inst);

    let meet_base = enum_elem.get_greatest_subtype(&mut f.base.reg, &f.base.ast, base_inst);
    let meet_base_primitive = meet_base
        .to_maybe_enum_element_type(&f.base.reg)
        .unwrap()
        .get_primitive_type(&f.base.reg);
    TypeSubject::assert_type(meet_base_primitive).is_equal_to(
        &mut f.base.reg,
        &f.base.ast,
        base_inst,
    );

    let meet_disjoint =
        enum_elem.get_greatest_subtype(&mut f.base.reg, &f.base.ast, f.base.number_type);
    assert!(meet_disjoint.is_no_type(&f.base.reg));
}

// port: EnumElementTypeTest#testResolveAllResolvesEnumElementWrappingUnresolvedNamedTypeInUnions
#[test]
fn test_resolve_all_resolves_enum_element_wrapping_unresolved_named_type_in_unions() {
    let f = Fixture::set_up();
    let mut error_reporter = SharedTestErrorReporter(f.base.error_reporter.clone());
    let mut ast = Ast::new();
    let mut reg = JSTypeRegistry::new(
        &mut ast,
        Box::new(error_reporter.clone()),
        vec![JsString::from("Missing.T")],
    );
    let null_type = reg.get_native_type(JSTypeNative::NULL_TYPE);
    let void_type = reg.get_native_type(JSTypeNative::VOID_TYPE);
    let num_type = reg.get_native_type(JSTypeNative::NUMBER_TYPE);
    let str_type = reg.get_native_type(JSTypeNative::STRING_TYPE);
    let empty_scope: Arc<dyn StaticTypedScope> = Arc::new(MapBasedScope::empty_scope());

    let enum_q;
    let elem_q;
    let enum_b;
    let elem_b;
    let u_q_void;
    let u_q_null;
    let u_b_void;
    let u_b_num;
    let u_b_str;
    {
        let mut closer = reg.get_resolver().open_for_definition();
        let missing_named = reg.create_named_type(
            &ast,
            Some(empty_scope.clone()),
            "Missing.T",
            "logger.js",
            1,
            0,
        );
        let nullable_missing = reg.create_union_type(&ast, &[missing_named, null_type]);

        enum_q = EnumTypeBuilder::new()
            .set_name("MissQ")
            .set_element_type(nullable_missing)
            .build(&mut reg, &ast);
        elem_q = enum_q.get_elements_type(&reg);

        enum_b = EnumTypeBuilder::new()
            .set_name("MissB")
            .set_element_type(missing_named)
            .build(&mut reg, &ast);
        elem_b = enum_b.get_elements_type(&reg);

        u_q_void = reg.create_union_type(&ast, &[elem_q, void_type]);
        u_q_null = reg.create_union_type(&ast, &[elem_q, null_type]);
        u_b_void = reg.create_union_type(&ast, &[elem_b, void_type]);
        u_b_num = reg.create_union_type(&ast, &[elem_b, num_type]);
        u_b_str = reg.create_union_type(&ast, &[elem_b, str_type]);
        closer.close(&mut reg, &ast);
    }

    assert!(elem_q.is_resolved(&reg));
    assert!(elem_b.is_resolved(&reg));
    assert!(enum_q.is_resolved(&reg));
    assert!(enum_b.is_resolved(&reg));

    // Every union must preserve its EnumElementType alternate rather than collapsing to
    // undefined/null/number/string.
    let assert_union_pair = |reg: &mut JSTypeRegistry,
                             ast: &Ast,
                             reporter: &mut SharedTestErrorReporter,
                             union: TypeId,
                             a: TypeId,
                             b: TypeId| {
        let resolved = union.resolve_with_reporter(reg, ast, reporter);
        let alts = resolved
            .to_maybe_union_type(reg)
            .unwrap()
            .get_alternates(reg, ast);
        assert_eq!(alts.len(), 2);
        assert!(
            (alts[0].equals(reg, ast, a) && alts[1].equals(reg, ast, b))
                || (alts[0].equals(reg, ast, b) && alts[1].equals(reg, ast, a))
        );
    };
    assert_union_pair(
        &mut reg,
        &ast,
        &mut error_reporter,
        u_q_void,
        elem_q,
        void_type,
    );
    assert_union_pair(
        &mut reg,
        &ast,
        &mut error_reporter,
        u_q_null,
        elem_q,
        null_type,
    );
    assert_union_pair(
        &mut reg,
        &ast,
        &mut error_reporter,
        u_b_void,
        elem_b,
        void_type,
    );
    assert_union_pair(
        &mut reg,
        &ast,
        &mut error_reporter,
        u_b_num,
        elem_b,
        num_type,
    );
    assert_union_pair(
        &mut reg,
        &ast,
        &mut error_reporter,
        u_b_str,
        elem_b,
        str_type,
    );

    // Constructing an EnumType under a closed resolver with a UnionType element resolves cleanly.
    let closed_union = reg.create_union_type(&ast, &[num_type, str_type, null_type]);
    let closed_enum = EnumTypeBuilder::new()
        .set_name("ClosedUnionEnum")
        .set_element_type(closed_union)
        .build(&mut reg, &ast);
    let closed_elem = closed_enum.get_elements_type(&reg);
    assert!(closed_elem.is_resolved(&reg));
    assert_eq!(
        closed_elem
            .get_primitive_type(&reg)
            .to_string(&mut reg, &ast),
        "(null|number|string)"
    );
}

// port: EnumElementTypeTest#testEnumElementImplicitPrototypeAndSubtyping
#[test]
fn test_enum_element_implicit_prototype_and_subtyping() {
    let mut f = Fixture::set_up();
    let en = f
        .create_enum_type("EN", f.base.number_type)
        .get_elements_type(&f.base.reg);
    let eo = f
        .create_enum_type("EO", f.base.object_type)
        .get_elements_type(&f.base.reg);

    // EnumElementType is not a ProxyObjectType and has null implicit prototype, so Object is not
    // on the implicit prototype chain of either EN<number> or EO<Object>, and EO<Object> is not
    // on the implicit prototype chain of Object.
    assert!(
        en.get_implicit_prototype(&mut f.base.reg, &f.base.ast)
            .is_none()
    );
    assert!(
        eo.get_implicit_prototype(&mut f.base.reg, &f.base.ast)
            .is_none()
    );
    assert!(
        !f.base
            .object_type
            .is_implicit_prototype_of(&mut f.base.reg, &f.base.ast, en)
    );
    assert!(
        !f.base
            .object_type
            .is_implicit_prototype_of(&mut f.base.reg, &f.base.ast, eo)
    );
    assert!(!eo.is_implicit_prototype_of(&mut f.base.reg, &f.base.ast, f.base.object_type));

    TypeSubject::assert_type(en).is_not_subtype_of(
        &mut f.base.reg,
        &f.base.ast,
        f.base.object_type,
    );
    // EO<Object> <: Object still holds via primitiveType <: Object, while non-structural Object
    // is not a subtype of EO<Object>.
    TypeSubject::assert_type(eo).is_subtype_of(&mut f.base.reg, &f.base.ast, f.base.object_type);
    TypeSubject::assert_type(f.base.object_type).is_not_subtype_of(
        &mut f.base.reg,
        &f.base.ast,
        eo,
    );
}
