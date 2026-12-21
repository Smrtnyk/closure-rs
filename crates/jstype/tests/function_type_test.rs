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
//   test/com/google/javascript/rhino/jstype/FunctionTypeTest.java.

use closure_jstype::{
    TypeId,
    function_param_builder::FunctionParamBuilder,
    function_type::{FunctionType, FunctionTypeBuilder},
    js_type::JSType,
    js_type_class::JSTypeClass,
    js_type_native::JSTypeNative,
    js_type_registry::JSTypeRegistry,
    named_type::{NamedType, NamedTypeBuilder, ResolutionKind},
    object_type::ObjectType,
    property::Property,
    prototype_object_type::PrototypeObjectType,
    proxy_object_type::{self, ProxyObjectType},
    record_type_builder::RecordTypeBuilder,
    static_typed_scope::StaticTypedScope,
    template_type_replacer::TemplateTypeReplacer,
    testing::{
        asserts::Asserts,
        base_js_type_test_case::{BaseJSTypeTestCase, SharedTestErrorReporter},
        map_based_scope::MapBasedScope,
        type_subject::TypeSubject,
    },
    union_type::{UnionType, UnionTypeBuilder},
};
use closure_rhino::{ir::IR, js_string::JsString, node::Ast, token::Token};
use std::sync::Arc;

// port: FunctionTypeTest#assertLeastSupertype
fn assert_least_supertype(f: &mut BaseJSTypeTestCase, s: &str, t1: TypeId, t2: TypeId) {
    let left = t1.get_least_supertype(&mut f.reg, &f.ast, t2);
    assert_eq!(left.to_string(&mut f.reg, &f.ast), s);
    let right = t2.get_least_supertype(&mut f.reg, &f.ast, t1);
    assert_eq!(right.to_string(&mut f.reg, &f.ast), s);
}
// port: FunctionTypeTest#assertGreatestSubtype
fn assert_greatest_subtype(f: &mut BaseJSTypeTestCase, s: &str, t1: TypeId, t2: TypeId) {
    let left = t1.get_greatest_subtype(&mut f.reg, &f.ast, t2);
    assert_eq!(left.to_string(&mut f.reg, &f.ast), s);
    let right = t2.get_greatest_subtype(&mut f.reg, &f.ast, t1);
    assert_eq!(right.to_string(&mut f.reg, &f.ast), s);
}
// port: FunctionTypeTest#createInterfaceType
fn create_interface_type(
    f: &mut BaseJSTypeTestCase,
    name: &str,
    template_keys: Vec<TypeId>,
    struct_: bool,
) -> TypeId {
    let fn_ = FunctionTypeBuilder::new()
        .for_interface()
        .with_name(name)
        .with_no_parameters()
        .with_template_keys(&mut f.reg, &f.ast, template_keys)
        .build(&mut f.reg, &f.ast);
    if struct_ {
        fn_.set_struct(&mut f.reg);
    }
    fn_
}

