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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit 382240f:
//   test/com/google/javascript/rhino/jstype/UnionTypeBuilderTest.java.

use closure_jstype::{
    TypeId,
    enum_type::EnumTypeBuilder,
    function_type::FunctionTypeBuilder,
    known_symbol_type::KnownSymbolType,
    prelude::*,
    record_type_builder::RecordTypeBuilder,
    testing::{
        base_js_type_test_case::BaseJSTypeTestCase, map_based_scope::MapBasedScope,
        type_subject::TypeSubject,
    },
    union_type::UnionTypeBuilder,
};
use closure_rhino::js_string::JsString;
use std::sync::Arc;
struct Fixture {
    base: BaseJSTypeTestCase,
    base_type: TypeId,
    sub: TypeId,
}
impl Fixture {
    // port: UnionTypeBuilderTest#setUp
    fn set_up() -> Self {
        let mut f = Self {
            base: BaseJSTypeTestCase::new(),
            base_type: TypeId(0),
            sub: TypeId(0),
        };
        {
            let mut _expr1 = f.base.reg.get_resolver().open_for_definition();
            let _expr2 = FunctionTypeBuilder::new();
            let _expr3 = _expr2.for_constructor();
            let _expr4 = _expr3.with_name("Base");
            let _expr5 = _expr4.build(&mut f.base.reg, &f.base.ast);
            let base_ctor = _expr5;
            let _expr6 = base_ctor.get_instance_type(&f.base.reg);
            f.base_type = _expr6.unwrap();
            let _expr7 = FunctionTypeBuilder::new();
            let _expr8 = _expr7.for_constructor();
            let _expr9 = _expr8.with_name("Sub");
            let _expr10 = _expr9.with_prototype_based_on(f.base_type);
            let _expr11 = _expr10.build(&mut f.base.reg, &f.base.ast);
            let sub_ctor = _expr11;
            let _expr12 = sub_ctor.get_instance_type(&f.base.reg);
            f.sub = _expr12.unwrap();
            _expr1.close(&mut f.base.reg, &f.base.ast);
        }
        f
    }

    // port: UnionTypeBuilderTest#createDistinctInstanceTypes
    fn create_distinct_instance_types(&mut self, prefix: &str, count: i32) -> Vec<TypeId> {
        let f = self;
        let mut result = Vec::new();
        {
            let mut closer = f.base.reg.get_resolver().open_for_definition();
            for i in 0..count {
                result.push(
                    FunctionTypeBuilder::new()
                        .for_constructor()
                        .with_name(format!("{prefix}{i}"))
                        .build(&mut f.base.reg, &f.base.ast)
                        .get_instance_type(&f.base.reg)
                        .unwrap(),
                );
            }
            closer.close(&mut f.base.reg, &f.base.ast);
        }
        result
    }

    /// Truth's `contains` on a `List<JSType>`: List#contains calls JSType#equals, which is
    /// isEquivalentTo.
    fn list_contains(&mut self, list: &[TypeId], type_: TypeId) -> bool {
        list.iter()
            .any(|&element| type_.equals(&mut self.base.reg, &self.base.ast, element))
    }

    /// Truth's `containsExactly` on a `List<JSType>`: the same elements under JSType#equals, in
    /// any order.
    fn assert_contains_exactly(&mut self, list: &[TypeId], expected: &[TypeId]) {
        assert_eq!(list.len(), expected.len());
        let mut matched = vec![false; list.len()];
        for &type_ in expected {
            let found = (0..list.len()).find(|&i| {
                !matched[i] && type_.equals(&mut self.base.reg, &self.base.ast, list[i])
            });
            match found {
                Some(i) => matched[i] = true,
                None => panic!("missing alternate {type_:?} in {list:?}"),
            }
        }
    }

    // port: UnionTypeBuilderTest#addRecordType
    fn add_record_type(&mut self, builder: &mut UnionTypeBuilder, inferred: bool) {
        let f = self;
        let mut _expr1 = RecordTypeBuilder::new();
        let mut rec_builder = _expr1;
        rec_builder.set_synthesized(inferred);
        rec_builder.add_property("prop", f.base.number_type, None);
        let _expr3 = rec_builder.build(&mut f.base.reg, &f.base.ast);
        builder.add_alternate(&mut f.base.reg, &f.base.ast, _expr3);
    }

    // port: UnionTypeBuilderTest#assertUnion
    fn assert_union(&mut self, expected: &str, types: &[TypeId]) {
        let f = self;
        let mut _expr1 = UnionTypeBuilder::new();
        let mut builder = _expr1;
        for &type_ in types {
            builder.add_alternate(&mut f.base.reg, &f.base.ast, type_);
        }
        let _expr2 = builder.build(&mut f.base.reg, &f.base.ast);
        let _expr3 = _expr2.to_string(&mut f.base.reg, &f.base.ast);
        assert_eq!(_expr3, expected);
    }

    // port: UnionTypeBuilderTest#createFunctionWithReturn
    fn create_function_with_return(&mut self, type_: TypeId) -> TypeId {
        let f = self;
        let _expr1 = FunctionTypeBuilder::new();
        let _expr2 = f.base.reg.create_parameters(&[]);
        let _expr3 = _expr1.with_parameters(_expr2);
        let _expr4 = _expr3.with_return_type(type_);

        _expr4.build(&mut f.base.reg, &f.base.ast)
    }
}
// port: UnionTypeBuilderTest#testWildcardType_allType
#[test]
fn test_wildcard_type_all_type() {
    let mut f = Fixture::set_up();
    f.assert_union("*", &[f.base.all_type]);
    f.assert_union("*", &[f.base.all_type, f.base.all_type]);
    f.assert_union("*", &[f.base.number_type, f.base.all_type]);
    f.assert_union("*", &[f.base.all_type, f.base.number_type]);
    f.assert_union("*", &[f.base.all_type, f.base.number_type, f.base.no_type]);
    f.assert_union("(*|undefined)", &[f.base.all_type, f.base.void_type]);
    f.assert_union("*", &[f.base.all_type, f.base.unknown_type]);
    f.assert_union("*", &[f.base.all_type, f.base.checked_unknown_type]);
}

