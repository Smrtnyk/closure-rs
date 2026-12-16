## JSTypeColorIdHasherTest (post-call assertions, gate 0.2 (a))

Methods of `com.google.javascript.jscomp.serialization.JSTypeColorIdHasherTest` that, in addition to comparing `labelToColorId`, inspect Java `JSType` objects from `getLastCompiler().getTopScope()` after `testSame(...)`. While replay compares `testFieldsAfter.labelToColorId`, `JSType.isFunctionType()` and `ObjectType.getOwnPropertyNames()` are Java `JSType` state not recorded in any snapshot, so the record is excluded from gate (a) counting and the check is ported as a Rust unit test.

- JSTypeColorIdHasherTest#haveSameIds_anonymousCtorWithAndWithoutPrototypeAccess: after two `testSame` calls (with and without `void B.prototype;`), asserts that `compiler.getTopScope().getSlot("B").getType()` is a function type whose `getOwnPropertyNames()` contains `"prototype"` in the first call and does not contain `"prototype"` in the second, while both calls produce the same hashed `ColorId` for `TARGET` (test lines 475-521)