// port: FunctionTypeTest#testDefaultReturnType
#[test]
fn test_default_return_type() {
    let mut f = BaseJSTypeTestCase::new();
    let fn_ = FunctionTypeBuilder::new().build(&mut f.reg, &f.ast);
    assert!(
        fn_.get_return_type(&f.reg)
            .equals(&mut f.reg, &f.ast, f.unknown_type)
    );
}
// port: FunctionTypeTest#testSupAndInfOfReturnTypes
#[test]
fn test_sup_and_inf_of_return_types() {
    let mut f = BaseJSTypeTestCase::new();
    let ret_string = FunctionTypeBuilder::new()
        .with_parameters(f.reg.create_parameters(&[]))
        .with_inferred_return_type(f.string_type)
        .build(&mut f.reg, &f.ast);
    let ret_number = FunctionTypeBuilder::new()
        .with_parameters(f.reg.create_parameters(&[]))
        .with_return_type(f.number_type)
        .build(&mut f.reg, &f.ast);
    assert_least_supertype(
        &mut f,
        "function(): (number|string)",
        ret_string,
        ret_number,
    );
    assert_greatest_subtype(&mut f, "function(): None", ret_string, ret_number);
    assert!(ret_string.is_return_type_inferred(&f.reg));
    assert!(!ret_number.is_return_type_inferred(&f.reg));
    assert!(
        ret_string
            .get_least_supertype(&mut f.reg, &f.ast, ret_number)
            .is_return_type_inferred(&f.reg)
    );
    assert!(
        ret_string
            .get_greatest_subtype(&mut f.reg, &f.ast, ret_string)
            .is_return_type_inferred(&f.reg)
    );
}
// port: FunctionTypeTest#testSupAndInfOfReturnTypesWithDifferentParams
#[test]
fn test_sup_and_inf_of_return_types_with_different_params() {
    let mut f = BaseJSTypeTestCase::new();
    let ret_string = FunctionTypeBuilder::new()
        .with_parameters(f.reg.create_parameters(&[f.number_type]))
        .with_inferred_return_type(f.string_type)
        .build(&mut f.reg, &f.ast);
    let ret_number = FunctionTypeBuilder::new()
        .with_parameters(f.reg.create_parameters(&[]))
        .with_return_type(f.number_type)
        .build(&mut f.reg, &f.ast);
    assert_least_supertype(&mut f, "Function", ret_string, ret_number);
    assert_greatest_subtype(&mut f, "function(...*): None", ret_string, ret_number);
}
// port: FunctionTypeTest#testSupAndInfWithDifferentParams
#[test]
fn test_sup_and_inf_with_different_params() {
    let mut f = BaseJSTypeTestCase::new();
    let ret_string = FunctionTypeBuilder::new()
        .with_parameters(f.reg.create_parameters(&[f.number_type]))
        .with_return_type(f.string_type)
        .build(&mut f.reg, &f.ast);
    let ret_number = FunctionTypeBuilder::new()
        .with_parameters(f.reg.create_parameters(&[f.string_type]))
        .with_return_type(f.number_type)
        .build(&mut f.reg, &f.ast);
    assert_least_supertype(&mut f, "Function", ret_string, ret_number);
    assert_greatest_subtype(&mut f, "function(...*): None", ret_string, ret_number);
}
// port: FunctionTypeTest#testSupAndInfWithDifferentThisTypes
#[test]
fn test_sup_and_inf_with_different_this_types() {
    let mut f = BaseJSTypeTestCase::new();
    let ret_string = FunctionTypeBuilder::new()
        .with_parameters(f.reg.create_parameters(&[]))
        .with_type_of_this(f.object_type)
        .with_return_type(f.string_type)
        .build(&mut f.reg, &f.ast);
    let ret_number = FunctionTypeBuilder::new()
        .with_parameters(f.reg.create_parameters(&[]))
        .with_type_of_this(f.date_type)
        .with_return_type(f.number_type)
        .build(&mut f.reg, &f.ast);
    assert_least_supertype(
        &mut f,
        "function(this:Object): (number|string)",
        ret_string,
        ret_number,
    );
    assert_greatest_subtype(&mut f, "function(this:Date): None", ret_string, ret_number);
}
// port: FunctionTypeTest#testSupAndInfWithDifferentThisTypes2
#[test]
fn test_sup_and_inf_with_different_this_types2() {
    let mut f = BaseJSTypeTestCase::new();
    let ret_string = FunctionTypeBuilder::new()
        .with_parameters(f.reg.create_parameters(&[]))
        .with_type_of_this(f.array_type)
        .with_return_type(f.string_type)
        .build(&mut f.reg, &f.ast);
    let ret_number = FunctionTypeBuilder::new()
        .with_parameters(f.reg.create_parameters(&[]))
        .with_type_of_this(f.date_type)
        .with_return_type(f.number_type)
        .build(&mut f.reg, &f.ast);
    assert_least_supertype(
        &mut f,
        "function(this:(Array|Date)): (number|string)",
        ret_string,
        ret_number,
    );
    assert_greatest_subtype(
        &mut f,
        "function(this:NoObject): None",
        ret_string,
        ret_number,
    );
}
// port: FunctionTypeTest#testSupAndInfOfReturnTypesWithNumOfParams
#[test]
fn test_sup_and_inf_of_return_types_with_num_of_params() {
    let mut f = BaseJSTypeTestCase::new();
    let two_numbers = FunctionTypeBuilder::new()
        .with_parameters(f.reg.create_parameters(&[f.number_type, f.number_type]))
        .with_return_type(f.boolean_type)
        .build(&mut f.reg, &f.ast);
    let one_number = FunctionTypeBuilder::new()
        .with_parameters(f.reg.create_parameters(&[f.number_type]))
        .with_return_type(f.boolean_type)
        .build(&mut f.reg, &f.ast);
    assert_least_supertype(
        &mut f,
        "function(number, number): boolean",
        two_numbers,
        one_number,
    );
    assert_greatest_subtype(&mut f, "function(number): boolean", two_numbers, one_number);
}
// port: FunctionTypeTest#testSubtypeWithInterfaceThisType
#[test]
fn test_subtype_with_interface_this_type() {
    let mut f = BaseJSTypeTestCase::new();
    let iface = create_interface_type(&mut f, "I", vec![], false);
    let iface_return_boolean = FunctionTypeBuilder::new()
        .with_parameters(f.reg.create_parameters(&[]))
        .with_type_of_this(iface.get_instance_type(&f.reg))
        .with_return_type(f.boolean_type)
        .build(&mut f.reg, &f.ast);
    let obj_return_boolean = FunctionTypeBuilder::new()
        .with_parameters(f.reg.create_parameters(&[]))
        .with_type_of_this(f.object_type)
        .with_return_type(f.boolean_type)
        .build(&mut f.reg, &f.ast);
    assert!(obj_return_boolean.is_subtype(&mut f.reg, &f.ast, iface_return_boolean));
}
// port: FunctionTypeTest#testOrdinaryFunctionPrototype
#[test]
fn test_ordinary_function_prototype() {
    let mut f = BaseJSTypeTestCase::new();
    let one_number = FunctionTypeBuilder::new()
        .with_parameters(f.reg.create_parameters(&[f.number_type]))
        .with_return_type(f.boolean_type)
        .build(&mut f.reg, &f.ast);
    assert!(one_number.get_own_property_names(&f.reg).is_empty());
}
// port: FunctionTypeTest#testCtorWithPrototypeSet
#[test]
fn test_ctor_with_prototype_set() {
    let mut f = BaseJSTypeTestCase::new();
    let mut closer = f.reg.get_resolver().open_for_definition();
    let ctor =
        f.reg
            .create_constructor_type(&f.ast, Some("Foo".into()), None, None, None, None, false);
    assert!(
        !ctor
            .get_instance_type(&f.reg)
            .unwrap()
            .is_unknown_type(&mut f.reg, &f.ast)
    );
    let node = f.ast.new_node(Token::OBJECTLIT);
    ctor.define_declared_property(&mut f.reg, &f.ast, "prototype", f.unknown_type, Some(node));
    assert!(
        ctor.get_instance_type(&f.reg)
            .unwrap()
            .is_unknown_type(&mut f.reg, &f.ast)
    );
    assert_eq!(
        ctor.get_own_property_names(&f.reg)
            .into_iter()
            .collect::<Vec<_>>(),
        vec![JsString::from("prototype")]
    );
    assert!(ctor.is_property_type_inferred(&mut f.reg, &f.ast, "prototype"));
    assert!(
        ctor.get_property_type(&mut f.reg, &f.ast, "prototype")
            .is_unknown_type(&mut f.reg, &f.ast)
    );
    assert_eq!(
        ctor.get_property_node(&mut f.reg, &f.ast, "prototype"),
        Some(node)
    );
    closer.close(&mut f.reg, &f.ast);
}
// port: FunctionTypeTest#testCtorWithInstanceInheritance
#[test]
fn test_ctor_with_instance_inheritance() {
    let mut f = BaseJSTypeTestCase::new();
    let mut closer = f.reg.get_resolver().open_for_definition();
    let foo_ctor = FunctionTypeBuilder::new()
        .for_constructor()
        .with_name("Foo")
        .build(&mut f.reg, &f.ast);
    let bar_ctor = FunctionTypeBuilder::new()
        .for_constructor()
        .with_name("Bar")
        .build(&mut f.reg, &f.ast);
    let foo_instance = foo_ctor.get_instance_type(&f.reg).unwrap();
    bar_ctor.set_prototype_based_on(&mut f.reg, &f.ast, foo_instance);
    foo_ctor
        .get_prototype(&mut f.reg, &f.ast)
        .define_declared_property(&mut f.reg, &f.ast, "bar", f.string_type, None);
    let proto = bar_ctor
        .get_prototype(&mut f.reg, &f.ast)
        .get_implicit_prototype(&mut f.reg, &f.ast)
        .unwrap();
    assert!(proto.equals(&mut f.reg, &f.ast, foo_instance));
    let type_ = foo_ctor
        .get_instance_type(&f.reg)
        .unwrap()
        .get_slot(&mut f.reg, &f.ast, "bar")
        .unwrap()
        .get_type(&f.reg);
    assert!(type_.equals(&mut f.reg, &f.ast, f.string_type));
    closer.close(&mut f.reg, &f.ast);
}
// port: FunctionTypeTest#testCtorWithClassSideInheritance
#[test]
fn test_ctor_with_class_side_inheritance() {
    let mut f = BaseJSTypeTestCase::new();
    let mut closer = f.reg.get_resolver().open_for_definition();
    let foo_ctor = FunctionTypeBuilder::new()
        .for_constructor()
        .with_name("Foo")
        .build(&mut f.reg, &f.ast);
    let source = f.ast.new_node(Token::CLASS);
    let bar_ctor = FunctionTypeBuilder::new()
        .with_source_node(Some(source))
        .for_constructor()
        .with_name("Bar")
        .build(&mut f.reg, &f.ast);
    let foo_instance = foo_ctor.get_instance_type(&f.reg).unwrap();
    bar_ctor.set_prototype_based_on(&mut f.reg, &f.ast, foo_instance);
    foo_ctor.define_declared_property(&mut f.reg, &f.ast, "foo", f.number_type, None);
    let proto = bar_ctor.get_implicit_prototype(&mut f.reg, &f.ast).unwrap();
    assert!(proto.equals(&mut f.reg, &f.ast, foo_ctor));
    let type_ = bar_ctor
        .get_slot(&mut f.reg, &f.ast, "foo")
        .unwrap()
        .get_type(&f.reg);
    assert!(type_.equals(&mut f.reg, &f.ast, f.number_type));
    closer.close(&mut f.reg, &f.ast);
}
// port: FunctionTypeTest#testEqualityOfProxyForCtor
#[test]
fn test_equality_of_proxy_for_ctor() {
    let mut f = BaseJSTypeTestCase::new();
    let mut closer = f.reg.get_resolver().open_for_definition();
    let empty_scope = Arc::new(MapBasedScope::new(vec![]));
    let key = f.reg.create_template_type(&f.ast, "KEY");
    let foo_ctor = FunctionTypeBuilder::new()
        .for_constructor()
        .with_name("Foo")
        .with_template_keys(&mut f.reg, &f.ast, vec![key])
        .build(&mut f.reg, &f.ast);
    let bar_type = f
        .reg
        .create_named_type(&f.ast, Some(empty_scope.clone()), "Bar", "", -1, -1);
    f.reg
        .declare_type(&f.ast, Some(empty_scope.as_ref()), "Bar", foo_ctor);
    closer.close(&mut f.reg, &f.ast);
    assert!(foo_ctor.equals(&mut f.reg, &f.ast, bar_type));
    assert!(foo_ctor.is_subtype_of(&mut f.reg, &f.ast, bar_type));
    assert!(bar_type.is_function_type(&f.reg));
}
// port: FunctionTypeTest#testCtorsSpecializedOnTemplateTypes
#[test]
fn test_ctors_specialized_on_template_types() {
    let mut f = BaseJSTypeTestCase::new();
    let mut closer = f.reg.get_resolver().open_for_definition();
    let key = f.reg.create_template_type(&f.ast, "KEY");
    let foo_ctor = FunctionTypeBuilder::new()
        .for_constructor()
        .with_name("Foo")
        .with_template_keys(&mut f.reg, &f.ast, vec![key])
        .with_return_type(key)
        .build(&mut f.reg, &f.ast);
    let mut string_replacer = TemplateTypeReplacer::for_inference(
        &mut f.reg,
        &f.ast,
        &closure_rhino::fast_hash::IndexMap::<_, _>::from_iter([(key, Some(f.string_type))]),
    );
    let mut number_replacer = TemplateTypeReplacer::for_inference(
        &mut f.reg,
        &f.ast,
        &closure_rhino::fast_hash::IndexMap::<_, _>::from_iter([(key, Some(f.number_type))]),
    );
    let foo_of_string = foo_ctor
        .visit(&mut f.reg, &f.ast, &mut string_replacer)
        .to_maybe_function_type(&f.reg)
        .unwrap();
    let foo_of_number = foo_ctor
        .visit(&mut f.reg, &f.ast, &mut number_replacer)
        .to_maybe_function_type(&f.reg)
        .unwrap();
    closure_jstype::testing::asserts::assert_equality_groups(
        &mut f.reg,
        &f.ast,
        &[vec![foo_ctor], vec![foo_of_string], vec![foo_of_number]],
    );
    closer.close(&mut f.reg, &f.ast);
}
// port: FunctionTypeTest#testEmptyFunctionTypes
#[test]
fn test_empty_function_types() {
    let f = BaseJSTypeTestCase::new();
    assert!(f.least_function_type.is_empty_type(&f.reg));
    assert!(!f.greatest_function_type.is_empty_type(&f.reg));
}