// port: UnionTypeBuilderTest#testWildcardType_unknownType
#[test]
fn test_wildcard_type_unknown_type() {
    let mut f = Fixture::set_up();
    f.assert_union("?", &[f.base.unknown_type]);
    f.assert_union("?", &[f.base.unknown_type, f.base.unknown_type]);
    f.assert_union("?", &[f.base.number_type, f.base.unknown_type]);
    f.assert_union("?", &[f.base.unknown_type, f.base.number_type]);
    f.assert_union(
        "?",
        &[f.base.unknown_type, f.base.number_type, f.base.no_type],
    );
    f.assert_union("(?|undefined)", &[f.base.unknown_type, f.base.void_type]);
    f.assert_union("*", &[f.base.all_type, f.base.unknown_type]);
    f.assert_union("?", &[f.base.checked_unknown_type, f.base.unknown_type]);
}

// port: UnionTypeBuilderTest#testWildcardType_checkedUnknownType
#[test]
fn test_wildcard_type_checked_unknown_type() {
    let mut f = Fixture::set_up();
    f.assert_union("??", &[f.base.checked_unknown_type]);
    f.assert_union(
        "??",
        &[f.base.checked_unknown_type, f.base.checked_unknown_type],
    );
    f.assert_union("??", &[f.base.number_type, f.base.checked_unknown_type]);
    f.assert_union("??", &[f.base.checked_unknown_type, f.base.number_type]);
    f.assert_union(
        "??",
        &[
            f.base.checked_unknown_type,
            f.base.number_type,
            f.base.no_type,
        ],
    );
    f.assert_union(
        "(??|undefined)",
        &[f.base.checked_unknown_type, f.base.void_type],
    );
    f.assert_union("*", &[f.base.all_type, f.base.checked_unknown_type]);
    f.assert_union("?", &[f.base.unknown_type, f.base.checked_unknown_type]);
}

// port: UnionTypeBuilderTest#testEmptyUnion
#[test]
fn test_empty_union() {
    let mut f = Fixture::set_up();
    f.assert_union("None", &[]);
    f.assert_union("None", &[f.base.no_type, f.base.no_type]);
}

// port: UnionTypeBuilderTest#testUnionTypes
#[test]
fn test_union_types() {
    let mut f = Fixture::set_up();
    let _expr1 = f
        .base
        .reg
        .create_union_type(&f.base.ast, &[f.base.string_type, f.base.object_type]);
    let union = _expr1;
    f.assert_union("*", &[f.base.all_type, union]);
    f.assert_union("(Object|string)", &[f.base.object_type, union]);
    f.assert_union("(Object|string)", &[union, f.base.object_type]);
    f.assert_union("(Object|number|string)", &[f.base.number_type, union]);
    f.assert_union("(Object|number|string)", &[union, f.base.number_type]);
    let _expr7 = f
        .base
        .reg
        .create_union_type(&f.base.ast, &[f.base.number_type, f.base.boolean_type]);
    f.assert_union("(Object|boolean|number|string)", &[union, _expr7]);
    let _expr9 = f
        .base
        .reg
        .create_union_type(&f.base.ast, &[f.base.number_type, f.base.boolean_type]);
    f.assert_union("(Object|boolean|number|string)", &[_expr9, union]);
    f.assert_union("(Object|string)", &[union, f.base.string_object_type]);
}

// port: UnionTypeBuilderTest#testUnknownTypes
#[test]
fn test_unknown_types() {
    let mut f = Fixture::set_up();
    f.assert_union("?", &[f.base.unknown_type]);
    f.assert_union("?", &[f.base.unknown_type, f.base.unknown_type]);
    f.assert_union("(?|undefined)", &[f.base.unknown_type, f.base.void_type]);
    f.assert_union("(?|undefined)", &[f.base.void_type, f.base.unknown_type]);
    f.assert_union(
        "(?|undefined)",
        &[f.base.void_type, f.base.number_type, f.base.unknown_type],
    );
    f.assert_union(
        "(*|undefined)",
        &[f.base.all_type, f.base.void_type, f.base.null_type],
    );
}

// port: UnionTypeBuilderTest#testUnresolvedNamedTypes
#[test]
fn test_unresolved_named_types() {
    let mut f = Fixture::set_up();
    f.base.error_reporter.lock().unwrap().expect_all_warnings(&[
        "Bad type annotation. Unknown type not.resolved.A",
        "Bad type annotation. Unknown type not.resolved.B",
    ]);
    {
        let mut _expr1 = f.base.reg.get_resolver().open_for_definition();
        let _expr2 = -1;
        let _expr3 = -1;
        let _expr4 = f.base.reg.create_named_type(
            &f.base.ast,
            Some(Arc::new(MapBasedScope::empty_scope()).clone()),
            "not.resolved.A",
            "",
            _expr2,
            _expr3,
        );
        let unresolved_name_a1 = _expr4;
        let _expr5 = -1;
        let _expr6 = -1;
        let _expr7 = f.base.reg.create_named_type(
            &f.base.ast,
            Some(Arc::new(MapBasedScope::empty_scope()).clone()),
            "not.resolved.A",
            "",
            _expr5,
            _expr6,
        );
        let unresolved_name_a2 = _expr7;
        let _expr8 = -1;
        let _expr9 = -1;
        let _expr10 = f.base.reg.create_named_type(
            &f.base.ast,
            Some(Arc::new(MapBasedScope::empty_scope()).clone()),
            "not.resolved.B",
            "",
            _expr8,
            _expr9,
        );
        let unresolved_name_b = _expr10;
        f.assert_union("?", &[f.base.unknown_type, unresolved_name_a1]);
        f.assert_union(
            "(not.resolved.A|not.resolved.A)",
            &[unresolved_name_a1, unresolved_name_a2],
        );
        f.assert_union(
            "(not.resolved.A|not.resolved.B)",
            &[unresolved_name_a1, unresolved_name_b],
        );
        f.assert_union(
            "(Object|not.resolved.A)",
            &[unresolved_name_a1, f.base.object_type],
        );
        _expr1.close(&mut f.base.reg, &f.base.ast);
    }
}

