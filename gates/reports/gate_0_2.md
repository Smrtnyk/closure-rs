# Gate 0.2 (unit corpus validity, docs/PORTING.md §4.2)

Generated 2026-12-22T00:19:23+0100 by `gates/gate_0_2.sh` (`gates/lib/unit_gate02.py`). Work dir `build/gate02/`.

**Overall: FAIL**

**Ratchet: FAILS** (against `gates/gate_0_2_ratchet.json`, see "Ratchet" below)

Result stamp (records, descriptors, hook stats, jars, JaCoCo jars, JVM flags, replay and helper sources, gate phase code): `c662fdb52316b248f63a4248d8056caa6f3bbd2a9db48f7c489e892dc2c9125b`; identical to the stamp the phases ran under: True.

| Criterion | Result | Measured |
|---|---|---|
| (a) replay 100% | FAIL | 25491/25491 pass, 0 fail, 3 excluded (descriptor-marked), 1075 excluded (post-call not captured), 0 excluded (no verifiable passTrace); exclusions 1078 = 4.06% (cap 3%: EXCEEDED); post state unclassified 1; post-call-assertion methods unclassified 138/1390; records demoted by the no-op vacuity rule 67; postcondition-count mismatches 0; processor identity (passTrace): statuses {'equal': 26569}, mismatch 0, unverified (excluded) 0, missing/incomplete trace files 0; processor leaf check (additional): mismatch 0, statuses {'equal': 15638, 'classDiffers': 6358, 'bothNull': 18}; rule 6 clean |
| (b) records within 2% of hooked calls | PASS | 26569 records vs 26569 hooked (outermost) calls, deviation 0.0000%; 0 classes outside 2% |
| (c) coverage ratio >= 98% | PASS | in-scope src/ (681 files): harness-class original 84.01%, replay 82.83%, ratio 0.9859 (whole suite 93.82%, ratio 0.8829; all of src/, informational: ratio 0.9865); non-harness in-scope classes not in RUST_UNIT_TESTS.md: 0 of 170; RUST_UNIT_TESTS.md fresh: True |
| (d) class-level no-op mutation >= 90% of change-expecting records per pass and per group | FAIL | 28/30 passes, 9/19 groups with change-expecting records reach 90% |
| (e) unrepresentable <= 3% | FAIL | 1081/26569 = 4.07% |

## Ratchet

The state behind the criteria compared with the committed baseline `gates/gate_0_2_ratchet.json` (gates/lib/unit_gate02_ratchet.py): it fails on a replay or other always-required check that fails, a criterion of the baseline's `strictPassing` that fails, an unclassified method, unclassified post state, excluded or unrepresentable record that the baseline does not list, a (d) unit that fails without being listed (or with a new fault), and a listed (d) unit whose rate drops by more than max(0.5 percentage points, one change-expecting record). Verdict: **FAILS**.

Now: criteria passing (b), (c); unclassified post-call-assertion methods 138; records with unclassified post state 1; excluded records 1078; unrepresentable records 1081; failing (d) units 12.

Failures (12):

- record excluded from (a) not in the baseline: PeepholeReplaceKnownMethodsTest#testFoldStringFromCharCodeLoneSurrogate@0 (post-call not captured)
- record excluded from (a) not in the baseline: PeepholeReplaceKnownMethodsTest#testFoldStringFromCharCodeNul@0 (post-call not captured)
- record excluded from (a) not in the baseline: RemoveCastNodesAndTrailingCommasTest#preservesCastsWhenRemoveCastsIsFalse@0 (post-call not captured)
- record excluded from (a) not in the baseline: RemoveCastNodesAndTrailingCommasTest#preservesTrailingCommasWhenRemoveTrailingCommasIsFalse@0 (post-call not captured)
- record excluded from (a) not in the baseline: RemoveCastNodesAndTrailingCommasTest#stripsTrailingCommasByDefault@0 (post-call not captured)
- record excluded from (a) not in the baseline: SerializeAndDeserializeAstTest#serializeAndDeserializeFileOnDiskWithAscii@0 (descriptor-marked)
- record counted in (e) not in the baseline: PeepholeReplaceKnownMethodsTest#testFoldStringFromCharCodeLoneSurrogate@0 (post-call not captured)
- record counted in (e) not in the baseline: PeepholeReplaceKnownMethodsTest#testFoldStringFromCharCodeNul@0 (post-call not captured)
- record counted in (e) not in the baseline: RemoveCastNodesAndTrailingCommasTest#preservesCastsWhenRemoveCastsIsFalse@0 (post-call not captured)
- record counted in (e) not in the baseline: RemoveCastNodesAndTrailingCommasTest#preservesTrailingCommasWhenRemoveTrailingCommasIsFalse@0 (post-call not captured)
- record counted in (e) not in the baseline: RemoveCastNodesAndTrailingCommasTest#stripsTrailingCommasByDefault@0 (post-call not captured)
- record counted in (e) not in the baseline: SerializeAndDeserializeAstTest#serializeAndDeserializeFileOnDiskWithAscii@0 (descriptor-marked, post-call not captured)

Baseline entries no longer recorded or measured (gone, 6; not failures, `--update-baseline` drops them):

- excluded SerializeAndDeserializeAstTest#serializeAndDeserializeFileOnDiskWithUTF16@0
- excluded SerializeAndDeserializeAstTest#testTrailingComma@1
- excluded SerializeAndDeserializeAstTest#testTrailingComma@2
- unrepresentable SerializeAndDeserializeAstTest#serializeAndDeserializeFileOnDiskWithUTF16@0
- unrepresentable SerializeAndDeserializeAstTest#testTrailingComma@1
- unrepresentable SerializeAndDeserializeAstTest#testTrailingComma@2

Baseline update (--grow): applied.

- + excluded PeepholeReplaceKnownMethodsTest#testFoldStringFromCharCodeLoneSurrogate@0 (post-call not captured)
- + excluded PeepholeReplaceKnownMethodsTest#testFoldStringFromCharCodeNul@0 (post-call not captured)
- + excluded RemoveCastNodesAndTrailingCommasTest#preservesCastsWhenRemoveCastsIsFalse@0 (post-call not captured)
- + excluded RemoveCastNodesAndTrailingCommasTest#preservesTrailingCommasWhenRemoveTrailingCommasIsFalse@0 (post-call not captured)
- + excluded RemoveCastNodesAndTrailingCommasTest#stripsTrailingCommasByDefault@0 (post-call not captured)
- + excluded SerializeAndDeserializeAstTest#serializeAndDeserializeFileOnDiskWithAscii@0 (descriptor-marked)
- - excluded SerializeAndDeserializeAstTest#serializeAndDeserializeFileOnDiskWithUTF16@0
- - excluded SerializeAndDeserializeAstTest#testTrailingComma@1
- - excluded SerializeAndDeserializeAstTest#testTrailingComma@2
- + unrepresentable PeepholeReplaceKnownMethodsTest#testFoldStringFromCharCodeLoneSurrogate@0 (post-call not captured)
- + unrepresentable PeepholeReplaceKnownMethodsTest#testFoldStringFromCharCodeNul@0 (post-call not captured)
- + unrepresentable RemoveCastNodesAndTrailingCommasTest#preservesCastsWhenRemoveCastsIsFalse@0 (post-call not captured)
- + unrepresentable RemoveCastNodesAndTrailingCommasTest#preservesTrailingCommasWhenRemoveTrailingCommasIsFalse@0 (post-call not captured)
- + unrepresentable RemoveCastNodesAndTrailingCommasTest#stripsTrailingCommasByDefault@0 (post-call not captured)
- + unrepresentable SerializeAndDeserializeAstTest#serializeAndDeserializeFileOnDiskWithAscii@0 (descriptor-marked, post-call not captured)
- - unrepresentable SerializeAndDeserializeAstTest#serializeAndDeserializeFileOnDiskWithUTF16@0
- - unrepresentable SerializeAndDeserializeAstTest#testTrailingComma@1
- - unrepresentable SerializeAndDeserializeAstTest#testTrailingComma@2