// port: FunctionTypeTest#testInterfacePrototypeChain1
#[test]
fn test_interface_prototype_chain1() {
    let mut f = BaseJSTypeTestCase::new();
    let iface = create_interface_type(&mut f, "I", vec![], false);
    let prototype = iface.get_prototype(&mut f.reg, &f.ast);
    let implicit = iface
        .get_instance_type(&f.reg)
        .unwrap()
        .get_implicit_prototype(&mut f.reg, &f.ast)
        .unwrap();
    assert!(prototype.equals(&mut f.reg, &f.ast, implicit));
    let implicit = prototype
        .get_implicit_prototype(&mut f.reg, &f.ast)
        .unwrap();
    assert!(f.object_type.equals(&mut f.reg, &f.ast, implicit));
}
// port: FunctionTypeTest#testInterfacePrototypeChain2
#[test]
fn test_interface_prototype_chain2() {
    let mut f = BaseJSTypeTestCase::new();
    let iface = create_interface_type(&mut f, "I", vec![], false);
    iface
        .get_prototype(&mut f.reg, &f.ast)
        .define_declared_property(&mut f.reg, &f.ast, "numberProp", f.number_type, None);
    let sub_iface = create_interface_type(&mut f, "SubI", vec![], false);
    let iface_instance = iface.get_instance_type(&f.reg).unwrap();
    sub_iface.set_extended_interfaces(&mut f.reg, &f.ast, vec![iface_instance]);
    let prototype = sub_iface.get_prototype(&mut f.reg, &f.ast);
    let implicit = sub_iface
        .get_instance_type(&f.reg)
        .unwrap()
        .get_implicit_prototype(&mut f.reg, &f.ast)
        .unwrap();
    assert!(prototype.equals(&mut f.reg, &f.ast, implicit));
    let implicit = prototype
        .get_implicit_prototype(&mut f.reg, &f.ast)
        .unwrap();
    assert!(f.object_type.equals(&mut f.reg, &f.ast, implicit));
    let instance = sub_iface.get_instance_type(&f.reg).unwrap();
    assert!(instance.has_property(&mut f.reg, &f.ast, "numberProp"));
    assert!(instance.is_property_type_declared(&mut f.reg, &f.ast, "numberProp"));
    assert!(!instance.is_property_type_inferred(&mut f.reg, &f.ast, "numberProp"));
}
// port: FunctionTypeTest#testInterfacePrototypeChain3
#[test]
fn test_interface_prototype_chain3() {
    let mut f = BaseJSTypeTestCase::new();
    let template_t = f.reg.create_template_type(&f.ast, "T");
    let iface = create_interface_type(&mut f, "I", vec![template_t], false);
    iface
        .get_prototype(&mut f.reg, &f.ast)
        .define_declared_property(&mut f.reg, &f.ast, "genericProp", template_t, None);
    let sub_iface = create_interface_type(&mut f, "SubI", vec![], false);
    let iface_instance = iface.get_instance_type(&f.reg).unwrap();
    sub_iface.set_extended_interfaces(&mut f.reg, &f.ast, vec![iface_instance]);
    let prototype = sub_iface.get_prototype(&mut f.reg, &f.ast);
    let implicit = sub_iface
        .get_instance_type(&f.reg)
        .unwrap()
        .get_implicit_prototype(&mut f.reg, &f.ast)
        .unwrap();
    assert!(prototype.equals(&mut f.reg, &f.ast, implicit));
    let implicit = prototype
        .get_implicit_prototype(&mut f.reg, &f.ast)
        .unwrap();
    assert!(f.object_type.equals(&mut f.reg, &f.ast, implicit));
    let instance = sub_iface.get_instance_type(&f.reg).unwrap();
    assert!(instance.has_property(&mut f.reg, &f.ast, "genericProp"));
    assert!(instance.is_property_type_declared(&mut f.reg, &f.ast, "genericProp"));
    assert!(!instance.is_property_type_inferred(&mut f.reg, &f.ast, "genericProp"));
    let type_ = instance.get_property_type(&mut f.reg, &f.ast, "genericProp");
    assert!(type_.equals(&mut f.reg, &f.ast, template_t));
}

// port: FunctionTypeTest#testequals
#[test]
fn testequals() {
    let mut f = BaseJSTypeTestCase::new();
    let type_ = FunctionTypeBuilder::new().build(&mut f.reg, &f.ast);
    assert!(!type_.equals(&mut f.reg, &f.ast, None));
    assert!(type_.equals(&mut f.reg, &f.ast, type_));
}
// port: FunctionTypeTest#testequalsParams
#[test]
fn testequals_params() {
    let mut f = BaseJSTypeTestCase::new();
    let one_num = FunctionTypeBuilder::new()
        .with_parameters(f.reg.create_parameters(&[f.number_type]))
        .build(&mut f.reg, &f.ast);
    let optional_params = f.reg.create_optional_parameters(&f.ast, &[f.number_type]);
    let opt_num = FunctionTypeBuilder::new()
        .with_parameters(optional_params)
        .build(&mut f.reg, &f.ast);
    let var_num = FunctionTypeBuilder::new()
        .with_parameters(f.reg.create_parameters_with_var_args(&[f.number_type]))
        .build(&mut f.reg, &f.ast);
    Asserts::assert_equivalence_operations(&mut f.reg, &f.ast, one_num, one_num);
    Asserts::assert_equivalence_operations(&mut f.reg, &f.ast, opt_num, opt_num);
    Asserts::assert_equivalence_operations(&mut f.reg, &f.ast, var_num, var_num);
    assert!(!one_num.equals(&mut f.reg, &f.ast, opt_num));
    assert!(!one_num.equals(&mut f.reg, &f.ast, var_num));
    assert!(!opt_num.equals(&mut f.reg, &f.ast, var_num));
}
// port: FunctionTypeTest#testIsEquivalentOptAndVarArgs
#[test]
fn test_is_equivalent_opt_and_var_args() {
    let mut f = BaseJSTypeTestCase::new();
    let var_num = FunctionTypeBuilder::new()
        .with_parameters(f.reg.create_parameters_with_var_args(&[f.number_type]))
        .build(&mut f.reg, &f.ast);
    let mut builder = FunctionParamBuilder::new();
    builder.add_optional_params(&mut f.reg, &f.ast, &[f.number_type]);
    builder.add_var_args(f.number_type);
    let opt_and_var_num = FunctionTypeBuilder::new()
        .with_parameters(builder.build())
        .build(&mut f.reg, &f.ast);
    assert!(!var_num.equals(&mut f.reg, &f.ast, opt_and_var_num));
    assert!(!opt_and_var_num.equals(&mut f.reg, &f.ast, var_num));
}
// port: FunctionTypeTest#testRecursiveFunction
#[test]
fn test_recursive_function() {
    let mut f = BaseJSTypeTestCase::new();
    let loop_ = proxy_object_type::create(&mut f.reg, &f.ast, f.number_type, None);
    let fn_ = FunctionTypeBuilder::new()
        .with_parameters(f.reg.create_parameters(&[loop_]))
        .with_return_type(loop_)
        .build(&mut f.reg, &f.ast);
    loop_.set_referenced_type(&mut f.reg, fn_);
    assert_eq!(
        fn_.to_string(&mut f.reg, &f.ast),
        "function(Function): Function"
    );
    Asserts::assert_equivalence_operations(&mut f.reg, &f.ast, fn_, loop_);
}
// port: FunctionTypeTest#testBindSignature
#[test]
fn test_bind_signature() {
    let mut f = BaseJSTypeTestCase::new();
    let fn_ = FunctionTypeBuilder::new()
        .with_type_of_this(f.date_type)
        .with_parameters(f.reg.create_parameters(&[f.string_type, f.number_type]))
        .with_return_type(f.boolean_type)
        .build(&mut f.reg, &f.ast);
    let bind = fn_.get_property_type(&mut f.reg, &f.ast, "bind");
    assert_eq!(
        bind.to_string(&mut f.reg, &f.ast),
        "function((Date|null|undefined), string=, number=): function(...?): boolean"
    );
}
// port: FunctionTypeTest#testCallSignature1
#[test]
fn test_call_signature1() {
    let mut f = BaseJSTypeTestCase::new();
    let fn_ = FunctionTypeBuilder::new()
        .with_type_of_this(f.date_type)
        .with_parameters(f.reg.create_parameters(&[f.string_type, f.number_type]))
        .with_return_type(f.boolean_type)
        .build(&mut f.reg, &f.ast);
    let call = fn_.get_property_type(&mut f.reg, &f.ast, "call");
    assert_eq!(
        call.to_string(&mut f.reg, &f.ast),
        "function((Date|null|undefined), string, number): boolean"
    );
}
// port: FunctionTypeTest#testCallSignature2
#[test]
fn test_call_signature2() {
    let mut f = BaseJSTypeTestCase::new();
    let fn_ = FunctionTypeBuilder::new()
        .with_type_of_this(f.date_type)
        .with_parameters(f.reg.create_parameters(&[]))
        .with_return_type(f.boolean_type)
        .build(&mut f.reg, &f.ast);
    let call = fn_.get_property_type(&mut f.reg, &f.ast, "call");
    assert_eq!(
        call.to_string(&mut f.reg, &f.ast),
        "function((Date|null)=): boolean"
    );
}
// port: FunctionTypeTest#testTemplatedFunctionDerivedFunctions
#[test]
fn test_templated_function_derived_functions() {
    let mut f = BaseJSTypeTestCase::new();
    let template = f.reg.create_template_type(&f.ast, "T");
    let fn_ = FunctionTypeBuilder::new()
        .with_type_of_this(template)
        .with_template_keys(&mut f.reg, &f.ast, vec![template])
        .with_return_type(f.boolean_type)
        .build(&mut f.reg, &f.ast);
    let call = fn_.get_property_type(&mut f.reg, &f.ast, "call");
    assert_eq!(template_keys_string(&mut f, call), "[T]");
    let apply = fn_.get_property_type(&mut f.reg, &f.ast, "apply");
    assert_eq!(template_keys_string(&mut f, apply), "[T]");
    let bind = fn_.get_property_type(&mut f.reg, &f.ast, "bind");
    assert_eq!(template_keys_string(&mut f, bind), "[T]");
    let bind_return = fn_.get_bind_return_type(&mut f.reg, &f.ast, 0);
    assert_eq!(template_keys_string(&mut f, bind_return), "[T]");
}
fn template_keys_string(f: &mut BaseJSTypeTestCase, type_: TypeId) -> String {
    let strings: Vec<_> = type_
        .get_template_type_map(&f.reg)
        .get_template_keys()
        .iter()
        .map(|t| t.to_string(&mut f.reg, &f.ast))
        .collect();
    format!("[{}]", strings.join(", "))
}
// port: FunctionTypeTest#testPrint_ordinaryFunction_withTemplatedThis
#[test]
fn test_print_ordinary_function_with_templated_this() {
    let mut f = BaseJSTypeTestCase::new();
    let template = f.reg.create_template_type(&f.ast, "T");
    let fn_ = FunctionTypeBuilder::new()
        .with_type_of_this(template)
        .with_return_type(f.boolean_type)
        .build(&mut f.reg, &f.ast);
    assert_eq!(
        fn_.to_string(&mut f.reg, &f.ast),
        "function(this:T, ...?): boolean"
    );
}
// port: FunctionTypeTest#testPrint_constructorFunction_withoutSource
#[test]
fn test_print_constructor_function_without_source() {
    let mut f = BaseJSTypeTestCase::new();
    let mut closer = f.reg.get_resolver().open_for_definition();
    let fn_ = FunctionTypeBuilder::new()
        .for_constructor()
        .with_name("Foo")
        .build(&mut f.reg, &f.ast);
    assert_eq!(
        fn_.to_string(&mut f.reg, &f.ast),
        "function(new:Foo, ...?): ?"
    );
    closer.close(&mut f.reg, &f.ast);
}
// port: FunctionTypeTest#testPrint_interfaceFunction_withoutSource
#[test]
fn test_print_interface_function_without_source() {
    let mut f = BaseJSTypeTestCase::new();
    let fn_ = FunctionTypeBuilder::new()
        .for_interface()
        .with_name("Foo")
        .build(&mut f.reg, &f.ast);
    assert_eq!(fn_.to_string(&mut f.reg, &f.ast), "function(this:Foo): ?");
}
// port: FunctionTypeTest#testPrint_constructorFunction_withSource
#[test]
fn test_print_constructor_function_with_source() {
    let mut f = BaseJSTypeTestCase::new();
    let mut closer = f.reg.get_resolver().open_for_definition();
    let name = IR::name(&mut f.ast, "");
    let params = IR::param_list(&mut f.ast, &[]);
    let block = IR::block(&mut f.ast);
    let source = IR::function(&mut f.ast, name, params, block);
    let fn_ = FunctionTypeBuilder::new()
        .for_constructor()
        .with_name("Foo")
        .with_source_node(Some(source))
        .build(&mut f.reg, &f.ast);
    assert_eq!(fn_.to_string(&mut f.reg, &f.ast), "(typeof Foo)");
    closer.close(&mut f.reg, &f.ast);
}
// port: FunctionTypeTest#testPrint_interfaceFunction_withSource
#[test]
fn test_print_interface_function_with_source() {
    let mut f = BaseJSTypeTestCase::new();
    let mut closer = f.reg.get_resolver().open_for_definition();
    let name = IR::name(&mut f.ast, "");
    let params = IR::param_list(&mut f.ast, &[]);
    let block = IR::block(&mut f.ast);
    let source = IR::function(&mut f.ast, name, params, block);
    let fn_ = FunctionTypeBuilder::new()
        .for_interface()
        .with_name("Foo")
        .with_source_node(Some(source))
        .build(&mut f.reg, &f.ast);
    assert_eq!(fn_.to_string(&mut f.reg, &f.ast), "(typeof Foo)");
    closer.close(&mut f.reg, &f.ast);
}
// port: FunctionTypeTest#testSetImplementsOnInterface
#[test]
fn test_set_implements_on_interface() {
    let mut f = BaseJSTypeTestCase::new();
    let iface = create_interface_type(&mut f, "I", vec![], false);
    let sub_iface = create_interface_type(&mut f, "SubI", vec![], false);
    let instance = iface.get_instance_type(&f.reg).unwrap();
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || sub_iface.set_implemented_interfaces(&mut f.reg, &f.ast, vec![instance])
        ))
        .is_err()
    );
}