// port: UnionTypeBuilderTest#testRemovalOfDupes
#[test]
fn test_removal_of_dupes() {
    let mut f = Fixture::set_up();
    let _expr1 = f
        .base
        .reg
        .create_union_type(&f.base.ast, &[f.base.string_type, f.base.object_type]);
    let string_and_object = _expr1;
    f.assert_union(
        "(Object|string)",
        &[string_and_object, f.base.string_object_type],
    );
    f.assert_union(
        "(Object|string)",
        &[f.base.string_object_type, string_and_object],
    );
}

// port: UnionTypeBuilderTest#testRemovalOfDupes2
#[test]
fn test_removal_of_dupes2() {
    let mut f = Fixture::set_up();
    let _expr1 = f.create_function_with_return(f.base_type);
    let _expr2 = f.create_function_with_return(f.sub);
    let _expr3 = f
        .base
        .reg
        .create_union_type(&f.base.ast, &[f.sub, _expr1, f.base_type, _expr2]);
    let union = _expr3;
    let _expr4 = union.to_string(&mut f.base.reg, &f.base.ast);
    assert_eq!(_expr4, "(Base|function(): Base)");
}

// port: UnionTypeBuilderTest#testRemovalOfDupes3
#[test]
fn test_removal_of_dupes3() {
    let mut f = Fixture::set_up();
    let _expr1 = f.create_function_with_return(f.sub);
    let _expr2 = f.create_function_with_return(f.base_type);
    let _expr3 = f
        .base
        .reg
        .create_union_type(&f.base.ast, &[f.base_type, _expr1, f.sub, _expr2]);
    let union = _expr3;
    let _expr4 = union.to_string(&mut f.base.reg, &f.base.ast);
    assert_eq!(_expr4, "(Base|function(): Base)");
}

// port: UnionTypeBuilderTest#testRemovalOfIdenticalRecordTypes_beforeResolution
#[test]
fn test_removal_of_identical_record_types_before_resolution() {
    let mut f = Fixture::set_up();
    let record_union;
    {
        let mut _expr1 = f.base.reg.get_resolver().open_for_definition();
        let _expr2 = vec![(JsString::from("prop"), f.base.string_type)];
        let _expr3 = f.base.reg.create_record_type(&f.base.ast, _expr2);
        let type_ = _expr3;
        let _expr4 = f
            .base
            .reg
            .create_union_type(&f.base.ast, &[type_, type_, f.base.null_type]);
        record_union = _expr4;
        let _expr5 = record_union.get_alternates(&mut f.base.reg, &f.base.ast);
        assert_eq!(_expr5.len(), 2);
        _expr1.close(&mut f.base.reg, &f.base.ast);
    }
}

// port: UnionTypeBuilderTest#testRemovalOfDuplicateRecordTypes_deferredUntilResolution
#[test]
fn test_removal_of_duplicate_record_types_deferred_until_resolution() {
    let mut f = Fixture::set_up();
    let record_union;
    {
        let mut _expr1 = f.base.reg.get_resolver().open_for_definition();
        let _expr2 = vec![(JsString::from("prop"), f.base.string_type)];
        let _expr3 = f.base.reg.create_record_type(&f.base.ast, _expr2);
        let type_a = _expr3;
        let _expr4 = vec![(JsString::from("prop"), f.base.string_type)];
        let _expr5 = f.base.reg.create_record_type(&f.base.ast, _expr4);
        let type_b = _expr5;
        let _expr6 = f.base.reg.create_union_type(&f.base.ast, &[type_a, type_b]);
        record_union = _expr6;
        let _expr7 = record_union.get_alternates(&mut f.base.reg, &f.base.ast);
        assert_eq!(_expr7.len(), 2);
        _expr1.close(&mut f.base.reg, &f.base.ast);
    }
    let _expr8 = record_union.get_alternates(&mut f.base.reg, &f.base.ast);
    assert_eq!(_expr8.len(), 1);
}

// port: UnionTypeBuilderTest#testRemovalOfDuplicateRecordTypes1
#[test]
fn test_removal_of_duplicate_record_types1() {
    let mut f = Fixture::set_up();
    let mut _expr1 = UnionTypeBuilder::new();
    let mut builder = _expr1;
    f.add_record_type(&mut builder, false);
    f.add_record_type(&mut builder, false);
    let _expr4 = builder.build(&mut f.base.reg, &f.base.ast);
    let _expr5 = _expr4.to_maybe_union_type(&f.base.reg);
    assert!(_expr5.is_none());
}

// port: UnionTypeBuilderTest#testRemovalOfDuplicateRecordTypes2
#[test]
fn test_removal_of_duplicate_record_types2() {
    let mut f = Fixture::set_up();
    let mut _expr1 = UnionTypeBuilder::new();
    let mut builder = _expr1;
    f.add_record_type(&mut builder, true);
    f.add_record_type(&mut builder, true);
    let _expr4 = builder.build(&mut f.base.reg, &f.base.ast);
    let _expr5 = _expr4.to_maybe_union_type(&f.base.reg);
    assert!(_expr5.is_none());
}

