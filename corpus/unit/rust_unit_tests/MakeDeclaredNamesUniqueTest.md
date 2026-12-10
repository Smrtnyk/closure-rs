## MakeDeclaredNamesUniqueTest (post-call assertions, gate 0.2 (a))

Methods of `com.google.javascript.jscomp.MakeDeclaredNamesUniqueTest` whose post-call assertions inspect `Node.IS_CONSTANT_NAME` boolean properties on output AST nodes via `assertConstantNameFlag`. Ported in `crates/jscomp/tests/make_declared_names_unique_test.rs`.

- MakeDeclaredNamesUniqueTest#testConstRemovingRenameClearsIsConstantNameOnVarAndLet: after const-removing rename of `var CONST`, `@const var c`, and `@const let d`, all three renamed NAME nodes have `IS_CONSTANT_NAME == false`
- MakeDeclaredNamesUniqueTest#testConstRemovingRenamePreservesNamedClassExpressionAndOuterConst: after const-removing rename of named class expressions and `@const` bindings, the renamed inner class names and `c$jscomp$unique_1` have `IS_CONSTANT_NAME == false`
- MakeDeclaredNamesUniqueTest#testConstRemovingRenameRefBeforeDeclaration: after const-removing rename where `c` is referenced before `@const var c`, all occurrences of `c$jscomp$unique_1` have `IS_CONSTANT_NAME == false`