// port: FunctionTypeTest#testFindAndGetPropertyTypeLazilyDefinesCallApplyBind
#[test]
fn test_find_and_get_property_type_lazily_defines_call_apply_bind() {
    let f = BaseJSTypeTestCase::new();
    let mut ast = Ast::new();
    let mut reg = JSTypeRegistry::new(
        &mut ast,
        Box::new(SharedTestErrorReporter(f.error_reporter.clone())),
        Vec::new(),
    );
    let ctor;
    {
        let mut closer = reg.get_resolver().open_for_definition();
        ctor = FunctionTypeBuilder::new()
            .with_name("MyService")
            .for_constructor()
            .build(&mut reg, &ast);
        closer.close(&mut reg, &ast);
    }

    assert!(ctor.find_property_type(&mut reg, &ast, "apply").is_none());
    let own_names = ctor.get_own_property_names(&reg);
    for prop in ["apply", "call", "bind"] {
        assert!(!own_names.contains(&JsString::from(prop)));
    }

    let call_type = ctor.get_property_type(&mut reg, &ast, "call");
    assert!(call_type.is_function_type(&reg));
    assert!(
        ctor.get_own_property_names(&reg)
            .contains(&JsString::from("call"))
    );

    let fn_proto = reg.get_native_object_type(JSTypeNative::FUNCTION_PROTOTYPE);
    let fn_type = reg.get_native_type(JSTypeNative::FUNCTION_TYPE);
    for prop in ["apply", "call", "bind"] {
        fn_proto.define_declared_property(&mut reg, &ast, prop, fn_type, None);
    }

    for prop in ["apply", "bind"] {
        let prop_type = ctor.find_property_type(&mut reg, &ast, prop);
        assert!(prop_type.is_some());
        assert!(prop_type.unwrap().is_function_type(&reg));
        assert!(
            ctor.get_own_property_names(&reg)
                .contains(&JsString::from(prop))
        );
    }

    let ctor2;
    {
        let mut closer = reg.get_resolver().open_for_definition();
        ctor2 = FunctionTypeBuilder::new()
            .with_name("ElementCtor")
            .for_constructor()
            .build(&mut reg, &ast);
        closer.close(&mut reg, &ast);
    }
    assert!(!ctor2.has_own_property(&mut reg, &ast, "apply"));
    assert!(
        !ctor2
            .get_own_property_names(&reg)
            .contains(&JsString::from("apply"))
    );

    let rec = RecordTypeBuilder::new()
        .add_property("apply", fn_type, None)
        .build(&mut reg, &ast);
    TypeSubject::assert_type(ctor2).is_subtype_of(&mut reg, &ast, rec);
    assert!(ctor2.has_own_property(&mut reg, &ast, "apply"));
    let own_names2 = ctor2.get_own_property_names(&reg);
    assert!(own_names2.contains(&JsString::from("apply")));
    for prop in ["call", "bind"] {
        assert!(!own_names2.contains(&JsString::from(prop)));
    }
}

// port: FunctionTypeTest#testArrowResolvePreservesNamedTemplatizedParamForTemplateTypeReplacer
#[test]
fn test_arrow_resolve_preserves_named_templatized_param_for_template_type_replacer() {
    let f = BaseJSTypeTestCase::new();
    let mut ast = Ast::new();
    let mut reg = JSTypeRegistry::new(
        &mut ast,
        Box::new(SharedTestErrorReporter(f.error_reporter.clone())),
        Vec::new(),
    );
    let empty_scope: Arc<dyn StaticTypedScope> = Arc::new(MapBasedScope::empty_scope());

    let base_ctor;
    let tpl_t;
    let fwd_service_id;
    let sub_ctor;
    {
        let mut closer = reg.get_resolver().open_for_definition();
        base_ctor = FunctionTypeBuilder::new()
            .for_constructor()
            .with_name("BaseKey")
            .build(&mut reg, &ast);
        let base_inst = base_ctor.get_instance_type(&reg).unwrap();

        tpl_t = reg.create_template_type(&ast, "T");
        fwd_service_id = NamedTypeBuilder::new(&reg, "FwdServiceId")
            .set_scope(Some(empty_scope.clone()))
            .set_resolution_kind(ResolutionKind::TYPE_NAME)
            .set_error_reporting_location("patchers.js", 10, 0)
            .set_template_types(vec![tpl_t])
            .build(&mut reg, &ast);

        let parameters = reg.create_parameters(&[fwd_service_id]);
        sub_ctor = FunctionTypeBuilder::new()
            .for_constructor()
            .with_name("SyncKey")
            .with_parameters(parameters)
            .with_template_keys(&mut reg, &ast, vec![tpl_t])
            .build(&mut reg, &ast);
        PrototypeObjectType::set_implicit_prototype(sub_ctor, &mut reg, Some(base_ctor));
        sub_ctor.set_prototype_based_on(&mut reg, &ast, base_inst);

        let tpl_v = reg.create_template_type(&ast, "V");
        let svc_ctor = FunctionTypeBuilder::new()
            .for_constructor()
            .with_name("FwdServiceId")
            .with_template_keys(&mut reg, &ast, vec![tpl_v])
            .build(&mut reg, &ast);
        let svc_inst = svc_ctor.get_instance_type(&reg).unwrap();
        reg.declare_type(&ast, None, "FwdServiceId", svc_inst);
        closer.close(&mut reg, &ast);
    }

    let param_type = sub_ctor.get_parameters(&reg)[0].get_jstype();
    TypeSubject::assert_type(param_type).is_same_instance_as(fwd_service_id);
    assert!(param_type.is_named_type(&reg));
    assert!(NamedType::get_referenced_type(fwd_service_id, &reg).is_templatized_type(&reg));

    let string_type = reg.get_native_type(JSTypeNative::STRING_TYPE);
    let map = reg.get_empty_template_type_map().copy_with_extension(
        &mut reg,
        &ast,
        &[tpl_t],
        &[string_type],
    );
    let mut replacer = TemplateTypeReplacer::for_total_replacement(map);
    let replaced = sub_ctor.visit(&mut reg, &ast, &mut replacer);
    TypeSubject::assert_type(replaced).is_same_instance_as(sub_ctor);
    let replaced_implicit_prototype = replaced
        .to_maybe_function_type(&reg)
        .unwrap()
        .get_implicit_prototype(&mut reg, &ast);
    TypeSubject::assert_type(replaced_implicit_prototype).is_same_instance_as(base_ctor);
}