// port: UnionTypeBuilderTest#testDifferentTemplateSpecializations_whenUnioned_doNotLeakRawType
#[test]
fn test_different_template_specializations_when_unioned_do_not_leak_raw_type() {
    let mut f = Fixture::set_up();
    let _expr1 =
        f.base
            .reg
            .create_templatized_type(&f.base.ast, f.base.array_type, &[f.base.string_type]);
    let array_of_string = _expr1;
    let _expr2 =
        f.base
            .reg
            .create_templatized_type(&f.base.ast, f.base.array_type, &[f.base.number_type]);
    let array_of_number = _expr2;
    let _expr3 =
        f.base
            .reg
            .create_templatized_type(&f.base.ast, f.base.array_type, &[f.base.unknown_type]);
    let array_of_unknown = _expr3;
    let mut _expr4 = UnionTypeBuilder::new();
    _expr4.add_alternate(&mut f.base.reg, &f.base.ast, array_of_string);
    _expr4.add_alternate(&mut f.base.reg, &f.base.ast, array_of_number);
    let mut builder = _expr4;
    let _expr5 = builder.build(&mut f.base.reg, &f.base.ast);
    let result = _expr5;
    let _expr6 = result.is_raw_type_of_templatized_type(&f.base.reg);
    assert!(!_expr6);
    TypeSubject::assert_type(result).is_equal_to(&mut f.base.reg, &f.base.ast, array_of_unknown);
}

// port: UnionTypeBuilderTest#testAfterBuild_cannotRebuild
#[test]
fn test_after_build_cannot_rebuild() {
    let mut f = Fixture::set_up();
    let mut builder = UnionTypeBuilder::new();
    builder.build(&mut f.base.reg, &f.base.ast);
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || builder.build(&mut f.base.reg, &f.base.ast)
        ))
        .is_err()
    );
}
// port: UnionTypeBuilderTest#testAfterBuild_cannotAdd
#[test]
fn test_after_build_cannot_add() {
    let mut f = Fixture::set_up();
    let mut builder = UnionTypeBuilder::new();
    builder.build(&mut f.base.reg, &f.base.ast);
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            builder.add_alternate(&mut f.base.reg, &f.base.ast, f.base.number_type);
        }))
        .is_err()
    );
}

// port: UnionTypeBuilderTest#testLargeUnion_deduplicatesIdenticalAndSubsumedAlternates
#[test]
fn test_large_union_deduplicates_identical_and_subsumed_alternates() {
    let mut f = Fixture::set_up();
    let classes = f.create_distinct_instance_types("C", 12);

    let mut builder = UnionTypeBuilder::new();
    for &cls in &classes {
        builder.add_alternate(&mut f.base.reg, &f.base.ast, cls);
    }
    builder
        .add_alternate(&mut f.base.reg, &f.base.ast, f.base.string_type)
        .add_alternate(&mut f.base.reg, &f.base.ast, f.base.number_type);

    // Re-add identical alternates after the large-union threshold.
    builder
        .add_alternate(&mut f.base.reg, &f.base.ast, classes[0])
        .add_alternate(&mut f.base.reg, &f.base.ast, classes[7])
        .add_alternate(&mut f.base.reg, &f.base.ast, f.base.string_type)
        .add_alternate(&mut f.base.reg, &f.base.ast, f.base.number_type);

    // Subsumption and equality checks must still apply alongside identity dedup.
    builder.add_alternate(&mut f.base.reg, &f.base.ast, f.base.array_type);
    let array_of_string =
        f.base
            .reg
            .create_templatized_type(&f.base.ast, f.base.array_type, &[f.base.string_type]);
    builder.add_alternate(&mut f.base.reg, &f.base.ast, array_of_string);
    builder.add_alternate(&mut f.base.reg, &f.base.ast, f.sub);
    builder.add_alternate(&mut f.base.reg, &f.base.ast, f.base_type);
    f.add_record_type(&mut builder, false);
    f.add_record_type(&mut builder, false);

    let union = builder
        .build(&mut f.base.reg, &f.base.ast)
        .to_maybe_union_type(&f.base.reg);
    assert!(union.is_some());
    let union = union.unwrap();
    let alternates = union.get_alternates(&mut f.base.reg, &f.base.ast);
    assert_eq!(alternates.len(), 17);
    for &cls in &classes {
        assert!(f.list_contains(&alternates, cls));
    }
    for type_ in [
        f.base.string_type,
        f.base.number_type,
        f.base.array_type,
        f.base_type,
    ] {
        assert!(f.list_contains(&alternates, type_));
    }
    assert!(!f.list_contains(&alternates, f.sub));
}

// port: UnionTypeBuilderTest#testLargeUnion_enumElementTypeAndPrimitiveDeduplication
#[test]
fn test_large_union_enum_element_type_and_primitive_deduplication() {
    let mut f = Fixture::set_up();
    let classes = f.create_distinct_instance_types("EnumCls", 10);
    let enum_type;
    {
        let mut closer = f.base.reg.get_resolver().open_for_definition();
        enum_type = EnumTypeBuilder::new()
            .set_name("E")
            .set_element_type(f.base.number_type)
            .build(&mut f.base.reg, &f.base.ast);
        closer.close(&mut f.base.reg, &f.base.ast);
    }
    let enum_element = enum_type.get_elements_type(&f.base.reg);

    // EnumElementType preceding a FunctionType must still be removed when NUMBER_TYPE arrives,
    // shifting functionTypePosition properly so subsequent functions merge.
    let mut remove_before_fn_builder = UnionTypeBuilder::new();
    remove_before_fn_builder.add_alternate(&mut f.base.reg, &f.base.ast, enum_element);
    let fn_returning_sub = f.create_function_with_return(f.sub);
    remove_before_fn_builder.add_alternate(&mut f.base.reg, &f.base.ast, fn_returning_sub);
    for &cls in &classes {
        remove_before_fn_builder.add_alternate(&mut f.base.reg, &f.base.ast, cls);
    }
    remove_before_fn_builder.add_alternate(&mut f.base.reg, &f.base.ast, f.base.number_type);
    let fn_returning_base = f.create_function_with_return(f.base_type);
    remove_before_fn_builder.add_alternate(&mut f.base.reg, &f.base.ast, fn_returning_base);

    let removed_union = remove_before_fn_builder
        .build(&mut f.base.reg, &f.base.ast)
        .to_maybe_union_type(&f.base.reg);
    assert!(removed_union.is_some());
    let removed_union = removed_union.unwrap();
    let alternates = removed_union.get_alternates(&mut f.base.reg, &f.base.ast);
    assert_eq!(alternates.len(), 12);
    assert!(f.list_contains(&alternates, f.base.number_type));
    assert!(!f.list_contains(&alternates, enum_element));
    assert_eq!(
        alternates
            .iter()
            .filter(|t| t.is_function_type(&f.base.reg))
            .count(),
        1
    );
    let function_alternate = *alternates
        .iter()
        .find(|t| t.is_function_type(&f.base.reg))
        .unwrap();
    let expected = f.create_function_with_return(f.base_type);
    TypeSubject::assert_type(function_alternate).is_equal_to(
        &mut f.base.reg,
        &f.base.ast,
        expected,
    );

    // Adding EnumElementType when its primitive NUMBER_TYPE is already present must be redundant.
    let mut existing_primitive_builder = UnionTypeBuilder::new();
    existing_primitive_builder.add_alternate(&mut f.base.reg, &f.base.ast, f.base.number_type);
    for &cls in &classes {
        existing_primitive_builder.add_alternate(&mut f.base.reg, &f.base.ast, cls);
    }
    existing_primitive_builder.add_alternate(&mut f.base.reg, &f.base.ast, enum_element);
    let existing_primitive_union = existing_primitive_builder
        .build(&mut f.base.reg, &f.base.ast)
        .to_maybe_union_type(&f.base.reg);
    assert!(existing_primitive_union.is_some());
    let existing_primitive_union = existing_primitive_union.unwrap();
    let alternates = existing_primitive_union.get_alternates(&mut f.base.reg, &f.base.ast);
    assert_eq!(alternates.len(), 11);
    assert!(f.list_contains(&alternates, f.base.number_type));
    assert!(!f.list_contains(&alternates, enum_element));
}

