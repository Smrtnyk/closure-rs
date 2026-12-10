/*
 * Copyright 2026 The Closure Compiler Authors.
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
// Ported from Closure Compiler (https://github.com/google/closure-compiler), commit ab8910a:
//   test/com/google/javascript/jscomp/ScopeTest.java.

//! Tests for the variable storage in `AbstractScope`, exercised through `Scope`.

use closure_jscomp::{Compiler, scope::ScopeId, var::VarId};
use closure_rhino::ir::IR;
use std::panic::{AssertUnwindSafe, catch_unwind};

struct ScopeTest {
    compiler: Compiler,
    global_scope: ScopeId,
    function_scope: ScopeId,
}

impl ScopeTest {
    // port: ScopeTest#setUp
    fn set_up() -> Self {
        let mut compiler = Compiler::new();
        let name = IR::name(&mut compiler, "f");
        let params = IR::param_list(&mut compiler, &[]);
        let body = IR::block(&mut compiler);
        let function = IR::function(&mut compiler, name, params, body);
        let expr_result = IR::expr_result(&mut compiler, function);
        let script = IR::script_with_children(&mut compiler, &[expr_result]);
        let root = IR::root(&mut compiler, &[script]);
        let global_scope = ScopeId::create_global_scope(&mut compiler, root);
        let function_scope = ScopeId::create_child_scope(&mut compiler, global_scope, function);
        Self {
            compiler,
            global_scope,
            function_scope,
        }
    }

    // port: ScopeTest#declare
    fn declare(&mut self, scope: ScopeId, name: &str) -> VarId {
        let name_node = IR::name(&mut self.compiler, name);
        scope.declare(&mut self.compiler, name, name_node, None)
    }

    // port: ScopeTest#declareN
    fn declare_n(&mut self, scope: ScopeId, count: usize) -> Vec<VarId> {
        let mut vars = Vec::new();
        for i in 0..count {
            let name = format!("v{i}");
            vars.push(self.declare(scope, &name));
        }
        vars
    }

    // port: ScopeTest#newVar
    fn new_var(&mut self, scope: ScopeId, name: &str) -> VarId {
        let name_node = IR::name(&mut self.compiler, name);
        VarId::new(
            &mut self.compiler,
            name,
            Some(name_node),
            scope,
            -1,
            None,
            None,
        )
    }

    // port: ScopeTest#assertVarsInOrder
    fn assert_vars_in_order(&mut self, scope: ScopeId, expected: &[VarId]) {
        assert_eq!(scope.get_var_iterable(&self.compiler), expected);
        assert_eq!(scope.get_all_symbols(&self.compiler), expected);
        assert_eq!(scope.get_var_count(&self.compiler) as usize, expected.len());
        for &v in expected {
            let name = v.get_name(&self.compiler).clone();
            assert_eq!(scope.get_own_slot(&mut self.compiler, &name), Some(v));
            assert!(scope.has_own_slot(&self.compiler, &name));
        }
        assert_eq!(scope.get_own_slot(&mut self.compiler, "notDeclared"), None);
    }

    // port: ScopeTest#assertUndeclareOfUndeclaredVarThrows
    fn assert_undeclare_of_undeclared_var_throws(&mut self, count: usize) {
        let function_scope = self.function_scope;
        let vars = self.declare_n(function_scope, count);
        let not_declared = self.new_var(function_scope, "notDeclared");

        assert!(
            catch_unwind(AssertUnwindSafe(|| {
                function_scope.undeclare(&mut self.compiler, not_declared);
            }))
            .is_err()
        );

        self.assert_vars_in_order(function_scope, &vars);
    }

    /// Checks that mutating the views returned by `get_var_iterable()` or `get_all_symbols()`
    /// does not modify the scope in every tier (in Rust both return owned snapshots).
    // port: ScopeTest#assertVarViewsAreUnmodifiable
    fn assert_var_views_are_unmodifiable(&mut self, count: usize) {
        let function_scope = self.function_scope;
        let vars = self.declare_n(function_scope, count);
        for mut view in [
            function_scope.get_var_iterable(&self.compiler),
            function_scope.get_all_symbols(&self.compiler),
        ] {
            view.remove(0);
        }

        self.assert_vars_in_order(function_scope, &vars);
    }

    // port: ScopeTest#assertReplacingExistingNameKeepsPosition
    fn assert_replacing_existing_name_keeps_position(&mut self, count: usize) {
        let function_scope = self.function_scope;
        let mut vars = self.declare_n(function_scope, count);
        let index = count / 2;
        let name = format!("v{index}");
        let replacement = self.new_var(function_scope, &name);

        function_scope.declare_internal(&mut self.compiler, name, replacement);
        vars[index] = replacement;

        self.assert_vars_in_order(function_scope, &vars);
    }
}

fn panic_message(f: impl FnOnce()) -> String {
    let err = catch_unwind(AssertUnwindSafe(f)).unwrap_err();
    err.downcast_ref::<String>()
        .cloned()
        .unwrap_or_else(|| err.downcast_ref::<&str>().unwrap().to_string())
}

// port: ScopeTest#testDeclare_preservesOrderAndLookupsAcrossStorageTiers
#[test]
fn test_declare_preserves_order_and_lookups_across_storage_tiers() {
    let mut t = ScopeTest::set_up();
    let scope = t.function_scope;
    // Crosses every storage representation: empty, single var, array, and map.
    let mut declared = Vec::new();
    for i in 0..20 {
        t.assert_vars_in_order(scope, &declared);
        let name = format!("v{i}");
        declared.push(t.declare(scope, &name));
    }
    t.assert_vars_in_order(scope, &declared);
}

// port: ScopeTest#testUndeclare_singleVar
#[test]
fn test_undeclare_single_var() {
    let mut t = ScopeTest::set_up();
    let scope = t.function_scope;
    let a = t.declare(scope, "a");

    scope.undeclare(&mut t.compiler, a);

    t.assert_vars_in_order(scope, &[]);
}

// port: ScopeTest#testUndeclare_twoVars_first
#[test]
fn test_undeclare_two_vars_first() {
    let mut t = ScopeTest::set_up();
    let scope = t.function_scope;
    let a = t.declare(scope, "a");
    let b = t.declare(scope, "b");

    scope.undeclare(&mut t.compiler, a);

    t.assert_vars_in_order(scope, &[b]);
}

// port: ScopeTest#testUndeclare_twoVars_second
#[test]
fn test_undeclare_two_vars_second() {
    let mut t = ScopeTest::set_up();
    let scope = t.function_scope;
    let a = t.declare(scope, "a");
    let b = t.declare(scope, "b");

    scope.undeclare(&mut t.compiler, b);

    t.assert_vars_in_order(scope, &[a]);
}

// port: ScopeTest#testUndeclare_arrayTier_firstMiddleLast
#[test]
fn test_undeclare_array_tier_first_middle_last() {
    let mut t = ScopeTest::set_up();
    let scope = t.function_scope;
    let mut vars = t.declare_n(scope, 5);

    let first = vars.remove(0);
    scope.undeclare(&mut t.compiler, first);
    t.assert_vars_in_order(scope, &vars);

    let middle = vars.remove(1);
    scope.undeclare(&mut t.compiler, middle);
    t.assert_vars_in_order(scope, &vars);

    let last = vars.pop().unwrap();
    scope.undeclare(&mut t.compiler, last);
    t.assert_vars_in_order(scope, &vars);
}

// port: ScopeTest#testUndeclare_grownArrayOfLength4_demotesToSingleVar
#[test]
fn test_undeclare_grown_array_of_length4_demotes_to_single_var() {
    let mut t = ScopeTest::set_up();
    let scope = t.function_scope;
    let mut vars = t.declare_n(scope, 3);

    let v0 = vars.remove(0);
    scope.undeclare(&mut t.compiler, v0);
    t.assert_vars_in_order(scope, &vars);
    let v1 = vars.remove(1);
    scope.undeclare(&mut t.compiler, v1);
    t.assert_vars_in_order(scope, &vars);

    // Growing again after the demotion still works.
    vars.push(t.declare(scope, "x"));
    vars.push(t.declare(scope, "y"));
    t.assert_vars_in_order(scope, &vars);
}

// port: ScopeTest#testUndeclare_grownArrayOfLength8_demotesToSingleVar
#[test]
fn test_undeclare_grown_array_of_length8_demotes_to_single_var() {
    let mut t = ScopeTest::set_up();
    let scope = t.function_scope;
    let mut vars = t.declare_n(scope, 5);

    while vars.len() > 1 {
        let last = vars.pop().unwrap();
        scope.undeclare(&mut t.compiler, last);
        t.assert_vars_in_order(scope, &vars);
    }
}

// port: ScopeTest#testUndeclare_mapTier_preservesOrder
#[test]
fn test_undeclare_map_tier_preserves_order() {
    let mut t = ScopeTest::set_up();
    let scope = t.function_scope;
    let mut vars = t.declare_n(scope, 12);

    let removed = vars.remove(5);
    scope.undeclare(&mut t.compiler, removed);

    t.assert_vars_in_order(scope, &vars);
}

// port: ScopeTest#testUndeclareAll_thenRedeclare
#[test]
fn test_undeclare_all_then_redeclare() {
    let mut t = ScopeTest::set_up();
    let scope = t.function_scope;
    let vars = t.declare_n(scope, 10);
    for v in vars {
        scope.undeclare(&mut t.compiler, v);
    }
    t.assert_vars_in_order(scope, &[]);

    let a = t.declare(scope, "a");
    t.assert_vars_in_order(scope, &[a]);
}

// port: ScopeTest#testUndeclareThenDeclareSameName_movesToEnd
#[test]
fn test_undeclare_then_declare_same_name_moves_to_end() {
    let mut t = ScopeTest::set_up();
    let scope = t.function_scope;
    let mut vars = t.declare_n(scope, 4);

    let removed = vars.remove(1);
    scope.undeclare(&mut t.compiler, removed);
    vars.push(t.declare(scope, "v1"));

    t.assert_vars_in_order(scope, &vars);
}

// port: ScopeTest#testDeclareInternal_replacingExistingName_singleVar_keepsPosition
#[test]
fn test_declare_internal_replacing_existing_name_single_var_keeps_position() {
    let mut t = ScopeTest::set_up();
    t.assert_replacing_existing_name_keeps_position(1);
}

// port: ScopeTest#testDeclareInternal_replacingExistingName_arrayTier_keepsPosition
#[test]
fn test_declare_internal_replacing_existing_name_array_tier_keeps_position() {
    let mut t = ScopeTest::set_up();
    t.assert_replacing_existing_name_keeps_position(4);
}

// port: ScopeTest#testDeclareInternal_replacingExistingName_mapTier_keepsPosition
#[test]
fn test_declare_internal_replacing_existing_name_map_tier_keeps_position() {
    let mut t = ScopeTest::set_up();
    t.assert_replacing_existing_name_keeps_position(12);
}

// port: ScopeTest#testVarViews_singleVar_areUnmodifiable
#[test]
fn test_var_views_single_var_are_unmodifiable() {
    let mut t = ScopeTest::set_up();
    t.assert_var_views_are_unmodifiable(1);
}

// port: ScopeTest#testVarViews_arrayTier_areUnmodifiable
#[test]
fn test_var_views_array_tier_are_unmodifiable() {
    let mut t = ScopeTest::set_up();
    t.assert_var_views_are_unmodifiable(4);
}

// port: ScopeTest#testVarViews_mapTier_areUnmodifiable
#[test]
fn test_var_views_map_tier_are_unmodifiable() {
    let mut t = ScopeTest::set_up();
    t.assert_var_views_are_unmodifiable(12);
}

// port: ScopeTest#testUndeclare_nameNotDeclared_singleVar_throws
#[test]
fn test_undeclare_name_not_declared_single_var_throws() {
    let mut t = ScopeTest::set_up();
    t.assert_undeclare_of_undeclared_var_throws(1);
}

// port: ScopeTest#testUndeclare_nameNotDeclared_arrayTier_throws
#[test]
fn test_undeclare_name_not_declared_array_tier_throws() {
    let mut t = ScopeTest::set_up();
    t.assert_undeclare_of_undeclared_var_throws(4);
}

// port: ScopeTest#testUndeclare_nameNotDeclared_mapTier_throws
#[test]
fn test_undeclare_name_not_declared_map_tier_throws() {
    let mut t = ScopeTest::set_up();
    t.assert_undeclare_of_undeclared_var_throws(12);
}

// port: ScopeTest#testUndeclare_emptyScope_throws
#[test]
fn test_undeclare_empty_scope_throws() {
    let mut t = ScopeTest::set_up();
    let scope = t.function_scope;
    let not_declared = t.new_var(scope, "a");

    assert!(
        catch_unwind(AssertUnwindSafe(|| {
            scope.undeclare(&mut t.compiler, not_declared);
        }))
        .is_err()
    );
}

// port: ScopeTest#testDeclareInternal_nameMismatch_throws
#[test]
fn test_declare_internal_name_mismatch_throws() {
    let mut t = ScopeTest::set_up();
    let scope = t.function_scope;
    let a = t.new_var(scope, "a");

    let msg = panic_message(|| {
        scope.declare_internal(&mut t.compiler, "b", a);
    });
    assert!(msg.contains("Var name mismatch"), "{msg}");
}

// port: ScopeTest#testImplicitVars_functionScope
#[test]
fn test_implicit_vars_function_scope() {
    let mut t = ScopeTest::set_up();
    let scope = t.function_scope;
    let arguments = scope.get_own_slot(&mut t.compiler, "arguments");
    let this_var = scope.get_own_slot(&mut t.compiler, "this");
    let super_var = scope.get_own_slot(&mut t.compiler, "super");

    assert!(arguments.is_some());
    assert!(this_var.is_some());
    assert!(super_var.is_some());
    // Implicit vars are created once and then reused.
    assert_eq!(scope.get_own_slot(&mut t.compiler, "arguments"), arguments);
    assert_eq!(scope.get_own_slot(&mut t.compiler, "this"), this_var);
    assert_eq!(scope.get_arguments_var(&mut t.compiler), arguments);
    // Implicit vars are not part of the declared vars.
    assert_eq!(scope.get_var_count(&t.compiler), 0);
    assert!(scope.get_var_iterable(&t.compiler).is_empty());
}

// port: ScopeTest#testImplicitVars_globalScopeHasNone
#[test]
fn test_implicit_vars_global_scope_has_none() {
    let mut t = ScopeTest::set_up();
    let scope = t.global_scope;
    assert_eq!(scope.get_own_slot(&mut t.compiler, "arguments"), None);
    assert_eq!(scope.get_own_slot(&mut t.compiler, "this"), None);
    assert_eq!(scope.get_own_slot(&mut t.compiler, "exports"), None);
}