// port: FunctionTypeTest#testSetPrototypeBasedOnAnonymousObjectLiteralUsesObjectDirectly
#[test]
fn test_set_prototype_based_on_anonymous_object_literal_uses_object_directly() {
    let f = BaseJSTypeTestCase::new();
    let mut ast = Ast::new();
    let mut reg = JSTypeRegistry::new(
        &mut ast,
        Box::new(SharedTestErrorReporter(f.error_reporter.clone())),
        Vec::new(),
    );

    let anim_ctor;
    let anim2_ctor;
    let bar_ctor;
    let foo_ctor;
    {
        let mut closer = reg.get_resolver().open_for_definition();
        anim_ctor = reg.create_constructor_type(
            &ast,
            Some("scope.Animation".into()),
            None,
            None,
            None,
            None,
            false,
        );
        anim2_ctor = reg.create_constructor_type(
            &ast,
            Some("scope.Animation2".into()),
            None,
            None,
            None,
            None,
            false,
        );
        bar_ctor =
            reg.create_constructor_type(&ast, Some("Bar".into()), None, None, None, None, false);
        foo_ctor =
            reg.create_constructor_type(&ast, Some("Foo".into()), None, None, None, None, false);
        closer.close(&mut reg, &ast);
    }

    // Anonymous object literal with own properties.
    let obj_lit = reg.create_anonymous_object_type(&ast, None);
    assert_eq!(obj_lit.get_type_class(&reg), JSTypeClass::PROTOTYPE_OBJECT);
    assert!(obj_lit.is_anonymous(&reg));
    let fn_ty = reg.get_native_type(JSTypeNative::FUNCTION_TYPE);
    obj_lit.define_inferred_property(&mut reg, &ast, "_updatePromises", fn_ty, None);
    obj_lit.define_inferred_property(&mut reg, &ast, "_arrangeChildren", fn_ty, None);

    // Anonymous object literals have no reference name and are not function prototypes, so
    // setPrototypeBasedOn uses them directly instead of wrapping.
    anim_ctor.set_prototype_based_on(&mut reg, &ast, obj_lit);
    let proto = anim_ctor.get_prototype(&mut reg, &ast);
    TypeSubject::assert_type(proto).is_same_instance_as(obj_lit);

    // Subsequent getPropertyType("prototype") preserves the object literal and its own properties.
    let looked_up_proto = anim_ctor.get_property_type(&mut reg, &ast, "prototype");
    TypeSubject::assert_type(looked_up_proto).is_same_instance_as(obj_lit);

    // Adding a later property lands on the same prototype object alongside existing own properties.
    let proto_obj = looked_up_proto.to_maybe_object_type(&reg);
    assert!(proto_obj.is_some());
    let proto_obj = proto_obj.unwrap();
    proto_obj.define_inferred_property(&mut reg, &ast, "_register", fn_ty, None);
    let own_names = proto_obj.get_own_property_names(&reg);
    assert_eq!(own_names.len(), 3);
    assert!(own_names.contains(&JsString::from("_arrangeChildren")));
    assert!(own_names.contains(&JsString::from("_register")));
    assert!(own_names.contains(&JsString::from("_updatePromises")));

    // Also test via defineDeclaredProperty("prototype", objLit) (the F.prototype = {...} path).
    let obj_lit2 = reg.create_anonymous_object_type(&ast, None);
    obj_lit2.define_inferred_property(&mut reg, &ast, "foo", fn_ty, None);
    assert!(anim2_ctor.define_declared_property(&mut reg, &ast, "prototype", obj_lit2, None));
    let looked_up2 = anim2_ctor.get_property_type(&mut reg, &ast, "prototype");
    TypeSubject::assert_type(looked_up2).is_same_instance_as(obj_lit2);
    assert!(
        looked_up2
            .to_maybe_object_type(&reg)
            .unwrap()
            .get_own_property_names(&reg)
            .contains(&JsString::from("foo"))
    );

    // Contrast: a named instance type (Foo.prototype = new Bar()) must still be wrapped.
    let bar_inst = bar_ctor.get_instance_type(&reg).unwrap();
    foo_ctor.set_prototype_based_on(&mut reg, &ast, bar_inst);
    let foo_proto = foo_ctor.get_prototype(&mut reg, &ast);
    TypeSubject::assert_type(foo_proto).is_not_same_instance_as(bar_inst);
    TypeSubject::assert_type(foo_proto.get_implicit_prototype(&mut reg, &ast))
        .is_same_instance_as(bar_inst);
}