// port: UnionTypeBuilderTest#testLargeUnion_functionTypePositionShiftsWhenAlternateRemovedBeforeFunction
#[test]
fn test_large_union_function_type_position_shifts_when_alternate_removed_before_function() {
    let mut f = Fixture::set_up();
    let classes = f.create_distinct_instance_types("ShiftCls", 11);

    let mut builder = UnionTypeBuilder::new();
    builder
        .add_alternate(&mut f.base.reg, &f.base.ast, f.sub)
        .add_alternate(&mut f.base.reg, &f.base.ast, classes[0]);
    let fn_returning_sub = f.create_function_with_return(f.sub);
    builder.add_alternate(&mut f.base.reg, &f.base.ast, fn_returning_sub);
    for &cls in &classes[1..] {
        builder.add_alternate(&mut f.base.reg, &f.base.ast, cls);
    }
    // Removing `sub` at index 0 shifts the function alternate index down by 1.
    builder.add_alternate(&mut f.base.reg, &f.base.ast, f.base_type);
    // Merging a second function must hit the shifted functionTypePosition, not insert a duplicate.
    let fn_returning_base = f.create_function_with_return(f.base_type);
    builder.add_alternate(&mut f.base.reg, &f.base.ast, fn_returning_base);

    let union = builder
        .build(&mut f.base.reg, &f.base.ast)
        .to_maybe_union_type(&f.base.reg);
    assert!(union.is_some());
    let union = union.unwrap();
    let alternates = union.get_alternates(&mut f.base.reg, &f.base.ast);
    assert_eq!(alternates.len(), 13);
    assert!(!f.list_contains(&alternates, f.sub));
    assert!(f.list_contains(&alternates, f.base_type));
    assert_eq!(
        alternates
            .iter()
            .filter(|t| t.is_function_type(&f.base.reg))
            .count(),
        1
    );
    let function_alternate = *alternates
        .iter()
        .find(|t| t.is_function_type(&f.base.reg))
        .unwrap();
    let expected = f.create_function_with_return(f.base_type);
    TypeSubject::assert_type(function_alternate).is_equal_to(
        &mut f.base.reg,
        &f.base.ast,
        expected,
    );
}

// port: UnionTypeBuilderTest#testLargeUnion_unresolvedAlternates_deferredUntilResolution
#[test]
fn test_large_union_unresolved_alternates_deferred_until_resolution() {
    let mut f = Fixture::set_up();
    let classes = f.create_distinct_instance_types("UnresCls", 11);
    let union;
    {
        let mut closer = f.base.reg.get_resolver().open_for_definition();
        let rec_a1 = f.base.reg.create_record_type(
            &f.base.ast,
            vec![(JsString::from("prop"), f.base.string_type)],
        );
        let rec_a2 = f.base.reg.create_record_type(
            &f.base.ast,
            vec![(JsString::from("prop"), f.base.string_type)],
        );

        let mut builder = UnionTypeBuilder::new();
        for &cls in &classes {
            builder.add_alternate(&mut f.base.reg, &f.base.ast, cls);
        }
        builder
            .add_alternate(&mut f.base.reg, &f.base.ast, rec_a1)
            .add_alternate(&mut f.base.reg, &f.base.ast, rec_a1)
            .add_alternate(&mut f.base.reg, &f.base.ast, rec_a2);

        let built = builder
            .build(&mut f.base.reg, &f.base.ast)
            .to_maybe_union_type(&f.base.reg);
        assert!(built.is_some());
        union = built.unwrap();
        assert!(!union.is_resolved(&f.base.reg));
        // Identity duplicate `recA1` dropped immediately; distinct equal `recA2` deferred until
        // close.
        assert_eq!(union.get_alternates(&mut f.base.reg, &f.base.ast).len(), 13);
        closer.close(&mut f.base.reg, &f.base.ast);
    }
    assert!(union.is_resolved(&f.base.reg));
    assert_eq!(union.get_alternates(&mut f.base.reg, &f.base.ast).len(), 12);
}

