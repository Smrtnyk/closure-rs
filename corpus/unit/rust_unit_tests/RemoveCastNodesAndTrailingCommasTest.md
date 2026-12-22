## RemoveCastNodesAndTrailingCommasTest (post-call assertions, gate 0.2 (a))

Methods of `com.google.javascript.jscomp.RemoveCastNodesAndTrailingCommasTest` that, after the hooked `test(...)` call, walk the output AST `getLastCompiler().getJsRoot()` and read `Node.hasTrailingComma()` (and `Node.isCast()`) on every node. `Node.isEquivalentTo` ignores the trailing-comma flag, so the records cannot show it. The checks are Rust unit tests in `crates/jscomp/tests/remove_cast_nodes_and_trailing_commas_test.rs`.

- RemoveCastNodesAndTrailingCommasTest#preservesCastsWhenRemoveCastsIsFalse: with removeCasts=false, a CAST node is left and no node has a trailing comma
- RemoveCastNodesAndTrailingCommasTest#preservesTrailingCommasWhenRemoveTrailingCommasIsFalse: with removeTrailingCommas=false, no CAST node is left and the array literal keeps its trailing comma
- RemoveCastNodesAndTrailingCommasTest#stripsTrailingCommasByDefault: no node of a parameter list, array literal, object literal or call has a trailing comma
