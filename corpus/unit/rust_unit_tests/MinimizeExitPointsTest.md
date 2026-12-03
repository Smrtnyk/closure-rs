## MinimizeExitPointsTest (post-call assertions, gate 0.2 (a))

Methods of `com.google.javascript.jscomp.MinimizeExitPointsTest` whose assertions after the hooked call inspect Java-internal state; their records stay in the corpus (input, expected output and the thrown exception's class and message replay) and the post-call checks below are ported as Rust unit tests next to the pass (crates/jscomp/tests/minimize_exit_points_test.rs).

The `_knownBug` method (b/589806379) wraps each hooked `test(js, expected)` call in `assertThrows(RuntimeException.class, ...)` and checks the exception's message and the class of its cause; a Rust panic carries no cause object, so the Rust port checks the message and that it is the internal-error wrapper `Compiler#throwInternalError` puts around the pass's exception.

- MinimizeExitPointsTest#testFoldDestructuringBlockScopedVariables_knownBug: folding an early exit before a destructuring let/const rewrites it to a `var` destructuring declaration, so the Normalize check throws; the RuntimeException's message contains `Normalize constraints violated:\nVar destructuring declaration rewritten` and its cause is an IllegalStateException