// port: UnionTypeBuilderTest#testLargeUnion_recordTypeEqualityAndNonStructuralSubtyping
#[test]
fn test_large_union_record_type_equality_and_non_structural_subtyping() {
    let mut f = Fixture::set_up();
    let classes = f.create_distinct_instance_types("RecCls", 10);
    let sub_rec = f
        .base
        .reg
        .create_record_type(
            &f.base.ast,
            vec![
                (JsString::from("keepProp"), f.base.string_type),
                (JsString::from("extraProp"), f.base.number_type),
            ],
        )
        .to_maybe_record_type(&f.base.reg)
        .unwrap();
    let super_rec1 = f
        .base
        .reg
        .create_record_type(
            &f.base.ast,
            vec![(JsString::from("keepProp"), f.base.string_type)],
        )
        .to_maybe_record_type(&f.base.reg)
        .unwrap();
    let super_rec2 = f
        .base
        .reg
        .create_record_type(
            &f.base.ast,
            vec![(JsString::from("keepProp"), f.base.string_type)],
        )
        .to_maybe_record_type(&f.base.reg)
        .unwrap();

    let mut builder = UnionTypeBuilder::new();
    for &cls in &classes {
        builder.add_alternate(&mut f.base.reg, &f.base.ast, cls);
    }
    builder
        .add_alternate(&mut f.base.reg, &f.base.ast, sub_rec)
        .add_alternate(&mut f.base.reg, &f.base.ast, super_rec1)
        .add_alternate(&mut f.base.reg, &f.base.ast, super_rec2);

    let union = builder
        .build(&mut f.base.reg, &f.base.ast)
        .to_maybe_union_type(&f.base.reg);
    assert!(union.is_some());
    let union = union.unwrap();
    // Builder uses non-structural subtyping so subRec and superRec1 stay distinct, while equal
    // superRec2 is deduplicated against superRec1 even past the identity-set threshold.
    let alternates = union.get_alternates(&mut f.base.reg, &f.base.ast);
    for &cls in &classes {
        assert!(f.list_contains(&alternates, cls));
    }
    assert!(f.list_contains(&alternates, sub_rec));
    assert_eq!(alternates.len(), 12);
}

// port: UnionTypeBuilderTest#testIdentitySetThreshold_growthReplacementsAndRemovalsMaintainIdentityDeduplication
#[test]
fn test_identity_set_threshold_growth_replacements_and_removals_maintain_identity_deduplication() {
    let mut f = Fixture::set_up();
    let classes = f.create_distinct_instance_types("ThreshCls", 9);
    let fn_string = f.create_function_with_return(f.base.string_type);
    let fn_number = f.create_function_with_return(f.base.number_type);
    let fn_sub = f.create_function_with_return(f.sub);
    let fn_base = f.create_function_with_return(f.base_type);

    let mut builder = UnionTypeBuilder::new();
    // Stay below IDENTITY_SET_THRESHOLD (7 alternates: sub, fnString, classes[0..4]).
    builder
        .add_alternate(&mut f.base.reg, &f.base.ast, f.sub)
        .add_alternate(&mut f.base.reg, &f.base.ast, fn_string);
    for &cls in &classes[..5] {
        builder.add_alternate(&mut f.base.reg, &f.base.ast, cls);
    }
    // Linear identity scan before threshold must drop exact duplicates.
    builder
        .add_alternate(&mut f.base.reg, &f.base.ast, f.sub)
        .add_alternate(&mut f.base.reg, &f.base.ast, fn_string)
        .add_alternate(&mut f.base.reg, &f.base.ast, classes[0]);

    // Cross IDENTITY_SET_THRESHOLD = 8 (7 -> 8 -> 9 -> 10 -> 11 alternates).
    for &cls in &classes[5..] {
        builder.add_alternate(&mut f.base.reg, &f.base.ast, cls);
    }
    // Lazy IdentityHashMap must contain alternates added both before and after crossing 8.
    builder
        .add_alternate(&mut f.base.reg, &f.base.ast, classes[0])
        .add_alternate(&mut f.base.reg, &f.base.ast, classes[8])
        .add_alternate(&mut f.base.reg, &f.base.ast, fn_string);

    // Function supremum replacement (`replaceAlternate`) updates alternateIdentitySet to hold
    // `function(): (number|string)` and evict `fnString`.
    builder.add_alternate(&mut f.base.reg, &f.base.ast, fn_number);
    // Removing `sub` via `removeAlternateAt` shifts `functionTypePosition` down and evicts `sub`.
    builder.add_alternate(&mut f.base.reg, &f.base.ast, f.base_type);
    builder
        .add_alternate(&mut f.base.reg, &f.base.ast, f.base_type)
        .add_alternate(&mut f.base.reg, &f.base.ast, fn_string)
        .add_alternate(&mut f.base.reg, &f.base.ast, fn_number);

    let union = builder
        .build(&mut f.base.reg, &f.base.ast)
        .to_maybe_union_type(&f.base.reg);
    assert!(union.is_some());
    let union = union.unwrap();
    let alternates = union.get_alternates(&mut f.base.reg, &f.base.ast);
    // 9 classes + base + 1 merged function = 11 alternates.
    assert_eq!(alternates.len(), 11);
    for &cls in &classes {
        assert!(f.list_contains(&alternates, cls));
    }
    assert!(f.list_contains(&alternates, f.base_type));
    assert!(!f.list_contains(&alternates, f.sub));
    assert_eq!(
        alternates
            .iter()
            .filter(|t| t.is_function_type(&f.base.reg))
            .count(),
        1
    );
    let function_alternate = *alternates
        .iter()
        .find(|t| t.is_function_type(&f.base.reg))
        .unwrap();
    let number_or_string = f
        .base
        .reg
        .create_union_type(&f.base.ast, &[f.base.number_type, f.base.string_type]);
    let expected = f.create_function_with_return(number_or_string);
    TypeSubject::assert_type(function_alternate).is_equal_to(
        &mut f.base.reg,
        &f.base.ast,
        expected,
    );

    // Also verify `replaceAlternate` when supremum is reference-identical to the incoming function
    // (`fnBase`), and `removeAlternateAt` when `OBJECT_TYPE` removes all classes and the function
    // at `index == functionTypePosition`.
    let mut collapse_builder = UnionTypeBuilder::new();
    collapse_builder
        .add_alternate(&mut f.base.reg, &f.base.ast, f.base.string_type)
        .add_alternate(&mut f.base.reg, &f.base.ast, fn_sub);
    for &cls in &classes {
        collapse_builder.add_alternate(&mut f.base.reg, &f.base.ast, cls);
    }
    collapse_builder
        .add_alternate(&mut f.base.reg, &f.base.ast, fn_base)
        .add_alternate(&mut f.base.reg, &f.base.ast, fn_base);
    collapse_builder
        .add_alternate(&mut f.base.reg, &f.base.ast, f.base.object_type)
        .add_alternate(&mut f.base.reg, &f.base.ast, f.base.object_type)
        .add_alternate(&mut f.base.reg, &f.base.ast, f.base.string_type);

    let collapsed = collapse_builder
        .build(&mut f.base.reg, &f.base.ast)
        .to_maybe_union_type(&f.base.reg);
    assert!(collapsed.is_some());
    let alternates = collapsed
        .unwrap()
        .get_alternates(&mut f.base.reg, &f.base.ast);
    f.assert_contains_exactly(&alternates, &[f.base.string_type, f.base.object_type]);
}