## (a) Replay

Every record-bearing class (253 classes) was replayed through `ReplayMain` with the same JVM flags as `scripts/unit_replay.sh` (no coverage agent), cwd = the recording workspace. Records marked unrepresentable in a descriptor are excluded from the denominator and counted in (e).

**Rule 6 proof.** Replay classpath = `build/upstream-sync/v20261216/unit/jars/unit_support_deploy.jar` + `build/gate02/replay-classes`. All 12154 class entries are listed in `build/gate02/rule6_classpath_entries.txt`. Each entry's name was matched against `Test(\$.*)?\.class$` and each class file's `SourceFile` attribute was parsed and matched against `Test.java$`. Hits by name: 0; hits by SourceFile: 0; class-file parse errors: 0. Allowed (the replay harness's own classes, sources in `oracle/replay/src`): 3. Support jar sha256 `83e0175f223beece2b0bf7bbe67f80f8d028942c2de8b289b6316998aa795c12`.

Independent cross-check: `unzip -Z1` lists 12684 entries of the support jar, and the replay class directory holds 261 class files (all listed in `build/gate02/rule6_unzip_listing.txt`). grep `Test(\$[^/]*)?\.class$` over them: 12 hits in the jar, 0 of them in `com/google/javascript` or `com/google/debugging` (must be 0); 3 hits in replay-classes, all of them the replay harness or helper-compiled classes (0 unexplained, must be 0). The original suite jar `unit_all_tests.jar` is not on the replay classpath.

Not counted as violations, listed for audit:

- third-party library class (not in Closure's namespaces, no source under the reference `test/`): `unit_support_deploy.jar:com/google/protobuf/UnredactedDebugFormatForTest.class (SourceFile UnredactedDebugFormatForTest.java)`
- third-party library class (not in Closure's namespaces, no source under the reference `test/`): `unit_support_deploy.jar:junit/framework/Test.class (SourceFile Test.java)`
- third-party library class (not in Closure's namespaces, no source under the reference `test/`): `unit_support_deploy.jar:junit/extensions/RepeatedTest.class (SourceFile RepeatedTest.java)`
- third-party library class (not in Closure's namespaces, no source under the reference `test/`): `unit_support_deploy.jar:org/junit/Test$None.class (SourceFile Test.java)`
- third-party library class (not in Closure's namespaces, no source under the reference `test/`): `unit_support_deploy.jar:org/junit/Test.class (SourceFile Test.java)`
- third-party library class (not in Closure's namespaces, no source under the reference `test/`): `unit_support_deploy.jar:com/google/common/collect/testing/MapInterfaceTest$1.class (SourceFile MapInterfaceTest.java)`
- third-party library class (not in Closure's namespaces, no source under the reference `test/`): `unit_support_deploy.jar:com/google/common/collect/testing/MapInterfaceTest$IncompatibleKeyType.class (SourceFile MapInterfaceTest.java)`
- third-party library class (not in Closure's namespaces, no source under the reference `test/`): `unit_support_deploy.jar:com/google/common/collect/testing/MapInterfaceTest.class (SourceFile MapInterfaceTest.java)`
- third-party library class (not in Closure's namespaces, no source under the reference `test/`): `unit_support_deploy.jar:com/google/common/collect/testing/SortedMapInterfaceTest.class (SourceFile SortedMapInterfaceTest.java)`
- third-party library class (not in Closure's namespaces, no source under the reference `test/`): `unit_support_deploy.jar:com/google/common/testing/AbstractClassInitializationTest$IsolatedClassLoader.class (SourceFile AbstractClassInitializationTest.java)`
- third-party library class (not in Closure's namespaces, no source under the reference `test/`): `unit_support_deploy.jar:com/google/common/testing/AbstractClassInitializationTest.class (SourceFile AbstractClassInitializationTest.java)`
- third-party library class (not in Closure's namespaces, no source under the reference `test/`): `unit_support_deploy.jar:com/google/common/util/concurrent/testing/AbstractListenableFutureTest.class (SourceFile AbstractListenableFutureTest.java)`

The recording workspace `src/` is byte-identical to the pristine `src/` (diff -rq): True.

## (a) Post-call state, post-call assertions and no-op vacuity

Post-call state (FORMAT.md "Post-call state"): unclassified records 1 by class {"PolymerPassFindExternsTest": 1}; excluded as not captured 1075. Of these, records that replay compares but whose compared value holds library-internal object dumps (protobuf messages, com.google.protobuf.*, com.google.common.*; FORMAT.md rule 1a), demoted from checked to unclassified: {"PolymerPassFindExternsTest": 4}.

Static post-call-assertion audit (gates/lib/unit_postassert_scan.py): 1390 methods, 589 captured, 663 Rust unit test, 6 with a captured claim the records do not support, 138 unclassified (including invalid claims); postcall file schema errors 0; descriptor `postCallAssertions` entries ignored (must move to corpus/unit/postcall/): 0. Classification source: corpus/unit/postcall/<Class>.json (FORMAT.md). Per class: `criteria.a.postCallAssertionAudit.perClass` in gate_0_2.json; per method: build/gate02/postcall_audit_methods.json.

Exclusions (cap 3% of all records): 1078 = 4.06%.

Whole-processor no-op (`--noop-processor`): 7744 counted compiler_test_case records pass (no assertion-type failure). Vacuous classes: InferJSDocInfoTest, GatherGetterAndSetterPropertiesTest, GatherExternPropertiesTest, CheckTemplateParamsTest, ManageClosureUnawareCodeTest, Es6RewriteScriptsToModulesTest; 67 of their records have no replay-checked post-call state or postcondition and are notCaptured (excluded from (a), counted in (e)). Postcondition-count mismatches: 0.

Harness-pass no-op (descriptor `vacuityNoopClass`, class-level NoopAgent): classes rescued from vacuity {"TypeValidatorTest": [["com.google.javascript.jscomp.TypeCheck", 14]], "TypeCheckFunctionCheckTest": [["com.google.javascript.jscomp.TypeCheck", 18]], "MissingProvideTest": [["com.google.javascript.jscomp.CheckClosureImports", 8]], "FunctionTypeBuilderTest": [["com.google.javascript.jscomp.TypeCheck", 2]], "RewriteJsonToModuleTest": [["com.google.javascript.jscomp.RewriteJsonToModule", 7]]}; classes still vacuous although they name one {}; errors [].

Integration api=compile records resolved (not notCaptured): {"capturedClaimVerified": 54, "noPostCallAssertion": 5} by class {"IntegrationTest": 21, "AdvancedOptimizationsIntegrationTest": 8, "ClosureIntegrationTest": 12, "ES2022IntegrationTest": 3, "ClosureUnawareCodeIntegrationTest": 4, "PolymerIntegrationTest": 6, "TranspileOnlyIntegrationTest": 5} (noPostCallAssertion = the static scan flags no assertion after the call; capturedClaimVerified = the method's captured claim via observed.* holds).

## (b) Record count vs hooked calls

Records are counted independently (lines in `corpus/unit/records/*.jsonl.gz`) and compared per class with the hook's outermost-call count in `build/upstream-sync/v20261216/unit/recording/stats`. Total 26569 records vs 26569 outermost hooked calls (deviation 0.0000%); hooked entries at all depths, including nested calls that by design are not recorded: 30009. JVM crashes during recording: 0.


Caveat: the recorder writes exactly one record per outermost hooked call, so this comparison mainly guards against lost or truncated record files. Calls that bypass the hooked harness APIs are neither counted nor recorded (known cases: about 8,000 `printHelper` comparisons in PeepholeFoldConstantsTest; 70 TypeCheckTest tests that use `testClosureTypes*`, `typeCheck(Node)`, `testNameNode` or `TypedScopeCreator` directly). Their effect shows up in (c), not here. The hook counts only when recording is on, so the counts come from the recording run itself.

## (c) Coverage

JaCoCo 0.8.15 from Maven Central: agent `https://repo1.maven.org/maven2/org/jacoco/org.jacoco.agent/0.8.15/org.jacoco.agent-0.8.15-runtime.jar` sha256 `fb5b0036a0899ea97edfa0fc2c7985b55f3f7c5695028163e5e60d4f3cf6075d`; CLI `https://repo1.maven.org/maven2/org/jacoco/org.jacoco.cli/0.8.15/org.jacoco.cli-0.8.15-nodeps.jar` sha256 `d2b74b20b415163c1f53261e7c5ef4445b788327094208ff821e0c2baf9bc8f1`. Agent options (identical in both runs): `includes=com.google.javascript.*:com.google.debugging.*,output=file,append=false`. Both runs are plain `java -javaagent:...` outside Bazel, one JVM per test class, same JVM flags, cwd = recording workspace, classes from `unit_support_deploy.jar`. Original suite = all 430 `*Test` classes via `UnitRecordingMain` with the recording hook off. Lines are counted for source files that exist under the pristine `src/`.

Scope (gate 0.2 (c) 'in-scope src/'): the verdict counts only source files that are in scope under §2, the same test (d) ranks passes with: the directories com/google/javascript/refactoring/, com/google/javascript/jscomp/ant/, com/google/javascript/jscomp/instrumentation/, com/google/javascript/jscomp/lint/ and the files whose simple name starts with J2cl, Polymer, Chrome, Debugger are dropped. 681 in-scope source files, 99034 lines.

| in-scope src/ | covered lines | of 99034 | % |
|---|---:|---:|---:|
| original suite | 92910 | 99034 | 93.82 |
| original suite, harness-based classes only (253: classes with at least one hooked call) | 83202 | 99034 | 84.01 |
| corpus replay | 82031 | 99034 | 82.83 |

Classes that inherit a harness (static class-hierarchy check of the pristine test/ tree, {'bases': ['CompilerTestCase', 'IntegrationTestCase', 'CompilerTypeTestCase'], 'topLevelClassesParsed': 273, 'concreteHarnessClasses': 249}) but produced zero records: non-harness classes, not in the denominator, listed in RUST_UNIT_TESTS.md: ['ClosureReverseAbstractInterpreterTest', 'LinkedFlowScopeTest', 'PolymerBehaviorExtractorTest', 'PolymerClassDefinitionTest', 'SemanticReverseAbstractInterpreterTest', 'TypeTransformationTest', 'TypedAstIntegrationTest'].

Gate measure (in-scope src/): replay / harness-based classes = **0.9859** (threshold 0.98; 81538 replay-covered lines needed, 82031 covered). Whole-suite ratio on in-scope src/ (reported, not the gate): 0.8829. In-scope non-harness test classes: 170, not listed in corpus/unit/RUST_UNIT_TESTS.md: [].

Informational only (not the gate): over all of src/ (752 files, out-of-scope code included) the original suite covers 97794 lines, its harness-based classes 86921, the replay 85749: ratio 0.9865, whole-suite ratio 0.8768. Replay failures under the agent: 3. Original-suite tests not passing in the coverage run: 1 ['com.google.javascript.jscomp.parsing.ParserTest#testParseDeep4'].

Top 30 in-scope src files by lost covered lines (original harness-based classes minus replay):

| file | lines | original | replay | loss |
|---|---:|---:|---:|---:|
| com/google/javascript/jscomp/CompilerOptions.java | 1344 | 1125 | 931 | 194 |
| com/google/javascript/jscomp/NodeUtil.java | 2284 | 2119 | 1930 | 189 |
| com/google/javascript/jscomp/AstValidator.java | 1296 | 1201 | 1076 | 125 |
| com/google/javascript/rhino/testing/TypeSubject.java | 152 | 95 | 0 | 95 |
| com/google/javascript/rhino/testing/NodeSubject.java | 233 | 180 | 100 | 80 |
| com/google/javascript/jscomp/parsing/parser/Scanner.java | 673 | 561 | 514 | 47 |
| com/google/javascript/jscomp/CompilationLevel.java | 115 | 74 | 27 | 47 |
| com/google/javascript/jscomp/WarningLevel.java | 42 | 42 | 0 | 42 |
| com/google/javascript/jscomp/testing/TestExternsBuilder.java | 148 | 144 | 106 | 38 |
| com/google/javascript/jscomp/AbstractCommandLineRunner.java | 1311 | 36 | 0 | 36 |
| com/google/javascript/jscomp/testing/CodeSubTree.java | 32 | 32 | 0 | 32 |
| com/google/javascript/jscomp/SourceFile.java | 412 | 242 | 212 | 30 |
| com/google/javascript/jscomp/JsMessage.java | 346 | 166 | 136 | 30 |
| com/google/javascript/rhino/IR.java | 356 | 301 | 272 | 29 |
| com/google/javascript/jscomp/parsing/IRFactory.java | 2075 | 1847 | 1819 | 28 |
| com/google/javascript/jscomp/JSCompZipFileCache.java | 37 | 28 | 0 | 28 |
| com/google/javascript/jscomp/testing/JSChunkGraphBuilder.java | 49 | 49 | 28 | 21 |
| com/google/javascript/jscomp/testing/ColorSubject.java | 35 | 18 | 0 | 18 |
| com/google/javascript/rhino/Node.java | 1414 | 1224 | 1207 | 17 |
| com/google/javascript/rhino/dtoa/DToA.java | 254 | 230 | 214 | 16 |
| com/google/javascript/jscomp/type/ClosureReverseAbstractInterpreter.java | 36 | 32 | 16 | 16 |
| com/google/javascript/jscomp/DefaultExterns.java | 16 | 16 | 0 | 16 |
| com/google/javascript/jscomp/ShowByPathWarningsGuard.java | 19 | 16 | 2 | 14 |
| com/google/javascript/jscomp/PreprocessorSymbolTable.java | 30 | 18 | 4 | 14 |
| com/google/javascript/jscomp/testing/ScopeSubject.java | 82 | 25 | 12 | 13 |
| com/google/javascript/jscomp/graph/StandardUnionFind.java | 79 | 55 | 42 | 13 |
| com/google/javascript/jscomp/Compiler.java | 2110 | 1478 | 1466 | 12 |
| com/google/javascript/jscomp/testing/TypedVarSubject.java | 11 | 11 | 0 | 11 |
| com/google/javascript/jscomp/ByPathWarningsGuard.java | 23 | 21 | 11 | 10 |
| com/google/javascript/rhino/testing/TestErrorReporter.java | 17 | 8 | 0 | 8 |

## (d) No-op mutation

Attribution of records to passes: Ranking candidates per record, for gate (d) (HARNESS.md "Pass trace and group no-op"). A record of test class T (kind compiler_test_case or type_check) is a record of src pass P when:   1. name convention: P's simple name S is the longest src pass-role class name with      T == S + 'Test', or T starting with S followed by an upper-case letter when the record's      processor dump names P or no src pass-role class at all; or   2. P is the outermost class of a src class named anywhere in the record's processor dump      (class/object/unrepresentable/classRef) where that class or P has a pass role,      excluding harness wrappers (PeepholeOptimizationsPass, PhaseOptimizer, CombinedCompilerPass); or   3. kind type_check: P = TypeCheck (TypeCheckTestCase runs TypeCheck). When rule 1 applies (the test class is named after P, prefix form included, with the name-prefix fix) the record is a record of P only; members of the type-check unit {TypedScopeCreator, TypeInferencePass, TypeCheck} count as the unit (unit_key). Per record the map also keeps whether rule 1 applied ("named") and the record's passTrace (FORMAT.md "passTrace") mapped through unit_key ("trace"), which d_units uses to attribute records to the ranked passes and groups. Integration records test whole pipelines and are not attributed to a pass.

Ranking: the 30 in-scope passes with the most change-expecting records. in-scope passes (docs/PORTING.md §2 out-of-scope packages and J2cl*/Polymer*/Chrome*/Debugger* classes excluded, in_scope_src) by change-expecting records: Gate 0.2 (d), FORMAT.md "Change-expecting records": the record expects   - an output AST different from its input: the input and the expected output, parsed in the     record's language mode, are not isEquivalentTo (no normalization; a text-only difference is     no-change; a record whose comparison could not be made counts as change-expecting); or   - a diagnostic (unchanged); or   - a postcondition whose expected value differs from the value observed on the parsed,     unprocessed input (whole-processor no-op replay; a record whose comparison could not be made     counts as change-expecting). Integration records (never attributed to a pass) count as change-expecting, as before.

Mutation: class-level: oracle/replay/agent NoopAgent rewrites the pass class's entry points at load time. For each pass, every class holding records of the pass was replayed under the agent (`-javaagent:noop-agent.jar=<FQCN>`). A record counts as failed when it fails with an assertion-type failure under mutation and passed in (a); crashes of test-side code never count. The rate is over change-expecting records; records that expect no change are reported and are expected to pass. A pass whose entry points the agent never rewrote fails, and so does a pass with a loaded pass-role class under P that has no REWROTE line (declared or synthesized for an inherited entry point), unless every executable entry point of that class is inherited from a method with a REWROTE line (such classes are listed in brackets as covered).

| pass | change-expecting | failed | rate | no-change records | no-change failing | entry points rewritten | loaded pass classes not rewritten | >= 90% |
|---|---:|---:|---:|---:|---:|---|---|---|
| TypeCheck (unit: TypedScopeCreator, TypeInferencePass, TypeCheck) | 1676 | 79 | 4.7% | 1909 | 1803 | 15 | 0 [covered: TypedScopeCreator$ClassScopeBuilder, TypedScopeCreator$FunctionScopeBuilder, TypedScopeCreator$NormalScopeBuilder] | NO |
| PeepholeFoldConstants | 1227 | 1220 | 99.4% | 510 | 0 | 1 | 0 | yes |
| PeepholeReplaceKnownMethods | 588 | 586 | 99.7% | 318 | 0 | 1 | 0 | yes |
| RemoveUnusedCode | 734 | 726 | 98.9% | 561 | 1 | 1 | 0 | yes |
| PeepholeRemoveDeadCode | 429 | 429 | 100.0% | 204 | 1 | 1 | 0 | yes |
| PeepholeMinimizeConditions | 215 | 215 | 100.0% | 181 | 0 | 1 | 0 | yes |
| PeepholeSubstituteAlternateSyntax | 140 | 140 | 100.0% | 115 | 0 | 1 | 0 | yes |
| Es6NormalizeClasses | 0 | 0 | 0.0% | 0 | 0 | 0 | 0 | NO |
| MinimizeExitPoints | 90 | 88 | 97.8% | 53 | 1 | 1 | 0 | yes |
| PureFunctionIdentifier | 310 | 310 | 100.0% | 172 | 2 | 2 | 0 | yes |
| InlineFunctions | 297 | 296 | 99.7% | 166 | 2 | 1 | 0 | yes |
| CheckConformance | 290 | 275 | 94.8% | 289 | 1 | 3 | 0 | yes |
| ClosureRewriteModule | 260 | 251 | 96.5% | 24 | 3 | 1 | 0 | yes |
| RescopeGlobalSymbols | 260 | 257 | 98.8% | 67 | 0 | 1 | 0 | yes |
| ReplaceMessages | 259 | 259 | 100.0% | 2 | 0 | 5 | 0 | yes |
| InlineAndCollapseProperties | 243 | 238 | 97.9% | 53 | 3 | 1 | 0 | yes |
| Es6RewriteModules | 241 | 237 | 98.3% | 9 | 9 | 3 | 0 | yes |
| CheckAccessControls | 232 | 232 | 100.0% | 223 | 0 | 3 | 0 | yes |
| ConvertToTypedInterface | 220 | 220 | 100.0% | 80 | 0 | 1 | 0 | yes |
| VariableReferenceCheck | 207 | 207 | 100.0% | 214 | 0 | 1 | 0 | yes |
| InlineVariables | 189 | 188 | 99.5% | 146 | 0 | 1 | 0 | yes |
| OptimizeParameters | 169 | 169 | 100.0% | 189 | 0 | 2 | 0 | yes |
| Normalize | 168 | 160 | 95.2% | 84 | 1 | 1 | 0 | yes |
| StripCode | 168 | 168 | 100.0% | 24 | 0 | 1 | 0 | yes |
| Es6RewriteClass | 152 | 152 | 100.0% | 1 | 1 | 3 | 0 | yes |
| DeadAssignmentsElimination | 146 | 146 | 100.0% | 131 | 0 | 5 | 0 | yes |
| Es6RewriteDestructuring | 146 | 146 | 100.0% | 1 | 1 | 3 | 0 | yes |
| ScopedAliases | 143 | 143 | 100.0% | 0 | 0 | 1 | 0 | yes |
| CheckJSDoc | 141 | 141 | 100.0% | 162 | 0 | 2 | 0 | yes |
| MakeDeclaredNamesUnique | 135 | 135 | 100.0% | 43 | 1 | 8 | 0 | yes |

### (d) Groups

Measurement units: Measurement units (HARNESS.md "Pass trace and group no-op") over the 30 ranked passes R:   - a record whose test class is named after a pass (compute_pass_map rule 1) belongs to that pass     only (when it is ranked);   - otherwise the record belongs to the ranked passes whose entry points its passTrace shows     executing; if its trace shows none, to its ranked candidates (no record leaves the measurement);   - one ranked pass -> that pass; two or more -> that group, no-op'd jointly (NoopAgent A;B;C);   - the type-check unit {TypedScopeCreator, TypeInferencePass, TypeCheck} is one ranked pass, no-op'd     jointly; TypeCheck alone is measured on the unit's records for information only. Returns a list of {key, kind (pass|group|info), label, dir, members, records {class: [index]}}.

Change-expecting facts: code comparison statuses {"different (JSDoc compared)": 8262, "equivalent (JSDoc compared)": 7118, "equivalent": 1626, "different": 2426, "equivalent (no languageIn: CompilerOptions default) (JSDoc c": 24, "different (no languageIn: CompilerOptions default) (JSDoc co": 40, "error: java.lang.IllegalStateException: parse error: JSC_PAR": 6}; postcondition comparison statuses {"differs": 456, "equal": 168}.

Each group is no-op'd jointly (`-javaagent:noop-agent.jar=A;B;C`). A group whose records all expect no change is reported and not judged.

| group | change-expecting | failed | rate | no-change records | no-change failing | classes | members without a REWROTE line (reported) | loaded pass classes not rewritten | >= 90% |
|---|---:|---:|---:|---:|---:|---|---|---|---|
| {ClosureRewriteModule, Es6NormalizeClasses, MakeDeclaredNamesUnique, Normalize, ScopedAliases, TypeCheck} | 24 | 0 | 0.0% | 2 | 2 | Es6ExtractClassesTest | MakeDeclaredNamesUnique | 0 | NO |
| {ClosureRewriteModule, ScopedAliases} | 8 | 0 | 0.0% | 10 | 0 | MissingProvideTest | 0 | 0 | NO |
| {ClosureRewriteModule, ScopedAliases, TypeCheck} | 1 | 1 | 100.0% | 18 | 18 | JSTypeColorIdHasherTest, SerializeAndDeserializeAstTest | 0 | 0 | yes |
| {Es6NormalizeClasses, Es6RewriteClass, Es6RewriteDestructuring, Es6RewriteModules, InlineAndCollapseProperties, MakeDeclaredNamesUnique, Normalize} | 7 | 0 | 0.0% | 0 | 0 | CollapsePropertiesTest | Es6RewriteClass, Es6RewriteDestructuring | 0 | NO |
| {Es6NormalizeClasses, Es6RewriteClass, Es6RewriteDestructuring, MakeDeclaredNamesUnique, Normalize} | 167 | 0 | 0.0% | 11 | 11 | Es6TranspilationIntegrationTest | Es6RewriteClass, Es6RewriteDestructuring | 0 | NO |
| {Es6NormalizeClasses, Es6RewriteClass, Es6RewriteDestructuring, MakeDeclaredNamesUnique, Normalize, TypeCheck} | 6 | 0 | 0.0% | 0 | 0 | Es6TranspilationIntegrationTest | Es6RewriteClass, Es6RewriteDestructuring | 0 | NO |
| {Es6NormalizeClasses, Es6RewriteModules, InlineAndCollapseProperties, MakeDeclaredNamesUnique, Normalize} | 2 | 2 | 100.0% | 0 | 0 | CollapsePropertiesAndModuleRewritingTest | MakeDeclaredNamesUnique | 0 | yes |
| {Es6NormalizeClasses, InlineAndCollapseProperties, MakeDeclaredNamesUnique, Normalize} | 502 | 493 | 98.2% | 234 | 234 | AggressiveInlineAliasesTest, CollapsePropertiesTest | 0 | 0 | yes |
| {Es6NormalizeClasses, InlineAndCollapseProperties, MakeDeclaredNamesUnique, Normalize, TypeCheck} | 39 | 0 | 0.0% | 13 | 13 | InlineAliasesTest | MakeDeclaredNamesUnique | 0 | NO |
| {Es6NormalizeClasses, MakeDeclaredNamesUnique, Normalize} | 3 | 3 | 100.0% | 0 | 0 | Es6RewriteClassExtendsExpressionsTest | MakeDeclaredNamesUnique | 0 | yes |
| {Es6NormalizeClasses, MakeDeclaredNamesUnique, Normalize, TypeCheck} | 291 | 0 | 0.0% | 13 | 13 | Es6RewriteClassExtendsExpressionsTest, RewriteClassMembersTest | MakeDeclaredNamesUnique | 0 | NO |
| {Es6RewriteDestructuring, MakeDeclaredNamesUnique, Normalize, TypeCheck} | 10 | 0 | 0.0% | 0 | 0 | MultiPassTest | MakeDeclaredNamesUnique | 0 | NO |
| {InlineFunctions, MakeDeclaredNamesUnique, Normalize, PeepholeFoldConstants, PeepholeMinimizeConditions, PeepholeRemoveDeadCode, PeepholeReplaceKnownMethods, PeepholeSubstituteAlternateSyntax, TypeCheck} | 1 | 1 | 100.0% | 0 | 0 | MultiPassTest | MakeDeclaredNamesUnique | 0 | yes |
| {InlineVariables, MakeDeclaredNamesUnique, Normalize, PeepholeFoldConstants, PeepholeMinimizeConditions, PeepholeRemoveDeadCode, PeepholeReplaceKnownMethods, PeepholeSubstituteAlternateSyntax, TypeCheck} | 3 | 3 | 100.0% | 0 | 0 | MultiPassTest | MakeDeclaredNamesUnique | 0 | yes |
| {MakeDeclaredNamesUnique, MinimizeExitPoints, Normalize, PeepholeFoldConstants, PeepholeMinimizeConditions, PeepholeRemoveDeadCode, PeepholeReplaceKnownMethods, PeepholeSubstituteAlternateSyntax} | 0 | 0 | n/a | 1 | 0 | PeepholeIntegrationTest | MakeDeclaredNamesUnique | 0 | not judged |
| {MakeDeclaredNamesUnique, MinimizeExitPoints, Normalize, PeepholeFoldConstants, PeepholeMinimizeConditions, PeepholeRemoveDeadCode, PeepholeReplaceKnownMethods, PeepholeSubstituteAlternateSyntax, PureFunctionIdentifier} | 228 | 227 | 99.6% | 47 | 0 | PeepholeIntegrationTest | MakeDeclaredNamesUnique | 0 | yes |
| {MakeDeclaredNamesUnique, Normalize} | 6 | 0 | 0.0% | 0 | 0 | Es6TranspilationIntegrationTest | 0 | 0 | NO |
| {MakeDeclaredNamesUnique, Normalize, RemoveUnusedCode, TypeCheck} | 4 | 4 | 100.0% | 0 | 0 | MultiPassTest | MakeDeclaredNamesUnique | 0 | yes |
| {MakeDeclaredNamesUnique, Normalize, TypeCheck} | 4 | 0 | 0.0% | 0 | 0 | Es6TemplateLiteralsTest, MultiPassTest | MakeDeclaredNamesUnique | 0 | NO |
| {TypeCheck, ConvertToTypedInterface} | 2 | 2 | 100.0% | 0 | 0 | SuggestConstTypesTest | 0 | 0 | yes |

TypeCheck alone (information, not part of the verdict): 1392/1676 change-expecting records fail (83.1%); 1909 no-change records, 101 of them failing.

### (d) Surviving change-expecting records by cause (informational, not part of the verdict)

A surviving record is change-expecting, passed in (a), and did not fail with an assertion-type failure under the class-level no-op of the pass. Each survivor gets the first matching cause:

- `crash-not-counted`: the record failed under mutation, but not with an assertion-type failure (never counted as caught).
- `pass-not-reached-in-class`: no record of the pass in this class fails under mutation (the class's replay never reaches the pass).
- `postcondition-not-replayed`: the record has postconditions but replay did not run as many as were recorded (the postcondition-count rule does not hold for it).
- `postcondition-asserts-empty`: change-expecting only through its postcondition: the output is unchanged, no diagnostic is expected, the replayed postcondition still holds under the no-op, and the postcondition's captured expected value is an empty list (a no-op passes it by construction).
- `noop-passable-postcondition`: change-expecting only through its postcondition: the output is unchanged, no diagnostic is expected, and the replayed postcondition still holds under the no-op (no empty-list capture found).
- `co-attributed-multi-pass`: the record's processor runs more than one attributed pass; the other pass(es) still produce the expected result.
- `diagnostic-expected`: the expected diagnostic is still reported with the pass a no-op (it comes from code other than the pass class).
- `output-only`: the expected output differs textually from the input, yet the no-op output still compares equal (includes text-only differences).

| pass | survivors | crash-not-counted | pass-not-reached-in-class | postcondition-not-replayed | postcondition-asserts-empty | noop-passable-postcondition | co-attributed-multi-pass | diagnostic-expected | output-only | classes holding most survivors |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| TypeCheck | 1597 | 1596 | 1 | 0 | 0 | 0 | 0 | 0 | 0 | TypeCheckTest (935), TypeCheckNoTranspileTest (358), TypeCheckBugsAndIssuesTest (47) |
| PeepholeFoldConstants | 7 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 7 | PeepholeFoldConstantsTest (7) |
| PeepholeReplaceKnownMethods | 2 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 2 | PeepholeReplaceKnownMethodsTest (2) |
| RemoveUnusedCode | 8 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 8 | RemoveUnusedCodeTest (8) |
| MinimizeExitPoints | 2 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 2 | MinimizeExitPointsTest (2) |
| InlineFunctions | 1 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 1 | InlineFunctionsTest (1) |
| CheckConformance | 15 | 0 | 0 | 0 | 0 | 0 | 0 | 15 | 0 | CheckConformanceTest (15) |
| ClosureRewriteModule | 9 | 0 | 0 | 0 | 0 | 0 | 0 | 9 | 0 | ClosureRewriteModuleTest (9) |
| RescopeGlobalSymbols | 3 | 0 | 0 | 0 | 0 | 0 | 0 | 3 | 0 | RescopeGlobalSymbolsTest (3) |
| InlineAndCollapseProperties | 5 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 5 | InlineAndCollapsePropertiesTest (5) |
| Es6RewriteModules | 4 | 1 | 0 | 0 | 0 | 0 | 0 | 3 | 0 | Es6RewriteModulesTest (2), Es6RewriteModulesWithGoogInteropTest (1), Es6RewriteModulesBeforeTypeCheckingTest (1) |
| InlineVariables | 1 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 1 | InlineVariablesTest (1) |
| Normalize | 8 | 6 | 0 | 0 | 0 | 0 | 0 | 0 | 2 | NormalizeTest (8) |

## (e) Unrepresentable records

Definition: records with a non-empty recorder-level `unrepresentable` list, or an {"unrepresentable":...} placeholder in any section (processor, options, testFields, testFieldsAfter, expected, harness), or marked unrepresentable in their descriptor, or whose post-call assertions are not captured (replay post state notCaptured, or postCallAssertions out_of_scope). 1081 of 26569 records = 4.07% (limit 3%).

Records with a placeholder, by section: {"expected": 24}. Listed-or-marked only (the pre-round-1 definition): 28. Consistency: records with a placeholder but an empty `unrepresentable` list: 0 (must be 0).

| class | records | recorder-level | descriptor-marked | post-call not captured | sections | recorder-level failing replay | main reasons |
|---|---:|---:|---:|---:|---|---:|---|
| TypedScopeCreatorTest | 357 | 0 | 0 | 357 |  | 0 | post-call assertions not captured: post-call assertions ported as a Rust unit test: after the hooked call it asserts the JSType of labeled or located AST nodes (getLabeledStatement(..).statementN (94); post-call assertions not captured: post-call assertions ported as a Rust unit test: after the hooked call it asserts the JSType attached to AST nodes found by findNameType/findTokenType (a walk o (9 |
| AstValidatorTest | 124 | 0 | 0 | 124 |  | 0 | post-call assertions not captured: post-call assertions ported as a Rust unit test: each testFeatureValidation call (test lines 1833-1844) runs valid(code) (testSame; its lastCheckViolationMessag (74); post-call assertions not captured: post-call assertions ported as a Rust unit test: after its testSame calls (whose lastCheckViolationMessages assertions are compared by replay, testFieldsAfter.l (4 |
| SerializeAndDeserializeAstTest | 86 | 0 | 3 | 86 |  | 0 | post-call assertions not captured: post-call assertions ported as a Rust unit test: the hooked call is the super.test inside toInputStream; after it, testAndReturnResult and run deserialize the T (84); post-call assertions not captured: post-call assertions ported as a Rust unit test: the hooked call is the super.testNoWarning inside runWithoutExpected; after it, run deserializes the TypedAst w (2 |
| InferJSDocInfoTest | 54 | 0 | 0 | 54 |  | 0 | post-call assertions not captured: post-call assertions not captured (method unclassified): FORMAT.md "Post-call snapshot" compiler.typeJSDoc (Review fixer round 1): the method asserts the JSDoc  (53); post-call assertions not captured: vacuous class: every counted record passes with the whole processor replaced by a no-op, and this record has no replay-checked post-call state or postcondition (1) |
| TypeCheckTest | 44 | 0 | 0 | 44 |  | 0 | post-call assertions not captured: type_check observed_only: the test's assertions on the returned TypeCheckResult are not recorded (44) |
| RemoveUnusedCodeTest | 37 | 0 | 0 | 37 |  | 0 | post-call assertions not captured: post-call assertions ported as a Rust unit test: the only statements the scan takes for post-call assertions are calls of PolyfillRemovalTester.addPolyfill, who (25); post-call assertions not captured: post-call assertions ported as a Rust unit test: the statements the scan takes for post-call assertions (22) are the PolyfillRemovalTester builder calls expectS (1 |
| GatherGetterAndSetterPropertiesTest | 36 | 0 | 0 | 36 |  | 0 | post-call assertions not captured: vacuous class: every counted record passes with the whole processor replaced by a no-op, and this record has no replay-checked post-call state or postcondition (33); post-call assertions not captured: post-call assertions not captured (method unclassified) (3) |
| CheckConformanceTest | 30 | 0 | 0 | 30 |  | 0 | post-call assertions not captured: post-call assertions not captured (method unclassified) (30) |
| CheckTemplateParamsTest | 29 | 0 | 0 | 29 |  | 0 | post-call assertions not captured: vacuous class: every counted record passes with the whole processor replaced by a no-op, and this record has no replay-checked post-call state or postcondition (29) |
| ManageClosureUnawareCodeTest | 23 | 0 | 0 | 23 |  | 0 | post-call assertions not captured: vacuous class: every counted record passes with the whole processor replaced by a no-op, and this record has no replay-checked post-call state or postcondition (3); post-call assertions not captured: post-call assertions ported as a Rust unit test: Test method at source line 458. The method calls doTest (source lines 108-128). After its first test(js, expect (2); |
| NormalizeTest | 16 | 0 | 0 | 16 |  | 0 | post-call assertions not captured: post-call assertions ported as a Rust unit test: asserts Node.IS_CONSTANT_NAME on name nodes of the output AST (getLastCompiler().getRoot()); no postCall key or (16) |
| Es6ConvertSuperTest | 16 | 0 | 0 | 16 |  | 0 | post-call assertions not captured: post-call assertions ported as a Rust unit test: after test() (enableTypeCheck + replaceTypesWithColors, multistage) asserts with assertNode(...).hasColorThat() (16) |
| ColorFindPropertyReferencesTest | 16 | 0 | 0 | 16 |  | 0 | post-call assertions not captured: post-call assertions ported as a Rust unit test: assertThatUsesOf(name) maps each use site of PropertyClustering.getUseSites() (Node -> ColorGraphNode) to the l (15); post-call assertions not captured: post-call assertions ported as a Rust unit test: asserts flattener.created (the LinkedHashSet<Color> passed to StubColorGraphNodeFactory.createNode) containsExa (1 |
| ClosureRewriteModuleTest | 13 | 10 | 0 | 13 | expected 10 | 0 | post-call assertions not captured: postconditions: the original call ran 1, the selected case replays 0 (10); expected.postconditions[*]: postcondition lambda com.google.javascript.jscomp.ClosureRewriteModuleTest$$Lambda (10); post-call assertions not captured: post-call assertions ported as a Rust unit test: after testGoogRequireDynamic() asserts on the module$exports$a$b$c NAME node in the secon |
| GenerateExportsTest | 12 | 12 | 0 | 12 | expected 12 | 0 | post-call assertions not captured: postconditions: the original call ran 1, the selected case replays 0 (12); expected.postconditions[*]: postcondition lambda com.google.javascript.jscomp.GenerateExportsTest$$Lambda (12) |
| ColorGraphBuilderTest | 12 | 0 | 0 | 12 |  | 0 | post-call assertions not captured: post-call assertions ported as a Rust unit test: after the hooked testSame inside createBuilderIncludingCode, the test builds a ColorGraphBuilder from the Color (12) |
| IntegrationTest | 11 | 1 | 0 | 10 |  | 0 | post-call assertions not captured: post-call assertions not captured (method unclassified) (6); post-call assertions not captured: integration compile: the test's assertions on the returned compiler are not recorded (3); post-call assertions not captured: post-call assertions ported as a Rust unit test: asserts on Node.getOriginalQualifiedName()/getOriginalName() of a GETPROP in the compiled AST ( |
| Es6RewriteClassTest | 10 | 0 | 0 | 10 |  | 0 | post-call assertions not captured: post-call assertions ported as a Rust unit test: after the hooked call (reached through the helper testAndReturnAsts, Es6RewriteClassTest.java:3460-3466, which  (5); post-call assertions not captured: post-call assertions ported as a Rust unit test: after test() asserts Color objects that ConvertTypesToColors and the multistage TypedAST round trip attach to n (5) |
| Es6RewriteDestructuringTest | 10 | 0 | 0 | 10 |  | 0 | post-call assertions not captured: post-call assertions ported as a Rust unit test: asserts the Color objects (StandardColors constants, ColorRegistry colors, color identity with another node) on (6); post-call assertions not captured: post-call assertions not captured: captured claim does not hold: record 48: outcome claim needs a non-assertion exception with a message (3); post-call assertions n |
| AdvancedOptimizationsIntegrationTest | 10 | 0 | 0 | 10 |  | 0 | post-call assertions not captured: post-call assertions ported as a Rust unit test: after the fourth test() call (record 3) asserts the Java exception chain of the RuntimeException that assertThr (4); post-call assertions not captured: integration compile: the test's assertions on the returned compiler are not recorded (4); post-call assertions not captured: post-call assertions ported as a Rust u |
| ReferenceCollectorTest | 10 | 0 | 0 | 10 |  | 0 | post-call assertions not captured: post-call assertions ported as a Rust unit test: asserts Reference.getBasicBlock().getRoot() (BasicBlock graph objects) inside the Behavior callback; postCall.p (4); post-call assertions not captured: post-call assertions ported as a Rust unit test: asserts the list of names the test's anonymous Behavior collects in afterVisitNode (the node name of every non- (3) |
| RewriteAsyncIterationTest | 9 | 0 | 0 | 9 |  | 0 | post-call assertions not captured: post-call assertions ported as a Rust unit test: asserts output-AST Colors after each hooked call: the wrapper reference, NEW expression and inner generator cal (4); post-call assertions not captured: post-call assertions ported as a Rust unit test: asserts tokens and Colors of the generated for-await temporaries (tempIterator, makeAsyncIterator call, next()  (4) |
| PeepholeFoldConstantsTest | 8 | 0 | 0 | 8 |  | 0 | post-call assertions not captured: post-call assertions not captured (method unclassified): assertSameResults/assertNotSameResults compare printed JS source strings (output code, a neutral value, (6); post-call assertions not captured: post-call assertions ported as a Rust unit test: walks the output AST with Node accessors (isTemplateLit, getChildCount, getCookedString, getRawString, isTempla (2) |
| Es6TranspilationIntegrationTest | 6 | 0 | 0 | 6 |  | 0 | post-call assertions not captured: post-call assertions not captured: captured claim does not hold: record 83: postCall.compiler.injectedLibraries not in its postCall snapshot (6) |
| RewriteAsyncFunctionsTest | 6 | 0 | 0 | 6 |  | 0 | post-call assertions not captured: post-call assertions ported as a Rust unit test: asserts the Color objects (class instance colors, A.prototype.m's color, registry ARGUMENTS color, StandardColo (5); post-call assertions not captured: post-call assertions not captured (method unclassified) (1) |
| InlineFunctionsTest | 5 | 0 | 0 | 5 |  | 0 | post-call assertions not captured: post-call assertions not captured (method unclassified) (2); post-call assertions not captured: post-call assertions ported as a Rust unit test: after test() (InlineFunctionsTest.java:5992-6042) walks getLastCompiler().getJsRoot() and asserts Node.getLinen (1); post-call assertions not captured: post-call assertions ported as a Rust unit test: after test() (Inlin |
| Es6RewriteGeneratorsTest | 5 | 0 | 0 | 5 |  | 0 | post-call assertions not captured: post-call assertions ported as a Rust unit test: after the hooked call (reached through the helper testAndReturnBodyForNumericGenerator, Es6RewriteGeneratorsTes (5) |
| ClosureUnawareCodeIntegrationTest | 5 | 0 | 0 | 5 |  | 0 | post-call assertions not captured: post-call assertions ported as a Rust unit test: asserts JSDocInfo and non-JSDoc comment objects attached to nodes of the compiled AST (lastCompiler.getRoot()), (3); post-call assertions not captured: post-call assertions not captured: captured claim does not hold: record 8: postCall.compiler.injectedLibraries not in its postCall snapshot (1); post-call assertion |
| OptimizeCallsTest | 5 | 0 | 0 | 5 |  | 0 | post-call assertions not captured: post-call assertions ported as a Rust unit test: Source lines 182-214: after test(...) it copies references.getNameReferences() (the OptimizeCalls.ReferenceMap  (1); post-call assertions not captured: post-call assertions ported as a Rust unit test: Source lines 321-345: after test(...) it takes getNameReferences().get("obj") (asserted non-null) and calls the (1) |
| InlineAndCollapsePropertiesTest | 4 | 0 | 0 | 4 |  | 0 | post-call assertions not captured: post-call assertions not captured (method unclassified): rust_unit_test (category exception) once crates/ has a Rust port '// port: InlineAndCollapsePropertiesT (2); post-call assertions not captured: post-call assertions not captured (method unclassified) (1); post-call assertions not captured: post-call assertions ported as a Rust unit test: asserts source file |
| ProcessClosurePrimitivesTest | 4 | 0 | 0 | 4 |  | 0 | post-call assertions not captured: post-call assertions ported as a Rust unit test: asserts JSTypeRegistry.isForwardDeclaredType(name) on getLastCompiler().getTypeRegistry() (test lines 152-169), (3); post-call assertions not captured: post-call assertions ported as a Rust unit test: asserts JSTypeRegistry.isForwardDeclaredType(name) on getLastCompiler().getTypeRegistry() (test lines 103-108), (1) |
| JSTypeColorIdHasherTest | 4 | 0 | 0 | 4 |  | 0 | post-call assertions not captured: post-call assertions ported as a Rust unit test: in addition to comparing labelToColorId across both testSame calls (which replay checks via testFieldsAfter.lab (4) |
| CollapseAnonymousFunctionsTest | 4 | 0 | 0 | 4 |  | 0 | post-call assertions not captured: post-call assertions ported as a Rust unit test: checkState that the NAME nodes `f` (function name, and in the second call the called name) in getLastCompiler() (4) |
| PolymerPassFindExternsTest | 4 | 0 | 0 | 4 |  | 0 | post-call assertions not captured: post-call state ported as a Rust unit test: lines 134-140 assert on the Node objects findExternsCallback.getPolymerElementProps() returns: the list size and, pe (1); post-call assertions not captured: post-call state ported as a Rust unit test: lines 104-110 assert on the Node findExternsCallback.getPolymerElementExterns() returns: not null, Node.isVar(), get (1) |
| PeepholeRemoveDeadCodeTest | 3 | 0 | 0 | 3 |  | 0 | post-call assertions not captured: post-call assertions not captured (method unclassified) (3) |
| ClosureExportTypeClassifierTest | 3 | 0 | 0 | 3 |  | 0 | post-call assertions not captured: post-call assertions ported as a Rust unit test: after the hooked testError(MIXED_MODULE_TYPE) the test passes the a.b module's ModuleMetadata#rootNode() (its S (2); post-call assertions not captured: post-call assertions ported as a Rust unit test: after the hooked testSame the test passes the a.b module's ModuleMetadata#rootNode() (its SCRIPT node, a module (1) |
| MakeDeclaredNamesUniqueTest | 3 | 0 | 0 | 3 |  | 0 | post-call assertions not captured: post-call assertions ported as a Rust unit test: after test() walks getLastCompiler().getJsRoot() via assertConstantNameFlag() to assert Node.IS_CONSTANT_NAME b (3) |
| ES2022IntegrationTest | 3 | 0 | 0 | 3 |  | 0 | post-call assertions not captured: integration compile: the test's assertions on the returned compiler are not recorded (2); post-call assertions not captured: post-call assertions not captured (method unclassified): rust_unit_test (category exception) once crates/ has a Rust port '// port: ES2022IntegrationTest#privat (1) |
| Es6ForOfConverterTest | 3 | 0 | 0 | 3 |  | 0 | post-call assertions not captured: post-call assertions ported as a Rust unit test: after test() (Es6ForOfConverterTest.java:287-301) walks getLastCompiler().getJsRoot() to the `let CID = KEY$1$C (1); post-call assertions not captured: post-call assertions ported as a Rust unit test: after untypedTest.test() (Es6ForOfConverterTest.java:690-728) walks getLastCompiler().getJsRoot() to the lowere (1) |
| RemoveCastNodesAndTrailingCommasTest | 3 | 0 | 0 | 3 |  | 0 | post-call assertions not captured: post-call assertions ported as a Rust unit test: after the hooked call, a NodeTraversal over getLastCompiler().getJsRoot() asserts that a CAST node is left and  (1); post-call assertions not captured: post-call assertions ported as a Rust unit test: after the hooked call, a NodeTraversal over getLastCompiler().getJsRoot() asserts that no CAST node is left and (1) |
| RuntimeLibraryTypedAstInjectionTest | 3 | 0 | 0 | 3 |  | 0 | post-call assertions not captured: post-call assertions ported as a Rust unit test: after testNoWarning() (line 114, record index 0: util/global injected, type checking disabled, no expected outp (1); post-call assertions not captured: post-call assertions ported as a Rust unit test: after test() (line 82, record index 1: util/owns injected, type checking disabled) the test walks getLastCompil (1) |
| PeepholeReplaceKnownMethodsTest | 2 | 0 | 0 | 2 |  | 0 | post-call assertions not captured: post-call assertions ported as a Rust unit test: the hooked call is the fold(...) at the start of assertFoldedStringSurvivesCompilerState; after it the test sav (2) |
| RewriteClassMembersTest | 2 | 0 | 0 | 2 |  | 0 | post-call assertions not captured: post-call assertions not captured (method unclassified) (1); post-call assertions not captured: post-call assertions not captured (method unclassified): rust_unit_test (category exception) once crates/ has a Rust port '// port: RewriteClassMembersTest#test (1) |
| ReplaceMessagesTest | 2 | 0 | 0 | 2 |  | 0 | post-call assertions not captured: post-call assertions not captured (method unclassified): FORMAT.md "Postcondition data" sideEffectFlags encoding (Review fixer round 1): asserts Node.getSideEff (1); post-call assertions not captured: post-call assertions not captured (method unclassified): FORMAT.md "Post-call snapshot" compiler.uniqueIdSupplier: asserts compiler.getUniqueIdSupplier().getUni (1) |
| RenameVarsTest | 2 | 0 | 0 | 2 |  | 0 | post-call assertions not captured: post-call state ported as a Rust unit test: asserts that getLastCompiler().getRoot().getFirstChild() is a ROOT node with getChildCount() >= 2 after test() (Rena (1); post-call assertions not captured: post-call state ported as a Rust unit test: asserts source positions (source file name, lineno, charno, length) of the output AST nodes of getLastCompiler().get (1) |
| ValidityCheckTest | 2 | 0 | 0 | 2 |  | 0 | post-call assertions not captured: post-call assertions not captured (method unclassified): per-record outcome claim: record 6 (testSame('$jscomp;')) has outcome status normal while record 7 (ass (2) |
| PeepholeOptimizationsPassTest | 2 | 0 | 0 | 2 |  | 0 | post-call assertions not captured: post-call assertions ported as a Rust unit test: asserts the Node.FEATURE_SET property of the output SCRIPT node testcode (compiler.getScriptNode("testcode").ge (1); post-call assertions not captured: post-call assertions ported as a Rust unit test: asserts a method-local List<String> (visitationLog) that two test-local anonymous AbstractPeepholeOptimization  (1) |
| StripProtectionTest | 2 | 0 | 0 | 2 |  | 0 | post-call assertions not captured: post-call assertions not captured: captured claim does not hold: record 0: outcome claim needs a non-assertion exception with a message (2) |
| TypeCheckNoTranspileTest | 1 | 0 | 0 | 1 |  | 0 | post-call assertions not captured: post-call assertions not captured (method unclassified) (1) |
| OptimizeParametersTest | 1 | 0 | 0 | 1 |  | 0 | post-call assertions not captured: post-call assertions not captured (method unclassified): FORMAT.md "Postcondition data" sideEffectFlags encoding (Review fixer round 1): asserts Node.getSideEff (1) |
| AggressiveInlineAliasesTest | 1 | 0 | 0 | 1 |  | 0 | post-call assertions not captured: post-call assertions not captured (method unclassified): FORMAT.md "Post-call snapshot" compiler.uniqueIdSupplier: asserts compiler.getUniqueIdSupplier().getUni (1) |
| VarCheckTest | 1 | 0 | 0 | 1 |  | 0 | post-call assertions not captured: post-call assertions not captured (method unclassified) (1) |
| PolymerPassTest | 1 | 1 | 0 | 0 | expected 1 | 0 | expected.postconditions[*]: postcondition lambda com.google.javascript.jscomp.PolymerPassTest$$Lambda (1) |
| ScopedAliasesTest | 1 | 0 | 0 | 1 |  | 0 | post-call assertions not captured: post-call assertions ported as a Rust unit test: after testScoped() (a helper that makes one hooked test() call; record index 10, no postcondition) the test tak (1) |
| RemoveUnusedCodeClassPropertiesTest | 1 | 0 | 0 | 1 |  | 0 | post-call assertions not captured: post-call assertions not captured (method unclassified) (1) |
| DevirtualizeMethodsTest | 1 | 0 | 0 | 1 |  | 0 | post-call assertions not captured: post-call assertions ported as a Rust unit test: after test() (enableTypeCheck + replaceTypesWithColors) checkColorOfRewrittenMethods() asserts the Color object (1) |
| ProcessClosureProvidesAndRequiresTest | 1 | 0 | 0 | 1 |  | 0 | post-call assertions not captured: post-call assertions ported as a Rust unit test: asserts getLineno()/getCharno() of output AST nodes; source positions are compared neither by the AST compariso (1) |
| ClosureIntegrationTest | 1 | 0 | 0 | 1 |  | 0 | post-call assertions not captured: post-call assertions ported as a Rust unit test: after test() (record api 'test', 1 record) asserts Node.getOriginalQualifiedName() == 'Foo.method' and Node.get (1) |
| InlineSimpleMethodsTest | 1 | 0 | 0 | 1 |  | 0 | post-call assertions not captured: post-call assertions ported as a Rust unit test: assertThrows(AssertionError.class, () -> testSame(js)) then hasMessageThat().contains("+    return 2;"): the as (1) |
| ReplaceCssNamesTest | 1 | 0 | 0 | 1 |  | 0 | post-call assertions not captured: post-call assertions not captured: captured claim does not hold: testFieldsAfter.cssNames: the field never changed during the hooked call (input state, not post (1) |
| OptionalChainTypeCheckTest | 1 | 0 | 0 | 1 |  | 0 | post-call assertions not captured: type_check observed_only: the test's assertions on the returned TypeCheckResult are not recorded (1) |
| IsolatePolyfillsTest | 1 | 0 | 0 | 1 |  | 0 | post-call assertions not captured: post-call assertions not captured (method unclassified) (1) |
| CreateSyntheticBlocksTest | 1 | 0 | 0 | 1 |  | 0 | post-call assertions not captured: post-call assertions ported as a Rust unit test: after testSame() asserts on Node objects of getLastCompiler().getJsRoot(): the only SCRIPT's first child is a B (1) |
| J2clPassTest | 1 | 0 | 0 | 1 |  | 0 | post-call assertions not captured: post-call assertions ported as a Rust unit test: asserts that the inlined `Foo` NAME node has the same Color object as the declared `var Foo` NAME node in the o (1) |
| RewriteObjectSpreadTest | 1 | 0 | 0 | 1 |  | 0 | post-call assertions not captured: post-call assertions ported as a Rust unit test: asserts the Color objects attached to output-AST nodes (obj has StandardColors.TOP_OBJECT; the Object.assign ca (1) |
| TranspileOnlyIntegrationTest | 1 | 0 | 0 | 1 |  | 0 | post-call assertions not captured: integration compile: the test's assertions on the returned compiler are not recorded (1) |
| RewriteCatchWithNoBindingTest | 1 | 0 | 0 | 1 |  | 0 | post-call assertions not captured: post-call assertions ported as a Rust unit test: asserts the Color of the added catch binding NAME UNUSED_CATCH$0 of the output AST (getLastCompiler().getRoot() (1) |
| Es6NormalizeShorthandPropertiesTest | 1 | 1 | 0 | 0 | expected 1 | 0 | expected.postconditions[*]: postcondition lambda com.google.javascript.jscomp.Es6NormalizeShorthandPropertiesTest$$Lambda (1) |
| Es6RewriteScriptsToModulesTest | 1 | 0 | 0 | 1 |  | 0 | post-call assertions not captured: vacuous class: every counted record passes with the whole processor replaced by a no-op, and this record has no replay-checked post-call state or postcondition (1) |

Per-class plans: each descriptor's `unrepresentableAudit`/`note` is copied into `gate_0_2.json` (`criteria.e.perClass.*.descriptorNote`).