// port: FunctionTypeTest#testFunctionPrototypeDisplayNameAndChainedPrototypeAmbiguity
#[test]
fn test_function_prototype_display_name_and_chained_prototype_ambiguity() {
    let f = BaseJSTypeTestCase::new();
    let mut ast = Ast::new();
    let src_quadtree = {
        let name = IR::name(&mut ast, "quadtree");
        let params = IR::param_list(&mut ast, &[]);
        let body = IR::block(&mut ast);
        IR::function(&mut ast, name, params, body)
    };
    let src_transform = {
        let name = IR::name(&mut ast, "Transform");
        let params = IR::param_list(&mut ast, &[]);
        let body = IR::block(&mut ast);
        IR::function(&mut ast, name, params, body)
    };
    let src_transform1 = {
        let name = IR::name(&mut ast, "transform$1");
        let params = IR::param_list(&mut ast, &[]);
        let body = IR::block(&mut ast);
        IR::function(&mut ast, name, params, body)
    };
    let src_bar = {
        let name = IR::name(&mut ast, "Bar");
        let params = IR::param_list(&mut ast, &[]);
        let body = IR::block(&mut ast);
        IR::function(&mut ast, name, params, body)
    };
    let src_sub = {
        let name = IR::name(&mut ast, "Sub");
        let params = IR::param_list(&mut ast, &[]);
        let body = IR::block(&mut ast);
        IR::function(&mut ast, name, params, body)
    };

    let mut reg = JSTypeRegistry::new(
        &mut ast,
        Box::new(SharedTestErrorReporter(f.error_reporter.clone())),
        Vec::new(),
    );
    let fn_ty = reg.get_native_type(JSTypeNative::FUNCTION_TYPE);

    let transform_fn;
    let transform1_ctor;
    let quadtree_fn;
    let quadtree_ctor;
    let bar_ctor;
    let sub_ctor;
    {
        let mut closer = reg.get_resolver().open_for_definition();
        transform_fn = FunctionTypeBuilder::new()
            .with_name("Transform")
            .with_source_node(Some(src_transform))
            .build(&mut reg, &ast);
        transform1_ctor = reg.create_constructor_type(
            &ast,
            Some("transform$1".into()),
            Some(src_transform1),
            None,
            None,
            None,
            false,
        );
        quadtree_fn = FunctionTypeBuilder::new()
            .with_name("Quadtree")
            .build(&mut reg, &ast);
        quadtree_ctor = reg.create_constructor_type(
            &ast,
            Some("quadtree".into()),
            Some(src_quadtree),
            None,
            None,
            None,
            false,
        );
        bar_ctor = reg.create_constructor_type(
            &ast,
            Some("Bar".into()),
            Some(src_bar),
            None,
            None,
            None,
            false,
        );
        sub_ctor = reg.create_constructor_type(
            &ast,
            Some("Sub".into()),
            Some(src_sub),
            None,
            None,
            None,
            false,
        );
        closer.close(&mut reg, &ast);
    }

    // Case 1: Ordinary function Transform with anonymous object literal prototype
    // (Transform.prototype = { scale: function() {} }), then constructor transform$1 with
    // transform$1.prototype = Transform.prototype.
    let anon_proto = reg.create_anonymous_object_type(&ast, None);
    anon_proto.define_inferred_property(&mut reg, &ast, "scale", fn_ty, None);

    assert!(transform_fn.define_declared_property(&mut reg, &ast, "prototype", anon_proto, None));
    let transform_proto = transform_fn
        .get_property_type(&mut reg, &ast, "prototype")
        .to_maybe_object_type(&reg)
        .unwrap();
    TypeSubject::assert_type(transform_proto).is_same_instance_as(anon_proto);
    assert!(transform_proto.is_function_prototype_type(&reg));
    assert!(transform_proto.has_reference_name(&reg));
    assert_eq!(
        transform_proto.get_display_name(&reg).as_deref(),
        Some("Transform.prototype")
    );
    assert_eq!(
        transform_proto.get_reference_name(&reg),
        Some(JsString::from("Transform.prototype"))
    );
    assert!(transform_proto.is_anonymous(&reg));

    // Materialize transform$1's default prototype slot (implicit prototype = Object) before
    // reassigning transform$1.prototype = Transform.prototype.
    let object_ctor = reg.get_native_function_type(JSTypeNative::OBJECT_FUNCTION_TYPE);
    let _unused_transform1_default_proto =
        transform1_ctor.get_property_type(&mut reg, &ast, "prototype");
    TypeSubject::assert_type(transform1_ctor.get_super_class_constructor(&mut reg, &ast))
        .is_same_instance_as(object_ctor);

    assert!(transform1_ctor.define_declared_property(
        &mut reg,
        &ast,
        "prototype",
        transform_proto,
        None,
    ));
    let transform1_proto = transform1_ctor
        .get_property_type(&mut reg, &ast, "prototype")
        .to_maybe_object_type(&reg)
        .unwrap();
    TypeSubject::assert_type(transform1_proto).is_not_same_instance_as(transform_proto);
    TypeSubject::assert_type(transform1_proto.get_implicit_prototype(&mut reg, &ast))
        .is_same_instance_as(transform_proto);
    assert!(
        transform1_ctor
            .get_super_class_constructor(&mut reg, &ast)
            .is_none()
    );
    assert!(transform1_ctor.is_ambiguous_constructor(&mut reg, &ast));

    // Case 2: Ordinary function Quadtree with standard function prototype, then constructor
    // quadtree with quadtree.prototype = Quadtree.prototype.
    let quadtree_proto = quadtree_fn
        .get_property_type(&mut reg, &ast, "prototype")
        .to_maybe_object_type(&reg)
        .unwrap();
    assert!(quadtree_proto.is_function_prototype_type(&reg));
    assert_eq!(
        quadtree_proto.get_display_name(&reg).as_deref(),
        Some("Quadtree.prototype")
    );

    let _unused_quadtree_default_proto =
        quadtree_ctor.get_property_type(&mut reg, &ast, "prototype");
    TypeSubject::assert_type(quadtree_ctor.get_super_class_constructor(&mut reg, &ast))
        .is_same_instance_as(object_ctor);

    assert!(quadtree_ctor.define_declared_property(
        &mut reg,
        &ast,
        "prototype",
        quadtree_proto,
        None,
    ));
    assert!(
        quadtree_ctor
            .get_super_class_constructor(&mut reg, &ast)
            .is_none()
    );
    assert!(quadtree_ctor.is_ambiguous_constructor(&mut reg, &ast));

    // Case 3: Clearing owner function on an anonymous prototype clears its synthesized name.
    transform_proto.set_owner_function(&mut reg, None);
    assert!(!transform_proto.is_function_prototype_type(&reg));
    assert!(transform_proto.get_reference_name(&reg).is_none());

    // Contrast: normal Sub.prototype = new Bar() preserves Bar as superclass constructor and stays
    // unambiguous.
    let bar_inst = bar_ctor.get_instance_type(&reg).unwrap();
    let _unused_sub_default_proto = sub_ctor.get_property_type(&mut reg, &ast, "prototype");
    assert!(sub_ctor.define_declared_property(&mut reg, &ast, "prototype", bar_inst, None));
    TypeSubject::assert_type(sub_ctor.get_super_class_constructor(&mut reg, &ast))
        .is_same_instance_as(bar_ctor);
    assert!(!sub_ctor.is_ambiguous_constructor(&mut reg, &ast));

    // Case 4: Resetting implicit prototype on a function prototype updates constructor lookup.
    let sub_proto = sub_ctor.get_property_type(&mut reg, &ast, "prototype");
    let impl_proto = sub_proto.get_implicit_prototype(&mut reg, &ast).unwrap();
    TypeSubject::assert_type(impl_proto.get_constructor(&reg)).is_same_instance_as(bar_ctor);
    PrototypeObjectType::set_implicit_prototype(sub_proto, &mut reg, Some(quadtree_proto));
    let impl_proto = sub_proto.get_implicit_prototype(&mut reg, &ast).unwrap();
    assert!(impl_proto.get_constructor(&reg).is_none());
    PrototypeObjectType::set_implicit_prototype(sub_proto, &mut reg, Some(bar_inst));
    let impl_proto = sub_proto.get_implicit_prototype(&mut reg, &ast).unwrap();
    TypeSubject::assert_type(impl_proto.get_constructor(&reg)).is_same_instance_as(bar_ctor);
    PrototypeObjectType::set_implicit_prototype(sub_proto, &mut reg, None);
    assert!(sub_proto.get_implicit_prototype(&mut reg, &ast).is_none());
}

// port: FunctionTypeTest#testAnonymousConstructorPrototypeAssignmentAfterGetPrototypeSetsNullPrototype
#[test]
fn test_anonymous_constructor_prototype_assignment_after_get_prototype_sets_null_prototype() {
    let f = BaseJSTypeTestCase::new();
    let mut ast = Ast::new();
    let mut reg = JSTypeRegistry::new(
        &mut ast,
        Box::new(SharedTestErrorReporter(f.error_reporter.clone())),
        Vec::new(),
    );
    let empty_scope: Arc<dyn StaticTypedScope> = Arc::new(MapBasedScope::empty_scope());

    let event_ctor;
    {
        let mut closer = reg.get_resolver().open_for_definition();
        event_ctor = FunctionTypeBuilder::new()
            .for_constructor()
            .with_name("Event")
            .build(&mut reg, &ast);
        closer.close(&mut reg, &ast);
    }
    let event_inst = event_ctor.get_instance_type(&reg).unwrap();
    let event_proto = event_ctor.get_prototype(&mut reg, &ast);

    // Anonymous constructor without a reference name (mirrors function(new:Event)).
    let shim_ctor = FunctionTypeBuilder::new()
        .for_constructor()
        .with_type_of_this(event_inst)
        .build(&mut reg, &ast);

    // 1. Lazy .prototype access before assignment returns an unknown prototype.
    let initial_proto = shim_ctor.get_prototype(&mut reg, &ast);
    assert!(initial_proto.is_unknown_type(&mut reg, &ast));

    // 2. Assigning shim.prototype = Event.prototype creates a non-unknown "null.prototype"
    // inheriting from Event.prototype.
    assert!(shim_ctor.define_declared_property(&mut reg, &ast, "prototype", event_proto, None));
    let assigned_proto = shim_ctor.get_prototype(&mut reg, &ast);
    assert!(!assigned_proto.is_unknown_type(&mut reg, &ast));
    assert_eq!(
        assigned_proto.get_reference_name(&reg),
        Some(JsString::from("null.prototype"))
    );
    assert!(assigned_proto.is_function_prototype_type(&reg));
    TypeSubject::assert_type(assigned_proto.get_implicit_prototype(&mut reg, &ast))
        .is_same_instance_as(event_proto);

    // 3. Assigning .prototype through a resolved NamedType alias pointing to an anonymous
    // constructor delegates to the underlying FunctionType.
    let shim2;
    let shim2_alias;
    {
        let mut closer = reg.get_resolver().open_for_definition();
        shim2 = FunctionTypeBuilder::new()
            .for_constructor()
            .with_type_of_this(event_inst)
            .build(&mut reg, &ast);
        assert!(
            shim2
                .get_prototype(&mut reg, &ast)
                .is_unknown_type(&mut reg, &ast)
        );
        shim2_alias =
            reg.create_named_type(&ast, Some(empty_scope), "ShimCtorAlias", "ext.js", 1, 0);
        assert!(reg.declare_type(&ast, None, "ShimCtorAlias", shim2));
        closer.close(&mut reg, &ast);
    }
    assert!(shim2_alias.define_declared_property(&mut reg, &ast, "prototype", event_proto, None));
    let assigned_proto2 = shim2.get_prototype(&mut reg, &ast);
    assert!(!assigned_proto2.is_unknown_type(&mut reg, &ast));
    assert_eq!(
        assigned_proto2.get_reference_name(&reg),
        Some(JsString::from("null.prototype"))
    );
    TypeSubject::assert_type(assigned_proto2.get_implicit_prototype(&mut reg, &ast))
        .is_same_instance_as(event_proto);
}