// port: UnionTypeBuilderTest#testDisjointFastSkips_valueTypesKnownSymbolsAndCleanInstanceObjects
#[test]
fn test_disjoint_fast_skips_value_types_known_symbols_and_clean_instance_objects() {
    let mut f = Fixture::set_up();
    // All 7 pure ValueType singletons are mutually disjoint, while identical repeats short-circuit.
    let all_pure_values = UnionTypeBuilder::new()
        .add_alternate(&mut f.base.reg, &f.base.ast, f.base.boolean_type)
        .add_alternate(&mut f.base.reg, &f.base.ast, f.base.number_type)
        .add_alternate(&mut f.base.reg, &f.base.ast, f.base.bigint_type)
        .add_alternate(&mut f.base.reg, &f.base.ast, f.base.string_type)
        .add_alternate(&mut f.base.reg, &f.base.ast, f.base.void_type)
        .add_alternate(&mut f.base.reg, &f.base.ast, f.base.null_type)
        .add_alternate(&mut f.base.reg, &f.base.ast, f.base.symbol_type)
        .add_alternate(&mut f.base.reg, &f.base.ast, f.base.string_type)
        .add_alternate(&mut f.base.reg, &f.base.ast, f.base.symbol_type)
        .build(&mut f.base.reg, &f.base.ast)
        .to_maybe_union_type(&f.base.reg);
    assert!(all_pure_values.is_some());
    let alternates = all_pure_values
        .unwrap()
        .get_alternates(&mut f.base.reg, &f.base.ast);
    f.assert_contains_exactly(
        &alternates,
        &[
            f.base.boolean_type,
            f.base.number_type,
            f.base.bigint_type,
            f.base.string_type,
            f.base.void_type,
            f.base.null_type,
            f.base.symbol_type,
        ],
    );

    // KnownSymbolType extends SymbolType (a ValueType) and is a subtype of `symbol`, so it must NOT
    // be fast-skipped as disjoint from SYMBOL_TYPE, while distinct KnownSymbolTypes stay separate.
    let sym_iterator = KnownSymbolType::new(&mut f.base.reg, &f.base.ast, "Symbol.iterator");
    let sym_async_iterator =
        KnownSymbolType::new(&mut f.base.reg, &f.base.ast, "Symbol.asyncIterator");
    let distinct_known_symbols = f
        .base
        .reg
        .create_union_type(&f.base.ast, &[sym_iterator, sym_async_iterator])
        .to_maybe_union_type(&f.base.reg);
    assert!(distinct_known_symbols.is_some());
    let alternates = distinct_known_symbols
        .unwrap()
        .get_alternates(&mut f.base.reg, &f.base.ast);
    f.assert_contains_exactly(&alternates, &[sym_iterator, sym_async_iterator]);
    assert_eq!(
        f.base
            .reg
            .create_union_type(&f.base.ast, &[sym_iterator, f.base.symbol_type]),
        f.base.symbol_type
    );
    assert_eq!(
        f.base
            .reg
            .create_union_type(&f.base.ast, &[f.base.symbol_type, sym_iterator]),
        f.base.symbol_type
    );

    // Pure ValueTypes and clean concrete InstanceObjectTypes (including boxed wrapper objects) are
    // mutually disjoint regardless of insertion order.
    let value_then_objects = UnionTypeBuilder::new()
        .add_alternate(&mut f.base.reg, &f.base.ast, f.base.string_type)
        .add_alternate(&mut f.base.reg, &f.base.ast, f.base.number_type)
        .add_alternate(&mut f.base.reg, &f.base.ast, f.base.boolean_type)
        .add_alternate(&mut f.base.reg, &f.base.ast, f.base.string_object_type)
        .add_alternate(&mut f.base.reg, &f.base.ast, f.base.number_object_type)
        .add_alternate(&mut f.base.reg, &f.base.ast, f.base.boolean_object_type)
        .add_alternate(&mut f.base.reg, &f.base.ast, f.base_type)
        .add_alternate(&mut f.base.reg, &f.base.ast, f.base.date_type)
        .build(&mut f.base.reg, &f.base.ast)
        .to_maybe_union_type(&f.base.reg);
    let objects_then_values = UnionTypeBuilder::new()
        .add_alternate(&mut f.base.reg, &f.base.ast, f.base.string_object_type)
        .add_alternate(&mut f.base.reg, &f.base.ast, f.base.number_object_type)
        .add_alternate(&mut f.base.reg, &f.base.ast, f.base.boolean_object_type)
        .add_alternate(&mut f.base.reg, &f.base.ast, f.base_type)
        .add_alternate(&mut f.base.reg, &f.base.ast, f.base.date_type)
        .add_alternate(&mut f.base.reg, &f.base.ast, f.base.string_type)
        .add_alternate(&mut f.base.reg, &f.base.ast, f.base.number_type)
        .add_alternate(&mut f.base.reg, &f.base.ast, f.base.boolean_type)
        .build(&mut f.base.reg, &f.base.ast)
        .to_maybe_union_type(&f.base.reg);
    assert!(value_then_objects.is_some());
    let value_then_objects = value_then_objects.unwrap();
    assert_eq!(
        value_then_objects
            .get_alternates(&mut f.base.reg, &f.base.ast)
            .len(),
        8
    );
    TypeSubject::assert_type(value_then_objects).is_equal_to(
        &mut f.base.reg,
        &f.base.ast,
        objects_then_values.unwrap(),
    );
}

