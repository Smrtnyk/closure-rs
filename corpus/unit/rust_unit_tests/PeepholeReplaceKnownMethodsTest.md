## PeepholeReplaceKnownMethodsTest (post-call assertions, gate 0.2 (a))

Methods of `com.google.javascript.jscomp.PeepholeReplaceKnownMethodsTest` that, after the hooked `fold(...)` call, save the compiler's state and restore it into a second `Compiler` made by the test. The records hold the first compiler only. The checks are Rust unit tests in `crates/jscomp/tests/peephole_replace_known_methods_test.rs`.

- PeepholeReplaceKnownMethodsTest#testFoldStringFromCharCodeLoneSurrogate: `x=String.fromCharCode(0xD800)` folds to a string with an unpaired surrogate, and a compiler restored from the saved state prints `x="\ud800";`
- PeepholeReplaceKnownMethodsTest#testFoldStringFromCharCodeNul: `x=String.fromCharCode(0)` folds to a string with U+0000, and a compiler restored from the saved state prints `x="\x00";`