// port: FunctionTypeTest#testAnonymousConstructorSynthesizedInstanceHasUnknownPrototype
#[test]
fn test_anonymous_constructor_synthesized_instance_has_unknown_prototype() {
    let f = BaseJSTypeTestCase::new();
    let mut ast = Ast::new();
    let mut reg = JSTypeRegistry::new(
        &mut ast,
        Box::new(SharedTestErrorReporter(f.error_reporter.clone())),
        Vec::new(),
    );
    let unk = reg.get_native_object_type(JSTypeNative::UNKNOWN_TYPE);

    // 1. Closed resolver: anonymous constructor with synthesized InstanceObjectType resolves
    // immediately with UNKNOWN_TYPE implicit prototype and materializes its prototype slot.
    let ctor_closed = FunctionTypeBuilder::new()
        .for_constructor()
        .build(&mut reg, &ast);
    let inst_closed = ctor_closed.get_instance_type(&reg).unwrap();
    TypeSubject::assert_type(inst_closed.get_implicit_prototype(&mut reg, &ast))
        .is_same_instance_as(unk);
    assert!(inst_closed.is_unknown_type(&mut reg, &ast));
    assert!(
        ctor_closed
            .get_own_property_names(&reg)
            .contains(&JsString::from("prototype"))
    );

    // 2. Open resolver -> close: matches scope resolution behavior.
    let ctor_open;
    {
        let mut closer = reg.get_resolver().open_for_definition();
        ctor_open = FunctionTypeBuilder::new()
            .for_constructor()
            .build(&mut reg, &ast);
        closer.close(&mut reg, &ast);
    }
    let inst_open = ctor_open.get_instance_type(&reg).unwrap();
    TypeSubject::assert_type(inst_open.get_implicit_prototype(&mut reg, &ast))
        .is_same_instance_as(unk);
    assert!(inst_open.is_unknown_type(&mut reg, &ast));
    assert!(
        ctor_open
            .get_own_property_names(&reg)
            .contains(&JsString::from("prototype"))
    );
}

// port: FunctionTypeTest#testReplacingPrototypeDisassociatesOldPrototypeOwner
#[test]
fn test_replacing_prototype_disassociates_old_prototype_owner() {
    let f = BaseJSTypeTestCase::new();
    let mut ast = Ast::new();
    let mut reg = JSTypeRegistry::new(
        &mut ast,
        Box::new(SharedTestErrorReporter(f.error_reporter.clone())),
        Vec::new(),
    );
    let ctor;
    {
        let mut closer = reg.get_resolver().open_for_definition();
        ctor = FunctionTypeBuilder::new()
            .for_constructor()
            .with_name("DomEvent")
            .build(&mut reg, &ast);
        closer.close(&mut reg, &ast);
    }

    // 1. Default synthesized prototype initially owns DomEvent.prototype.
    let default_proto = ctor
        .get_property_type(&mut reg, &ast, "prototype")
        .to_maybe_object_type(&reg)
        .unwrap();
    assert!(default_proto.is_function_prototype_type(&reg));
    TypeSubject::assert_type(default_proto.get_owner_function(&reg)).is_same_instance_as(ctor);
    assert_eq!(
        default_proto.get_reference_name(&reg),
        Some(JsString::from("DomEvent.prototype"))
    );

    // 2. First anonymous object literal becomes DomEvent.prototype, disassociating defaultProto.
    let anon1 = reg.create_anonymous_object_type(&ast, None);
    assert!(ctor.define_declared_property(&mut reg, &ast, "prototype", anon1, None));
    assert!(!default_proto.is_function_prototype_type(&reg));
    assert!(default_proto.get_owner_function(&reg).is_none());
    assert_eq!(
        default_proto.get_reference_name(&reg),
        Some(JsString::from("DomEvent.prototype"))
    );
    assert!(anon1.is_function_prototype_type(&reg));
    assert_eq!(
        anon1.get_reference_name(&reg),
        Some(JsString::from("DomEvent.prototype"))
    );

    // 3. Second anonymous object literal disassociates anon1 and clears its synthesized refName.
    let anon2 = reg.create_anonymous_object_type(&ast, None);
    assert!(ctor.define_declared_property(&mut reg, &ast, "prototype", anon2, None));
    assert!(!anon1.is_function_prototype_type(&reg));
    assert!(anon1.get_reference_name(&reg).is_none());
    assert!(anon2.is_function_prototype_type(&reg));
    assert_eq!(
        anon2.get_reference_name(&reg),
        Some(JsString::from("DomEvent.prototype"))
    );

    // 4. Named prototype ("Bar") set via setPrototype loses owner when replaced while preserving
    // its explicit class name "Bar".
    let named_proto = reg.create_object_type(&ast, "Bar", None);
    assert!(ctor.set_prototype(&mut reg, &ast, Some(named_proto), None));
    assert!(!anon2.is_function_prototype_type(&reg));
    assert!(anon2.get_reference_name(&reg).is_none());
    assert!(named_proto.is_function_prototype_type(&reg));
    assert_eq!(
        named_proto.get_reference_name(&reg),
        Some(JsString::from("Bar"))
    );

    let anon3 = reg.create_anonymous_object_type(&ast, None);
    assert!(ctor.define_declared_property(&mut reg, &ast, "prototype", anon3, None));
    assert!(!named_proto.is_function_prototype_type(&reg));
    assert_eq!(
        named_proto.get_reference_name(&reg),
        Some(JsString::from("Bar"))
    );

    // 5. Replacing with UNKNOWN_TYPE disassociates anon3.
    let unk = reg.get_native_type(JSTypeNative::UNKNOWN_TYPE);
    assert!(ctor.define_declared_property(&mut reg, &ast, "prototype", unk, None));
    assert!(!anon3.is_function_prototype_type(&reg));
    assert!(anon3.get_reference_name(&reg).is_none());
}

// port: FunctionTypeTest#testResolveResolvesFunctionImplicitPrototype
#[test]
fn test_resolve_resolves_function_implicit_prototype() {
    let f = BaseJSTypeTestCase::new();
    let mut error_reporter = SharedTestErrorReporter(f.error_reporter.clone());
    let mut ast = Ast::new();
    let class_node = ast.new_node(Token::CLASS);
    let mut reg = JSTypeRegistry::new(&mut ast, Box::new(error_reporter.clone()), Vec::new());
    let empty_scope: Arc<dyn StaticTypedScope> = Arc::new(MapBasedScope::empty_scope());

    let fwd_hovercard;
    let fwd_chart_behavior;
    let fwd_placer;
    let hovercard_ctor;
    let qmark_ctor;
    let sub_fn;
    let hovercard_inst;
    let cb_inst;
    let placer_inst;
    let super_base_inst;
    let set_placer_ret;
    {
        let mut closer = reg.get_resolver().open_for_definition();
        // 1. Forward reference to Hovercard queued before Hovercard itself.
        fwd_hovercard = reg.create_named_type(
            &ast,
            Some(empty_scope.clone()),
            "Hovercard",
            "builder.js",
            1,
            0,
        );

        // 2. ES6 class Hovercard implementing ChartBehavior, with
        // Hovercard.prototype.constructor = qmarkCtor (whose implicitPrototype is Hovercard ctor)
        // and Hovercard.prototype.setPlacer(): (null|!Hovercard|!HovercardPlacer).
        fwd_chart_behavior = reg.create_named_type(
            &ast,
            Some(empty_scope.clone()),
            "ChartBehavior",
            "hovercard.js",
            1,
            0,
        );
        fwd_placer = reg.create_named_type(
            &ast,
            Some(empty_scope.clone()),
            "HovercardPlacer",
            "hovercard.js",
            2,
            0,
        );

        hovercard_ctor = FunctionTypeBuilder::new()
            .for_constructor()
            .with_name("Hovercard")
            .with_source_node(Some(class_node))
            .build(&mut reg, &ast);
        hovercard_inst = hovercard_ctor.get_instance_type(&reg).unwrap();
        reg.declare_type(&ast, None, "Hovercard", hovercard_inst);
        hovercard_ctor.set_implemented_interfaces(&mut reg, &ast, vec![fwd_chart_behavior]);

        qmark_ctor = hovercard_ctor.forget_parameter_and_return_types(&mut reg, &ast);
        let hovercard_proto = hovercard_ctor.get_prototype(&mut reg, &ast);
        assert!(hovercard_proto.define_declared_property(
            &mut reg,
            &ast,
            "constructor",
            qmark_ctor,
            None,
        ));

        let null_type = reg.get_native_type(JSTypeNative::NULL_TYPE);
        let mut ub = UnionTypeBuilder::new();
        ub.add_alternate(&mut reg, &ast, null_type);
        ub.add_alternate(&mut reg, &ast, hovercard_inst);
        ub.add_alternate(&mut reg, &ast, fwd_placer);
        set_placer_ret = ub.build(&mut reg, &ast);
        let set_placer_fn = FunctionTypeBuilder::new()
            .with_return_type(set_placer_ret)
            .build(&mut reg, &ast);
        assert!(hovercard_proto.define_declared_property(
            &mut reg,
            &ast,
            "setPlacer",
            set_placer_fn,
            None,
        ));

        // 3. FunctionType with an unresolved NamedType implicitPrototype resolves to the target type.
        let fwd_super_base =
            reg.create_named_type(&ast, Some(empty_scope), "SuperBase", "sub.js", 1, 0);
        sub_fn = FunctionTypeBuilder::new()
            .with_name("subFn")
            .build(&mut reg, &ast);
        PrototypeObjectType::set_implicit_prototype(sub_fn, &mut reg, Some(fwd_super_base));
        TypeSubject::assert_type(sub_fn.get_implicit_prototype(&mut reg, &ast))
            .is_same_instance_as(fwd_super_base);
        assert!(!fwd_super_base.is_resolved(&reg));

        // 4. ChartBehavior, HovercardPlacer, and SuperBase declared after forward references.
        let cb_ctor = FunctionTypeBuilder::new()
            .for_interface()
            .with_name("ChartBehavior")
            .build(&mut reg, &ast);
        cb_inst = cb_ctor.get_instance_type(&reg).unwrap();
        reg.declare_type(&ast, None, "ChartBehavior", cb_inst);

        let placer_ctor = FunctionTypeBuilder::new()
            .for_interface()
            .with_name("HovercardPlacer")
            .build(&mut reg, &ast);
        placer_inst = placer_ctor.get_instance_type(&reg).unwrap();
        reg.declare_type(&ast, None, "HovercardPlacer", placer_inst);

        let super_base_ctor = FunctionTypeBuilder::new()
            .for_constructor()
            .with_name("SuperBase")
            .build(&mut reg, &ast);
        super_base_inst = super_base_ctor.get_instance_type(&reg).unwrap();
        reg.declare_type(&ast, None, "SuperBase", super_base_inst);
        closer.close(&mut reg, &ast);
    }

    TypeSubject::assert_type(sub_fn.resolve_with_reporter(&mut reg, &ast, &mut error_reporter))
        .is_same_instance_as(sub_fn);
    TypeSubject::assert_type(sub_fn.get_implicit_prototype(&mut reg, &ast))
        .is_same_instance_as(super_base_inst);
    TypeSubject::assert_type(qmark_ctor.get_implicit_prototype(&mut reg, &ast))
        .is_same_instance_as(hovercard_ctor);
    TypeSubject::assert_type(fwd_hovercard.resolve_with_reporter(
        &mut reg,
        &ast,
        &mut error_reporter,
    ))
    .is_same_instance_as(hovercard_inst);
    TypeSubject::assert_type(fwd_chart_behavior.resolve_with_reporter(
        &mut reg,
        &ast,
        &mut error_reporter,
    ))
    .is_same_instance_as(cb_inst);
    let impl_ifaces = hovercard_ctor.get_implemented_interfaces(&mut reg, &ast);
    assert_eq!(impl_ifaces.len(), 1);
    assert!(impl_ifaces[0].equals(&mut reg, &ast, cb_inst));

    let resolved_ret = set_placer_ret.resolve_with_reporter(&mut reg, &ast, &mut error_reporter);
    assert!(resolved_ret.is_union_type(&reg));
    let alts = resolved_ret
        .to_maybe_union_type(&reg)
        .unwrap()
        .get_alternates(&mut reg, &ast);
    let null_type = reg.get_native_type(JSTypeNative::NULL_TYPE);
    assert_eq!(alts.len(), 3);
    assert!(alts.iter().any(|&t| t.equals(&mut reg, &ast, null_type)));
    assert!(
        alts.iter()
            .any(|&t| t.equals(&mut reg, &ast, hovercard_inst))
    );
    assert!(alts.iter().any(|&t| t.equals(&mut reg, &ast, fwd_placer)));
    TypeSubject::assert_type(fwd_placer.resolve_with_reporter(&mut reg, &ast, &mut error_reporter))
        .is_same_instance_as(placer_inst);
}