// port: UnionTypeBuilderTest#testHoistedLoopInvariants_unresolvedNamedTypesAndTemplateTypes
#[test]
fn test_hoisted_loop_invariants_unresolved_named_types_and_template_types() {
    let mut f = Fixture::set_up();
    let classes = f.create_distinct_instance_types("InvCls", 8);
    let template_t = f.base.reg.create_template_type(&f.base.ast, "T");
    let array_of_t1 =
        f.base
            .reg
            .create_templatized_type(&f.base.ast, f.base.array_type, &[template_t]);
    // Java constructs this one with `new TemplatizedType(...)`, which the port does not expose.
    // createTemplatizedType constructs it the same way: the interner declines the template-bearing
    // argument, so the two `Array<T>` stay distinct instances as in Java.
    let array_of_t2 =
        f.base
            .reg
            .create_templatized_type(&f.base.ast, f.base.array_type, &[template_t]);
    assert_ne!(array_of_t2, array_of_t1);
    let array_of_string =
        f.base
            .reg
            .create_templatized_type(&f.base.ast, f.base.array_type, &[f.base.string_type]);
    let array_of_number =
        f.base
            .reg
            .create_templatized_type(&f.base.ast, f.base.array_type, &[f.base.number_type]);
    let array_of_unknown =
        f.base
            .reg
            .create_templatized_type(&f.base.ast, f.base.array_type, &[f.base.unknown_type]);

    // `Array<T>` is not itself an unknown type, so `altHasTemplateTypes` must prevent Case 7a from
    // merging `(Array<T> | Array<string>)` into `Array<?>`, while deduplicating equal `Array<T>`s.
    let template_and_concrete = UnionTypeBuilder::new()
        .add_alternate(&mut f.base.reg, &f.base.ast, array_of_string)
        .add_alternate(&mut f.base.reg, &f.base.ast, array_of_t1)
        .add_alternate(&mut f.base.reg, &f.base.ast, array_of_t2)
        .add_alternate(&mut f.base.reg, &f.base.ast, template_t)
        .add_alternate(&mut f.base.reg, &f.base.ast, template_t)
        .build(&mut f.base.reg, &f.base.ast)
        .to_maybe_union_type(&f.base.reg);
    assert!(template_and_concrete.is_some());
    let alternates = template_and_concrete
        .unwrap()
        .get_alternates(&mut f.base.reg, &f.base.ast);
    f.assert_contains_exactly(&alternates, &[array_of_string, array_of_t1, template_t]);

    // Combine unresolved NamedTypes, template-bearing types, and Case 7a mid-loop rewrites across
    // resolution.
    f.base.reg.declare_type(
        &f.base.ast,
        Some(&MapBasedScope::empty_scope()),
        "AliasArrayNum",
        array_of_number,
    );
    let deferred_union;
    {
        let mut closer = f.base.reg.get_resolver().open_for_definition();
        let unresolved_alias = f.base.reg.create_named_type(
            &f.base.ast,
            Some(Arc::new(MapBasedScope::empty_scope())),
            "AliasArrayNum",
            "test.js",
            1,
            1,
        );

        let mut builder = UnionTypeBuilder::new();
        for &cls in &classes {
            builder.add_alternate(&mut f.base.reg, &f.base.ast, cls);
        }
        builder
            .add_alternate(&mut f.base.reg, &f.base.ast, unresolved_alias)
            .add_alternate(&mut f.base.reg, &f.base.ast, unresolved_alias)
            .add_alternate(&mut f.base.reg, &f.base.ast, array_of_string)
            .add_alternate(&mut f.base.reg, &f.base.ast, array_of_t1)
            .add_alternate(&mut f.base.reg, &f.base.ast, array_of_t2);

        let built = builder
            .build(&mut f.base.reg, &f.base.ast)
            .to_maybe_union_type(&f.base.reg);
        assert!(built.is_some());
        deferred_union = built.unwrap();
        assert!(!deferred_union.is_resolved(&f.base.reg));
        // Duplicate `unresolvedAlias` (by identity) and `arrayOfT2` (by template equality) are
        // dropped immediately; `unresolvedAlias` defers merging with `arrayOfString` until close.
        assert_eq!(
            deferred_union
                .get_alternates(&mut f.base.reg, &f.base.ast)
                .len(),
            11
        );
        closer.close(&mut f.base.reg, &f.base.ast);
    }

    assert!(deferred_union.is_resolved(&f.base.reg));
    // On resolution, `AliasArrayNum` resolves to `Array<number>` and merges with `Array<string>`
    // into `Array<?>` via Case 7a (resetting hoisted invariants so `Array<T>` stays distinct).
    let alternates = deferred_union.get_alternates(&mut f.base.reg, &f.base.ast);
    assert_eq!(alternates.len(), 10);
    for &cls in &classes {
        assert!(f.list_contains(&alternates, cls));
    }
    assert!(f.list_contains(&alternates, array_of_t1));
    let expected = UnionTypeBuilder::new()
        .add_alternates(&mut f.base.reg, &f.base.ast, &classes)
        .add_alternate(&mut f.base.reg, &f.base.ast, array_of_unknown)
        .add_alternate(&mut f.base.reg, &f.base.ast, array_of_t1)
        .build(&mut f.base.reg, &f.base.ast);
    TypeSubject::assert_type(deferred_union).is_equal_to(&mut f.base.reg, &f.base.ast, expected);
}