// port: FunctionTypeTest#testResolveInterfaceListsUnwrapNamedTypesAndWarnActualNonObjectTypes
#[test]
fn test_resolve_interface_lists_unwrap_named_types_and_warn_actual_non_object_types() {
    let f = BaseJSTypeTestCase::new();
    let error_reporter = SharedTestErrorReporter(f.error_reporter.clone());
    let mut ast = Ast::new();
    let mut reg = JSTypeRegistry::new(&mut ast, Box::new(error_reporter), Vec::new());
    let empty_scope: Arc<dyn StaticTypedScope> = Arc::new(MapBasedScope::empty_scope());

    let impl_ctor;
    let sub_iface;
    let only_bad_ctor;
    let good_iface_inst;
    let str_nt;
    let only_bad_impls: Vec<TypeId>;

    {
        let mut closer = reg.get_resolver().open_for_definition();
        let good_nt = NamedTypeBuilder::new(&reg, "GoodIface")
            .set_resolution_kind(ResolutionKind::TYPE_NAME)
            .set_scope(Some(empty_scope.clone()))
            .set_error_reporting_location("impl.js", 1, 0)
            .build(&mut reg, &ast);
        str_nt = NamedTypeBuilder::new(&reg, "StrAlias")
            .set_resolution_kind(ResolutionKind::TYPE_NAME)
            .set_scope(Some(empty_scope.clone()))
            .set_error_reporting_location("impl.js", 2, 0)
            .build(&mut reg, &ast);
        let sym_nt = NamedTypeBuilder::new(&reg, "SymAlias")
            .set_resolution_kind(ResolutionKind::TYPE_NAME)
            .set_scope(Some(empty_scope.clone()))
            .set_error_reporting_location("impl.js", 3, 0)
            .build(&mut reg, &ast);
        let union_nt = NamedTypeBuilder::new(&reg, "NumOrStr")
            .set_resolution_kind(ResolutionKind::TYPE_NAME)
            .set_scope(Some(empty_scope.clone()))
            .set_error_reporting_location("sub.js", 4, 0)
            .build(&mut reg, &ast);
        let unresolved_nt = NamedTypeBuilder::new(&reg, "MissingIface")
            .set_resolution_kind(ResolutionKind::TYPE_NAME)
            .set_scope(Some(empty_scope))
            .set_error_reporting_location("impl.js", 5, 0)
            .build(&mut reg, &ast);

        let impl_fn_node = {
            let n = IR::name(&mut ast, "ImplCtor");
            let p = IR::param_list(&mut ast, &[]);
            let b = IR::block(&mut ast);
            IR::function(&mut ast, n, p, b)
        };
        impl_ctor = FunctionTypeBuilder::new()
            .with_name("ImplCtor")
            .with_source_node(Some(impl_fn_node))
            .for_constructor()
            .build(&mut reg, &ast);
        impl_ctor.set_implemented_interfaces(
            &mut reg,
            &ast,
            vec![good_nt, str_nt, sym_nt, unresolved_nt],
        );

        let sub_fn_node = {
            let n = IR::name(&mut ast, "SubIface");
            let p = IR::param_list(&mut ast, &[]);
            let b = IR::block(&mut ast);
            IR::function(&mut ast, n, p, b)
        };
        sub_iface = FunctionTypeBuilder::new()
            .with_name("SubIface")
            .with_source_node(Some(sub_fn_node))
            .for_interface()
            .build(&mut reg, &ast);
        sub_iface.set_extended_interfaces(&mut reg, &ast, vec![good_nt, union_nt]);

        let only_bad_fn_node = {
            let n = IR::name(&mut ast, "OnlyBadCtor");
            let p = IR::param_list(&mut ast, &[]);
            let b = IR::block(&mut ast);
            IR::function(&mut ast, n, p, b)
        };
        only_bad_ctor = FunctionTypeBuilder::new()
            .with_name("OnlyBadCtor")
            .with_source_node(Some(only_bad_fn_node))
            .for_constructor()
            .build(&mut reg, &ast);
        only_bad_ctor.set_implemented_interfaces(&mut reg, &ast, vec![str_nt]);
        only_bad_impls = only_bad_ctor.get_own_implemented_interfaces(&reg);

        good_iface_inst = FunctionTypeBuilder::new()
            .with_name("GoodIface")
            .for_interface()
            .build(&mut reg, &ast)
            .get_instance_type(&reg)
            .unwrap();
        let str_type = reg.get_native_type(JSTypeNative::STRING_TYPE);
        let sym_type = reg.get_native_type(JSTypeNative::SYMBOL_TYPE);
        let num_str_type = reg.get_native_type(JSTypeNative::NUMBER_STRING);
        reg.declare_type(&ast, None, "GoodIface", good_iface_inst);
        reg.declare_type(&ast, None, "StrAlias", str_type);
        reg.declare_type(&ast, None, "SymAlias", sym_type);
        reg.declare_type(&ast, None, "NumOrStr", num_str_type);
        closer.close(&mut reg, &ast);
    }

    let impls = impl_ctor.get_own_implemented_interfaces(&reg);
    assert_eq!(impls.len(), 2);
    TypeSubject::assert_type(impls[0]).is_same_instance_as(good_iface_inst);
    let unk = reg.get_native_object_type(JSTypeNative::UNKNOWN_TYPE);
    TypeSubject::assert_type(impls[1]).is_same_instance_as(unk);

    let extended = sub_iface.get_extended_interfaces(&reg);
    assert_eq!(extended.len(), 1);
    TypeSubject::assert_type(extended[0]).is_same_instance_as(good_iface_inst);

    let preserved_only_bad_impls = only_bad_ctor.get_own_implemented_interfaces(&reg);
    assert_eq!(preserved_only_bad_impls, only_bad_impls);
    assert_eq!(preserved_only_bad_impls.len(), 1);
    TypeSubject::assert_type(preserved_only_bad_impls[0]).is_same_instance_as(str_nt);

    let impl_str = impl_ctor.to_string(&mut reg, &ast);
    let sub_str = sub_iface.to_string(&mut reg, &ast);
    let only_bad_str = only_bad_ctor.to_string(&mut reg, &ast);
    let w1 = format!("not an object type: string (at {impl_str})");
    let w2 = format!("not an object type: symbol (at {impl_str})");
    let w3 = format!("not an object type: (number|string) (at {sub_str})");
    let w4 = format!("not an object type: string (at {only_bad_str})");
    let mut reporter = f.error_reporter.lock().unwrap();
    reporter.expect_all_warnings(&[
        "Bad type annotation. Unknown type MissingIface",
        w1.as_str(),
        w2.as_str(),
        w3.as_str(),
        w4.as_str(),
    ]);
    reporter.verify_has_encountered_all_warnings_and_errors();
}
